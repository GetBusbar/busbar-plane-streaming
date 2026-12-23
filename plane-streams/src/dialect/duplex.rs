// SPDX-License-Identifier: Apache-2.0
//! Connect a caller reader and renderer to a far reader and renderer across the event IR.
use super::{
    caller::{Caller, Transcript},
    caller_reader, far, far_reader,
    negotiated::Negotiated,
};
use crate::{
    codec::ir::{
        codec::{
            peek::{base64_len, reset_frame_arena, Head},
            OpenAiRealtimeCodec, UNREAD_DECODE,
        },
        config::SessionConfig,
        media::AudioFormat,
        usage::IrDuplexUsage,
    },
    ir::{
        bridge::{release_peak, Converter, Limits, Phase, Queue},
        event::{self, Down, Event, Field, Part, Payload, Up},
        seam::{Direction, Drops, Seam},
    },
    provider::{GEMINI_LIVE, OPENAI_REALTIME},
    session::TurnCounters,
    session_pump::{mark_cut, TurnSink},
    session_unit::{Carry, CumulativeUnits},
    splice::LockedKeys,
};
use serde_json::value::RawValue;
use std::{
    borrow::Cow,
    collections::{BTreeMap, VecDeque},
};

/// Queued caller text/mixed-content frames held while a response is active, paired with the input
/// audio format active when each frame arrived so later `session.update` changes cannot corrupt it.
#[derive(Debug, Default)]
struct TextQueue {
    frames: VecDeque<(bytes::Bytes, AudioFormat)>,
    bytes: usize,
    /// The id of the last waiting item, where the caller gave one short enough to anchor on.
    last: Option<String>,
}

impl TextQueue {
    fn push(
        &mut self,
        frame: &[u8],
        id: Option<&str>,
        format: AudioFormat,
        count: usize,
        bytes: usize,
    ) -> bool {
        let size = self.bytes.saturating_add(frame.len());
        if self.frames.len() >= count || size > bytes {
            return false;
        }
        self.frames
            .push_back((bytes::Bytes::copy_from_slice(frame), format));
        self.bytes = size;
        self.last = id
            .filter(|id| id.len() <= crate::playback::MAX_ID_BYTES)
            .map(String::from);
        true
    }

    fn drain(&mut self) -> impl Iterator<Item = (bytes::Bytes, AudioFormat)> + '_ {
        self.bytes = 0;
        self.last = None;
        self.frames.drain(..)
    }
}

/// The far frames of one caller item, held until every part has rendered: the Live API is sent
/// the whole item or none of it. One reused byte buffer with each frame's end, and the audio its
/// parts admit once the item is sent.
#[derive(Default)]
struct Staged {
    bytes: Vec<u8>,
    ends: Vec<usize>,
    heard: Vec<usize>,
}

impl Staged {
    fn clear(&mut self) {
        release_peak(&mut self.bytes);
        self.bytes.clear();
        self.ends.clear();
        self.heard.clear();
    }
    /// Send the staged frames, in order.
    fn send(&self, to: &mut dyn Carry) {
        let mut start = 0;
        for &end in &self.ends {
            to.far_end(&self.bytes[start..end]);
            start = end;
        }
    }
}

impl Carry for Staged {
    fn degraded(&mut self, _: crate::ir::seam::Dropped) {}
    fn far_end(&mut self, frame: &[u8]) {
        self.bytes.extend_from_slice(frame);
        self.ends.push(self.bytes.len());
    }
    fn caller(&mut self, _: &[u8]) {}
}

pub(crate) struct Duplex {
    phase: Phase,
    cfg: Negotiated,
    held_input: AudioFormat,
    limits: Limits,
    caller: Caller,
    drops: Drops,
    held: Queue,
    text: TextQueue,
    /// The waiting items are being sent: each one's place was checked as it was queued.
    replaying: bool,
    calls: BTreeMap<String, String>,
    buf: Vec<u8>,
    staged: Staged,
    arena: bumpalo::Bump,
    up: Converter,
    down: Converter,
    turn: TurnCounters,
    settled: CumulativeUnits,
    report: Option<IrDuplexUsage>,
    owed: bool,
    audio_ticks: u64,
    pending_audio: bool,
    activity: bool,
    suppress: bool,
    implicit: bool,
    /// The bridge itself sent the member a message since the caller was last heard or the model
    /// last spoke: an interruption now answers that message, not the caller's voice.
    own: bool,
    go_away: bool,
}
impl std::fmt::Debug for Duplex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Duplex")
            .field("phase", &self.phase)
            .finish_non_exhaustive()
    }
}

