// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! The session pump: what one live session does with each frame, in both directions, sans I/O.

use std::borrow::Cow;
use std::time::Duration;

use std::sync::Arc;

use bumpalo::Bump;

use crate::calls::CallInputFormat;
use crate::codec::ir::codec::peek::{reset_frame_arena, Head, Lite};
use crate::codec::ir::codec::{DuplexReader, Metered, WireEvent, UNREAD_TRUNCATED};
use crate::codec::ir::config::SessionConfig;
use crate::codec::ir::media::AudioFormat;
use crate::codec::ir::usage::IrDuplexUsage;
use crate::session::TurnCounters;
use crate::splice::{splice_into, LockedKeys, Rule};

/// The reason code of the error frame a session past its configured ceiling is closed with.
pub const SESSION_CEILING_REASON: &str = "session_expired";

/// Reuse ordinary updates; release larger governed rewrites after their caller has sent them.
const MAX_RETAINED_SPLICE_BYTES: usize = 64 * 1024;

/// One frame's plan, each frame kept: the tests' reading of [`SessionPump::client_frame`] and
/// [`SessionPump::server_frame`].
#[cfg(test)]
#[derive(Debug, Default)]
pub struct Outbound {
    /// Frames bound for the far end.
    pub upstream: Vec<WireEvent>,
    /// Frames bound for the caller.
    pub downlink: Vec<WireEvent>,
}

/// Receives settled turn counters and provider usage adjustments.
pub trait TurnSink {
    /// Applies settled counters and any reported usage (late reports may arrive after a turn).
    fn turn_closed(&mut self, usage: Option<&IrDuplexUsage>, counters: TurnCounters);
    /// Marks the session unread with a closed reason word when a usage report cannot be read.
    fn unread(&mut self, _reason: &'static str, _dialect: &'static str) {}
}

// Marks `sink` truncated if the session ends with an unbilled open turn or an owed report.
pub(crate) fn mark_cut(
    sink: &mut dyn TurnSink,
    report: Option<&IrDuplexUsage>,
    owed: bool,
    turn: TurnCounters,
    dialect: &'static str,
) {
    if report.is_none() && (owed || !turn.is_empty()) {
        sink.unread(UNREAD_TRUNCATED, dialect);
    }
}

/// The session pump over the session's codec `C`.
#[derive(Debug)]
pub struct SessionPump<C> {
    codec: C,
    /// A sideband mirrors an existing call: its session settings are read-only and the call
    /// meters its own provider events. Audio the sideband injects is metered here.
    pub(crate) mirrored: bool,
    /// Authored control frames are written here and frozen without an intermediate Vec copy.
    authored: bytes::BytesMut,
    turn: TurnCounters,
    /// The open turn's last usage report, where the dialect's report does not close its turn
    /// ([`DuplexReader::REPORT_ENDS_TURN`]): a later report replaces it, and the turn's end settles it.
    report: Option<IrDuplexUsage>,
    /// The last boundary had no usage. A standalone report can settle that turn's tokens.
    /// A report attached to another boundary belongs to the turn ending there.
    report_owed: bool,
    /// The locked `session` config: its keys are spliced over a caller's own.
    locked_config: Option<SessionConfig>,
    /// The locked or last provider-confirmed input format, initially PCM16 if unlocked.
    /// Caller requests remain provisional until the provider reports its effective settings.
    audio_in: AudioFormat,
    /// Shared only by a negotiable SDP call and the sidebands following its provider events.
    pub(crate) negotiated_input: Option<Arc<CallInputFormat>>,
    /// The initial configuration has been relayed by the session unit.
    pub(crate) locked_told: bool,
    /// The governed splice of the object that configures the session, built once at the lock.
    configure: Option<Rule>,
    /// The governed splice of the object that asks for one response, built once at the lock.
    response: Option<Rule>,
    /// The two buffers a caller frame's splices are written into, in turn, reused frame to frame.
    spliced: [Vec<u8>; 2],
    /// Empty between frames. Ordinary appends reuse its backing chunk.
    caller_arena: Bump,
    /// What the far end's frame says that the session meters, reused frame to frame.
    metered: Vec<Metered>,
    /// Whether the session already said, once, that it refused a caller's audio it cannot meter.
    told_unmeterable: bool,
    /// Whether the session already said, once, that it did not relay a caller's frame.
    told_dropped: bool,
}

