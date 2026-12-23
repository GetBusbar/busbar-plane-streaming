// SPDX-License-Identifier: Apache-2.0
//! The core's single entry to dialect-specific translation policy.
use crate::codec::ir::config::{gemini_dropped_vad, SessionConfig};
use crate::door::Door;
use crate::ir::seam::{Direction, Drops, Seam};
use busbar_plugin_sdk::typed::plane::Sink;
use busbar_plugin_sdk::typed::Full;

pub(crate) fn note_locked(
    door: Door,
    egress: &'static str,
    configured: &SessionConfig,
    locked: &SessionConfig,
    drops: &mut Drops,
    out: &mut impl Sink,
) -> Result<(), Full> {
    let ingress = match door {
        Door::Gemini => crate::reply::GEMINI_EGRESS,
        Door::Twilio => "twilio_media_streams",
        _ => return Ok(()),
    };
    let mut scope = drops.scope(Seam {
        direction: Direction::Request,
        ingress,
        egress,
    });
    if egress == crate::provider::GEMINI_LIVE {
        for path in gemini_dropped_vad(locked) {
            if let Some(dropped) = scope.note(path) {
                dropped.audit(out)?;
            }
        }
    }
    if door == Door::Twilio {
        for (path, present) in [
            ("tools", !configured.tools.is_empty()),
            ("tool_choice", configured.tool_choice.is_some()),
        ] {
            if present {
                if let Some(dropped) = scope.note(path) {
                    dropped.audit(out)?;
                }
            }
        }
    }
    Ok(())
}

pub mod gemini_live;
#[path = "gemini_live/output.rs"]
mod live_output;
pub mod openai_realtime;
pub(crate) mod output;
#[path = "openai_realtime/output.rs"]
mod realtime_output;
pub mod twilio_media_streams;

use crate::ir::event::{AudioFormat, Chunk, Down, Event, Up};
use crate::ir::Lite;
use bumpalo::Bump;
use bytes::BytesMut;

/// One provider frame's facts, from the tree the meter already parsed where it parsed one.
type ReadDown = for<'f> fn(
    &'f [u8],
    Option<&'f Lite<'f>>,
    &'f Bump,
    AudioFormat<'f>,
) -> Option<Event<'f, Down<'f>>>;

/// The audio reader and writer selected for the provider at admission.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ModelAudio {
    pub dialect: &'static str,
    pub pcm: bool,
    pub read: ReadDown,
    pub write: fn(&Chunk<'_>, &mut BytesMut) -> Option<()>,
}

impl ModelAudio {
    pub(crate) fn for_dialect(dialect: &'static str) -> Self {
        if dialect == crate::provider::GEMINI_LIVE {
            Self {
                dialect,
                pcm: true,
                read: |frame, tree, arena, _| {
                    Some(gemini_live::read::down_facts(frame, tree, arena)?.event)
                },
                write: far::append_audio,
            }
        } else {
            Self {
                dialect,
                pcm: false,
                read: |frame, _, arena, format| member_reader(frame, arena, format),
                write: openai_realtime::write::append_audio,
            }
        }
    }
}

pub(crate) use crate::codec::topology::twilio::{CallerStep, TwilioBridge as CarrierBridge};

pub(crate) fn is_carrier(door: Door) -> bool {
    door == Door::Twilio
}

pub(crate) fn ending_frame(
    door: Door,
    code: &str,
    window: std::time::Duration,
    output: &mut BytesMut,
) -> Option<bytes::Bytes> {
    use crate::codec::ir::codec::{gemini::GeminiLiveCodec, OpenAiRealtimeCodec};
    use crate::splice::LockedKeys;
    match door {
        Door::Twilio | Door::Mint => None,
        Door::Gemini => GeminiLiveCodec.ceiling_frame_into(code, window, output),
        Door::Realtime | Door::Sideband | Door::Sdp => {
            OpenAiRealtimeCodec.ceiling_frame_into(code, window, output)
        }
    }
}

mod duplex;
mod negotiated;
mod wire;
pub(crate) use duplex::Duplex;
#[path = "openai_realtime/render.rs"]
mod caller;
#[path = "gemini_live/render.rs"]
mod far;
// The translated pairs' readers, chosen here (the one entry to dialect policy) so each duplex
// connects its caller and far ends only through the event IR.
use gemini_live::read::down_facts as far_reader;

