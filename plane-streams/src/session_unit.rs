// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! One live session as the driver serves it, sans I/O: the session pump, the telephony
//! carrier's envelope where the session came in over the telephony door, the session's
//! cumulative units and its wall-clock ceiling.

use std::time::Duration;

use std::sync::Arc;

use crate::calls::CallInputFormat;
use crate::codec::ir::codec::peek::{reset_frame_arena, Head, Lite};
use crate::codec::ir::codec::DuplexReader;
use crate::codec::ir::config::SessionConfig;
use crate::codec::ir::usage::IrDuplexUsage;
use crate::dialect::{CallerStep, CarrierBridge};
use crate::door::Door;
use crate::meta;
use crate::playback::Playback;
use crate::session::{class_amounts, TurnCounters};
use crate::session_pump::{SessionPump, TurnSink};
use crate::splice::LockedKeys;

/// The billable classes a session reports, in the tail's order (their index is the class a unit
/// count names).
pub const CLASSES: [&str; 10] = [
    meta::CLASS_AUDIO_TOKENS_IN,
    meta::CLASS_AUDIO_TOKENS_OUT,
    meta::CLASS_TEXT_TOKENS_IN,
    meta::CLASS_TEXT_TOKENS_OUT,
    meta::CLASS_AUDIO_SECONDS_IN,
    meta::CLASS_TOOL_CALLS,
    meta::CLASS_IMAGE_TOKENS_IN,
    meta::CLASS_VIDEO_TOKENS_IN,
    meta::CLASS_TOOL_USE_PROMPT_TOKENS,
    meta::CLASS_UNITEMIZED_TOKENS,
];

/// The index of the output text tokens in [`CLASSES`].
#[cfg(test)]
pub const TEXT_TOKENS_OUT: u32 = 3;

// A whole LEDGER count is converted to signed 64-bit ledger micro-units.
const MAX_WHOLE_UNITS: u64 = i64::MAX as u64 / 1_000_000;

/// Cumulative metered session totals per class, clamped to the host ledger's signed micro-unit range.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CumulativeUnits {
    /// Cumulative amounts in declared class order.
    pub totals: [u64; CLASSES.len()],
    /// First unreadable or truncated usage report seen on this session, emitted as `LEDGER_UNREAD`.
    pub unread: Option<UsageUnread>,
    overflowed: bool,
}

/// Why a session's usage could not be read: a closed reason word and the far dialect that sent it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UsageUnread {
    /// The reason, a closed word (`decode`; `truncated` for a session cut before its report came).
    pub reason: &'static str,
    /// The far end's dialect.
    pub dialect: &'static str,
}

impl CumulativeUnits {
    /// The units as the door reports them: (class index, amount), the zero classes left out.
    #[cfg(test)]
    pub fn reported_counts(self) -> impl Iterator<Item = (u32, u64)> {
        (0u32..).zip(self.totals).filter(|&(_, n)| n != 0)
    }

    /// The units as the door reports them, as a list of their own: the tests' reading.
    #[cfg(test)]
    #[must_use]
    pub fn reported(&self) -> Vec<(u32, u64)> {
        self.reported_counts().collect()
    }
}

impl TurnSink for CumulativeUnits {
    fn turn_closed(&mut self, usage: Option<&IrDuplexUsage>, counters: TurnCounters) {
        for (total, increment) in self.totals.iter_mut().zip(class_amounts(usage, counters)) {
            let admitted = increment.min(MAX_WHOLE_UNITS - *total);
            self.overflowed |= admitted < increment;
            *total += admitted;
        }
    }

    fn unread(&mut self, reason: &'static str, dialect: &'static str) {
        if self.unread.is_none() {
            self.unread = Some(UsageUnread { reason, dialect });
        }
    }
}

/// Where the frames one piece owes go, in the order they are owed. Every frame a session emits,
/// to either side, is one TEXT message (the door sets the text bit on each): the realtime dialects
/// and the telephony envelope are JSON events. What arrives may be either: Gemini Live's server
/// sends its JSON in binary frames, and a frame is read by its bytes, not its opcode. A frame is
/// lent for the call only (the piece's own bytes where it is relayed unchanged, the session's
/// where the session wrote it): whoever carries it writes it out before returning.
pub trait Carry {
    /// A translation loss owed to the session audit chain.
    fn degraded(&mut self, dropped: crate::ir::seam::Dropped);
    /// A frame bound for the far end.
    fn far_end(&mut self, frame: &[u8]);
    /// A frame bound for the caller.
    fn caller(&mut self, frame: &[u8]);
}

