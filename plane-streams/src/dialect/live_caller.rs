// SPDX-License-Identifier: Apache-2.0
//! Serve a Live caller from a member of the other socket dialect across the event IR. The two
//! readers are chosen in the dialect entry; the caller's messages are written by the caller
//! dialect's server writer (`serve`), the member's by its client writer (`dial`).
use super::{dial, live_reader, member_reader, serve};
use crate::{
    codec::ir::{
        codec::peek::{base64_len_any_alphabet, reset_frame_arena},
        config::{IrVad, SessionConfig},
        media::AudioFormat,
        usage::IrDuplexUsage,
    },
    ir::{
        bridge::{release_peak, Converter, Limits, Phase, Queue},
        event::{self, Down, Part, Payload, RawMember, Up},
        seam::{Direction, Drops, Seam},
    },
    session::TurnCounters,
    session_pump::{mark_cut, TurnSink},
    session_unit::{Carry, CumulativeUnits},
    splice::Rule,
};
use serde_json::value::RawValue;
use std::collections::{BTreeMap, BTreeSet};

/// The audio both ends of the member's socket carry: 24 kHz PCM16, mono.
const MEMBER_AUDIO: event::AudioFormat<'static> = event::AudioFormat {
    encoding: "pcm_s16le",
    rate: 24_000,
    channels: 1,
};

