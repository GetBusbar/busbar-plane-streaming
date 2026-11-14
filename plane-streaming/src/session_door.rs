// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! Live sessions through the door: a session is one unit with one line.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt::Write as _;

use busbar_contract::abi::mechanism::ticket::Ticket;
use bytes::Bytes;

use crate::codec::ir::codec::OpenAiRealtimeCodec;
use crate::codec::ir::config::{MaxOutputTokens, SessionConfig};
use crate::codec::ir::media::AudioFormat;
use crate::codec::ir::GeminiLiveCodec;
use crate::config::StreamsCfg;
use crate::driven::Door;
use crate::session_unit::{CumulativeUnits, Plan, SessionUnit};

pub use crate::codec::ir::config::{committed_session_config, hook_crossing};

/// Nanoseconds per second, on the kernel's tick clock.
const NS_PER_SEC: u64 = 1_000_000_000;

/// How often the door asks to be ticked while a live generation configures a session ceiling: a
/// session's clock starts, and its ceiling is enforced, at most this late.
pub const CEILING_TICK_NS: u64 = NS_PER_SEC;

/// The tail's class index of the session's fee unit (`per_session`), after the eight counted
/// classes ([`crate::session_unit::CLASSES`]).
pub const PER_SESSION_CLASS: u32 = crate::session_unit::CLASSES.len() as u32;

/// The most live sessions the door keeps at once; past it, a new stream is refused.
pub const MAX_SESSIONS: usize = 4096;

/// The side a session's frame is bound for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    /// The far end: one turn.
    FarEnd,
    /// The caller.
    Caller,
}

/// The session over its door's codec.
#[derive(Debug)]
enum Unit {
    /// The OpenAI Realtime far end (the sideband, telephony and plain realtime sockets, and the
    /// browser's call busbar terminates, its events on the call's data channel).
    Realtime(SessionUnit<OpenAiRealtimeCodec>),
    /// The Gemini Live far end.
    Gemini(SessionUnit<GeminiLiveCodec>),
}

macro_rules! each {
    ($unit:expr, |$u:ident| $body:expr) => {
        match $unit {
            Unit::Realtime($u) => $body,
            Unit::Gemini($u) => $body,
        }
    };
}

/// An answer's head: its status and its fields, in order.
pub type Head = (u16, Vec<(&'static str, Cow<'static, str>)>);

/// What one session answer carries.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Emit {
    /// The frame this answer writes, and the side it is bound for; `None` = nothing.
    pub frame: Option<(Side, Bytes)>,
    /// The session is over: this answer is its last.
    pub done: bool,
}

/// An answer as `on_piece` writes it: an [`Emit`] whose frame is borrowed from the piece it
/// answers where the session relays that piece unchanged.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Answer<'a> {
    /// The frame this answer writes, and the side it is bound for; `None` = nothing.
    pub frame: Option<(Side, Cow<'a, [u8]>)>,
    /// The session is over: this answer is its last.
    pub done: bool,
}

impl From<Emit> for Answer<'_> {
    fn from(emit: Emit) -> Self {
        Answer {
            frame: emit.frame.map(|(side, frame)| (side, Cow::Owned(frame))),
            done: emit.done,
        }
    }
}

impl Answer<'_> {
    /// The answer, owning its frame: what a re-call answers it from.
    #[must_use]
    pub fn into_owned(self) -> Emit {
        Emit {
            frame: self.frame.map(|(side, frame)| (side, frame.into_owned())),
            done: self.done,
        }
    }
}

/// The frames one piece owes, into a session's queue: every frame is queued (owned) in the order
/// owed, but the one the answer takes, which is kept aside as it came (borrowed where the piece is
/// relayed unchanged). `pick` names that frame: `Some(None)` the piece's first frame (the answer
/// takes the queue's head, and the queue was empty), `Some(Some(side))` its first frame bound for
/// `side` (the answer takes the first such frame, and none was queued), `None` none (the answer
/// takes a frame queued before the piece).
struct Owing<'q, 'a> {
    queued: &'q mut VecDeque<(Side, Vec<u8>)>,
    pick: Option<Option<Side>>,
    answer: Option<(Side, Cow<'a, [u8]>)>,
}

impl<'a> Owing<'_, 'a> {
    fn owe(&mut self, side: Side, frame: Cow<'a, [u8]>) {
        let picked = self.answer.is_none()
            && self
                .pick
                .is_some_and(|pick| pick.is_none_or(|wanted| wanted == side));
        if picked {
            self.answer = Some((side, frame));
        } else {
            self.queued.push_back((side, frame.into_owned()));
        }
    }
}