/// A Realtime caller's event, never written back: only a session's unmodeled members are kept.
fn caller_reader<'f>(
    frame: &'f [u8],
    arena: &'f Bump,
    format: AudioFormat<'f>,
) -> Option<Event<'f, Up<'f>>> {
    let layout = false;
    let source = openai_realtime::read::Source {
        frame,
        arena,
        layout,
    };
    openai_realtime::read::caller(source, format)
}

/// A Realtime member's event, kept as [`caller_reader`] keeps its caller's.
fn member_reader<'f>(
    frame: &'f [u8],
    arena: &'f Bump,
    format: AudioFormat<'f>,
) -> Option<Event<'f, Down<'f>>> {
    let layout = false;
    let source = openai_realtime::read::Source {
        frame,
        arena,
        layout,
    };
    openai_realtime::read::server(source, format)
}
// A Live caller served by a Realtime member: its reader, the member's reader, and the two
// writers, the caller dialect's server messages and the member dialect's client events.
#[path = "openai_realtime/dial.rs"]
mod dial;
mod live_caller;
#[path = "gemini_live/serve.rs"]
mod serve;
use gemini_live::read::up_facts as live_reader;
pub(crate) use live_caller::LiveDuplex;

/// The session's bridge across the event IR, by the caller's dialect.
#[derive(Debug)]
pub(crate) enum Bridge {
    /// An OpenAI Realtime caller on a Gemini Live member.
    Realtime(Box<Duplex>),
    /// A Gemini Live caller on an OpenAI Realtime member.
    Live(Box<LiveDuplex>),
}

macro_rules! either {
    ($bridge:expr, |$b:ident| $body:expr) => {
        match $bridge {
            Bridge::Realtime($b) => $body,
            Bridge::Live($b) => $body,
        }
    };
}

impl Bridge {
    pub fn opened(&mut self, to: &mut dyn crate::session_unit::Carry) {
        either!(self, |b| b.opened(to))
    }
    pub fn lock_sent(&self) -> bool {
        either!(self, |b| b.lock_sent())
    }
    pub fn needs_configure(&self) -> bool {
        either!(self, |b| b.needs_configure())
    }
    pub fn configure(&mut self, to: &mut dyn crate::session_unit::Carry) {
        either!(self, |b| b.configure(to))
    }
    pub fn closed(&self) -> bool {
        either!(self, |b| b.closed())
    }
    pub fn units(&self) -> crate::session_unit::CumulativeUnits {
        either!(self, |b| b.units())
    }
    pub fn owes_session_fee(&self) -> bool {
        either!(self, |b| b.owes_session_fee())
    }
    pub fn owe_lock(&mut self) {
        either!(self, |b| b.owe_lock())
    }
    pub fn meter_output(&mut self, bytes: &[u8]) {
        either!(self, |b| b.meter_output(bytes))
    }
    pub fn deliver_output(&mut self, frame: &[u8], to: &mut dyn crate::session_unit::Carry) {
        either!(self, |b| b.deliver_output(frame, to))
    }
    pub fn output_mark(&mut self, to: &mut dyn crate::session_unit::Carry) {
        either!(self, |b| b.output_mark(to))
    }
    pub fn end_session(&mut self) {
        either!(self, |b| b.end_session())
    }
    pub(crate) fn take_carrier_notice(&mut self) -> Option<u64> {
        None
    }
    pub fn close_with_reason_into(
        &mut self,
        code: &str,
        seconds: u64,
        to: &mut dyn crate::session_unit::Carry,
    ) {
        either!(self, |b| b.close_with_reason_into(code, seconds, to))
    }
    pub fn close_at_ceiling_into(&mut self, seconds: u64, to: &mut dyn crate::session_unit::Carry) {
        either!(self, |b| b.close_at_ceiling_into(seconds, to))
    }
    pub fn far_closed(&mut self, to: &mut dyn crate::session_unit::Carry) {
        either!(self, |b| b.far_closed(to))
    }
    pub fn caller_piece_into(
        &mut self,
        bytes: &[u8],
        to: &mut dyn crate::session_unit::Carry,
    ) -> bool {
        either!(self, |b| b.caller_piece_into(bytes, to))
    }
    pub fn far_end_piece_into(&mut self, bytes: &[u8], to: &mut dyn crate::session_unit::Carry) {
        either!(self, |b| b.far_end_piece_into(bytes, to))
    }
}

/// Whether a session of `door` reaches a member speaking `dialect` through an event bridge (the
/// socket doors' cross pairs; the telephony carrier translates in its own unit).
pub(crate) fn translated(door: Door, dialect: &str) -> bool {
    matches!(
        (door, dialect),
        (Door::Realtime, crate::provider::GEMINI_LIVE)
            | (Door::Gemini, crate::provider::OPENAI_REALTIME)
    )
}