pub(crate) struct LiveDuplex {
    phase: Phase,
    lock: SessionConfig,
    rule: Rule,
    limits: Limits,
    drops: Drops,
    /// Caller frames that arrived before the member was ready, in order.
    held: Queue,
    /// The member's open function calls: call id to name.
    calls: BTreeMap<String, String>,
    /// The member's function calls opened in the response in progress whose arguments have not
    /// ended: call id to name.
    named: BTreeMap<String, String>,
    /// The calls of the response in progress already told to the caller.
    said: BTreeSet<String>,
    buf: Vec<u8>,
    scratch: Vec<u8>,
    arena: bumpalo::Bump,
    up: Converter,
    turn: TurnCounters,
    settled: CumulativeUnits,
    /// The last `response.done` carried no readable report: its turn ended with its report owed.
    owed: bool,
    /// Lock values the member cannot take, noted at the 101.
    lost: Vec<&'static str>,
    /// The session's activity is signalled by the caller (`activityStart` / `activityEnd`).
    manual: bool,
    /// A response of the member is in progress.
    active: bool,
    /// The response in progress was interrupted: what it still says is not the caller's.
    suppress: bool,
    /// The response in progress asked for a function call: its end is not the turn's.
    tooled: bool,
    /// A response ended in a function call: Live's model turn is still open for the caller's
    /// `toolResponse`, so its `turnComplete` is still owed to the caller.
    open: bool,
    /// The caller asked for transcripts of the model's speech.
    transcribe: bool,
    /// The member sent a transcript delta of the caller's current input.
    heard: bool,
    /// The member announced the end of its session.
    go_away: bool,
    /// The caller's `setup` became the member's `session.update`: the session fee is owed from
    /// here on, and never for a session closed before it (a refused setup, a close or a far end
    /// lost while the setup was awaited).
    setup_sent: bool,
}
impl std::fmt::Debug for LiveDuplex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LiveDuplex")
            .field("phase", &self.phase)
            .finish_non_exhaustive()
    }
}
impl LiveDuplex {
    pub fn new(mut lock: SessionConfig, limits: Limits) -> Self {
        // The caller's audio is the Live API's own PCM16; the member hears and speaks 24 kHz PCM16.
        // The two paths it rewrites, recorded in a fixed pair and pushed into the duplex's own `lost`.
        let mut rewritten: [Option<&'static str>; 2] = [None; 2];
        for (slot, (path, format)) in rewritten.iter_mut().zip([
            ("audio.input.format", &mut lock.input_audio_format),
            ("audio.output.format", &mut lock.output_audio_format),
        ]) {
            if matches!(*format, Some(f) if f != AudioFormat::Pcm16) {
                *slot = Some(path);
            }
            *format = Some(AudioFormat::Pcm16);
        }
        let manual = matches!(lock.turn_detection, Some(None));
        let mut this = Self {
            phase: Phase::Opened,
            rule: dial::rule(&lock),
            lock,
            limits,
            drops: Drops::default(),
            held: Queue::default(),
            calls: BTreeMap::new(),
            named: BTreeMap::new(),
            said: BTreeSet::new(),
            buf: Vec::new(),
            scratch: Vec::new(),
            arena: bumpalo::Bump::new(),
            up: Converter::widen(),
            turn: TurnCounters::default(),
            settled: CumulativeUnits::default(),
            owed: false,
            lost: Vec::new(),
            manual,
            active: false,
            suppress: false,
            tooled: false,
            open: false,
            transcribe: false,
            heard: false,
            go_away: false,
            setup_sent: false,
        };
        this.lost.extend(rewritten.into_iter().flatten());
        this
    }
    fn loss(&mut self, path: &'static str, direction: Direction, to: &mut dyn Carry) {
        if let Some(d) = self
            .drops
            .scope(Seam {
                direction,
                ingress: crate::provider::GEMINI_LIVE,
                egress: crate::provider::OPENAI_REALTIME,
            })
            .note(path)
        {
            to.degraded(d)
        }
    }
    /// The member accepted the socket: the caller hears nothing until its own `setup` is taken.
    pub fn opened(&mut self, to: &mut dyn Carry) {
        for path in std::mem::take(&mut self.lost) {
            self.loss(path, Direction::Request, to)
        }
    }
    /// The caller's `setup` was forwarded: the member has the locked session.
    pub fn lock_sent(&self) -> bool {
        self.setup_sent
    }
    /// A Live caller configures with its first message, `setup`, which the protocol requires
    /// before any other; the bridge has no timer to configure it ahead of that.
    pub fn needs_configure(&self) -> bool {
        false
    }
    pub fn configure(&mut self, _to: &mut dyn Carry) {}
    pub fn closed(&self) -> bool {
        self.phase == Phase::Closing
    }
    pub fn units(&self) -> CumulativeUnits {
        let mut units = self.settled;
        units.turn_closed(None, self.turn);
        units
    }
    pub fn owes_session_fee(&self) -> bool {
        true
    }
    pub fn owe_lock(&mut self) {} // The caller's setup carries the lock.
    /// A gated session is never bridged (the plane refuses it at the attempt).
    pub fn meter_output(&mut self, _bytes: &[u8]) {}
    pub fn deliver_output(&mut self, frame: &[u8], to: &mut dyn Carry) {
        self.far_end_piece_into(frame, to)
    }
    pub fn output_mark(&mut self, _to: &mut dyn Carry) {}
    /// The session ends: its open turn settles once. CUT RULE (INTERFACE-MOVE row 11, LU_TRUNCATED),
    /// the session door's own rule ([`mark_cut`]): the member's report rides its `response.done`,
    /// which ends the turn, so an open turn never holds one; where the open turn counted caller
    /// audio or a tool call, or the last turn's report never came, the unit is marked truncated,
    /// once. The counters it did read still settle.
    pub fn end_session(&mut self) {
        if !self.closed() {
            mark_cut(
                &mut self.settled,
                None,
                self.owed,
                self.turn,
                crate::provider::OPENAI_REALTIME,
            );
            self.settled.turn_closed(None, self.turn.close());
            self.phase = Phase::Closing
        }
    }
    /// The session ends on the gateway's terms: Live's only word for it is `goAway`, with the
    /// drain window where core gave one and no time left otherwise.
    pub fn close_with_reason_into(&mut self, code: &str, seconds: u64, to: &mut dyn Carry) {
        if self.closed() {
            return;
        }
        let left = if code == "server_draining" {
            seconds
        } else {
            0
        };
        serve::go_away(left, &mut self.buf, to);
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
            self.fail(crate::reply::BACKEND_SESSION_LIMIT, "session_expired", to)
        } else if self.phase != Phase::Ready {
            self.fail(crate::reply::BRIDGE_UNAVAILABLE, "bridge_unavailable", to)
        } else {
            serve::go_away(0, &mut self.buf, to);
            self.end_session()
        }
    }
    fn fail(&mut self, diag: u16, reason: &str, to: &mut dyn Carry) {
        tracing::warn!(diag = u64::from(diag), reason, "translated session ended");
        serve::go_away(0, &mut self.buf, to);
        self.end_session();
    }
    fn overflow(&mut self, to: &mut dyn Carry) {
        self.fail(crate::reply::BRIDGE_OVERFLOW, "bridge_queue_overflow", to)
    }