impl<'a> crate::session_unit::Carry<'a> for Owing<'_, 'a> {
    fn far_end(&mut self, frame: Cow<'a, [u8]>) {
        self.owe(Side::FarEnd, frame);
    }
    fn caller(&mut self, frame: Cow<'a, [u8]>) {
        self.owe(Side::Caller, frame);
    }
}

/// ONE LIVE SESSION on the door.
#[derive(Debug)]
pub struct Live {
    unit: Unit,
    /// Frames owed the far end past the one each answer carries, oldest first, each with the
    /// order it was queued in among both sides' frames.
    far_queue: VecDeque<(u64, Bytes)>,
    /// Frames owed the caller, the same way.
    caller_queue: VecDeque<(u64, Bytes)>,
    /// The order the next queued frame takes (the opening call takes `0`, ahead of all).
    queued: u64,
    /// What the session's unit plans for one piece, reused piece to piece.
    plan: Plan,
    /// The session's opening call ([`Live::open_far`]) is still owed: the first far-bound frame is
    /// the body of the open that dials the far end, not a message on it ([`Live::take_opening`]).
    opening: bool,
    /// The session ended; it is over once its queued frames are collected.
    ending: bool,
    /// The wall-clock ceiling of the generation it opened under, in seconds.
    ceiling_secs: Option<u64>,
    /// When its clock started, on the tick clock; `None` until the first tick after its open.
    started_ns: Option<u64>,
    /// The far end has answered the session: its fee unit was incurred.
    answered: bool,
    /// The far end accepted the session's upgrade (its status a switch or a success).
    accepted: bool,
    /// The provider's call a sideband session attaches to, as its arrival named it. The call's
    /// fee unit was reported by the SDP offer that brokered it, so an attached session reports
    /// none of its own: one fee per call.
    call_id: Option<String>,
    dial_path: &'static str,
    /// The target the session dials: its socket's path, and, for a session attached to a call,
    /// that call (`?call_id=`), or, for a plain or telephony session, the session's model
    /// (`?model=`, the provider's wire name for the session model its route was named for: the
    /// catalog entry's `upstream_model`, else its name). The sideband names its call; the Gemini
    /// Live socket names no model (its model rides the setup frame).
    cached_target: Cow<'static, str>,
    /// The call placed by an SDP session, released when that session ends.
    placed: Option<String>,
    /// A sideband's payload-free initial dial is still owed on its empty opening crossing.
    attach_opening: bool,
    /// A far-bound frame of the session was written whole: its first turn, which dials the far
    /// end and carries the session's route. The kernel keeps that route for the session (core
    /// SP-R4), so no later frame states one.
    dialed: bool,
    /// What the frame a caller-side answer is writing still owes the reply buffer.
    pub(crate) near: crate::piece::Owed,
    /// What the frame a far-side answer is writing still owes the reply buffer.
    pub(crate) far: crate::piece::Owed,
    /// A caller-side answer that did not fit its buffers: the re-call carries the same piece,
    /// which is answered from here rather than read twice.
    pub(crate) short_near: Option<Emit>,
    /// The same, for a far-side answer.
    pub(crate) short_far: Option<Emit>,
    /// The open's head (its status and fields) a short caller-side answer did not write: the
    /// re-call answers it with the parked emit (the open happened once, and is answered whole).
    pub(crate) short_head: Option<Head>,
    /// The tickets the session's pieces crossed on, so its close forgets only its own.
    tickets: Vec<Ticket>,
}