pub(crate) fn far_door(door: Door, dialect: &str) -> Door {
    match (door, dialect) {
        (Door::Realtime | Door::Twilio, crate::provider::GEMINI_LIVE) => Door::Gemini,
        (Door::Gemini, crate::provider::OPENAI_REALTIME) => Door::Realtime,
        _ => door,
    }
}

// Records caller and upstream dialect facts once per bridged session.
pub(crate) fn translation(door: Door, far: Door, out: &mut impl Sink) -> Result<(), Full> {
    if let (Some(from), Some(to)) = (door.provider(), far.provider()) {
        out.fact_text(0x20c, from)?;
        out.fact_text(0x20d, to)?;
    }
    Ok(())
}

/// The lock as the far end `far` takes it from a caller of `door`: a Live member refuses what Live
/// cannot carry, and on any bridged member detection the operator never wrote is left to the
/// caller. The telephony carrier's audio formats are the carrier's own (its bridge converts them
/// to and from the member's PCM), so a Live member never judges them; they stay on the lock, which
/// meters the carrier's source bytes.
pub(crate) fn project_lock(
    lock: &mut SessionConfig,
    door: Door,
    far: Door,
) -> Result<(), busbar_plugin_sdk::fail::Fail> {
    if far == Door::Gemini {
        let carrier = is_carrier(door).then(|| {
            (
                lock.input_audio_format.take(),
                lock.output_audio_format.take(),
            )
        });
        let checked = lock.validate_gemini();
        if let Some((input, output)) = carrier {
            lock.input_audio_format = input;
            lock.output_audio_format = output;
        }
        checked.map_err(|why| {
            busbar_plugin_sdk::fail::Fail::refused_because(
                busbar_plugin_sdk::fail::refused::R_CONFIG,
                why,
            )
        })?;
    }
    // A Live caller is admitted under the Live rules only: an OpenAI Realtime member still judges
    // the lock as its own door does, before any dial.
    if far == Door::Realtime {
        lock.validate_openai().map_err(|why| {
            busbar_plugin_sdk::fail::Fail::refused_because(
                busbar_plugin_sdk::fail::refused::R_CONFIG,
                why,
            )
        })?;
    }
    if !lock.written.contains(&"turn_detection") {
        lock.turn_detection = None
    }
    Ok(())
}

impl crate::plane::Unit {
    pub(crate) fn for_provider(
        door: Door,
        far: Door,
        locked: SessionConfig,
        limits: crate::ir::bridge::Limits,
    ) -> Self {
        use crate::codec::ir::codec::{gemini::GeminiLiveCodec, OpenAiRealtimeCodec};
        use crate::session_unit::SessionUnit;
        match far {
            Door::Gemini if door == Door::Realtime => Self::Translated(Box::new(Bridge::Realtime(
                Box::new(Duplex::new(locked, limits)),
            ))),
            Door::Realtime if door == Door::Gemini => Self::Translated(Box::new(Bridge::Live(
                Box::new(LiveDuplex::new(locked, limits)),
            ))),
            Door::Gemini => {
                let mut unit = SessionUnit::open_for(GeminiLiveCodec, locked, door);
                unit.set_carrier_limits(limits);
                Self::Gemini(unit)
            }
            _ => Self::Realtime(SessionUnit::open_for(OpenAiRealtimeCodec, locked, door)),
        }
    }

    /// Meter a gated far-end frame on arrival. A translated unit meters what it translates.
    /// `true` when metering ends the session.
    pub(crate) fn meter_output(&mut self, frame: &[u8]) -> bool {
        match self {
            Self::Translated(b) => {
                b.meter_output(frame);
                b.closed()
            }
            Self::Realtime(u) => u.meter_output(frame),
            Self::Gemini(u) => u.meter_output(frame),
        }
    }

    /// Deliver a screened far-end frame of a unit relaying its far end's own dialect. `true` when
    /// delivery ends the session.
    pub(crate) fn deliver_output(
        &mut self,
        frame: &[u8],
        to: &mut dyn crate::session_unit::Carry,
    ) -> bool {
        match self {
            Self::Translated(b) => {
                b.deliver_output(frame, to);
                b.closed()
            }
            Self::Realtime(u) => u.deliver_output(frame, to),
            Self::Gemini(u) => u.deliver_output(frame, to),
        }
    }