/// What one piece asked the driver to carry, each frame kept: the tests' reading.
#[cfg(test)]
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Plan {
    /// Degraded audit records, encoded as the production writer encodes them.
    pub audit: Vec<u8>,
    /// Frames bound for the far end, in order.
    pub to_far_end: Vec<bytes::Bytes>,
    /// Frames bound for the caller, in order.
    pub to_caller: Vec<bytes::Bytes>,
    /// The session ends after these frames.
    pub end: bool,
}

#[cfg(test)]
impl Carry for Plan {
    fn degraded(&mut self, dropped: crate::ir::seam::Dropped) {
        let mut out = busbar_plugin_sdk::typed::plane::Staged::new();
        dropped.audit(&mut out).expect("audit fits");
        self.audit.extend_from_slice(out.as_bytes());
    }
    fn far_end(&mut self, frame: &[u8]) {
        self.to_far_end.push(bytes::Bytes::copy_from_slice(frame));
    }
    fn caller(&mut self, frame: &[u8]) {
        self.to_caller.push(bytes::Bytes::copy_from_slice(frame));
    }
}

/// ONE LIVE SESSION over the far end's codec `C`.
#[derive(Debug)]
pub struct SessionUnit<C> {
    pump: SessionPump<C>,
    caller: Option<Door>,
    units: CumulativeUnits,
    carrier: Option<CarrierBridge>,
    /// How much of the model's audio the telephony caller heard, by the carrier's echoed marks:
    /// the call's own state, whatever envelope reads and writes the carrier's frames.
    playback: Playback,
    /// A native socket's far end accepted it and has not yet been told the locked session.
    lock_owed: bool,
    /// A prepared first-frame prefix, retained if the candidate caller frame is discarded.
    prepared_lock: Option<crate::codec::ir::codec::WireEvent>,
    /// The caller's own first configuration carried the lock and the far end has not answered it.
    /// A far end that refuses it whole refuses the lock with it.
    lock_unconfirmed: bool,
    /// The far end refused that configuration: it is told the lock on its own.
    lock_refused: bool,
    /// Bounded scratch arena for reading far-end frame headers, reused across frames.
    head_arena: bumpalo::Bump,
    ended: bool,
}

/// A caller frame as the pump relays it to the far end: itself, its governed splice, or nothing.
/// Answers whether it was relayed.
fn relay_caller<C>(pump: &mut SessionPump<C>, frame: &[u8], to: &mut dyn Carry) -> bool
where
    C: DuplexReader + LockedKeys,
{
    match pump.client_frame(frame) {
        None => return false,
        Some(None) => to.far_end(frame),
        Some(Some(edited)) => to.far_end(&edited),
    }
    true
}