impl Live {
    /// The session params `door` locks under `cfg`, as the open's hooks are shown them: the
    /// section's session, with the carrier's 8 kHz µ-law both ways on the telephony door, so it
    /// passes straight through with no resample.
    #[must_use]
    pub fn locked(door: Door, cfg: &StreamsCfg) -> SessionConfig {
        match door {
            Door::Twilio => SessionConfig {
                input_audio_format: Some(AudioFormat::G711Ulaw),
                output_audio_format: Some(AudioFormat::G711Ulaw),
                ..cfg.session.clone()
            },
            _ => cfg.session.clone(),
        }
    }

    /// Open a session locked to `rewritten` when a hook supplied session parameters.
    /// ([`Self::locked`]) this session opens under, with the section's two token ceilings
    /// applied ([`with_ceilings`]).
    #[must_use]
    pub fn open_locked(
        door: Door,
        cfg: &StreamsCfg,
        rewritten: Option<SessionConfig>,
    ) -> Option<Live> {
        let ceiling = cfg.session_max_secs.map(|s| u64::from(s.get()));

        let mut base = rewritten.unwrap_or_else(|| Self::locked(door, cfg));
        // Twilio's G.711 µ-law format is physical: the carrier sends and receives it regardless
        // of what a hook rewrite asks, so the lock re-asserts it after the rewrite.
        if door == Door::Twilio {
            base.input_audio_format = Some(AudioFormat::G711Ulaw);
            base.output_audio_format = Some(AudioFormat::G711Ulaw);
        }
        let locked = with_ceilings(cfg.wire_session(base), cfg);
        if door == Door::Gemini && locked.validate_gemini().is_err() {
            return None;
        }
        let unit = match door {
            Door::Sideband | Door::Realtime | Door::Sdp => {
                Unit::Realtime(SessionUnit::open(OpenAiRealtimeCodec, locked, false))
            }
            Door::Twilio => Unit::Realtime(SessionUnit::open(OpenAiRealtimeCodec, locked, true)),
            Door::Gemini => Unit::Gemini(SessionUnit::open(GeminiLiveCodec, locked, false)),
            Door::Mint => return None,
        };
        let dial_model = match door {
            Door::Realtime | Door::Twilio => cfg
                .upstream_model
                .as_deref()
                .or(cfg.session.model.as_deref()),
            _ => None,
        };
        let dial_path = door.route(None)?.target;
        let cached_target = match dial_model {
            None => Cow::Borrowed(dial_path),
            Some(model) => {
                let mut target = String::new();
                target.push_str(dial_path);
                target.push_str("?model=");
                target.extend(url::form_urlencoded::byte_serialize(model.as_bytes()));
                Cow::Owned(target)
            }
        };
        let mut live = Live {
            unit,
            far_queue: VecDeque::new(),
            caller_queue: VecDeque::new(),
            queued: 1,
            plan: Plan::default(),
            opening: false,
            ending: false,
            ceiling_secs: ceiling,
            started_ns: None,
            answered: false,
            accepted: false,
            call_id: None,
            dial_path,
            cached_target,
            placed: None,
            attach_opening: door == Door::Sideband,
            dialed: false,
            near: crate::piece::Owed::default(),
            far: crate::piece::Owed::default(),
            short_near: None,
            short_far: None,
            short_head: None,
            tickets: Vec::new(),
        };
        if door == Door::Realtime {
            if let Some(lock) = each!(&mut live.unit, |u| u.initial_lock()) {
                live.far_queue.push_back((live.queued, lock));
                live.queued += 1;
            }
        }
        Some(live)
    }

    /// The provider's call this session attaches to (the sideband door's `{call_id}`).
    pub fn attach(&mut self, call_id: String) {
        let mut target = match std::mem::take(&mut self.cached_target) {
            Cow::Owned(target) => target,
            Cow::Borrowed(_) => String::new(),
        };
        target.clear();
        let _ = write!(target, "{}?call_id={call_id}", self.dial_path);
        self.cached_target = Cow::Owned(target);
        self.call_id = Some(call_id);
    }

    /// The far end accepted the session's upgrade: it answered the session, and its fee unit is
    /// incurred.
    pub fn accept(&mut self) {
        self.accepted = true;
        self.answered = true;
    }

