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

pub mod openai_realtime;
pub mod twilio_media_streams;

pub mod gemini_live;

use crate::ir::event::{AudioFormat, Chunk, Down, Event};
use bumpalo::Bump;
use bytes::BytesMut;

pub(crate) fn far_door(caller: Door, member: &str) -> Door {
    if caller == Door::Twilio && member == crate::provider::GEMINI_LIVE {
        Door::Gemini
    } else {
        caller
    }
}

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
                write: gemini_live::write::append_audio,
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

pub(crate) fn end_frame(
    door: Door,
    code: &str,
    seconds: u64,
    out: &mut BytesMut,
) -> Option<bytes::Bytes> {
    use crate::codec::ir::codec::{gemini::GeminiLiveCodec, OpenAiRealtimeCodec};
    use crate::splice::LockedKeys;
    match door {
        Door::Twilio | Door::Mint => None,
        Door::Gemini => GeminiLiveCodec.ceiling_frame_into(code, seconds, out),
        Door::Realtime | Door::Sideband | Door::Sdp => {
            OpenAiRealtimeCodec.ceiling_frame_into(code, seconds, out)
        }
    }
}