impl<C> SessionUnit<C>
where
    C: DuplexReader + LockedKeys,
{
    /// A session over `codec`, locked to `locked`. `telephony` puts the telephony carrier's
    /// envelope on the caller's side.
    pub fn open(codec: C, locked: SessionConfig, telephony: bool) -> Self {
        SessionUnit {
            pump: SessionPump::new(codec, Some(locked)),
            caller: None,
            units: CumulativeUnits::default(),
            carrier: telephony.then(|| CarrierBridge::new(C::DIALECT)),
            playback: Playback::default(),
            lock_owed: false,
            prepared_lock: None,
            lock_unconfirmed: false,
            lock_refused: false,
            head_arena: bumpalo::Bump::new(),
            ended: false,
        }
    }

    /// Opens a session for `door` over `codec` (telephony uses the carrier bridge; sideband mirrors its call without double-billing).
    pub fn open_for(codec: C, locked: SessionConfig, door: Door) -> Self {
        let negotiate_input = door == Door::Sdp && locked.input_audio_format.is_none();
        let mut session = Self::open(codec, locked, crate::dialect::is_carrier(door));
        if negotiate_input {
            session.pump.negotiated_input = Some(Arc::default());
        }
        session.caller = Some(door);
        session.pump.mirrored = door == Door::Sideband;
        session
    }
    /// The primary call's observed input format, shared with each sideband at attachment.
    pub(crate) fn negotiated_input(&self) -> Option<Arc<CallInputFormat>> {
        self.pump.negotiated_input.clone()
    }

    pub(crate) fn follow_call_input(&mut self, input: &Arc<CallInputFormat>) {
        self.pump.follow_call_input(input);
    }

    /// The session's cumulative units, per class in [`CLASSES`] order: every closed turn's, and
    /// the open turn's as it would settle now (its uplink audio, the tool calls it opened so far and
    /// the far end's last usage report for it). Core keeps the last amount stated, so a report the
    /// turn's end has not yet settled (Gemini Live's) is stated as it arrives: a session whose
    /// caller leaves before the far end ends the turn has its reported tokens on its unit.
    #[must_use]
    pub fn units(&self) -> CumulativeUnits {
        let mut units = self.units;
        let open = self.pump.open_turn();
        let report = self.pump.open_report();
        if !open.is_empty() || report.is_some() {
            units.turn_closed(report, open);
        }
        units
    }

    /// The far end accepted a native socket: it is owed the locked session. The caller's first
    /// relayed frame settles the debt: where that frame is the caller's own configuration of the
    /// session it carries the lock spliced over it, in its place; any other frame is preceded by
    /// the lock. So the far end reads one client configuration in the protocol's order, and nothing
    /// of the caller's reaches it unlocked.
    ///
    /// A far end that takes a configuration at any time may refuse the caller's own whole, the lock
    /// it carries included. So the lock counts as delivered by it only once the far end says the
    /// session was updated: a refusal is answered with the lock on its own, and a caller frame sent
    /// before the answer is preceded by it.
    pub fn owe_lock(&mut self) {
        if !self.pump.locked_told {
            self.lock_owed = true;
        }
    }

    /// The far end's answer to the caller's own configuration that carried the lock, read off its
    /// frame's head.
    fn judge_lock(&mut self, head: Option<&Head<'_>>) {
        if !self.lock_unconfirmed {
            return;
        }
        match head.and_then(|head| head.ty) {
            Some("session.updated") => {
                self.lock_unconfirmed = false;
                self.prepared_lock = None;
            }
            Some("error") => {
                self.lock_unconfirmed = false;
                self.lock_refused = true;
            }
            _ => {}
        }
    }

    /// A native socket's caller frame, the owed lock settled first.
    fn relay_native(&mut self, bytes: &[u8], to: &mut dyn Carry) {
        if !self.lock_owed && !self.lock_unconfirmed {
            relay_caller(&mut self.pump, bytes, to);
            return;
        }
        let configures = self.lock_owed && self.pump.configures(bytes);
        if !configures && self.prepared_lock.is_none() {
            self.prepared_lock = self.pump.locked_update();
        }
        let Some(relayed) = self.pump.client_frame(bytes) else {
            return;
        };
        if let Some(lock) = self.prepared_lock.take() {
            if !configures {
                to.far_end(&lock.0);
            }
        }
        to.far_end(relayed.as_deref().unwrap_or(bytes));
        self.lock_owed = false;
        self.lock_unconfirmed = configures && C::INITIAL_ONLY_CONFIG.is_none();
        self.pump.locked_told = true;
    }

    /// A piece from the caller: what it owes the far end goes to `to`. Answers whether the
    /// session ended.
    pub fn caller_piece_into(&mut self, bytes: &[u8], to: &mut dyn Carry) -> bool {
        if self.ended {
            return false;
        }
        let Some(bridge) = self.carrier.as_mut() else {
            self.relay_native(bytes, to);
            return false;
        };
        let step = bridge.caller_piece(bytes, to);
        let started = bridge.started();
        let append = match step {
            CallerStep::Append { frame, audio_len } => Some((frame.0, audio_len)),
            CallerStep::Stop | CallerStep::Refused => {
                self.end_session();
                return true;
            }
            CallerStep::Played(mark) => {
                self.playback.echoed(mark);
                None
            }
            CallerStep::Nothing => None,
        };
        if started && !self.pump.locked_told {
            self.pump.locked_told = true;
            if let Some(w) = self.pump.locked_update() {
                to.far_end(&w.0);
            }
        }
        if let Some((frame, audio_len)) = append {
            self.pump.client_append(audio_len);
            to.far_end(&frame);
        }
        false
    }

    /// Carry a far-end piece and report whether it ended the session.
    pub fn far_end_piece_into(&mut self, bytes: &[u8], to: &mut dyn Carry) -> bool {
        if self.ended || bytes.is_empty() {
            return false;
        }
        // The frame's head is read once: the meter and the carrier's envelope both read it. Its
        // arena is reused across pieces and bounded to MAX_RETAINED_ARENA_BYTES.
        let mut arena = std::mem::take(&mut self.head_arena);
        let head = C::provider_head(bytes, &arena);
        // The far end's own organisation limits are not the caller's to read: the frame is not relayed.
        if head.as_ref().and_then(|h| h.ty)
            == Some(crate::codec::ir::codec::openai_wire::RATE_LIMITS_UPDATED)
        {
            reset_frame_arena(&mut arena);
            self.head_arena = arena;
            return false;
        }
        // A dialect whose head is the whole frame's tree lends it to the carrier's envelope too.
        let tree = head.as_ref().and_then(|head| head.tree);
        let ended = self.meter(head.as_ref(), bytes) || self.deliver(bytes, tree, to);
        reset_frame_arena(&mut arena);
        self.head_arena = arena;
        ended
    }

    pub(crate) fn meter_output(&mut self, bytes: &[u8]) -> bool {
        let mut arena = std::mem::take(&mut self.head_arena);
        let head = C::provider_head(bytes, &arena);
        let ended = self.meter(head.as_ref(), bytes);
        reset_frame_arena(&mut arena);
        self.head_arena = arena;
        ended
    }

    fn meter(&mut self, head: Option<&Head<'_>>, bytes: &[u8]) -> bool {
        self.judge_lock(head);
        // A mirrored frame is the provider's copy of what the call it mirrors already metered: it
        // closes no turn, opens no tool call and floors nothing here.
        if !self.pump.mirrored {
            self.pump.server_frame(head, bytes, &mut self.units);
            if self.units.overflowed {
                self.end_session();
                return true;
            }
        }
        false
    }

    pub(crate) fn deliver_output(&mut self, frame: &[u8], to: &mut dyn Carry) -> bool {
        self.deliver(frame, None, to)
    }

    /// The output gate holds `frame`: an assistant item it announces is tracked from now, so a
    /// barge-in before the item's first audio interrupts it as on a route with no gate. `true` when
    /// the item could not be tracked and the call ends.
    pub(crate) fn hold_output(&mut self, frame: &[u8]) -> bool {
        let Some(bridge) = &self.carrier else {
            return false;
        };
        let tracked = bridge.announce_held(frame, &mut self.playback);
        tracked.is_err() && self.end_at_playback_limit()
    }

    /// The call ends because a further item's playback could not be tracked.
    fn end_at_playback_limit(&mut self) -> bool {
        crate::log_bridge::plane_warn!(
            "the carrier's playback accounting limit was reached; ending the call"
        );
        self.end_session();
        true
    }

    pub(crate) fn output_mark(&mut self, to: &mut dyn Carry) {
        if let Some(bridge) = &mut self.carrier {
            bridge.output_mark(self.playback.checkpoint(), to);
        }
    }

    /// Deliver a far-end frame, `tree` its parsed form where its head read built one.
    fn deliver(&mut self, bytes: &[u8], tree: Option<&Lite<'_>>, to: &mut dyn Carry) -> bool {
        if std::mem::take(&mut self.lock_refused) {
            let prepared = self.prepared_lock.take();
            if let Some(lock) = prepared.or_else(|| self.pump.locked_update()) {
                to.far_end(&lock.0);
            }
        }
        match self.carrier.as_mut() {
            Some(bridge) => {
                // The items the caller spoke over are cut, in the far end's dialect, at what they
                // heard; a dialect with no such frame cuts its own turn.
                let result =
                    bridge.rewrite_for_caller(bytes, tree, &mut self.playback, to, |cut, to| {
                        if let Some(w) = self.pump.truncate(cut.item_id, cut.audio_end_ms) {
                            to.far_end(&w.0);
                        }
                    });
                if result.is_err() {
                    return self.end_at_playback_limit();
                }
                self.pump.client_append(bridge.flush_ready(to));
                if bridge.closed {
                    self.end_session();
                    return true;
                }
            }
            None => to.caller(bytes),
        }
        false
    }

    pub(crate) fn take_carrier_notice(&mut self) -> Option<u64> {
        self.carrier.as_mut()?.go_away_ns.take()
    }

    pub fn set_carrier_limits(&mut self, limits: crate::ir::bridge::Limits) {
        if let Some(bridge) = &mut self.carrier {
            bridge.limits = limits;
        }
    }

    pub fn closed(&self) -> bool {
        self.ended
    }

    /// The governed configuration has been relayed to the provider.
    pub(crate) fn lock_sent(&self) -> bool {
        self.pump.locked_told
    }

    /// Whether the session owes the per-session fee once its far end accepts it. One call bills one
    /// session fee: a mirrored session (the browser sideband) attaches to a call busbar placed,
    /// which already paid it, so it owes none; the units its own caller sends are still its own.
    #[must_use]
    pub fn owes_session_fee(&self) -> bool {
        !self.pump.mirrored
    }

    /// The session reached the wall-clock ceiling of `ceiling_secs` its host measured: it is
    /// told why, in its dialect, and ends; the frame that tells it goes to `to`.
    pub fn close_at_ceiling_into(&mut self, ceiling_secs: u64, to: &mut dyn Carry) {
        self.close_with_reason_into(
            crate::session_pump::SESSION_CEILING_REASON,
            Duration::from_secs(ceiling_secs),
            to,
        );
    }

    /// Settle usage once, then emit the final control frame in the caller's dialect.
    /// `window` carries the remaining drain duration for `server_draining`.
    pub fn close_with_reason_into(&mut self, code: &str, window: Duration, to: &mut dyn Carry) {
        if self.ended {
            return;
        }
        self.end_session();
        let told = if self.caller.is_none() && code == crate::session_pump::SESSION_CEILING_REASON {
            self.pump.ceiling_error(window.as_secs())
        } else {
            self.pump.end_error(self.caller, code, window)
        };
        // The telephony carrier's envelope has no frame for an error: its caller is told by the
        // close alone.
        if let (Some(told), None) = (told, &self.carrier) {
            to.caller(&told.0);
        }
    }

    /// The session ends: its open turn settles once.
    pub fn end_session(&mut self) {
        if !self.ended {
            self.ended = true;
            self.pump.settle_open_turn(&mut self.units);
            if self.units.overflowed {
                crate::log_bridge::plane_warn!("streaming usage exceeded the host cumulative counter range; ending the session with the largest representable totals");
            }
        }
    }
}