    /// Whether the far end accepted the session's upgrade.
    #[must_use]
    pub fn accepted(&self) -> bool {
        self.accepted
    }

    /// Whether the session keeps a wall-clock ceiling of its own.
    #[must_use]
    pub(crate) fn has_ceiling(&self) -> bool {
        self.ceiling_secs.is_some()
    }

    /// The provider's call this session is attached to, if any.
    #[must_use]
    pub fn call_id(&self) -> Option<&str> {
        self.call_id.as_deref()
    }

    /// The target the session dials under the member's base URL: the dialect's socket `path`;
    /// for a session attached to a provider's call, that call only (`?call_id=`, the provider's
    /// sideband connection to the call's own session); for a plain or telephony session, the
    /// session's model (`?model=`, form-escaped, as OpenAI's own WS surface takes it). `path` is
    /// the session's own door's socket (the one target its far requests name).
    #[must_use]
    pub fn dial_target<'a>(&'a self, path: &'a str) -> &'a str {
        if path == self.dial_path {
            &self.cached_target
        } else {
            path
        }
    }

    /// Whether the far end sent a usage report the reader could not read and the kernel has not
    /// been told; telling clears it.
    pub fn take_unreadable(&mut self) -> bool {
        each!(&mut self.unit, |u| u.take_unreadable())
    }

    /// Whether a turn of the session billed the plane's floor (its output tokens).
    #[must_use]
    pub fn floored(&self) -> bool {
        each!(&self.unit, |u| u.floored())
    }

    /// THE SESSION'S OPENING CALL: `frame`, owed the far end before anything else (the SDP
    /// door's request, which places busbar's own call and so dials the session's far end at its
    /// open).
    /// THE SESSION'S OPENING CALL: `frame`, owed the far end before anything else (the SDP
    /// door's request, which places busbar's own call and so dials the session's far end at its
    /// open).
    pub fn open_far(&mut self, frame: Bytes) {
        self.far_queue.push_front((0, frame));
        self.opening = true;
    }

