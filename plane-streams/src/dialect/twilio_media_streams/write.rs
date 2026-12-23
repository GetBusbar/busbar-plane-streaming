// SPDX-License-Identifier: Apache-2.0
//! Render the carrier's three outbound envelopes using the session's admitted stream id.

use super::FORMAT;
use crate::ir::base64_len;
use crate::ir::event::{Chunk, Payload};
use bytes::{BufMut, Bytes, BytesMut};
use std::fmt;

/// The carrier accepts only 8 kHz mono µ-law. A validated payload can be copied
/// between JSON strings without changing its base64 spelling.
pub(crate) fn audio(chunk: Chunk<'_>) -> Option<(&str, usize)> {
    let Payload::Base64(data) = chunk.payload else {
        return None;
    };
    if chunk.format != FORMAT || data.bytes().any(|b| b < 0x20) {
        return None;
    }
    Some((data, base64_len(data)?))
}

#[derive(Debug)]
pub(crate) struct Envelope {
    media_prefix: Bytes,
    mark_prefix: Bytes,
    pub clear: Bytes,
}

impl Envelope {
    pub(crate) fn new(stream_sid: &str, out: &mut BytesMut) -> Self {
        out.put_slice(br#"{"event":"media","streamSid":"#);
        let sid_at = out.len();
        serde_json::to_writer((&mut *out).writer(), stream_sid)
            .expect("a string serializes into memory");
        let sid_end = out.len();
        out.put_slice(br#","media":{"payload":""#);
        let media_prefix = out.split().freeze();
        let sid = &media_prefix[sid_at..sid_end];
        out.put_slice(br#"{"event":"clear","streamSid":"#);
        out.put_slice(sid);
        out.put_slice(b"}");
        let clear = out.split().freeze();
        out.put_slice(br#"{"event":"mark","streamSid":"#);
        out.put_slice(sid);
        out.put_slice(br#","mark":{"name":"#);
        Self {
            media_prefix,
            clear,
            mark_prefix: out.split().freeze(),
        }
    }

    pub(crate) fn media(&self, chunk: Chunk<'_>, out: &mut BytesMut) -> Option<usize> {
        let (data, len) = audio(chunk)?;
        out.reserve(self.media_prefix.len() + data.len() + 3);
        out.put_slice(&self.media_prefix);
        out.put_slice(data.as_bytes());
        out.put_slice(br#""}}"#);
        Some(len)
    }

    pub(crate) fn mark(&self, name: impl fmt::Display, out: &mut BytesMut) {
        out.put_slice(&self.mark_prefix);
        serde_json::to_writer((&mut *out).writer(), &format_args!("{name}"))
            .expect("a mark serializes into memory");
        out.put_slice(b"}}");
    }
}

/// Reconstruct a carrier-originated envelope from its typed facts and source
/// members. A failed conversion leaves the destination buffer untouched.
pub fn up(frame: &super::read::Frame<'_>, out: &mut BytesMut) -> Option<()> {
    use super::read::Field;
    use crate::ir::event::{Carrier, Up};
    // A frame read for its facts alone has no source to write back.
    if frame.fields.is_empty() {
        return None;
    }
    let start = out.len();
    for binding in frame.fields {
        out.put_slice(binding.before);
        let text = match (&frame.event.kind, binding.field) {
            (kind, Field::Kind) => match kind {
                Up::Carrier(Carrier::Connected) => "connected",
                Up::Carrier(Carrier::Start { .. }) => "start",
                Up::Carrier(Carrier::Stop) => "stop",
                Up::Carrier(Carrier::Mark(_)) => "mark",
                Up::Carrier(Carrier::Dtmf(_)) => "dtmf",
                Up::Audio(_) => "media",
                _ => {
                    out.truncate(start);
                    return None;
                }
            },
            (_, Field::Stream) => frame.stream_sid,
            (
                Up::Carrier(Carrier::Start {
                    call_id: Some(id), ..
                }),
                Field::Call,
            ) => id,
            (
                Up::Carrier(Carrier::Start { format, .. }),
                field @ (Field::Encoding | Field::Rate | Field::Channels),
            ) if format.encoding == FORMAT.encoding => match field {
                Field::Rate => {
                    serde_json::to_writer((&mut *out).writer(), &format.rate)
                        .expect("numeric rate");
                    continue;
                }
                Field::Channels => {
                    serde_json::to_writer((&mut *out).writer(), &format.channels)
                        .expect("numeric channel count");
                    continue;
                }
                _ => "audio/x-mulaw",
            },
            (Up::Audio(chunk), Field::Audio) => match audio(*chunk) {
                Some((data, _)) => data,
                None => {
                    out.truncate(start);
                    return None;
                }
            },
            (Up::Carrier(Carrier::Mark(name)), Field::Mark) => name,
            (Up::Carrier(Carrier::Dtmf(digit)), Field::Digit) => digit,
            _ => {
                out.truncate(start);
                return None;
            }
        };
        serde_json::to_writer((&mut *out).writer(), text).expect("a string serializes into memory");
    }
    out.put_slice(frame.tail);
    Some(())
}

/// The effect of rendering one provider event. The bridge owns playback, so it
/// commits the rendered media only after checking the item has not been cut.
pub(crate) enum Output<'f> {
    Media {
        item_id: Option<&'f str>,
        len: usize,
    },
    Clear,
    Omitted(&'static str),
    Nothing,
}

pub(crate) fn down<'f>(
    event: &crate::ir::event::Down<'f>,
    envelope: Option<&Envelope>,
    out: &mut BytesMut,
) -> Output<'f> {
    use crate::ir::event::{Down, Part};
    match event {
        Down::AudioDelta { position, chunk } => match envelope {
            Some(envelope) => match envelope.media(*chunk, out) {
                Some(len) => Output::Media {
                    item_id: position.item_id,
                    len,
                },
                None => Output::Omitted("delta"),
            },
            None => Output::Nothing,
        },
        Down::SpeechStarted { .. } | Down::Interrupted => Output::Clear,
        Down::ToolCall { .. } | Down::ToolOpens(_) => Output::Omitted("function_call"),
        Down::ItemAdded(item) | Down::ItemDone(item)
            if item
                .parts
                .iter()
                .any(|part| matches!(part, Part::ToolCall(_))) =>
        {
            Output::Omitted("function_call")
        }
        Down::TextDelta { .. } | Down::TranscriptDelta { text: Some(_), .. } => {
            Output::Omitted("delta")
        }
        Down::TextDone { .. } => Output::Omitted("text"),
        Down::TranscriptDone { .. } => Output::Omitted("transcript"),
        Down::Error { .. } => Output::Omitted("error"),
        _ => Output::Nothing,
    }
}