/// The Gemini Live member names a usage report rides under, in either spelling.
const USAGE_MEMBERS: [&str; 2] = ["usageMetadata", "usage_metadata"];

/// Whether a far frame the reader refused names a top-level usage report: the one case its refusal
/// loses usage. A lenient head read: member names only, nothing of what they carry. A frame that is
/// no JSON object names none.
fn carries_usage(bytes: &[u8], arena: &bumpalo::Bump) -> bool {
    Head::read_naming_in(bytes, &USAGE_MEMBERS, arena).is_some_and(|head| head.named)
}

impl Duplex {
    pub fn new(lock: SessionConfig, limits: Limits) -> Self {
        let cfg = Negotiated::new(lock);
        let held_input = cfg.input;
        let up = Converter::new(cfg.input, true);
        let down = Converter::new(cfg.output, false);
        Self {
            phase: Phase::Opened,
            cfg,
            held_input,
            limits,
            caller: Caller::new(limits),
            drops: Drops::default(),
            held: Queue::default(),
            text: TextQueue::default(),
            replaying: false,
            calls: BTreeMap::new(),
            buf: Vec::new(),
            staged: Staged::default(),
            arena: bumpalo::Bump::new(),
            up,
            down,
            turn: TurnCounters::default(),
            settled: CumulativeUnits::default(),
            report: None,
            owed: false,
            audio_ticks: 0,
            pending_audio: false,
            activity: false,
            suppress: false,
            implicit: false,
            own: false,
            go_away: false,
        }
    }
    fn loss(&mut self, path: &'static str, direction: Direction, to: &mut dyn Carry) {
        let (ingress, egress) = (OPENAI_REALTIME, GEMINI_LIVE);
        if let Some(d) = self
            .drops
            .scope(Seam {
                direction,
                ingress,
                egress,
            })
            .note(path)
        {
            to.degraded(d)
        }
    }
    fn settings_losses(&mut self, to: &mut dyn Carry) {
        for path in std::mem::take(&mut self.cfg.lost) {
            self.loss(path, Direction::Request, to)
        }
    }
    fn invalid(&mut self, path: &'static str, id: Option<&str>, to: &mut dyn Carry) {
        self.loss(path, Direction::Request, to);
        self.caller.error("unsupported_event", path, id, to);
    }
    pub fn opened(&mut self, to: &mut dyn Carry) {
        self.settings_losses(to);
        self.caller.session(true, &self.cfg, to)
    }
    pub fn lock_sent(&self) -> bool {
        !self.needs_configure()
    }
    pub fn needs_configure(&self) -> bool {
        self.phase == Phase::Opened
    }
    pub fn configure(&mut self, to: &mut dyn Carry) {
        if self.needs_configure() {
            far::setup(&self.cfg, &mut self.buf, to);
            self.phase = Phase::Configuring;
        }
    }
    pub fn closed(&self) -> bool {
        self.phase == Phase::Closing
    }
    /// The settled turns' units and the open turn's as it would settle now: its counters and the
    /// member's last usage report for it, stated as it arrives (Core keeps the last amount stated).
    pub fn units(&self) -> CumulativeUnits {
        let mut units = self.settled;
        units.turn_closed(self.report.as_ref(), self.turn);
        units
    }
    pub fn owes_session_fee(&self) -> bool {
        true
    }
    pub fn owe_lock(&mut self) {} // Configure writes the lock with the first client patch.
    /// A gated session is never bridged (the plane refuses it at the attempt), so the output
    /// window's hooks only keep the bridge's own path: metering happens as the far frame is read.
    pub fn meter_output(&mut self, _bytes: &[u8]) {}
    /// A screened far frame is translated and metered exactly as an unscreened one.
    pub fn deliver_output(&mut self, frame: &[u8], to: &mut dyn Carry) {
        self.far_end_piece_into(frame, to)
    }
    /// The bridged caller is a socket client, which has no carrier playback checkpoint.
    pub fn output_mark(&mut self, _to: &mut dyn Carry) {}
    fn settle(&mut self) {
        self.settled
            .turn_closed(self.report.take().as_ref(), self.turn.close());
        self.owed = false;
    }
    fn settle_turn_end(&mut self, closing: Option<IrDuplexUsage>) {
        // Closing report supersedes earlier reports for this turn without lowering any counter.
        let final_report = match (self.report.take(), closing) {
            (Some(held), Some(closing)) => Some(held.at_least(closing)),
            (held, closing) => closing.or(held),
        };
        // A still-owed report from a prior closed turn cannot be satisfied by a later turn.
        mark_cut(
            &mut self.settled,
            None,
            self.owed,
            TurnCounters::default(),
            GEMINI_LIVE,
        );
        self.owed = final_report.is_none();
        let counters = self.turn.close();
        if final_report.is_some() || !counters.is_empty() {
            self.settled.turn_closed(final_report.as_ref(), counters);
        }
    }
    /// Settles the open turn at session end, marking truncated if a turn report was missed.
    pub fn end_session(&mut self) {
        if !self.closed() {
            mark_cut(
                &mut self.settled,
                self.report.as_ref(),
                self.owed,
                self.turn,
                GEMINI_LIVE,
            );
            self.settle();
            self.phase = Phase::Closing
        }
    }
    pub fn close_with_reason_into(&mut self, code: &str, seconds: u64, to: &mut dyn Carry) {
        if self.closed() {
            return;
        }
        self.caller.finish(Some("client_cancelled"), to);
        if let Some(frame) = OpenAiRealtimeCodec.ceiling_frame_into(
            code,
            std::time::Duration::from_secs(seconds),
            &mut bytes::BytesMut::new(),
        ) {
            to.caller(&frame)
        }
        self.end_session();
    }
    pub fn close_at_ceiling_into(&mut self, seconds: u64, to: &mut dyn Carry) {
        self.close_with_reason_into("session_expired", seconds, to)
    }
    pub fn far_closed(&mut self, to: &mut dyn Carry) {
        if self.closed() {
            return;
        }
        if self.go_away {
            self.fail(
                crate::reply::BACKEND_SESSION_LIMIT,
                "session_expired",
                "The provider reached its session limit",
                to,
            )
        } else if self.phase != Phase::Ready {
            self.fail(
                crate::reply::BRIDGE_UNAVAILABLE,
                "bridge_unavailable",
                "The provider closed before accepting setup",
                to,
            )
        } else {
            self.caller.finish(Some("client_cancelled"), to);
            self.end_session()
        }
    }
    fn fail(&mut self, diag: u16, code: &str, msg: &str, to: &mut dyn Carry) {
        crate::log_bridge::plane_warn!(
            diag = u64::from(diag),
            reason = code,
            "translated session ended"
        );
        self.caller.finish(Some("client_cancelled"), to);
        self.caller.error(code, msg, None, to);
        self.end_session();
    }
    fn overflow(&mut self, to: &mut dyn Carry) {
        self.fail(
            crate::reply::BRIDGE_OVERFLOW,
            "bridge_queue_overflow",
            "The translated session exceeded its configured capacity",
            to,
        )
    }
    fn input_format_for(format: AudioFormat) -> event::AudioFormat<'static> {
        event::AudioFormat {
            encoding: if format == AudioFormat::Pcm16 {
                "pcm_s16le"
            } else {
                format.wire_name()
            },
            rate: if format == AudioFormat::Pcm16 {
                24000
            } else {
                8000
            },
            channels: 1,
        }
    }
    fn patch(
        &mut self,
        p: &event::SessionPatch<'_>,
        raw: &[event::RawMember<'_>],
        to: &mut dyn Carry,
    ) {
        let (input, output) = (self.cfg.input, self.cfg.output);
        self.cfg.patch(p, self.needs_configure());
        for member in raw {
            let path = match member.name {
                "type" => continue,
                "noise_reduction" => "noise_reduction",
                "speed" => "speed",
                "truncation" => "truncation",
                "tracing" => "tracing",
                "include" => "include",
                _ => "session.update.extension",
            };
            self.loss(path, Direction::Request, to);
        }
        self.settings_losses(to);
        if input != self.cfg.input {
            self.up = Converter::new(self.cfg.input, true)
        }
        self.held_input = self.cfg.input;
        if output != self.cfg.output {
            self.down = Converter::new(self.cfg.output, false)
        }
    }
    pub fn caller_piece_into(&mut self, bytes: &[u8], to: &mut dyn Carry) -> bool {
        self.caller_piece_with_input(bytes, self.cfg.input, to)
    }
    fn caller_piece_with_input(
        &mut self,
        bytes: &[u8],
        input: AudioFormat,
        to: &mut dyn Carry,
    ) -> bool {
        if self.closed() {
            return true;
        }
        release_peak(&mut self.buf);
        let mut arena = std::mem::take(&mut self.arena);
        reset_frame_arena(&mut arena);
        let closed = self.caller_piece_in(bytes, input, &arena, to);
        reset_frame_arena(&mut arena);
        self.arena = arena;
        closed
    }
    fn caller_piece_in(
        &mut self,
        bytes: &[u8],
        input: AudioFormat,
        arena: &bumpalo::Bump,
        to: &mut dyn Carry,
    ) -> bool {
        let Some(e) = caller_reader(bytes, arena, Self::input_format_for(input)) else {
            // Nothing of the event can be carried: the caller is told, by its own id where one
            // can still be read.
            let id = crate::spans::last_member(bytes, "event_id")
                .flatten()
                .filter(|raw| raw.len() <= crate::playback::MAX_ID_BYTES)
                .and_then(crate::spans::text_of);
            self.invalid("client_event", id.as_deref(), to);
            return false;
        };
        if self.needs_configure() {
            match &e.kind {
                Up::Configure(p) => {
                    self.patch(p, e.unmodeled, to);
                    self.configure(to);
                    return false;
                }
                Up::Audio(_) | Up::Commit | Up::Item(_) | Up::ToolResult(_) => self.configure(to),
                Up::Respond(r) if !r.out_of_band => self.configure(to),
                _ => {
                    self.apply(&e, input, to);
                    return self.closed();
                }
            }
        }
        if self.phase == Phase::Configuring {
            if let Up::Configure(p) = &e.kind {
                self.held_input = self.cfg.next_input(self.held_input, p);
            }
            let held_input = self.held_input;
            let ticks = |c: &event::Chunk<'_>| match c.payload {
                Payload::Base64(s) => base64_len(s).map_or(0, |n| Self::ticks_for(held_input, n)),
                _ => 0,
            };
            let time = match &e.kind {
                Up::Audio(c) => ticks(c),
                Up::Item(i) => i
                    .parts
                    .iter()
                    .filter_map(|p| {
                        if let Part::Audio { chunk, .. } = p {
                            Some(ticks(chunk))
                        } else {
                            None
                        }
                    })
                    .fold(0, u64::saturating_add),
                _ => 0,
            };
            if !self.held.push(
                bytes,
                time,
                self.limits.held_events,
                self.limits.held_bytes,
                u64::from(self.limits.held_audio_ms) * 48,
            ) {
                self.overflow(to)
            }
        } else {
            self.apply(&e, input, to)
        }
        self.closed()
    }
    fn ticks_for(format: AudioFormat, n: usize) -> u64 {
        (n as u64).saturating_mul(48) / format.bytes_per_ms()
    }
    fn admit_in(&mut self, format: AudioFormat, n: usize) {
        self.turn.admit_audio(format, n);
        self.audio_ticks = self.audio_ticks.saturating_add(Self::ticks_for(format, n))
    }
    fn admit(&mut self, n: usize) {
        self.admit_in(self.cfg.input, n)
    }
    fn apply(&mut self, e: &Event<'_, Up<'_>>, input: AudioFormat, to: &mut dyn Carry) {
        match &e.kind {
            Up::Configure(p) => {
                self.patch(p, e.unmodeled, to);
                self.caller.session(false, &self.cfg, to)
            }
            Up::Audio(c) => {
                if let Payload::Base64(s) = c.payload {
                    if let Some((data, n)) = self.up.convert(s, true) {
                        if self.cfg.manual() && !self.activity {
                            to.far_end(far::START);
                            self.activity = true
                        }
                        far::audio(data, &mut self.buf, to);
                        self.admit(n);
                        self.pending_audio = true;
                        self.own = false;
                    } else {
                        self.loss("input_audio_buffer.append", Direction::Request, to)
                    }
                }
            }
            Up::Commit => {
                if self.cfg.manual() {
                    if self.activity {
                        to.far_end(far::END);
                        self.activity = false;
                        self.implicit = true;
                        self.pending_audio = false;
                        self.caller.commit(self.audio_ticks / 48, to);
                        self.loss("input_audio_buffer.commit", Direction::Request, to)
                    }
                } else {
                    to.far_end(far::STREAM_END)
                }
            }
            // The clear is not carried: the member's manual activity stays open for the commit
            // that ends it.
            Up::Clear => self.loss("input_audio_buffer.clear", Direction::Request, to),
            Up::Truncate { .. } => self.loss("conversation.item.truncate", Direction::Request, to),
            // The bridge answers from the items it rendered; the Live API has no peer.
            Up::Retrieve(id) => match self.caller.retrieve(id, to) {
                Some(true) => self.loss("conversation.item.retrieve", Direction::Request, to),
                Some(false) => {}
                None => self.invalid("conversation.item.retrieve", e.event_id, to),
            },
            Up::Delete(_) => self.invalid("conversation.item.delete", e.event_id, to),
            Up::Item(item) => {
                let waits = self.caller.active()
                    && item.parts.iter().any(|p| matches!(p, Part::Text { .. }));
                // An item that will wait goes after the last one waiting, where there is one.
                let queued = waits && !self.text.frames.is_empty();
                let last = if queued {
                    self.text.last.as_deref()
                } else {
                    self.caller.last()
                };
                let misplaced = match item.previous_id {
                    Field::Value(id) => last != Some(id),
                    Field::Null => queued || last.is_some(),
                    Field::Absent => false,
                };
                if misplaced && !self.replaying {
                    self.invalid("previous_item_id", e.event_id, to);
                    return;
                }
                if item
                    .role
                    .is_some_and(|role| !matches!(role, "assistant" | "user"))
                {
                    self.loss("conversation.item.role", Direction::Request, to);
                    return;
                }
                if waits {
                    if !self.text.push(
                        e.origin.bytes,
                        item.id,
                        input,
                        self.limits.text_items,
                        self.limits.text_bytes,
                    ) {
                        self.overflow(to)
                    }
                    return;
                }
                // Every part renders before any reaches the member: an item the Live API cannot
                // carry whole, or that answers a call the member never made (or already had
                // answered), is dropped whole and never echoed.
                self.staged.clear();
                for part in item.parts {
                    if let Part::ToolResult(r) = part {
                        if !self.calls.contains_key(r.call_id) {
                            self.loss("function_call_output.unknown_call", Direction::Request, to);
                            return;
                        }
                        far::result(
                            r.call_id,
                            &self.calls[r.call_id],
                            r.output.unwrap_or_default(),
                            &mut self.buf,
                            &mut self.staged,
                        );
                        continue;
                    }
                    let mut history_audio;
                    let audio = if let Part::Audio {
                        chunk:
                            event::Chunk {
                                payload: Payload::Base64(s),
                                ..
                            },
                        ..
                    } = part
                    {
                        history_audio = Converter::new(input, true);
                        history_audio.convert(s, true)
                    } else {
                        None
                    };
                    if !far::item_part(
                        if item.role == Some("assistant") || matches!(part, Part::ToolCall(_)) {
                            "model"
                        } else {
                            "user"
                        },
                        part,
                        audio.map(|a| a.0),
                        &mut self.buf,
                        &mut self.staged,
                    ) {
                        self.loss("conversation.item.content", Direction::Request, to);
                        return;
                    }
                    if let Some((_, n)) = audio {
                        self.staged.heard.push(n)
                    }
                }
                for part in item.parts {
                    if let Part::ToolResult(r) = part {
                        self.calls.remove(r.call_id);
                        self.implicit = true;
                    }
                }
                // A turn left open waits for its completion, whatever the member was to answer.
                if item
                    .parts
                    .iter()
                    .any(|p| !matches!(p, Part::ToolResult(_) | Part::Media(_)))
                {
                    self.implicit = false;
                    self.own = true;
                }
                self.staged.send(to);
                let heard = std::mem::take(&mut self.staged.heard);
                for &n in &heard {
                    self.admit_in(input, n)
                }
                self.staged.heard = heard;
                self.echo_item(e.origin.bytes, item.id, to);
            }
            Up::ToolResult(r) => {
                if self.tool_result(r, to) {
                    // The caller's own item id stays its insertion anchor, as on the item path.
                    self.echo_item(e.origin.bytes, None, to)
                }
            }
            Up::Respond(r) => {
                if r.out_of_band {
                    self.invalid("response.create.out_of_band", e.event_id, to);
                    return;
                }
                if self.caller.active() {
                    self.caller.error(
                        "conversation_already_has_active_response",
                        "A response is already in progress.",
                        e.event_id,
                        to,
                    );
                    return;
                }
                if r.overrides.is_some() {
                    self.loss("response.create.overrides", Direction::Request, to)
                }
                // Each request states its own metadata: an earlier one's names another response.
                self.caller.metadata = match r.metadata {
                    Field::Value(raw) => serde_json::from_slice(raw.0).ok(),
                    _ => None,
                };
                if !std::mem::take(&mut self.implicit) {
                    to.far_end(far::GREET);
                    self.own = true;
                    self.loss("response.create.greet_first", Direction::Request, to)
                }
            }
            Up::Cancel(id) => {
                if !self.caller.active() || id.is_some_and(|id| !self.caller.matches_response(id)) {
                    self.invalid("response.cancel.idle", e.event_id, to)
                } else {
                    self.down.reset();
                    self.caller.finish(Some("client_cancelled"), to);
                    self.suppress = true;
                    self.loss("response.cancel", Direction::Request, to);
                    self.flush(true, to)
                }
            }
            Up::Native(kind) => {
                let path = match *kind {
                    "output_audio_buffer.clear" => "output_audio_buffer.clear",
                    "session.close" => "session.close",
                    "transcription_session.update" => "transcription_session.update",
                    _ => "session.input_audio_buffer.append",
                };
                self.loss(path, Direction::Request, to)
            }
            _ => {}
        }
    }
    /// Echo the caller's item, under `id` or, where none was read, the id the item itself names.
    fn echo_item(&mut self, frame: &[u8], id: Option<&str>, to: &mut dyn Carry) {
        #[derive(serde::Deserialize)]
        struct Envelope<'a> {
            #[serde(borrow)]
            item: &'a RawValue,
        }
        #[derive(serde::Deserialize)]
        struct Named<'a> {
            #[serde(default, borrow)]
            id: Option<Cow<'a, str>>,
        }
        if let Ok(e) = serde_json::from_slice::<Envelope<'_>>(frame) {
            let named = match id {
                Some(_) => None,
                None => serde_json::from_str::<Named<'_>>(e.item.get()).ok(),
            };
            let id = id.or_else(|| named.as_ref()?.id.as_deref());
            // The echoed id is retained as an insertion anchor: one longer than the bound is
            // replaced by an id the bridge mints, never kept.
            let id = match id {
                Some(id) if id.len() > crate::playback::MAX_ID_BYTES => {
                    self.loss("conversation.item.id", Direction::Request, to);
                    None
                }
                id => id,
            };
            self.caller.caller_item(id, e.item, to)
        }
    }
    fn tool_result(&mut self, r: &event::ToolResult<'_>, to: &mut dyn Carry) -> bool {
        if let Some(name) = self.calls.remove(r.call_id) {
            far::result(
                r.call_id,
                &name,
                r.output.unwrap_or_default(),
                &mut self.buf,
                to,
            );
            self.implicit = true;
            true
        } else {
            self.loss("function_call_output.unknown_call", Direction::Request, to);
            false
        }
    }
    fn flush(&mut self, text: bool, to: &mut dyn Carry) {
        if text {
            let mut queue = std::mem::take(&mut self.text);
            self.replaying = true;
            for (frame, format) in queue.drain() {
                if self.caller_piece_with_input(&frame, format, to) {
                    break;
                }
            }
            self.replaying = false;
        } else {
            let mut queue = std::mem::take(&mut self.held);
            for frame in queue.drain() {
                if self.caller_piece_into(&frame, to) {
                    break;
                }
            }
        }
    }
    pub fn far_end_piece_into(&mut self, bytes: &[u8], to: &mut dyn Carry) {
        if self.closed() {
            return;
        }
        release_peak(&mut self.buf);
        let mut arena = std::mem::take(&mut self.arena);
        reset_frame_arena(&mut arena);
        self.far_end_piece_in(bytes, &arena, to);
        reset_frame_arena(&mut arena);
        self.arena = arena;
    }
    fn far_end_piece_in(&mut self, bytes: &[u8], arena: &bumpalo::Bump, to: &mut dyn Carry) {
        let Some(frame) = far_reader(bytes, None, arena) else {
            // Unreadable frames state nothing; mark unread only if a top-level usage member was lost.
            crate::log_bridge::plane_debug!(
                delivered = bytes.len(),
                "unreadable provider frame: nothing is stated for it"
            );
            if carries_usage(bytes, arena) {
                self.settled.unread(UNREAD_DECODE, GEMINI_LIVE);
            }
            if self.phase != Phase::Ready {
                self.fail(
                    crate::reply::BRIDGE_UNAVAILABLE,
                    "bridge_unavailable",
                    "The provider returned an unreadable setup response",
                    to,
                )
            }
            return;
        };
        let Down::Batch(es) = frame.event.kind else {
            return;
        };
        // A report carried beside turnComplete belongs to that turn, in either JSON member order,
        // taking precedence over any earlier owed report (matching native SessionPump). Count all
        // provider tool openings upfront so rendering overflow or suppression never drops charges.
        let mut frame_report: Option<IrDuplexUsage> = None;
        let mut has_turn_complete = false;
        let mut has_turn_content = false;
        let mut tool_opens: u64 = 0;
        let mut ready = self.phase == Phase::Ready;
        for e in es {
            match e {
                Down::Ready(_) if self.phase == Phase::Configuring => ready = true,
                Down::Usage(u) => {
                    frame_report = Some(match frame_report {
                        Some(held) => held.at_least(*u),
                        None => *u,
                    });
                }
                // An unreadable report states nothing; its turn end is still read below.
                Down::UsageUnread => self.settled.unread(UNREAD_DECODE, GEMINI_LIVE),
                Down::TurnComplete => has_turn_complete = true,
                Down::ToolOpens(count) if ready => {
                    has_turn_content = true;
                    tool_opens = tool_opens.saturating_add(*count);
                }
                Down::ToolCall { .. } if ready => {
                    has_turn_content = true;
                    tool_opens = tool_opens.saturating_add(1);
                }
                Down::ItemAdded(item) if ready => {
                    has_turn_content = true;
                    let inline = item
                        .parts
                        .iter()
                        .filter(|part| matches!(part, Part::ToolCall(_)))
                        .count() as u64;
                    tool_opens = tool_opens.saturating_add(inline);
                }
                Down::AudioDelta { .. } | Down::TextDelta { .. } | Down::TranscriptDelta { .. }
                    if ready =>
                {
                    has_turn_content = true;
                }
                _ => {}
            }
        }
        if tool_opens > 0 {
            self.turn.open_tool_calls(tool_opens);
        }
        if let Some(u) = frame_report.take() {
            if (has_turn_complete || has_turn_content) && self.owed {
                mark_cut(
                    &mut self.settled,
                    None,
                    true,
                    TurnCounters::default(),
                    GEMINI_LIVE,
                );
                self.owed = false;
            }
            self.usage(u);
        }
        let mut tools = false;
        // The object's turn end closes the response and settles the turn once everything the
        // object carries is read, in whatever member order: its content and its tool calls (and
        // their counters) belong to the turn it ends. A cancelled or interrupted response stays
        // silenced through the whole object that closes it; the suppression lifts after it.
        let mut complete = false;
        let mut resume = false;
        for e in es {
            if self.closed() {
                break;
            }
            match e {
                Down::Ready(_) if self.phase == Phase::Configuring => {
                    self.phase = Phase::Ready;
                    self.held_input = self.cfg.input;
                    self.caller.session(false, &self.cfg, to);
                    self.flush(false, to)
                }
                Down::Error { message, .. } => {
                    if let Some(u) = frame_report.take() {
                        self.usage(u);
                    }
                    crate::log_bridge::plane_warn!(
                        provider = *message,
                        "the member refused the bridged session"
                    );
                    self.fail(
                        crate::reply::BRIDGE_UNAVAILABLE,
                        "bridge_unavailable",
                        message,
                        to,
                    )
                }
                Down::GoAway { .. } => {
                    self.go_away = true;
                }
                Down::ToolCancel(ids) => {
                    for id in *ids {
                        self.calls.remove(*id);
                    }
                }
                _ if self.phase != Phase::Ready => {}
                Down::TurnComplete => complete = true,
                Down::Interrupted => {
                    self.down.reset();
                    // The member reports an interruption for a message as it does for speech: with
                    // no caller audio waiting, one after the caller's own cancel or after a message
                    // the bridge sent is no speech of the caller's.
                    let cancelled = std::mem::replace(&mut self.suppress, true);
                    let own = std::mem::take(&mut self.own) || cancelled;
                    resume = true;
                    self.caller.finish(Some("turn_detected"), to);
                    if self.pending_audio || !own {
                        self.caller.start_speech(self.audio_ticks / 48, to);
                    }
                    self.flush(true, to)
                }
                Down::ToolOpens(_) => {
                    self.loss("toolCall.functionCalls", Direction::Response, to);
                }
                Down::ToolCall { call, .. } => {
                    if !self.suppress {
                        self.tool(call, to);
                        tools = true
                    }
                }
                _ if self.suppress => {}
                Down::SpeechStarted { .. } => {
                    self.down.reset();
                    self.caller.finish(Some("turn_detected"), to);
                    self.caller.start_speech(self.audio_ticks / 48, to)
                }
                Down::SpeechStopped { .. } => {
                    self.caller.commit(self.audio_ticks / 48, to);
                    self.pending_audio = false
                }
                Down::ItemAdded(item) => {
                    self.own = false;
                    // Only output that opens a response ends the caller's turn: audio sent while
                    // the model speaks belongs to the turn after it.
                    if !self.caller.active() && (self.pending_audio || self.caller.speaking()) {
                        self.caller.commit(self.audio_ticks / 48, to);
                        self.pending_audio = false
                    }
                    self.implicit = false;
                    for part in item.parts {
                        match part {
                            // The model's reasoning is never its answer.
                            Part::Text {
                                kind: "thought", ..
                            } => self.loss("serverContent.modelTurn.part", Direction::Response, to),
                            Part::Native {
                                kind: "thought", ..
                            } => {}
                            Part::Text { text, .. } => {
                                if !self.caller.delta(false, text, to) {
                                    self.overflow(to);
                                }
                            }
                            Part::Audio { chunk, .. } if chunk.format.rate == 24000 => {
                                if let Payload::Base64(s) = chunk.payload {
                                    match self.down.convert_protojson(s, false) {
                                        Some((audio, _)) => {
                                            if !self.caller.delta(true, audio, to) {
                                                self.overflow(to);
                                            }
                                        }
                                        None => self.loss(
                                            "serverContent.modelTurn.part",
                                            Direction::Response,
                                            to,
                                        ),
                                    }
                                }
                            }
                            Part::ToolCall(call) => {
                                self.tool(call, to);
                                tools = true
                            }
                            _ => self.loss("serverContent.modelTurn.part", Direction::Response, to),
                        }
                        if self.closed() {
                            break;
                        }
                    }
                }
                Down::TranscriptDelta {
                    text: Some(s),
                    input: false,
                    ..
                } => match self.caller.transcript(s, to) {
                    Transcript::Sent => {}
                    Transcript::Dropped => {
                        self.loss("serverContent.outputTranscription", Direction::Response, to)
                    }
                    Transcript::Overflow => self.overflow(to),
                },
                Down::Native(kind) => match *kind {
                    "serverContent.groundingMetadata" => {
                        self.loss("groundingMetadata", Direction::Response, to)
                    }
                    "serverContent.urlContextMetadata" => {
                        self.loss("urlContextMetadata", Direction::Response, to)
                    }
                    "sessionResumptionUpdate" => {
                        self.loss("sessionResumptionUpdate", Direction::Response, to)
                    }
                    _ => {}
                },
                _ => {}
            }
        }
        if self.closed() {
            return;
        }
        if complete {
            self.settle_turn_end(frame_report.take());
            self.implicit = false;
            self.own = false;
            // A turn that ended with no output answers the request its metadata came with.
            if !self.suppress && !self.caller.active() {
                self.caller.metadata = None;
            }
        } else if let Some(u) = frame_report.take() {
            self.usage(u);
        }
        if complete || resume {
            self.suppress = false;
        }
        if complete || tools {
            self.caller.finish(None, to);
            self.flush(true, to)
        }
    }
    fn tool(&mut self, c: &event::ToolCall<'_>, to: &mut dyn Carry) {
        let Some(name) = c.name else { return };
        let generated;
        let id = match c.call_id {
            Some(id) => id,
            None => {
                generated = self.caller.call_id();
                &generated
            }
        };
        if !self.calls.contains_key(id) && self.calls.len() >= self.limits.calls {
            self.overflow(to);
            return;
        }
        self.calls.insert(id.into(), name.into());
        let args = c
            .structured_arguments
            .and_then(|r| std::str::from_utf8(r.0).ok())
            .unwrap_or("{}");
        if !self.caller.tool(id, name, args, to) {
            self.overflow(to);
        }
    }
    fn usage(&mut self, u: IrDuplexUsage) {
        if std::mem::take(&mut self.owed) {
            // The preceding boundary already settled its counters. This turn stays open.
            self.settled.turn_closed(Some(&u), TurnCounters::default());
        } else {
            // Keep running turn usage monotonic across updates.
            self.report = Some(match self.report.take() {
                Some(held) => held.at_least(u),
                None => u,
            });
        }
    }
}

#[cfg(test)]
#[path = "../tests/bridge.rs"]
mod tests;
