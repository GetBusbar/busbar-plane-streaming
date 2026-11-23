// SPDX-License-Identifier: Apache-2.0
//! The core's single entry to dialect-specific translation policy.
use crate::codec::ir::config::{gemini_dropped_vad, SessionConfig};
use crate::door::Door;
use crate::ir::seam::{Direction, Drops, Seam};
use busbar_plugin_abi::records::{Full, Writer};

pub(crate) fn note_locked(
    door: Door,
    egress: &'static str,
    configured: &SessionConfig,
    locked: &SessionConfig,
    drops: &mut Drops,
    out: &mut impl Writer,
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

use crate::ir::event::{AudioFormat, Chunk, Down, Event};
use bumpalo::Bump;
use bytes::BytesMut;

/// The audio reader and writer selected for the provider at admission.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ModelAudio {
    pub dialect: &'static str,
    pub pcm: bool,
    pub read: for<'f> fn(&'f [u8], &'f Bump, AudioFormat<'f>) -> Option<Event<'f, Down<'f>>>,
    pub write: fn(&Chunk<'_>, &mut BytesMut) -> Option<()>,
}

impl ModelAudio {
    pub(crate) fn for_dialect(dialect: &'static str) -> Self {
        if dialect == crate::provider::GEMINI_LIVE {
            Self {
                dialect,
                pcm: true,
                read: |frame, arena, _| Some(gemini_live::read::down(frame, arena)?.event),
                write: far::append_audio,
            }
        } else {
            Self {
                dialect,
                pcm: false,
                read: openai_realtime::read::down,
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
    seconds: u64,
    output: &mut BytesMut,
) -> Option<bytes::Bytes> {
    use crate::codec::ir::codec::{gemini::GeminiLiveCodec, OpenAiRealtimeCodec};
    use crate::splice::LockedKeys;
    match door {
        Door::Twilio | Door::Mint => None,
        Door::Gemini => GeminiLiveCodec.ceiling_frame_into(code, seconds, output),
        Door::Realtime | Door::Sideband | Door::Sdp => {
            OpenAiRealtimeCodec.ceiling_frame_into(code, seconds, output)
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
// The translated pair's two readers, chosen here (the one entry to dialect policy) so the duplex
// connects its caller and far ends only through the event IR.
use gemini_live::read::down as far_reader;
use openai_realtime::read::up as caller_reader;

pub(crate) fn translated(door: Door, dialect: &str) -> bool {
    door == Door::Realtime && dialect == crate::provider::GEMINI_LIVE
}

pub(crate) fn far_door(door: Door, dialect: &str) -> Door {
    if matches!(door, Door::Realtime | Door::Twilio) && dialect == crate::provider::GEMINI_LIVE {
        Door::Gemini
    } else {
        door
    }
}

/// Additive engine facts assigned in STREAMS-P3-ENGINE-PROBE-S1, plane ABI.
pub(crate) fn translation(out: &mut impl Writer) -> Result<(), Full> {
    out.put_fact_text(0x20c, crate::provider::OPENAI_REALTIME)?;
    out.put_fact_text(0x20d, crate::provider::GEMINI_LIVE)
}

pub(crate) fn project_lock(lock: &mut SessionConfig) -> Result<(), busbar_plugin_abi::fail::Fail> {
    lock.validate_gemini().map_err(|why| {
        busbar_plugin_abi::fail::Fail::refused_because(
            busbar_plugin_abi::fail::refused::R_CONFIG,
            why,
        )
    })?;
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
            Door::Gemini if door == Door::Realtime => {
                Self::Translated(Box::new(Duplex::new(locked, limits)))
            }
            Door::Gemini => {
                let mut unit = SessionUnit::open_for(GeminiLiveCodec, locked, door);
                unit.set_carrier_limits(limits);
                Self::Gemini(unit)
            }
            _ => Self::Realtime(SessionUnit::open_for(OpenAiRealtimeCodec, locked, door)),
        }
    }

    /// Meter a gated far-end frame on arrival. A translated unit meters what it translates.
    pub(crate) fn meter_output(&mut self, frame: &[u8]) {
        match self {
            Self::Translated(_) => {}
            Self::Realtime(u) => u.meter_output(frame),
            Self::Gemini(u) => u.meter_output(frame),
        }
    }

    /// Deliver a screened far-end frame of a unit relaying its far end's own dialect.
    pub(crate) fn deliver_output(&mut self, frame: &[u8], to: &mut dyn crate::session_unit::Carry) {
        match self {
            Self::Translated(_) => {}
            Self::Realtime(u) => u.deliver_output(frame, to),
            Self::Gemini(u) => u.deliver_output(frame, to),
        }
    }

    /// A carrier's playback checkpoint for screened output with no caller frame of its own.
    pub(crate) fn output_mark(&mut self, to: &mut dyn crate::session_unit::Carry) {
        match self {
            Self::Translated(_) => {}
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
) -> Result<(), busbar_plugin_abi::fail::Fail> {
    use crate::codec::ir::codec::gemini::{check_setup_model, SetupRefusal};
    use busbar_plugin_abi::fail::{refused, Fail};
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
    if door == Some(Door::Gemini) && matches!(status, 400 | 403) {
        let reason = if status == 400 {
            "INVALID_ARGUMENT"
        } else {
            "PERMISSION_DENIED"
        };
        return crate::cold::json(
            &serde_json::json!({"error":{"code":status,"message":text,"status":reason}}),
        )
        .unwrap_or_default();
    }
    crate::reply::refusal_render(status, code, text)
}

pub(crate) fn speaks(door: Door, dialect: &str) -> bool {
    far_door(door, dialect).provider() == Some(dialect)
}
pub(crate) fn validate_lock(lock: &SessionConfig) -> Result<(), &'static str> {
    lock.validate_gemini()
}
