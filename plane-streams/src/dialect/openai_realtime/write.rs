// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! Same-dialect reconstruction into the session's reusable output buffer.

use crate::ir::event::*;
use bytes::BytesMut;
use serde::Serialize;

struct Object<'a> {
    out: &'a mut BytesMut,
    first: bool,
}
impl Object<'_> {
    fn field(&mut self, key: &str, value: impl Serialize) -> Option<()> {
        self.key(key)?;
        let mut writer = Buffer(self.out);
        serde_json::to_writer(&mut writer, &value).ok()
    }
    fn key(&mut self, key: &str) -> Option<()> {
        if !self.first {
            self.out.extend_from_slice(b",");
        }
        self.first = false;
        serde_json::to_writer(Buffer(self.out), key).ok()?;
        self.out.extend_from_slice(b":");
        Some(())
    }
    fn raw(&mut self, member: &RawMember<'_>) -> Option<()> {
        if !member.path.is_empty() {
            return None;
        }
        self.key(member.name)?;
        self.out.extend_from_slice(member.value.0);
        Some(())
    }
    fn position(&mut self, p: &Position<'_>) -> Option<()> {
        if let Some(id) = p.response_id {
            self.field("response_id", id)?;
        }
        if let Some(id) = p.item_id {
            self.field("item_id", id)?;
        }
        if let Some(index) = p.output_index {
            self.field("output_index", index)?;
        }
        if let Some(index) = p.content_index {
            self.field("content_index", index)?;
        }
        Some(())
    }
}
struct Buffer<'a>(&'a mut BytesMut);
impl std::io::Write for Buffer<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn render<T>(
    event: &Event<'_, T>,
    out: &mut BytesMut,
    fields: impl FnOnce(&mut Object<'_>) -> Option<()>,
) -> Option<()> {
    if event.origin.dialect != Dialect("openai_realtime") {
        return None;
    }
    if !event.origin.bytes.is_empty() {
        out.extend_from_slice(event.origin.bytes);
        return Some(());
    }
    let start = out.len();
    out.extend_from_slice(b"{");
    let mut object = Object { out, first: true };
    let result = (|| {
        object.field("type", event.wire_kind)?;
        if let Some(id) = event.event_id {
            object.field("event_id", id)?;
        }
        fields(&mut object)?;
        for member in event.unmodeled {
            object.raw(member)?;
        }
        Some(())
    })();
    if result.is_some() {
        object.out.extend_from_slice(b"}");
    } else {
        object.out.truncate(start);
    }
    result
}

/// Append a caller event, or refuse a variant this dialect cannot represent.
pub fn up(event: &Event<'_, Up<'_>>, out: &mut BytesMut) -> Option<()> {
    render(event, out, |object| {
        match &event.kind {
            Up::Commit | Up::Clear => {}
            Up::Audio(chunk) => {
                if !audio_format(chunk.format) {
                    return None;
                }
                let Payload::Base64(data) = chunk.payload else {
                    return None;
                };
                object.field("audio", data)?;
            }
            Up::Retrieve(id) | Up::Delete(id) => object.field("item_id", id)?,
            Up::Truncate {
                item_id,
                content_index,
                end_ms,
            } => {
                object.field("item_id", item_id)?;
                object.field("content_index", content_index)?;
                object.field("audio_end_ms", end_ms)?;
            }
            Up::Cancel(id) => {
                if let Some(id) = id {
                    object.field("response_id", id)?;
                }
            }
            _ => return None,
        }
        Some(())
    })
}

/// Append a provider event, preserving unknown root members as borrowed spans.
pub fn down(event: &Event<'_, Down<'_>>, out: &mut BytesMut) -> Option<()> {
    render(event, out, |object| {
        match &event.kind {
            Down::TextDelta { position, text } => {
                object.position(position)?;
                object.field("delta", text)?;
            }
            Down::TranscriptDelta { position, text, .. } => {
                object.position(position)?;
                if let Some(text) = text {
                    object.field("delta", text)?;
                }
            }
            Down::TextDone { position, text } => {
                object.position(position)?;
                object.field("text", text)?;
            }
            Down::TranscriptDone { position, text, .. } => {
                object.position(position)?;
                object.field("transcript", text)?;
            }
            Down::AudioDelta { position, chunk } => {
                if !audio_format(chunk.format) {
                    return None;
                }
                let Payload::Base64(data) = chunk.payload else {
                    return None;
                };
                object.position(position)?;
                object.field("delta", data)?;
            }
            Down::AudioDone(position) => object.position(position)?,
            Down::SpeechStarted { ms } => {
                if let Some(ms) = ms {
                    object.field("audio_start_ms", ms)?;
                }
            }
            Down::SpeechStopped { ms } => {
                if let Some(ms) = ms {
                    object.field("audio_end_ms", ms)?;
                }
            }
            Down::Committed {
                item_id,
                previous_id,
            } => {
                if let Some(id) = item_id {
                    object.field("item_id", id)?;
                }
                if let Some(id) = previous_id {
                    object.field("previous_item_id", id)?;
                }
            }
            Down::ToolCall { position, call } => {
                object.position(position)?;
                if let Some(id) = call.call_id {
                    object.field("call_id", id)?;
                }
                if let Some(name) = call.name {
                    object.field("name", name)?;
                }
                if let Some(args) = call.arguments {
                    object.field(if call.done { "arguments" } else { "delta" }, args)?;
                }
            }
            _ => return None,
        }
        Some(())
    })
}

fn audio_format(format: AudioFormat<'_>) -> bool {
    matches!(
        (format.encoding, format.rate, format.channels),
        ("pcm_s16le", 24_000, 1) | ("g711_ulaw" | "g711_alaw", 8_000, 1)
    )
}