    /// The route `door` dials a far-bound frame of this session on (its verb, its target under
    /// the member's base URL, and its head fields), `caller` the caller's reference: stated only
    /// until the session has dialed ([`Self::dial`]); `None` after.
    #[must_use]
    pub fn far_route(
        &self,
        door: Door,
        caller: Option<&str>,
    ) -> Option<(&'static str, Cow<'_, str>, Vec<(&'static str, String)>)> {
        if self.dialed {
            return None;
        }
        let attempt = door.route(caller)?;
        #[cfg(test)]
        crate::counts::bump(&crate::counts::SESSION_ROUTES);
        Some((
            attempt.verb,
            self.dial_target(attempt.target),
            attempt.fields,
        ))
    }

    /// A far-bound frame of this session was written whole: the session has dialed.
    pub fn dial(&mut self) {
        self.dialed = true;
    }

    /// Whether the far-bound frame being written is the session's opening call (once): the body
    /// of the open that dials the far end, never a text message on it.
    pub fn take_opening(&mut self) -> bool {
        std::mem::take(&mut self.opening)
    }

    /// The session ends now: whatever it still owes is collected, then its end.
    pub fn end(&mut self) {
        self.ending = true;
    }

    /// The session placed busbar's own call `id` (the SDP door's open).
    pub fn place(&mut self, id: String) {
        self.placed = Some(id);
    }

    /// Busbar's own call the session placed, if any.
    #[must_use]
    pub fn placed_call(&self) -> Option<&str> {
        self.placed.as_deref()
    }

    /// The provider answered busbar's call with a success: the session's fee unit is incurred.
    pub fn answered_call(&mut self) {
        self.answered = true;
    }

    /// Queue what the session's plan owes either side, the far end's frames first.
    fn take(&mut self) {
        for frame in self.plan.to_far_end.drain(..) {
            self.far_queue.push_back((self.queued, frame));
            self.queued += 1;
        }
        for frame in self.plan.to_caller.drain(..) {
            self.caller_queue.push_back((self.queued, frame));
            self.queued += 1;
        }
        self.ending |= self.plan.end;
        self.plan.end = false;
    }

    /// A caller piece; `last` = the caller's side ended.
    #[allow(clippy::wrong_self_convention)]
    pub fn from_caller(&mut self, bytes: &[u8], last: bool) {
        if std::mem::take(&mut self.attach_opening) && bytes.is_empty() && !last {
            self.open_far(Bytes::new());
        }
        let plan = &mut self.plan;
        plan.clear();
        each!(&mut self.unit, |u| {
            if !bytes.is_empty() {
                u.caller_piece_into(bytes, plan);
            }
            if last {
                u.end_session();
                plan.end = true;
            }
        });
        self.take();
    }

    /// A far-end piece.
    #[cfg(test)]
    #[allow(clippy::wrong_self_convention)]
    pub fn from_far_end(&mut self, bytes: &[u8]) {
        let plan = &mut self.plan;
        plan.clear();
        each!(&mut self.unit, |u| u.far_end_piece_into(bytes, plan));
        self.take();
    }

    /// A caller piece that is not the caller's last, and the answer to it: what
    /// [`Self::from_caller`] (not `last`) and then [`Self::next`] (`near`) answer, the frame
    /// borrowed from `bytes` where the session relays it unchanged and owes nothing before it.
    pub fn answer_caller<'a>(&mut self, bytes: &'a [u8]) -> Answer<'a> {
        if std::mem::take(&mut self.attach_opening) && bytes.is_empty() {
            self.open_far(Vec::new());
        }
        if bytes.is_empty() {
            return self.next(true).into();
        }
        // `next(near)` answers the queue's first frame, either side: this piece's first, when
        // nothing is queued before it.
        let pick = self.queued.is_empty().then_some(None);
        self.answer_with(pick, true, |unit, into| {
            each!(unit, |u| u.carry_caller(bytes, into))
        })
    }

    /// A far-end piece, and the answer to it: what `from_far_end` (the tests') and then
    /// [`Self::next`] (not `near`) answer, the frame borrowed from `bytes` where the session
    /// relays it unchanged and owes the caller nothing before it.
    pub fn answer_far_end<'a>(&mut self, bytes: &'a [u8]) -> Answer<'a> {
        // `next(far)` answers the queue's first caller-bound frame: this piece's first, when no
        // caller-bound frame is queued before it.
        let pick = (!self.queued.iter().any(|(side, _)| *side == Side::Caller))
            .then_some(Some(Side::Caller));
        self.answer_with(pick, false, |unit, into| {
            each!(unit, |u| u.carry_far_end(bytes, into))
        })
    }

    /// The frames `carry` owes, queued as [`Self::take`] queues a plan's, but the one the answer
    /// writes (`pick`, see [`Owing`]); then the answer: that frame, or what [`Self::next`]
    /// (`near`) answers when the piece owed none it would take.
    fn answer_with<'a>(
        &mut self,
        pick: Option<Option<Side>>,
        near: bool,
        carry: impl FnOnce(&mut Unit, &mut Owing<'_, 'a>) -> bool,
    ) -> Answer<'a> {
        let mut into = Owing {
            queued: &mut self.queued,
            pick,
            answer: None,
        };
        let end = carry(&mut self.unit, &mut into);
        let answer = into.answer;
        self.ending |= end;
        match answer {
            Some(frame) => Answer {
                frame: Some(frame),
                done: false,
            },
            None => self.next(near).into(),
        }
    }

    /// The tick clock reads `now_ns`: the session's clock starts on its first tick, and a
    /// session past its ceiling is told why and ends.
    pub fn tick(&mut self, now_ns: u64) -> bool {
        let started = *self.started_ns.get_or_insert(now_ns);
        let Some(ceiling) = self.ceiling_secs else {
            return false;
        };
        if self.ending || now_ns.saturating_sub(started) < ceiling.saturating_mul(NS_PER_SEC) {
            return false;
        }
        let plan = &mut self.plan;
        plan.clear();
        each!(&mut self.unit, |u| u.close_at_ceiling_into(ceiling, plan));
        self.take();
        true
    }

    /// The next answer: one queued frame, or, with none queued, the session's end when it ended.
    pub fn next(&mut self, near: bool) -> Emit {
        let far_first = near
            && match (self.far_queue.front(), self.caller_queue.front()) {
                (Some((far, _)), Some((caller, _))) => far < caller,
                (Some(_), None) => true,
                _ => false,
            };
        let frame = if far_first {
            self.far_queue
                .pop_front()
                .map(|(_, frame)| (Side::FarEnd, frame))
        } else {
            self.caller_queue
                .pop_front()
                .map(|(_, frame)| (Side::Caller, frame))
        };
        match frame {
            Some(frame) => Emit {
                frame: Some(frame),
                done: false,
            },
            None => Emit {
                frame: None,
                done: near && self.ending,
            },
        }
    }

    /// Whether the session owes an answer of its own: a queued frame, or its end.
    #[must_use]
    pub fn ready(&self) -> bool {
        !self.far_queue.is_empty() || !self.caller_queue.is_empty() || self.ending
    }

    /// The session's cumulative units, as the door reports them: (class index, amount), the
    /// zero classes left out; the fee unit is `1` once the far end has answered, unless the
    /// session is attached to a call whose SDP offer already reported the call's fee.
    pub fn unit_counts(&self) -> impl Iterator<Item = (u32, u64)> {
        let units: CumulativeUnits = each!(&self.unit, |u| u.units());
        // Provider events mirror the SDP data channel, but caller audio injected on an attached
        // sideband was admitted only there and still contributes its own ingress seconds.
        let attached = self.call_id.is_some();
        let fee = (self.answered && !attached).then_some((PER_SESSION_CLASS, 1));
        units
            .reported_counts()
            .filter(move |(class, _)| {
                !attached
                    || crate::session_unit::CLASSES[*class as usize]
                        == crate::meta::CLASS_AUDIO_SECONDS_IN
            })
            .chain(fee)
    }

    /// The session's cumulative units, as a list of their own: the tests' reading.
    #[cfg(test)]
    #[must_use]
    pub fn units(&self) -> Vec<(u32, u64)> {
        self.unit_counts().collect()
    }

    /// `units` (the tests'), one unit at a time in the same order, nothing collected: what each
    /// answer reports.
    pub fn each_unit(&self, mut unit: impl FnMut(u32, u64)) {
        let units: CumulativeUnits = each!(&self.unit, |u| u.units());
        let attached = self.call_id.is_some();
        for (class, amount) in units.each_reported() {
            // As `units`: an attached sideband reports only its own ingress seconds.
            if !attached
                || crate::session_unit::CLASSES[class as usize]
                    == crate::meta::CLASS_AUDIO_SECONDS_IN
            {
                unit(class, amount);
            }
        }
        if self.answered && !attached {
            unit(PER_SESSION_CLASS, 1);
        }
    }
}

