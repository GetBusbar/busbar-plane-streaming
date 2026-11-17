// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! One live session as the driver serves it, sans I/O: the session pump, the telephony
//! carrier's envelope where the session came in over the telephony door, the session's
//! cumulative units and its wall-clock ceiling.

use bytes::Bytes;

use crate::codec::ir::codec::peek::Head;
use crate::codec::ir::codec::{DuplexReader, WireEvent};
use crate::codec::ir::config::SessionConfig;
use crate::codec::ir::usage::IrDuplexUsage;
use crate::codec::topology::twilio::{CallerStep, TwilioBridge};
use crate::meta;
use crate::session::{class_amounts, TurnCounters};
use crate::session_pump::{Outbound, SessionPump, TurnSink};
use crate::splice::LockedKeys;

/// The billable classes a session reports, in the tail's order (their index is the class a unit
/// count names).
pub const CLASSES: [&'static str; 8] = [
    meta::CLASS_AUDIO_TOKENS_IN,
    meta::CLASS_AUDIO_TOKENS_OUT,
    meta::CLASS_TEXT_TOKENS_IN,
    meta::CLASS_TEXT_TOKENS_OUT,
    meta::CLASS_AUDIO_SECONDS_IN,
    meta::CLASS_TOOL_CALLS,
    meta::CLASS_IMAGE_TOKENS_IN,
    meta::CLASS_VIDEO_TOKENS_IN,
];

/// The index of the output text tokens in [`CLASSES`]: the class an unreadable usage report's
/// floor bills.
pub const TEXT_TOKENS_OUT: u32 = 3;

/// The session's units so far, per class: every closed turn adds to them, and the session always
/// continues (the kernel owns the cut).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CumulativeUnits(pub [u64; CLASSES.len()]);

impl CumulativeUnits {
    /// The units as the door reports them: (class index, amount), the zero classes left out.
    pub fn reported_counts(self) -> impl Iterator<Item = (u32, u64)> {
        let Self(counts) = self;
        (0u32..).zip(counts).filter(|&(_, n)| n != 0)
    }

    /// The units as the door reports them, as a list of their own: the tests' reading.
    #[cfg(test)]
    #[must_use]
    pub fn reported(&self) -> Vec<(u32, u64)> {
        self.reported_counts().collect()
    }
}

impl TurnSink for CumulativeUnits {
    fn turn_closed(&mut self, usage: Option<&IrDuplexUsage>, counters: TurnCounters) -> bool {
        for (total, n) in self.0.iter_mut().zip(class_amounts(usage, counters)) {
            *total = total.saturating_add(n);
        }
        true
    }
}

/// What one piece asks the driver to carry. Every frame a session emits, to either side, is one
/// TEXT message (the door sets the text bit on each): the realtime dialects and the telephony envelope are JSON
/// events. What arrives may be either: Gemini Live's server sends its JSON in binary frames, and a
/// frame is read by its bytes, not its opcode.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Plan {
    /// Frames bound for the far end, in order.
    pub to_far_end: Vec<Bytes>,
    /// Frames bound for the caller, in order.
    pub to_caller: Vec<Bytes>,
    /// The session ends after these frames.
    pub end: bool,
}

impl Plan {
    /// Empty again, keeping the room its frame lists hold.
    pub fn clear(&mut self) {
        self.to_far_end.clear();
        self.to_caller.clear();
        self.end = false;
    }
}

/// One frame a piece owes, as it lies: borrowed from the piece where the session relays it
/// unchanged, owned where the session wrote it.
#[derive(Debug, PartialEq, Eq)]
pub enum Frame<'a> {
    /// The piece's own bytes, relayed as they came.
    Lent(&'a [u8]),
    /// A frame the session wrote.
    Owned(Bytes),
}

impl Frame<'_> {
    /// The frame's bytes.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        match *self {
            Frame::Lent(bytes) => bytes,
            Frame::Owned(ref bytes) => &bytes[..],
        }
    }

    /// The frame as one of its own: a lent frame is copied once, where it must outlive its piece.
    #[cfg(test)]
    #[must_use]
    pub fn into_owned(self) -> Bytes {
        match self {
            Frame::Lent(bytes) => Bytes::copy_from_slice(bytes),
            Frame::Owned(bytes) => bytes,
        }
    }
}