impl<C> SessionPump<C>
where
    C: DuplexReader + LockedKeys,
{
    /// A pump over `codec`, locked to `locked_config` when one is given.
    pub fn new(codec: C, locked_config: Option<SessionConfig>) -> Self {
        let audio_in = locked_config
            .as_ref()
            .and_then(|c| c.input_audio_format)
            .unwrap_or(AudioFormat::Pcm16);
        let (configure, response) = match &locked_config {
            Some(locked) => (
                Some(codec.configure_rule(locked)),
                codec.response_rule(locked),
            ),
            None => (None, None),
        };
        SessionPump {
            codec,
            mirrored: false,
            locked_told: false,
            authored: bytes::BytesMut::new(),
            configure,
            response,
            spliced: [Vec::new(), Vec::new()],
            caller_arena: Bump::new(),
            metered: Vec::new(),
            turn: TurnCounters::default(),
            report: None,
            report_owed: false,
            locked_config,
            audio_in,
            negotiated_input: None,
            told_unmeterable: false,
            told_dropped: false,
        }
    }

    pub(crate) fn follow_call_input(&mut self, input: &Arc<CallInputFormat>) {
        self.audio_in = input.current();
        self.negotiated_input = Some(Arc::clone(input));
    }

    /// The error frame a session past its `ceiling_secs` ceiling is told before it closes, in
    /// its dialect; `None` when the dialect has no place to say so.
    pub fn ceiling_error(&mut self, ceiling_secs: u64) -> Option<WireEvent> {
        self.end_error(
            None,
            SESSION_CEILING_REASON,
            Duration::from_secs(ceiling_secs),
        )
    }

    /// Render a control frame using the ingress door, independently of the metered far end.
    pub fn end_error(
        &mut self,
        door: Option<crate::door::Door>,
        code: &str,
        window: Duration,
    ) -> Option<WireEvent> {
        match door {
            Some(door) => crate::dialect::ending_frame(door, code, window, &mut self.authored),
            None => self
                .codec
                .ceiling_frame_into(code, window, &mut self.authored),
        }
        .map(WireEvent)
    }

    /// The frame that cuts the far end's model audio item `item_id` at the `audio_end_ms` the
    /// caller heard, in its dialect ([`LockedKeys::truncate_frame_into`]); `None` when the
    /// dialect has no such frame.
    pub fn truncate(&mut self, item_id: &str, audio_end_ms: u64) -> Option<WireEvent> {
        self.codec
            .truncate_frame_into(item_id, audio_end_ms, &mut self.authored)
            .map(WireEvent)
    }

    /// The locked session as a frame that configures the far end, in the shape its socket reads
    /// ([`LockedKeys::locked_frame_into`]): what a caller-side envelope that configures nothing
    /// itself (the telephony carrier) is translated into.
    pub fn locked_update(&mut self) -> Option<WireEvent> {
        let frame = self
            .codec
            .locked_frame_into(self.locked_config.as_ref()?, &mut self.authored)?;
        Some(WireEvent(frame))
    }

    /// Whether `frame` is the caller's own configuration of the session: it holds the object the
    /// lock's configure rule governs (`session.update`'s `session`, Gemini's `setup`), so, relayed,
    /// it carries the locked session spliced over it.
    pub fn configures(&mut self, frame: &[u8]) -> bool {
        let Some(rule) = &self.configure else {
            return false;
        };
        reset_frame_arena(&mut self.caller_arena);
        let matched = Lite::read_in(frame, &self.caller_arena).is_some_and(|read| {
            matches!(read.only(rule.at), Ok(Some(Lite::Obj(_)))) && Self::configure_kind(&read)
        });
        reset_frame_arena(&mut self.caller_arena);
        matched
    }

    fn configure_kind(event: &Lite<'_>) -> bool {
        C::CONFIGURE_TYPE.is_none_or(
            |kind| matches!(event.only("type"), Ok(Some(Lite::Str(ty))) if ty.as_ref() == kind),
        )
    }

    fn valid_oversized_session_ack(frame: &[u8], arena: &bumpalo::Bump) -> bool {
        let valid_json = if busbar_plugin_sdk::json::exceeds_max_depth(
            frame,
            busbar_plugin_sdk::json::MAX_JSON_DEPTH,
        ) {
            crate::spans::valid_deep_document(frame, arena)
        } else {
            crate::spans::valid_document(frame)
        };
        if !valid_json {
            return false;
        }
        let mut types = 0usize;
        let mut sessions = 0usize;
        let mut session_is_obj = false;
        let mut invalid_key = false;
        let scanned = crate::spans::scan(frame, 0, |member| {
            let Some(key) = crate::spans::text_of(member.raw_key) else {
                invalid_key = true;
                return;
            };
            match key.as_ref() {
                "type" => types += 1,
                "session" => {
                    sessions += 1;
                    session_is_obj = frame.get(member.value_start) == Some(&b'{');
                }
                _ => {}
            }
        });
        scanned.is_some() && !invalid_key && types == 1 && sessions == 1 && session_is_obj
    }

    /// A frame from the far end whose head the caller already read as `head` (`None`: it is not
    /// a JSON object), what it meters settled into `sink`: the frame's one head read, shared with
    /// whatever envelope it is relayed in. The frame itself, when it is not empty, is relayed to
    /// the caller unchanged: the caller of this writes it in that envelope.
    pub fn server_frame(&mut self, head: Option<&Head<'_>>, frame: &[u8], sink: &mut dyn TurnSink) {
        if frame.is_empty() {
            return;
        }
        if matches!(
            head.and_then(|h| h.ty),
            Some("session.created" | "session.updated")
        ) && !self.mirrored
            && self
                .locked_config
                .as_ref()
                .is_none_or(|c| c.input_audio_format.is_none())
        {
            // The acknowledgement states the effective format even with multiple updates in
            // flight. An error or ambiguous acknowledgement leaves the previous rate intact.
            let valid = match Lite::read_in(frame, &self.caller_arena) {
                Some(event) => {
                    event.only("type").is_ok()
                        && matches!(event.only("session"), Ok(Some(Lite::Obj(_))))
                }
                None => Self::valid_oversized_session_ack(frame, &self.caller_arena),
            };
            if valid {
                if let Ok(Some(format)) = self.codec.uplink_format(frame) {
                    self.audio_in = format;
                    if let Some(input) = &self.negotiated_input {
                        input.observe(format);
                    }
                }
            }
        }
        self.metered.clear();
        self.codec
            .meter_head_in(head, frame, &mut self.metered, &self.caller_arena);
        reset_frame_arena(&mut self.caller_arena);
        let mut report = None;
        let mut ends_turn = false;
        let mut has_turn_activity = false;
        for fact in self.metered.drain(..) {
            match fact {
                Metered::Usage(usage) => report = Some(usage),
                Metered::Unread(reason) => sink.unread(reason, C::DIALECT),
                Metered::TurnEnd => ends_turn = true,
                Metered::ToolOpens(count) => {
                    has_turn_activity = true;
                    self.turn.open_tool_calls(count);
                }
            }
        }
        if ends_turn || (C::REPORT_ENDS_TURN && report.is_some()) {
            // Closing report supersedes earlier reports for this turn without lowering any counter.
            let final_report = match (self.report.take(), report) {
                (Some(held), Some(closing)) => Some(held.at_least(closing)),
                (held, closing) => closing.or(held),
            };
            // A still-owed report from a prior closed turn cannot be satisfied by a later turn.
            if !self.mirrored {
                mark_cut(
                    sink,
                    None,
                    self.report_owed,
                    TurnCounters::default(),
                    C::DIALECT,
                );
            }
            self.report_owed = final_report.is_none();
            let counters = self.turn.close();
            if final_report.is_some() || !counters.is_empty() {
                sink.turn_closed(final_report.as_ref(), counters);
            }
        } else if let Some(usage) = report {
            if self.report_owed {
                let carries_content = has_turn_activity || {
                    let carries = self.codec.carries_turn_content(frame, &self.caller_arena);
                    reset_frame_arena(&mut self.caller_arena);
                    carries
                };
                if carries_content {
                    // Usage attached to the next turn's content cannot settle the preceding
                    // reportless turn; mark that prior turn cut and keep this report on the
                    // current open turn.
                    if !self.mirrored {
                        mark_cut(sink, None, true, TurnCounters::default(), C::DIALECT);
                    }
                    self.report_owed = false;
                    self.report = Some(match self.report.take() {
                        Some(held) => held.at_least(usage),
                        None => usage,
                    });
                } else {
                    // Previous boundary already settled its counters; keep the current turn open.
                    self.report_owed = false;
                    sink.turn_closed(Some(&usage), TurnCounters::default());
                }
            } else {
                // Keep running turn usage monotonic across updates.
                self.report = Some(match self.report.take() {
                    Some(held) => held.at_least(usage),
                    None => usage,
                });
            }
        }
    }

    /// A FRAME FROM THE CALLER: what the far end is sent for it. `None`: it is not relayed;
    /// `Some(None)`: the frame itself, as it came; `Some(Some(edited))`: its governed splice,
    /// written into the pump's reused buffer.
    pub fn client_frame(&mut self, frame: &[u8]) -> Option<Option<Cow<'_, [u8]>>> {
        let mut arena = std::mem::take(&mut self.caller_arena);
        let last = self.prepare_client_frame(frame, &arena);
        // Reset releases all but the current chunk. Return that chunk only if it fits,
        // including when parsing or admission refused the frame.
        reset_frame_arena(&mut arena);
        self.caller_arena = arena;
        let edited = last.flatten().filter(|&i| self.spliced[i] != frame);
        for (i, buffer) in self.spliced.iter_mut().enumerate() {
            if Some(i) != edited && buffer.capacity() > MAX_RETAINED_SPLICE_BYTES {
                *buffer = Vec::new();
            }
        }
        last?;
        Some(edited.map(|i| {
            let buffer = &mut self.spliced[i];
            if buffer.capacity() > MAX_RETAINED_SPLICE_BYTES {
                Cow::Owned(std::mem::take(buffer))
            } else {
                Cow::Borrowed(buffer.as_slice())
            }
        }))
    }

    /// Admit the frame and return the buffer index of its last splice, if any.
    fn prepare_client_frame(&mut self, frame: &[u8], arena: &Bump) -> Option<Option<usize>> {
        // A frame the meter cannot read (not JSON, or more values than it reads) is never
        // relayed: whatever audio it carries could not be counted.
        let Some(read) = Lite::read_in(frame, arena) else {
            self.dropped("it is not a JSON frame the meter reads");
            return None;
        };
        if self.locked_told && C::INITIAL_ONLY_CONFIG.is_some_and(|field| read.get(field).is_some())
        {
            self.dropped("the provider accepts this configuration only as its first client frame");
            return None;
        }
        if let Some(allowed) = C::ALLOWED_CLIENT_KEYS {
            if !Lite::keys(&read).is_some_and(|mut keys| keys.all(|k| allowed.contains(&k))) {
                self.dropped("client frame carries an ungoverned top-level member");
                return None;
            }
        }
        if self.mirrored {
            match read.only("type") {
                Ok(Some(Lite::Str(ty))) if ty.as_ref() == "session.update" => {
                    self.dropped("a sideband cannot change the call's session settings");
                    return None;
                }
                Err(_) => {
                    self.dropped("the sideband event type is ambiguous");
                    return None;
                }
                _ => {}
            }
        }
        let plain =
            Lite::keys(&read).is_some_and(|mut keys| !keys.any(|k| C::GOVERNED.contains(&k)));
        let locked_format = self
            .locked_config
            .as_ref()
            .and_then(|c| c.input_audio_format);
        if !plain {
            let Ok(named) = self.codec.uplink_format_in(frame, &read) else {
                self.dropped("it names an uplink audio format the plane cannot meter");
                return None;
            };
            match (locked_format, named) {
                (Some(locked), Some(named)) if locked != named => {
                    self.dropped("it names an uplink audio format other than the locked one");
                    return None;
                }
                (None, Some(_))
                    if !self.mirrored
                        && C::CONFIGURE_TYPE.is_some()
                        && read.only("type").is_err() =>
                {
                    self.dropped("a format update has an ambiguous event type");
                    return None;
                }
                _ => {}
            }
            if self.locked_config.is_some() && self.codec.authors_instructions_in(frame, &read) {
                self.dropped("it authors an instruction the locked session holds");
                return None;
            }
        }

        // Each rule that edits the frame writes the frame its predecessor left into the other
        // reused buffer; a rule with nothing to edit leaves it where it lies, uncopied. `last` is
        // where the frame as edited so far lies: `None` the frame itself.
        let mut last: Option<usize> = None;
        if !plain {
            let mut unread = false;
            let [first, second] = &mut self.spliced;
            for rule in self.configure.iter().chain(self.response.iter()) {
                // A rule edits only the inside of its named top-level object. Other
                // rules therefore cannot introduce its key. A present key, including
                // a duplicate, still goes through the ordinary raw splice.
                if matches!(read, Lite::Obj(_)) && read.get(rule.at).is_none() {
                    continue;
                }
                let (from, into): (&[u8], &mut Vec<u8>) = match last {
                    None => (frame, &mut *first),
                    Some(0) => (&first[..], &mut *second),
                    Some(_) => (&second[..], &mut *first),
                };
                into.clear();
                match splice_into(from, rule, into) {
                    None => {
                        unread = true;
                        break;
                    }
                    Some(false) => {}
                    Some(true) => last = Some(usize::from(last == Some(0))),
                }
            }
            if unread {
                self.dropped("its governed object cannot be read as one JSON object");
                return None;
            }
        }

        // One read of the frame's audio: counted only once all of it is known to be countable.
        let mut counted = self.turn;
        let audio_in = if self.mirrored {
            self.negotiated_input
                .as_ref()
                .map_or(self.audio_in, |input| input.current())
        } else {
            self.audio_in
        };
        let mut format_mismatch = false;
        if self
            .codec
            .uplink_audio(&read, &mut |format, len| {
                format_mismatch |= format
                    .zip(locked_format)
                    .is_some_and(|(stated, locked)| stated != locked);
                counted.admit_audio(format.unwrap_or(audio_in), len);
            })
            .is_err()
        {
            if !std::mem::replace(&mut self.told_unmeterable, true) {
                crate::log_bridge::plane_warn!(
                    "a caller frame carries audio the streaming plane cannot meter (a format \
                     other than the PCM rates it counts, or data that does not decode); the \
                     frame is not relayed, and nor is any like it on this session"
                );
            }
            return None;
        }

        if format_mismatch {
            self.dropped("its audio uses a format other than the locked input format");
            return None;
        }
        self.turn = counted;
        Some(last)
    }

    /// Bill the carrier's admitted bytes in the negotiated source format.
    pub fn client_append(&mut self, audio_len: usize) {
        self.turn.admit_audio(self.audio_in, audio_len);
    }

    /// A frame from the far end: its plan.
    #[cfg(test)]
    pub fn on_server_frame(&mut self, frame: WireEvent, sink: &mut dyn TurnSink) -> Outbound {
        let input = frame.0.clone();
        let mut out = Outbound::default();
        self.server_frame(
            C::provider_head(&frame.0, &bumpalo::Bump::new()).as_ref(),
            &frame.0,
            sink,
        );
        if !frame.0.is_empty() {
            out.downlink.push(frame);
        }
        crate::tests::session_recording::pump_step("far", &input, &out, self.turn);
        out
    }

    /// A frame from the caller: its plan.
    #[cfg(test)]
    pub fn on_client_frame(&mut self, frame: WireEvent) -> Outbound {
        let input = frame.0.clone();
        let mut out = Outbound::default();
        match self.client_frame(&frame.0) {
            None => {}
            Some(None) => out.upstream.push(frame),
            Some(Some(edited)) => out
                .upstream
                .push(WireEvent(bytes::Bytes::copy_from_slice(&edited))),
        }
        crate::tests::session_recording::pump_step("caller", &input, &out, self.turn);
        out
    }

    /// A caller frame is not relayed because `why`: said once per session (a caller cannot fill
    /// the log), the frame dropped.
    fn dropped(&mut self, why: &str) {
        if !std::mem::replace(&mut self.told_dropped, true) {
            crate::log_bridge::plane_warn!(
                "a caller frame is not relayed: {why}; no later frame this session drops is said"
            );
        }
    }

    /// The open turn's counters as they stand: what [`Self::settle_open_turn`] would settle now.
    #[must_use]
    pub fn open_turn(&self) -> TurnCounters {
        self.turn
    }

    /// The open turn's last usage report as it stands (a dialect whose report does not close its turn,
    /// [`DuplexReader::REPORT_ENDS_TURN`]): what [`Self::settle_open_turn`] would bill with the open
    /// turn's counters now. A later report replaces it.
    #[must_use]
    pub fn open_report(&self) -> Option<&IrDuplexUsage> {
        self.report.as_ref()
    }

    /// Settles open turn counters and any pending report at session end, marking truncated if a report was missed.
    pub fn settle_open_turn(&mut self, sink: &mut dyn TurnSink) {
        let owed = std::mem::take(&mut self.report_owed);
        let report = self.report.take();
        if !self.mirrored {
            mark_cut(sink, report.as_ref(), owed, self.turn, C::DIALECT);
        }
        if self.turn.is_empty() && report.is_none() {
            return;
        }
        let counters = self.turn.close();
        sink.turn_closed(report.as_ref(), counters);
    }
}

#[cfg(test)]
#[path = "tests/session_pump_tests.rs"]
mod tests;