/// The by-value readings the tests drive a session with.
#[cfg(test)]
impl<C> SessionUnit<C>
where
    C: DuplexReader + LockedKeys,
{
    /// A piece from the caller.
    #[allow(clippy::wrong_self_convention)]
    pub fn from_caller(&mut self, bytes: &[u8]) -> Plan {
        let mut plan = Plan::default();
        plan.end = self.caller_piece_into(bytes, &mut plan);
        crate::tests::session_recording::unit_step("caller", bytes, &plan, self.units());
        plan
    }

    /// A piece from the far end.
    #[allow(clippy::wrong_self_convention)]
    pub fn from_far_end(&mut self, bytes: &[u8]) -> Plan {
        let mut plan = Plan::default();
        plan.end = self.far_end_piece_into(bytes, &mut plan);
        crate::tests::session_recording::unit_step("far", bytes, &plan, self.units());
        plan
    }

    /// The session reached its wall-clock ceiling.
    pub fn close_at_ceiling(&mut self, ceiling_secs: u64) -> Plan {
        let mut plan = Plan {
            end: !self.ended,
            ..Plan::default()
        };
        self.close_at_ceiling_into(ceiling_secs, &mut plan);
        crate::tests::session_recording::unit_step(
            "ceiling",
            &ceiling_secs.to_le_bytes(),
            &plan,
            self.units(),
        );
        plan
    }

    /// The session ends.
    pub fn end(&mut self) -> Plan {
        self.end_session();
        let plan = Plan {
            end: true,
            ..Plan::default()
        };
        crate::tests::session_recording::unit_step("end", &[], &plan, self.units());
        plan
    }
}

#[cfg(test)]
#[path = "tests/session_unit_tests.rs"]
mod tests;
