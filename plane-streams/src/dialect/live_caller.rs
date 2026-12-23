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

/// The member's error refusing a `response.create` because a response is already in progress.
const ACTIVE_RESPONSE: &str = "conversation_already_has_active_response";

/// What asked the member for the response in flight.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Request {
    /// None is in flight.
    Idle,
    /// The caller: its turn's end, its text or its `turnComplete`.
    Caller,
    /// The continuation of a model turn whose calls the caller answered.
    Continuation,
}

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
    named: BTreeMap<String, Option<String>>,
    /// The calls of the response in progress already told to the caller, bounded by `calls` apart
    /// from the open calls (a response may tell calls as fast as the caller answers them).
    said: BTreeSet<String>,
    /// The open calls the current model turn told the caller, across its continuations: an
    /// interruption of the turn leaves them unanswerable.
    turn_calls: BTreeSet<String>,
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
    /// Whether caller activity interrupts model output, including between tool responses.
    barge_in: bool,
    /// A response of the member is in progress.
    active: bool,
    /// The response the bridge asked the member for that has neither started, ended nor been
    /// refused, and what asked for it.
    requested: Request,
    /// The request the response in progress is presumed to answer. Its `response.created` may be
    /// the member's own detection's instead: the member then refuses the bridge's request, which
    /// is owed again.
    serving: Request,
    /// The caller answered calls while a response was in progress or asked for: one
    /// continuation is owed once that response ends.
    continuation: bool,
    /// The caller asked for a response while one was in progress or asked for: one is owed once
    /// that response ends, and it answers whatever a continuation would.
    asked: bool,
    /// The response asked for was interrupted before it started: it is silenced (and cancelled)
    /// when it starts, and its end tells the caller nothing.
    stale: bool,
    /// The response in progress is a stale one: its end tells the caller nothing.
    quiet: bool,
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
            turn_calls: BTreeSet::new(),
            buf: Vec::new(),
            scratch: Vec::new(),
            arena: bumpalo::Bump::new(),
            up: Converter::widen(),
            turn: TurnCounters::default(),
            settled: CumulativeUnits::default(),
            owed: false,
            lost: Vec::new(),
            manual,
            barge_in: true,
            active: false,
            requested: Request::Idle,
            serving: Request::Idle,
            continuation: false,
            asked: false,
            stale: false,
            quiet: false,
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
    /// Ends the session and settles the open turn, marking truncated if a turn report was missed.
    pub fn end_session(&mut self) {
        if !self.closed() {
            mark_cut(
                &mut self.settled,
                None,
                self.owed || self.active,
                self.turn,
                crate::provider::OPENAI_REALTIME,
            );
            self.settled.turn_closed(None, self.turn.close());
            self.phase = Phase::Closing
        }
    }
    /// Closes the session with a Gemini `goAway` frame (using `seconds` for `server_draining`).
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
        crate::log_bridge::plane_warn!(diag = u64::from(diag), reason, "translated session ended");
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
            // Live has no in-band error: the message is dropped whole, and said to be.
            self.loss("clientMessage", Direction::Request, to);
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
            // Live continues the model's turn on a tool response; Realtime is asked to, once the
            // response in progress, or the one already asked for, has ended.
            self.respond(Request::Continuation, to);
        }
        self.closed()
    }
    fn hold(&mut self, bytes: &[u8], events: &[Up<'_>], to: &mut dyn Carry) {
        let time = events
            .iter()
            .filter_map(|e| match e {
                Up::Audio(c) => Some(Self::ticks(c)),
                Up::Item(item) if item.role != Some("model") => Some(
                    item.parts
                        .iter()
                        .filter_map(|part| match part {
                            Part::Audio { chunk, .. } if chunk.format.rate == 16_000 => {
                                Some(Self::ticks(chunk))
                            }
                            _ => None,
                        })
                        .fold(0, u64::saturating_add),
                ),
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
                "outputAudioTranscription" | "output_audio_transcription" => {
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
                Some(activity) => {
                    if activity.lost {
                        self.loss("setup.realtimeInputConfig", Direction::Request, to)
                    }
                    self.barge_in = activity.interrupt;
                    caller_vad = Some(activity.vad)
                }
                None => self.loss("setup.realtimeInputConfig", Direction::Request, to),
            }
        }
        // The operator's written detection wins over the caller's (the splice cuts the caller's).
        let effective = self.lock.turn_detection.as_ref().or(caller_vad.as_ref());
        self.manual = matches!(effective, Some(None));
        if let Some(Some(
            IrVad::ServerVad {
                interrupt_response, ..
            }
            | IrVad::SemanticVad {
                interrupt_response, ..
            },
        )) = effective
        {
            self.barge_in = *interrupt_response;
        }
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
                Some((data, n)) if n.is_multiple_of(2) => {
                    dial::append(data, &mut self.buf, to);
                    self.turn.admit_audio(AudioFormat::Pcm16, n);
                }
                _ => self.loss("realtimeInput.audio.data", Direction::Request, to),
            },
            _ => self.loss("realtimeInput.audio.rate", Direction::Request, to),
        }
    }
    /// Apply one caller event; `true` where it answered a function call.
    fn apply(&mut self, e: &Up<'_>, to: &mut dyn Carry) -> bool {
        match e {
            Up::Configure(_) => self.loss("setup", Direction::Request, to),
            Up::Audio(c) => self.audio(c, to),
            Up::ActivityStart if self.barge_in => {
                // The activity's own end asks for the response that answers all said before it.
                self.asked = false;
                self.serving = Request::Idle;
                if self.active {
                    if !self.suppress {
                        to.far_end(dial::CANCEL);
                        self.interrupt(to)
                    }
                } else if self.open || self.requested != Request::Idle {
                    // Between responses the caller's activity interrupts the model turn still
                    // open for its tool response, or the response asked for and not yet started.
                    self.interrupt_between(to)
                }
            }
            // Live takes activity signals only with its automatic detection disabled; the member's
            // own detection ends an automatic turn.
            Up::ActivityEnd if self.manual => {
                to.far_end(dial::COMMIT);
                self.respond(Request::Caller, to)
            }
            Up::ActivityEnd => self.loss("realtimeInput.activityEnd", Direction::Request, to),
            Up::AudioStreamEnd => self.loss("realtimeInput.audioStreamEnd", Direction::Request, to),
            Up::Text(text) => {
                dial::item(&dial::Item::UserText(text), &mut self.buf, to);
                self.respond(Request::Caller, to)
            }
            Up::Video(_) => self.loss("realtimeInput.video", Direction::Request, to),
            Up::Native(_) => self.loss("realtimeInput.mediaResolution", Direction::Request, to),
            Up::Item(item) => self.history(item, to),
            Up::Respond(_) => self.respond(Request::Caller, to),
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
                // A result that names no call has nothing to answer.
                Part::ToolResult(r) if !r.call_id.is_empty() => dial::item(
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
        self.turn_calls.remove(r.call_id);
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
        serve::cancel_calls(&self.turn_calls, &mut self.buf, to);
        self.suppress = self.active;
        self.abandon_turn();
    }
    /// The model turn was interrupted: the continuation its answered calls were owed is not asked
    /// for, and the calls it told and the caller has not answered are no longer answerable.
    fn abandon_turn(&mut self) {
        self.continuation = false;
        for id in std::mem::take(&mut self.turn_calls) {
            self.calls.remove(&id);
        }
    }
    /// The caller's activity, or the member's detection of it, interrupted the model turn between
    /// its responses: the caller stops playing the model, the turn's open calls and owed
    /// continuation are abandoned, the response asked for and not yet started is silenced when it
    /// starts, and a turn left open by a function call ends here, as Live ends an interrupted turn
    /// (no response is in progress to end it at its `response.done`).
    fn interrupt_between(&mut self, to: &mut dyn Carry) {
        self.interrupt(to);
        if self.requested != Request::Idle {
            self.stale = true;
        }
        if std::mem::take(&mut self.open) {
            serve::turn_end(true, None, &mut self.buf, to);
        }
    }
    /// Ask the member for a response: in flight until it starts, ends or is refused. The member
    /// refuses one asked for while another is in progress, so then, or while one is already in
    /// flight, it is owed instead and asked for once that one ends.
    fn respond(&mut self, by: Request, to: &mut dyn Carry) {
        if self.active || self.requested != Request::Idle {
            self.owe(by);
            return;
        }
        self.asked = false;
        self.continuation = false;
        to.far_end(dial::RESPOND);
        self.requested = by;
    }
    /// A response asked for by `by` is owed at the end of the one in progress.
    fn owe(&mut self, by: Request) {
        match by {
            Request::Caller => self.asked = true,
            Request::Continuation => self.continuation = true,
            Request::Idle => {}
        }
    }
    /// A response of the member is in progress, seen by its `response.created` or, where that
    /// could not be read, by its first output: the response asked for is no longer in flight, and
    /// one an interruption made stale is silenced and cancelled.
    fn start(&mut self, to: &mut dyn Carry) {
        if self.active {
            return;
        }
        self.active = true;
        self.serving = std::mem::replace(&mut self.requested, Request::Idle);
        if std::mem::take(&mut self.stale) {
            self.serving = Request::Idle;
            self.suppress = true;
            self.quiet = true;
            to.far_end(dial::CANCEL);
        }
    }
    /// Whether call `id` fits the bound on distinct open calls: those told and awaiting their
    /// result, and those opened whose arguments have not ended (`named` and `calls` are disjoint).
    fn call_room(&self, id: &str) -> bool {
        let open = self.calls.len() + self.named.len();
        self.named.contains_key(id) || self.calls.contains_key(id) || open < self.limits.calls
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
            match dial::projected(bytes, arena) {
                Some(dial::Projected::Done(usage, unread, ended)) => {
                    if let Some(reason) = unread {
                        self.settled
                            .unread(reason, crate::provider::OPENAI_REALTIME);
                    }
                    self.done(usage, ended, to)
                }
                Some(dial::Projected::Ready) => self.ready(to),
                Some(dial::Projected::ToolAdded { id, name }) if self.phase == Phase::Ready => {
                    self.start(to);
                    self.open_call(id.as_deref(), name.as_deref(), to);
                    self.loss("response.output_item.added", Direction::Response, to);
                }
                Some(dial::Projected::Unread(reason)) => {
                    self.settled
                        .unread(reason, crate::provider::OPENAI_REALTIME);
                }
                _ if self.phase == Phase::Configuring && dial::refuses(bytes, arena) => {
                    self.fail(crate::reply::BRIDGE_UNAVAILABLE, "bridge_unavailable", to)
                }
                _ => {}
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
                    crate::log_bridge::plane_warn!(
                        provider = *message,
                        "the member refused the bridged setup"
                    );
                    self.fail(crate::reply::BRIDGE_UNAVAILABLE, "bridge_unavailable", to)
                } else if *code == Some("session_expired") {
                    // The member ends the session: nothing asked for will start.
                    self.go_away = true;
                    self.requested = Request::Idle;
                    self.serving = Request::Idle;
                    self.asked = false;
                    self.stale = false;
                } else {
                    // The member refused the response asked for because one is in progress (the
                    // error names no event of the bridge's, which sends no event ids): it is no
                    // longer in flight, and is owed again at the end of the one in progress,
                    // unless an interruption abandoned it. Where that one started first, it was
                    // taken for the answer and is not. An error of any other
                    // kind may be an item's or the audio's: what is in flight stays so until it
                    // starts or a response ends. Live has no in-band error: the caller is not told.
                    if *code == Some(ACTIVE_RESPONSE) {
                        let presumed = std::mem::replace(&mut self.serving, Request::Idle);
                        let refused = match std::mem::replace(&mut self.requested, Request::Idle) {
                            Request::Idle => presumed,
                            asked => asked,
                        };
                        if !std::mem::take(&mut self.stale) {
                            self.owe(refused);
                        }
                    }
                    self.loss("error", Direction::Response, to)
                }
            }
            _ if self.phase != Phase::Ready => {}
            Down::RespStart { .. } => {
                self.start(to);
                self.requested = Request::Idle;
                self.tooled = false;
            }
            Down::SpeechStarted { .. } if self.barge_in => {
                // The member's detection heard the caller: Live tells its caller to stop playing
                // the model whether or not a response is still being generated, and what a
                // response in progress still says is not sent (the member cancels it at its
                // cancelled response.done, which ends the turn). Its detection answers what the
                // caller says next, and all said before it.
                self.asked = false;
                self.serving = Request::Idle;
                if self.active {
                    if !self.suppress {
                        self.interrupt(to);
                    }
                } else {
                    self.interrupt_between(to);
                }
            }
            Down::ItemAdded(item) => {
                self.start(to);
                for part in item.parts {
                    if let Part::ToolCall(call) = part {
                        self.open_call(call.call_id, call.name, to);
                        if self.closed() {
                            return;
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
            Down::AudioDelta { chunk, .. } => {
                self.start(to);
                if let (false, Payload::Base64(data)) = (self.suppress, chunk.payload) {
                    serve::audio(data, &mut self.buf, to)
                }
            }
            Down::TextDelta { text, .. } => {
                self.start(to);
                if !self.suppress {
                    serve::text(text, &mut self.buf, to)
                }
            }
            Down::TranscriptDelta {
                text: Some(text),
                input,
                ..
            } => {
                // An interruption silences the model only: the caller's own words are still told.
                if *input {
                    self.heard = true;
                    serve::transcription(true, text, &mut self.buf, to)
                } else if self.transcribe && !self.suppress {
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
    /// A replay can arrive before the arguments end or after delivery. Count the first
    /// addition only, including when the meter recovered it from an oversized item.
    fn open_call(&mut self, id: Option<&str>, name: Option<&str>, to: &mut dyn Carry) {
        if let Some(id) = id {
            if self.said.contains(id) || self.calls.contains_key(id) {
                return;
            }
            if let Some(pending) = self.named.get_mut(id) {
                if pending.is_none() {
                    *pending = name.map(String::from);
                }
                return;
            }
        }
        self.turn.open_tool_calls(1);
        if let Some(id) = id {
            if !self.call_room(id) {
                self.overflow(to);
                return;
            }
            self.named.insert(id.into(), name.map(String::from));
        }
    }
    /// A completed function call of the member, told to the caller once whichever of its
    /// arguments' end and its item's end comes first.
    fn call(&mut self, c: &event::ToolCall<'_>, to: &mut dyn Carry) {
        let Some(id) = c.call_id else {
            return;
        };
        let stored = self.named.remove(id).flatten();
        let Some(name) = c.name.or(stored.as_deref()) else {
            return;
        };
        if self.suppress || self.said.contains(id) {
            return;
        }
        if self.said.len() >= self.limits.calls || !self.call_room(id) {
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
        self.said.insert(id.into());
        self.calls.insert(id.into(), name.into());
        self.turn_calls.insert(id.into());
        self.tooled = true;
        serve::tool_call(id, name, args, &mut self.buf, to);
    }
    fn done(&mut self, usage: Option<IrDuplexUsage>, how: dial::Ended, to: &mut dyn Carry) {
        self.owed = usage.is_none();
        self.settled.turn_closed(usage.as_ref(), self.turn.close());
        let cancelled = how == dial::Ended::Cancelled;
        // A response that ends unseen (its `response.created` unread, no output) was the one asked
        // for, stale included; whatever ended, nothing sent to the member is in flight past it.
        let quiet = std::mem::take(&mut self.quiet) | std::mem::take(&mut self.stale);
        self.requested = Request::Idle;
        self.serving = Request::Idle;
        // An interrupted, cancelled or failed response ends its model turn, a function call it
        // asked for included: the turn's unanswered calls are no longer answerable, and the
        // continuation its answered ones were owed is not asked for. A turn that ends whole leaves
        // its unanswered calls open, owned by no turn.
        let interrupted = self.suppress || cancelled || how == dial::Ended::Failed;
        let ended = interrupted || !self.tooled;
        if cancelled
            && !self.suppress
            && !quiet
            && self.phase == Phase::Ready
            && (self.active || !self.turn_calls.is_empty())
        {
            self.interrupt(to);
        } else if interrupted {
            self.abandon_turn();
        } else if ended {
            self.turn_calls.clear();
        }
        if self.phase == Phase::Ready {
            // A stale response's turn already ended at its interruption: the caller is told
            // nothing of it. A cancelled response the caller never heard interrupted ends its turn
            // as Live's does: the interruption, then the turn's end. A failed one ends it with no
            // interruption (Live has no failure of its own).
            if !quiet {
                serve::turn_end(ended, usage.as_ref(), &mut self.buf, to);
            }
            self.open = !ended;
        }
        self.active = false;
        self.suppress = false;
        self.tooled = false;
        self.named.clear();
        self.said.clear();
        // What the caller asked for, and the calls it answered, while this response was in
        // progress are answered now, by one response.
        let asked = std::mem::take(&mut self.asked);
        let continuation = std::mem::take(&mut self.continuation);
        if self.phase == Phase::Ready {
            if asked {
                self.respond(Request::Caller, to);
            } else if continuation {
                self.respond(Request::Continuation, to);
            }
        }
    }
}

#[cfg(test)]
#[path = "../tests/live_bridge.rs"]
mod tests;