    pub fn caller_piece_into(&mut self, bytes: &[u8], to: &mut dyn Carry) -> bool {
        if self.closed() {
            return true;
        }
        release_peak(&mut self.buf);
        release_peak(&mut self.scratch);
        let mut arena = std::mem::take(&mut self.arena);
        reset_frame_arena(&mut arena);
        let closed = self.caller_piece_in(bytes, &arena, to);
        reset_frame_arena(&mut arena);
        self.arena = arena;
        closed
    }
    fn caller_piece_in(&mut self, bytes: &[u8], arena: &bumpalo::Bump, to: &mut dyn Carry) -> bool {
        let Some(frame) = live_reader(bytes, arena) else {
            return false;
        };
        let Up::Batch(events) = &frame.event.kind else {
            return false;
        };
        if self.phase == Phase::Opened {
            if let Some(Up::Configure(setup)) =
                events.iter().find(|e| matches!(e, Up::Configure(_)))
            {
                self.setup(setup, frame.event.unmodeled, to);
                return self.closed();
            }
        }
        if self.phase != Phase::Ready {
            // Live requires `setup` first; anything else waits, in order, for the member.
            self.hold(bytes, events, to);
            return self.closed();
        }
        let mut answered = false;
        for e in events.iter() {
            if self.closed() {
                break;
            }
            answered |= self.apply(e, to);
        }
        if answered && !self.closed() {
            // Live continues the model's turn on a tool response; Realtime is asked to.
            to.far_end(dial::RESPOND)
        }
        self.closed()
    }
    fn hold(&mut self, bytes: &[u8], events: &[Up<'_>], to: &mut dyn Carry) {
        let time = events
            .iter()
            .filter_map(|e| match e {
                Up::Audio(c) => Some(Self::ticks(c)),
                _ => None,
            })
            .fold(0, u64::saturating_add);
        if !self.held.push(
            bytes,
            time,
            self.limits.held_events,
            self.limits.held_bytes,
            u64::from(self.limits.held_audio_ms) * 48,
        ) {
            self.overflow(to)
        }
    }
    /// The chunk's duration in 1/48,000 s.
    fn ticks(c: &event::Chunk<'_>) -> u64 {
        let Payload::Base64(s) = c.payload else {
            return 0;
        };
        base64_len_any_alphabet(s).map_or(0, |n| {
            (n as u64).saturating_mul(24_000) / u64::from(c.format.rate.max(1))
        })
    }
    fn setup(&mut self, p: &event::SessionPatch<'_>, extra: &[RawMember<'_>], to: &mut dyn Carry) {
        for member in extra {
            let path = match member.name {
                "outputAudioTranscription" => {
                    self.transcribe = true;
                    continue;
                }
                "model" => continue,
                "inputAudioTranscription" => "setup.inputAudioTranscription",
                "contextWindowCompression" => "setup.contextWindowCompression",
                "sessionResumption" => "setup.sessionResumption",
                "proactivity" => "setup.proactivity",
                "enableAffectiveDialog" => "setup.enableAffectiveDialog",
                _ => "setup.extension",
            };
            self.loss(path, Direction::Request, to);
        }
        if !matches!(p.voice, event::Field::Absent) {
            // Live voice names are not Realtime voices: the member speaks the operator's voice
            // for its own protocol.
            self.loss(
                "setup.generationConfig.speechConfig",
                Direction::Request,
                to,
            );
        }
        let mut caller_vad: Option<Option<IrVad>> = None;
        if let event::Field::Value(raw) = p.turn_detection {
            match serve::activity(raw.0) {
                Some((vad, lost)) => {
                    if lost {
                        self.loss("setup.realtimeInputConfig", Direction::Request, to)
                    }
                    caller_vad = Some(vad)
                }
                None => self.loss("setup.realtimeInputConfig", Direction::Request, to),
            }
        }
        // The operator's written detection wins over the caller's (the splice cuts the caller's).
        self.manual = match (&self.lock.turn_detection, &caller_vad) {
            (Some(locked), _) => locked.is_none(),
            (None, Some(asked)) => asked.is_none(),
            (None, None) => false,
        };
        dial::session_update(
            p,
            caller_vad.as_ref().map(Option::as_ref),
            &self.rule,
            &mut self.scratch,
            &mut self.buf,
            to,
        );
        self.setup_sent = true;
        self.phase = Phase::Configuring;
    }
    fn audio(&mut self, c: &event::Chunk<'_>, to: &mut dyn Carry) {
        let Payload::Base64(s) = c.payload else {
            return;
        };
        match c.format.rate {
            16_000 => match self.up.convert_protojson(s, true) {
                Some((data, n)) => {
                    dial::append(data, &mut self.buf, to);
                    self.turn.admit_audio(AudioFormat::Pcm16At16k, n);
                }
                None => self.loss("realtimeInput.audio.data", Direction::Request, to),
            },
            24_000 => match self.up.normalize_standard(s) {
                Some((data, n)) => {
                    dial::append(data, &mut self.buf, to);
                    self.turn.admit_audio(AudioFormat::Pcm16, n);
                }
                None => self.loss("realtimeInput.audio.data", Direction::Request, to),
            },
            _ => self.loss("realtimeInput.audio.rate", Direction::Request, to),
        }
    }
    /// Apply one caller event; `true` where it answered a function call.
    fn apply(&mut self, e: &Up<'_>, to: &mut dyn Carry) -> bool {
        match e {
            Up::Configure(_) => self.loss("setup", Direction::Request, to),
            Up::Audio(c) => self.audio(c, to),
            Up::ActivityStart => {
                if self.active && !self.suppress {
                    to.far_end(dial::CANCEL);
                    self.interrupt(to)
                }
            }
            // Live takes activity signals only with its automatic detection disabled; the member's
            // own detection ends an automatic turn.
            Up::ActivityEnd if self.manual => {
                to.far_end(dial::COMMIT);
                to.far_end(dial::RESPOND)
            }
            Up::ActivityEnd => self.loss("realtimeInput.activityEnd", Direction::Request, to),
            Up::AudioStreamEnd => self.loss("realtimeInput.audioStreamEnd", Direction::Request, to),
            Up::Text(text) => {
                dial::item(&dial::Item::UserText(text), &mut self.buf, to);
                to.far_end(dial::RESPOND)
            }
            Up::Video(_) => self.loss("realtimeInput.video", Direction::Request, to),
            Up::Native(_) => self.loss("realtimeInput.mediaResolution", Direction::Request, to),
            Up::Item(item) => self.history(item, to),
            Up::Respond(_) => to.far_end(dial::RESPOND),
            Up::ToolResult(r) => return self.result(r, to),
            _ => {}
        }
        false
    }
    fn history(&mut self, item: &event::Item<'_>, to: &mut dyn Carry) {
        let model = item.role == Some("model");
        for part in item.parts {
            match part {
                Part::Text { text, .. } => {
                    let entry = if model {
                        dial::Item::ModelText(text)
                    } else {
                        dial::Item::UserText(text)
                    };
                    dial::item(&entry, &mut self.buf, to)
                }
                Part::Audio {
                    chunk:
                        event::Chunk {
                            format,
                            payload: Payload::Base64(s),
                        },
                    ..
                } if !model && format.rate == 16_000 => {
                    let mut widen = Converter::widen();
                    match widen.convert_protojson(s, true) {
                        Some((data, n)) => {
                            dial::item(&dial::Item::UserAudio(data), &mut self.buf, to);
                            self.turn.admit_audio(AudioFormat::Pcm16At16k, n);
                        }
                        None => self.loss("clientContent.turns.parts", Direction::Request, to),
                    }
                }
                Part::ToolCall(call) if model => match call.name {
                    Some(name) => dial::item(
                        &dial::Item::Call {
                            call_id: call.call_id,
                            name,
                            arguments: call
                                .structured_arguments
                                .and_then(|raw| std::str::from_utf8(raw.0).ok())
                                .unwrap_or("{}"),
                        },
                        &mut self.buf,
                        to,
                    ),
                    None => self.loss("clientContent.turns.parts", Direction::Request, to),
                },
                Part::ToolResult(r) => dial::item(
                    &dial::Item::Output {
                        call_id: r.call_id,
                        output: r
                            .structured_output
                            .and_then(|raw| std::str::from_utf8(raw.0).ok())
                            .unwrap_or("{}"),
                    },
                    &mut self.buf,
                    to,
                ),
                _ => self.loss("clientContent.turns.parts", Direction::Request, to),
            }
            if self.closed() {
                break;
            }
        }
    }
    fn result(&mut self, r: &event::ToolResult<'_>, to: &mut dyn Carry) -> bool {
        if self.calls.remove(r.call_id).is_none() {
            self.loss("toolResponse.functionResponses.id", Direction::Request, to);
            return false;
        }
        dial::item(
            &dial::Item::Output {
                call_id: r.call_id,
                output: r
                    .structured_output
                    .and_then(|raw| std::str::from_utf8(raw.0).ok())
                    .unwrap_or("{}"),
            },
            &mut self.buf,
            to,
        );
        true
    }
    fn interrupt(&mut self, to: &mut dyn Carry) {
        to.caller(serve::INTERRUPTED);
        self.suppress = true;
    }
    fn flush(&mut self, to: &mut dyn Carry) {
        let mut queue = std::mem::take(&mut self.held);
        for frame in queue.drain() {
            if self.caller_piece_into(&frame, to) {
                break;
            }
        }
    }