/// The section's token ceilings over the session params `locked`: the per-response output cap
/// is `streams.max_output_tokens`, or the session's own where that is lower, and the context
/// window is `streams.context_window_tokens`.
#[must_use]
pub fn with_ceilings(mut locked: SessionConfig, cfg: &StreamsCfg) -> SessionConfig {
    let cap = match locked.max_output_tokens {
        Some(MaxOutputTokens::Limit(n)) => n.min(cfg.max_output_tokens),
        _ => cfg.max_output_tokens,
    };
    locked.max_output_tokens = Some(MaxOutputTokens::Limit(cap));
    locked.context_window_tokens = Some(cfg.context_window_tokens);
    locked
}

/// Name a rejected session-open rewrite after its projection has completed.
pub fn report_unapplied_rewrite(why: &str) {
    tracing::warn!(
        "the session-open hook's rewrite was not applied ({why}); the session opens with \
         the params the hook was shown"
    );
}

/// The door's live sessions, by the kernel's stream.
#[derive(Debug, Default)]
pub struct Sessions {
    live: BTreeMap<u64, Live>,
    /// The session-open params a hook rewrote, by the unit (= the stream) the session opens on,
    /// until its first piece opens it.
    rewritten: BTreeMap<u64, SessionConfig>,
    /// The tickets each session's pieces crossed on (one per side), so a cancel on either ends it.
    tickets: foldhash::HashMap<Ticket, u64>,
    /// The streams whose sessions ended most recently, oldest first (at most [`MAX_SESSIONS`]): a
    /// cut ends a session before the kernel asks for the cut's frame.
    ended: VecDeque<u64>,
    // Only a completed reply permits a later payload-free far terminal. Cancellation and
    // refusal retain the stream identity but never grant that permission.
    /// Each recently ended stream's door, where its reply completed, by stream.
    ended_doors: foldhash::HashMap<u64, Option<Door>>,
    /// Busbar's calls placed by sessions that ended, until the door frees them
    /// ([`Sessions::take_ended_calls`]).
    ended_calls: Vec<String>,
    /// How many live sessions keep a wall-clock ceiling of their own.
    ceilings: usize,
    /// The live sessions that owe an answer of their own, as last judged.
    ready: BTreeSet<u64>,
    /// The live sessions handed out for a piece since they were last judged ready or not.
    touched: BTreeSet<u64>,
}