    /// Tell the unit of a far-end frame the output gate holds. `true` when that ends the session.
    /// A gated session is never bridged, so a translated unit has nothing to track.
    pub(crate) fn hold_output(&mut self, frame: &[u8]) -> bool {
        match self {
            Self::Translated(_) => false,
            Self::Realtime(u) => u.hold_output(frame),
            Self::Gemini(u) => u.hold_output(frame),
        }
    }

    /// A carrier's playback checkpoint for screened output with no caller frame of its own.
    pub(crate) fn output_mark(&mut self, to: &mut dyn crate::session_unit::Carry) {
        match self {
            Self::Translated(b) => b.output_mark(to),
            Self::Realtime(u) => u.output_mark(to),
            Self::Gemini(u) => u.output_mark(to),
        }
    }
}

/// Only the Live API accepts a model selector after the socket upgrade.
pub(crate) fn selects_in_setup(door: Door) -> bool {
    door == Door::Gemini
}

/// The caller's in-session selector must name the admitted stream model (`entry`, or its `wire`
/// name). A rejected setup is the session's REFUSED answer, so core ends the committed session
/// refused in its own words (transport-ws: close 1008 with the reason), never as a failure:
/// an unreadable or empty selector is `R_INVALID`, another stream model on this door the session
/// was not admitted to is `R_DENIED`, and a name no model on this door answers to is
/// `R_NOT_FOUND`.
pub(crate) fn check_selection(
    selection: &crate::selection::Selection,
    door: Door,
    bytes: &[u8],
    entry: &str,
    wire: &str,
) -> Result<(), busbar_plugin_sdk::fail::Fail> {
    use crate::codec::ir::codec::gemini::{check_setup_model, SetupRefusal};
    use busbar_plugin_sdk::fail::{refused, Fail};
    if !selects_in_setup(door) {
        return Ok(());
    }
    check_setup_model(bytes, entry, wire).map_err(|why| match why {
        SetupRefusal::Unreadable => {
            Fail::refused_because(refused::R_INVALID, "invalid Live setup or message")
        }
        SetupRefusal::Empty => Fail::refused_because(refused::R_INVALID, "setup.model is empty"),
        SetupRefusal::Other(name) => match selection.resolve(door, &name) {
            Some(_) => Fail::refused_because(
                refused::R_DENIED,
                "setup.model names a stream model this session was not admitted to",
            ),
            None => Fail::refused_because(
                refused::R_NOT_FOUND,
                "setup.model names no stream model on this door",
            ),
        },
    })
}

pub(crate) fn refusal(door: Option<Door>, status: u32, code: u32, text: &str) -> Vec<u8> {
    if door == Some(Door::Gemini) && matches!(status, 400 | 401 | 403 | 404 | 429) {
        use busbar_plugin_sdk::fail::refused;
        // A bad, missing or expired credential reads the same whatever core said, as on every door.
        let text = if matches!(
            code,
            refused::R_AUTH_REQUIRED | refused::R_BAD_CREDENTIAL | refused::R_EXPIRED
        ) {
            crate::reply::AUTH_FAILURE_MESSAGE
        } else {
            text
        };
        return crate::reply::status_error_render(status, text);
    }
    crate::reply::refusal_render(status, code, text)
}

pub(crate) fn speaks(door: Door, dialect: &str) -> bool {
    far_door(door, dialect).provider() == Some(dialect)
}
/// The lock rules of a Live member.
pub(crate) fn validate_live_lock(lock: &SessionConfig) -> Result<(), &'static str> {
    lock.validate_gemini()
}
/// The lock rules of a Realtime member.
pub(crate) fn validate_realtime_lock(lock: &SessionConfig) -> Result<(), &'static str> {
    lock.validate_openai()
}
/// The lock rules of a member speaking the door's own protocol.
pub(crate) fn validate_native_lock(door: Door, lock: &SessionConfig) -> Result<(), &'static str> {
    if door == Door::Gemini {
        validate_live_lock(lock)
    } else {
        validate_realtime_lock(lock)
    }
}
/// Whether a session of `door` is known at admission to reach a member speaking the door's own
/// protocol, `stated` the one its entry states. Any other member judges the lock by its own rules at
/// the attempt, where its protocol is known ([`project_lock`]).
pub(crate) fn admits_native(door: Door, stated: Option<&str>) -> bool {
    match stated {
        Some(protocol) => far_door(door, protocol) == door,
        None => !matches!(door, Door::Realtime | Door::Gemini | Door::Twilio),
    }
}