/// Where the frames one piece owes go, in the order they are owed: each borrowed from the piece
/// where it is relayed unchanged ([`Frame::Lent`]), owned where the session wrote it.
pub trait Carry<'a> {
    /// A frame bound for the far end.
    fn far_end(&mut self, frame: Frame<'a>);
    /// A frame bound for the caller.
    fn caller(&mut self, frame: Frame<'a>);
}

#[cfg(test)]
impl<'a> Carry<'a> for Plan {
    fn far_end(&mut self, frame: Frame<'a>) {
        self.to_far_end.push(frame.into_owned());
    }
    fn caller(&mut self, frame: Frame<'a>) {
        self.to_caller.push(frame.into_owned());
    }
}

/// ONE LIVE SESSION over the far end's codec `C`.
#[derive(Debug)]
pub struct SessionUnit<C> {
    pump: SessionPump<C>,
    units: CumulativeUnits,
    twilio: Option<TwilioBridge>,
    /// What the pump's frame plans, reused frame to frame.
    outbound: Outbound,
    /// The far end has been sent the locked session the telephony carrier's start called for.
    locked_told: bool,
    /// The far end reported usage the reader could not read; not yet reported to the kernel.
    unreadable: bool,
    /// A turn of the session billed the plane's floor (its output tokens): the far end's usage
    /// report could not be read.
    floored: bool,
    ended: bool,
}

/// The frames the pump bound for the caller, `frames`, as the caller's side carries them (the
/// telephony carrier's envelope, where the session has one), pushed onto `to`.
fn relay(
    twilio: &mut Option<TwilioBridge>,
    head: Option<Option<&Head<'_>>>,
    frames: &mut Vec<WireEvent>,
    to: &mut Vec<Bytes>,
) {
    for w in frames.drain(..) {
        let frame = match twilio.as_mut() {
            Some(bridge) => match head {
                Some(Some(head)) => bridge.rewrite_for_caller(head, &w.0),
                Some(None) => None,
                None => Head::read(&w.0).and_then(|head| bridge.rewrite_for_caller(&head, &w.0)),
            },
            None => Some(w.0),
        };
        to.extend(frame);
    }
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
            units: CumulativeUnits::default(),
            twilio: telephony.then(TwilioBridge::default),
            outbound: Outbound::default(),
            locked_told: false,
            unreadable: false,
            floored: false,
            ended: false,
        }
    }
    /// The session's cumulative units, per class in [`CLASSES`] order: every closed turn's, and
    /// the open turn's running counts (its uplink audio and the tool calls it opened so far).
    #[must_use]
    pub fn units(&self) -> CumulativeUnits {
        let mut units = self.units;
        let open = self.pump.open_turn();
        if !open.is_empty() {
            units.turn_closed(None, open);
        }
        units
    }

    /// The locked session, once, for a native socket's initial upstream request.
    pub fn initial_lock(&mut self) -> Option<Bytes> {
        if std::mem::replace(&mut self.locked_told, true) {
            return None;
        }
        self.pump.locked_update().map(|w| w.0)
    }

    #[cfg(test)]
    /// A piece from the caller.
    #[allow(clippy::wrong_self_convention)]
    pub fn from_caller(&mut self, bytes: &[u8]) -> Plan {
        let mut plan = Plan::default();
        plan.end = self.caller_piece_into(bytes, &mut plan);
        plan
    }

    /// A piece from the caller: what it owes the far end goes to `to`, the frame itself borrowed
    /// where it is relayed unchanged. Answers whether the session ended.
    pub fn caller_piece_into<'a>(&mut self, bytes: &'a [u8], to: &mut dyn Carry<'a>) -> bool {
        if self.ended {
            return false;
        }
        let frame = match self.twilio.as_mut() {
            None => Some((Frame::Lent(bytes), None)),
            Some(bridge) => {
                let step = bridge.from_caller(bytes);
                let started = bridge.started();
                let frame = match step {
                    CallerStep::Append { frame, audio_len } => {
                        Some((Frame::Owned(frame.0), Some(audio_len)))
                    }
                    CallerStep::Stop | CallerStep::Refused => {
                        self.end_session();
                        return true;
                    }
                    CallerStep::Nothing => None,
                };
                if started && !self.locked_told {
                    self.locked_told = true;
                    if let Some(w) = self.pump.locked_update() {
                        to.far_end(Frame::Owned(w.0));
                    }
                }
                frame
            }
        };
        if let Some((frame, audio_len)) = frame {
            // The carrier's append was counted as it was written: the pump does not read it again
            // where the far end's dialect is the one the append is written in.
            let relayed = match audio_len {
                Some(audio_len) if C::KNOWN_APPEND => {
                    self.pump.client_append(audio_len);
                    Some(None)
                }
                _ => self.pump.client_frame(frame.bytes()),
            };
            match relayed {
                None => {}
                Some(None) => to.far_end(frame),
                Some(Some(edited)) => to.far_end(Frame::Owned(Bytes::copy_from_slice(edited))),
            }
        }
        false
    }

    #[cfg(test)]
    /// A piece from the far end.
    #[allow(clippy::wrong_self_convention)]
    pub fn from_far_end(&mut self, bytes: &[u8]) -> Plan {
        let mut plan = Plan::default();
        plan.end = self.far_end_piece_into(bytes, &mut plan);
        plan
    }

    /// A piece from the far end: what it owes the caller goes to `to`, the frame itself borrowed
    /// where it is relayed unchanged. Answers whether the session ends after it.
    pub fn far_end_piece_into<'a>(&mut self, bytes: &'a [u8], to: &mut dyn Carry<'a>) -> bool {
        if self.ended {
            return false;
        }
        // The frame's head is read once: the meter and the carrier's envelope both read it.
        let head = if bytes.is_empty() {
            None
        } else {
            Head::read_naming(bytes, C::METERED_MEMBERS)
        };
        self.outbound.clear();
        self.pump
            .server_frame(head.as_ref(), bytes, &mut self.units, &mut self.outbound);
        if !bytes.is_empty() {
            match self.twilio.as_mut() {
                Some(bridge) => {
                    if let Some(frame) = head
                        .as_ref()
                        .and_then(|h| bridge.rewrite_for_caller(h, bytes))
                    {
                        to.caller(Frame::Owned(frame));
                    }
                }
                None => to.caller(Frame::Lent(bytes)),
            }
        }
        if self.outbound.usage_unreadable {
            self.unreadable = true;
            self.floored = true;
        }
        // A turn sink that refuses to continue ends the session once the frame is relayed.
        if self.outbound.close {
            self.end_session();
            return true;
        }
        false
    }

    /// Whether the far end sent a usage report the reader could not read and the kernel has not
    /// been told; telling clears it, so it is reported once.
    pub fn take_unreadable(&mut self) -> bool {
        std::mem::take(&mut self.unreadable)
    }

    /// Whether a turn of the session billed the plane's floor: its output tokens are the floor's.
    #[must_use]
    pub fn floored(&self) -> bool {
        self.floored
    }

    /// The session reached the wall-clock ceiling of `ceiling_secs` its host measured: it is
    /// told why, in its dialect, and ends; its frames pushed onto `plan`.
    pub fn close_at_ceiling_into(&mut self, ceiling_secs: u64, plan: &mut Plan) {
        if self.ended {
            return;
        }
        let told = self.pump.ceiling_error(ceiling_secs);
        self.end_session();
        plan.end = true;
        self.outbound.clear();
        self.outbound.downlink.extend(told);
        relay(
            &mut self.twilio,
            None,
            &mut self.outbound.downlink,
            &mut plan.to_caller,
        );
    }

    /// The session ends: its open turn settles once.
    pub fn end_session(&mut self) {
        if !self.ended {
            self.ended = true;
            self.pump.settle_open_turn(&mut self.units);
        }
    }
}

/// The by-value readings the tests drive a session with.
#[cfg(test)]
impl<C> SessionUnit<C>
where
    C: DuplexReader + LockedKeys,
{
    /// The session reached its wall-clock ceiling.
    pub fn close_at_ceiling(&mut self, ceiling_secs: u64) -> Plan {
        let mut plan = Plan::default();
        self.close_at_ceiling_into(ceiling_secs, &mut plan);
        plan
    }

    /// The session ends.
    pub fn end(&mut self) -> Plan {
        self.end_session();
        Plan {
            end: true,
            ..Plan::default()
        }
    }
}

#[cfg(test)]
#[path = "tests/session_unit_tests.rs"]
mod tests;