impl Sessions {
    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.live.len()
    }

    #[cfg(test)]
    pub fn ready_count(&self) -> usize {
        self.ready(usize::MAX).len()
    }

    /// Stream `stream`'s session, opened on `door` under `cfg` at its first piece. `None` for a
    /// door that answers one request, a stream past [`MAX_SESSIONS`], or a stream whose session
    /// ended: a caller's piece after its call ended (a second Twilio `stop`) is refused,
    /// never opened as a fresh session that ends and settles a second time.
    pub fn get_or_open(&mut self, stream: u64, door: Door, cfg: &StreamsCfg) -> Option<&mut Live> {
        if !self.live.contains_key(&stream) {
            if self.live.len() >= MAX_SESSIONS || self.ended(stream) {
                self.rewritten.remove(&stream);
                return None;
            }
            let rewritten = self.rewritten.remove(&stream);
            let live = Live::open_locked(door, cfg, rewritten)?;
            self.ceilings += usize::from(live.has_ceiling());
            self.live.insert(stream, live);
        }
        self.touched.insert(stream);
        self.live.get_mut(&stream)
    }

    /// Keep the session-open params a hook rewrote (or a ticket locks) for the session unit
    /// `unit` opens, until its first piece.
    #[must_use]
    pub fn rewrite(&mut self, unit: u64, params: SessionConfig) -> bool {
        if self.rewritten.len() >= MAX_SESSIONS && !self.rewritten.contains_key(&unit) {
            return false;
        }
        self.rewritten.insert(unit, params);
        true
    }

    /// The session-open params stated for the session unit `unit` opens (a hook's rewrite, or a
    /// ticket's record), until its first piece opens it.
    #[must_use]
    pub fn rewritten(&self, unit: u64) -> Option<&SessionConfig> {
        self.rewritten.get(&unit)
    }

    /// Whether as many sessions are live as the door keeps ([`MAX_SESSIONS`]): a new one is
    /// refused.
    #[must_use]
    pub fn full(&self) -> bool {
        self.live.len() >= MAX_SESSIONS
    }

    /// Stream `stream`'s session, when one is open.
    pub fn get(&mut self, stream: u64) -> Option<&mut Live> {
        let live = self.live.get_mut(&stream)?;
        self.touched.insert(stream);
        Some(live)
    }

    /// A piece of stream `stream` crossed on `ticket`.
    pub fn crossed(&mut self, stream: u64, ticket: Ticket) {
        if ticket == Ticket::NONE {
            return;
        }
        let Some(live) = self.live.get_mut(&stream) else {
            return;
        };
        if self.tickets.insert(ticket, stream) != Some(stream) {
            live.tickets.push(ticket);
        }
    }

    /// Stream `stream`'s session is over: it and its tickets are forgotten.
    pub fn close(&mut self, stream: u64) {
        self.end(stream, None);
    }

    /// The reply completed on `door`; the far side may still report its transport terminal.
    pub fn complete(&mut self, stream: u64, door: Door) {
        self.end(stream, Some(door));
    }

    fn end(&mut self, stream: u64, completed: Option<Door>) {
        if let Some(live) = self.live.remove(&stream) {
            self.ceilings -= usize::from(live.has_ceiling());
            self.ready.remove(&stream);
            self.touched.remove(&stream);
            while self.ended.len() >= MAX_SESSIONS {
                if let Some(evicted) = self.ended.pop_front() {
                    self.ended_doors.remove(&evicted);
                }
            }
            self.ended.push_back(stream);
            self.ended_doors.insert(stream, completed);
            for ticket in &live.tickets {
                if self.tickets.get(ticket) == Some(&stream) {
                    self.tickets.remove(ticket);
                }
            }
            self.ended_calls.extend(live.placed);
        } else if completed.is_none() {
            // Cancellation/refusal ends even the completed reply's cleanup custody.
            if let Some(door) = self.ended_doors.get_mut(&stream) {
                *door = None;
            }
        }
        self.rewritten.remove(&stream);
    }

    /// Whether `stream`'s session already ended: a late piece of it opens nothing.
    #[must_use]
    pub fn ended(&self, stream: u64) -> bool {
        self.ended_doors.contains_key(&stream)
    }

    /// Whether this exact stream and door completed their reply. The existing bounded
    /// recently-ended table retains no live session, tickets or metering state.
    #[must_use]
    pub fn completed(&self, stream: u64, door: Door) -> bool {
        self.ended_doors.get(&stream) == Some(&Some(door))
    }

    /// Whether any live session keeps a wall-clock ceiling: the door's tick must keep running.
    #[must_use]
    pub fn any_ceiling(&self) -> bool {
        self.ceilings > 0
    }

    /// Whether the session on `ticket`, or stream `stream` (`0` = none named), had its far end
    /// answer.
    #[must_use]
    pub fn far_answered(&self, ticket: Ticket, stream: u64) -> bool {
        self.tickets
            .get(&ticket)
            .copied()
            .into_iter()
            .chain((stream != 0).then_some(stream))
            .any(|s| self.live.get(&s).is_some_and(|live| live.answered))
    }

    /// Busbar's calls placed by the sessions that ended since this was last asked.
    pub fn take_ended_calls(&mut self) -> Vec<String> {
        std::mem::take(&mut self.ended_calls)
    }

    /// The op on `ticket` is cancelled: the session it serves, if any, is over.
    pub fn cancel(&mut self, ticket: Ticket) -> bool {
        match self.tickets.get(&ticket).copied() {
            Some(stream) => {
                self.close(stream);
                true
            }
            None => false,
        }
    }

    /// The tick clock reads `now_ns`: every session's clock and ceiling.
    pub fn tick(&mut self, now_ns: u64) -> bool {
        let mut owed = false;
        for (stream, live) in &mut self.live {
            owed |= live.tick(now_ns);
            if live.ready() {
                self.ready.insert(*stream);
            } else {
                self.ready.remove(stream);
            }
        }
        owed
    }

    /// The streams whose sessions owe an answer of their own, in stream order: each session
    /// handed out for a piece since the last asking is judged again first.
    pub fn ready_streams(&mut self) -> impl Iterator<Item = u64> + '_ {
        while let Some(stream) = self.touched.pop_first() {
            match self.live.get(&stream) {
                Some(live) if live.ready() => self.ready.insert(stream),
                _ => self.ready.remove(&stream),
            };
        }
        self.ready.iter().copied()
    }

    /// The streams whose sessions owe an answer of their own, up to `cap`: the tests' reading.
    #[cfg(test)]
    #[must_use]
    pub fn ready(&self, cap: usize) -> Vec<u64> {
        self.live
            .iter()
            .filter(|(_, l)| l.ready())
            .map(|(s, _)| *s)
            .take(cap)
            .collect()
    }

    /// Whether `stream` is, or was until recently, a live session's: a refusal of it is told in
    /// the session's stream, never as the answer to an upgrade.
    #[must_use]
    pub fn served(&self, stream: u64) -> bool {
        self.live.contains_key(&stream) || self.ended(stream)
    }
}

#[cfg(test)]
#[path = "tests/session_door_tests.rs"]
mod tests;
