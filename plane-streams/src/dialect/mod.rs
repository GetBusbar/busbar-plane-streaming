// SPDX-License-Identifier: Apache-2.0
//! The core's single entry to dialect-specific translation policy.
use crate::codec::ir::config::{gemini_dropped_vad, SessionConfig};
use crate::door::Door;
use crate::ir::seam::{Direction, Drops, Seam};
use busbar_plugin_abi::records::{Full, Writer};

pub(crate) fn note_locked(
    door: Door,
    configured: &SessionConfig,
    locked: &SessionConfig,
    drops: &mut Drops,
    out: &mut impl Writer,
) -> Result<(), Full> {
    let (ingress, egress) = match door {
        Door::Gemini => (crate::reply::GEMINI_EGRESS, crate::reply::GEMINI_EGRESS),
        Door::Twilio => ("twilio_media_streams", "openai_realtime"),
        _ => return Ok(()),
    };
    let mut scope = drops.scope(Seam {
        direction: Direction::Request,
        ingress,
        egress,
    });
    match door {
        Door::Gemini => {
            for path in gemini_dropped_vad(locked) {
                if let Some(dropped) = scope.note(path) {
                    dropped.audit(out)?;
                }
            }
        }
        Door::Twilio => {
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
        _ => unreachable!("only session dialects with lock losses open a seam"),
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

pub(crate) fn ending_frame(
    door: Door,
    code: &str,
    seconds: u64,
    output: &mut bytes::BytesMut,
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
    if translated(door, dialect) {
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
/// Only the Live API accepts a model selector after the socket upgrade.
pub(crate) fn selects_in_setup(door: Door) -> bool {
    door == Door::Gemini
}

pub(crate) fn check_selection(
    door: Door,
    bytes: &[u8],
    entry: &str,
    wire: &str,
) -> Result<(), &'static str> {
    if selects_in_setup(door) {
        crate::codec::ir::codec::gemini::check_setup_model(bytes, entry, wire)?;
    }
    Ok(())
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
    door.provider() == Some(dialect) || translated(door, dialect)
}
pub(crate) fn validate_lock(lock: &SessionConfig) -> Result<(), &'static str> {
    lock.validate_gemini()
}