    pub fn far_end_piece_into(&mut self, bytes: &[u8], to: &mut dyn Carry) {
        if self.closed() {
            return;
        }
        release_peak(&mut self.buf);
        release_peak(&mut self.scratch);
        let mut arena = std::mem::take(&mut self.arena);
        reset_frame_arena(&mut arena);
        self.far_end_piece_in(bytes, &arena, to);
        reset_frame_arena(&mut arena);
        self.arena = arena;
    }
    fn far_end_piece_in(&mut self, bytes: &[u8], arena: &bumpalo::Bump, to: &mut dyn Carry) {
        let Some(e) = member_reader(bytes, arena, MEMBER_AUDIO) else {
            // The one event the reader leaves unmodelled that the bridge settles on.
            if let Some((usage, unread, cancelled)) = dial::response_done(bytes) {
                if let Some(reason) = unread {
                    // Nothing is stated for an unreadable report; the turn still ends.
                    self.settled
                        .unread(reason, crate::provider::OPENAI_REALTIME);
                }
                self.done(usage, cancelled, to)
            } else if dial::session_updated(bytes) {
                self.ready(to)
            }
            return;
        };
        match &e.kind {
            Down::Ready(_) => {
                // The member's own `session.created` is swallowed; its answer to the caller's
                // setup is the caller's `setupComplete`.
                if e.wire_kind == "session.updated" {
                    self.ready(to)
                }
            }
            Down::Error { code, message, .. } => {
                if self.phase != Phase::Ready {
                    tracing::warn!(provider = *message, "the member refused the bridged setup");
                    self.fail(crate::reply::BRIDGE_UNAVAILABLE, "bridge_unavailable", to)
                } else if *code == Some("session_expired") {
                    self.go_away = true;
                } else {
                    // Live has no in-band error: the caller is not told.
                    self.loss("error", Direction::Response, to)
                }
            }
            _ if self.phase != Phase::Ready => {}
            Down::RespStart { .. } => {
                self.active = true;
                self.tooled = false;
            }
            Down::SpeechStarted { .. } => {
                // The member's detection heard the caller: Live tells its caller to stop playing
                // the model whether or not a response is still being generated, and what a
                // response in progress still says is not sent (the member cancels it).
                if !self.suppress {
                    to.caller(serve::INTERRUPTED);
                    self.suppress = self.active;
                    // With no response in progress the member sends no response.done, so a turn
                    // left open by a function call ends here, as Live ends an interrupted turn. A
                    // response in progress ends it at its cancelled response.done.
                    if !self.active && std::mem::take(&mut self.open) {
                        serve::turn_end(true, None, &mut self.buf, to);
                    }
                }
            }
            Down::ItemAdded(item) => {
                self.active = true;
                for part in item.parts {
                    if let Part::ToolCall(call) = part {
                        self.turn.open_tool_calls(1);
                        if let (Some(id), Some(name)) = (call.call_id, call.name) {
                            if !self.named.contains_key(id) && self.named.len() >= self.limits.calls
                            {
                                self.overflow(to);
                                return;
                            }
                            self.named.insert(id.into(), name.into());
                        }
                    }
                }
            }
            Down::ItemDone(item) => {
                for part in item.parts {
                    if let Part::ToolCall(call) = part {
                        self.call(call, to)
                    }
                }
            }
            // The arguments' end completes the call; the item's end may follow.
            Down::ToolCall { call, .. } if call.done => self.call(call, to),
            _ if self.suppress => {}
            Down::AudioDelta { chunk, .. } => {
                self.active = true;
                if let Payload::Base64(data) = chunk.payload {
                    serve::audio(data, &mut self.buf, to)
                }
            }
            Down::TextDelta { text, .. } => {
                self.active = true;
                serve::text(text, &mut self.buf, to)
            }
            Down::TranscriptDelta {
                text: Some(text),
                input,
                ..
            } => {
                if *input {
                    self.heard = true;
                    serve::transcription(true, text, &mut self.buf, to)
                } else if self.transcribe {
                    serve::transcription(false, text, &mut self.buf, to)
                }
            }
            Down::TranscriptDone {
                text, input: true, ..
            } if !std::mem::take(&mut self.heard) => {
                serve::transcription(true, text, &mut self.buf, to)
            }
            _ => {}
        }
    }
    /// The member answered the caller's setup: the caller has its `setupComplete`, then what it
    /// sent meanwhile is applied in order.
    fn ready(&mut self, to: &mut dyn Carry) {
        if self.phase == Phase::Configuring {
            self.phase = Phase::Ready;
            to.caller(serve::SETUP_COMPLETE);
            self.flush(to)
        }
    }
    /// A completed function call of the member, told to the caller once whichever of its
    /// arguments' end and its item's end comes first.
    fn call(&mut self, c: &event::ToolCall<'_>, to: &mut dyn Carry) {
        let Some(id) = c.call_id else {
            return;
        };
        let stored = self.named.remove(id);
        let Some(name) = c.name.or(stored.as_deref()) else {
            return;
        };
        if self.suppress || !self.said.insert(id.into()) {
            return;
        }
        if !self.calls.contains_key(id) && self.calls.len() >= self.limits.calls {
            self.overflow(to);
            return;
        }
        let args = c
            .arguments
            .and_then(|a| serde_json::from_str::<&RawValue>(a).ok())
            .filter(|raw| raw.get().starts_with('{'));
        let args = match args {
            Some(args) => args,
            None => {
                self.loss("function_call.arguments", Direction::Response, to);
                serde_json::from_str::<&RawValue>("{}").expect("an empty object is JSON")
            }
        };
        self.calls.insert(id.into(), name.into());
        self.tooled = true;
        serve::tool_call(id, name, args, &mut self.buf, to);
    }
    fn done(&mut self, usage: Option<IrDuplexUsage>, cancelled: bool, to: &mut dyn Carry) {
        // A turn whose report could not be read still ends; its report is owed (the CUT RULE).
        self.owed = usage.is_none();
        self.settled.turn_closed(usage.as_ref(), self.turn.close());
        if self.phase == Phase::Ready {
            // A cancelled response the caller never heard interrupted ends its turn as Live's
            // does: the interruption, then the turn's end.
            if cancelled && !self.suppress && self.active {
                to.caller(serve::INTERRUPTED)
            }
            serve::turn_end(!self.tooled, usage.as_ref(), &mut self.buf, to);
            self.open = self.tooled;
        }
        self.active = false;
        self.suppress = false;
        self.tooled = false;
        self.named.clear();
        self.said.clear();
    }
}

#[cfg(test)]
#[path = "../tests/live_bridge.rs"]
mod tests;
