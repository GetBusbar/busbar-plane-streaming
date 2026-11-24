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
    fn nested(
        &mut self,
        name: &str,
        members: &[RawMember<'_>],
        replaced: &[Option<&str>],
        fields: impl FnOnce(&mut Object<'_>) -> Option<()>,
    ) -> Option<()> {
        self.key(name)?;
        self.out.extend_from_slice(b"{");
        let mut object = Object {
            out: self.out,
            first: true,
        };
        fields(&mut object)?;
        for member in members {
            if member.path == [PathPart::Member(name)] && !replaced.contains(&Some(member.name)) {
                object.key(member.name)?;
                object.out.extend_from_slice(member.value.0);
            }
        }
        object.out.extend_from_slice(b"}");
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

    fn extensions(
        &mut self,
        members: &[RawMember<'_>],
        path: &[PathPart<'_>],
        modeled: &[&str],
    ) -> Option<()> {
        for member in members.iter().filter(|m| m.path == path) {
            if modeled.contains(&member.name) {
                return None;
            }
            self.key(member.name)?;
            self.out.extend_from_slice(member.value.0);
        }
        Some(())
    }

    fn item(&mut self, item: &Item<'_>, extensions: &[RawMember<'_>]) -> Option<()> {
        self.key("item")?;
        self.out.extend_from_slice(b"{");
        let mut object = Object {
            out: self.out,
            first: true,
        };
        if let Some(id) = item.id {
            object.field("id", id)?;
        }
        if let Some(role) = item.role {
            object.field("role", role)?;
        }
        let modeled: &[&str] = if let [Part::ToolCall(call)] = item.parts {
            object.field("type", "function_call")?;
            object.field("call_id", call.call_id?)?;
            object.field("name", call.name?)?;
            if let Some(arguments) = call.arguments {
                object.field("arguments", arguments)?;
            }
            &["type", "id", "role", "call_id", "name", "arguments"]
        } else {
            object.field("type", "message")?;
            object.key("content")?;
            object.out.extend_from_slice(b"[");
            // Callers may supply extensions in any order. Group each part's wire
            // members once and preserve the order supplied within that part.
            let mut by_part = std::collections::HashMap::<usize, Vec<RawMember<'_>>>::new();
            for member in extensions {
                if let [PathPart::Member("item"), PathPart::Member("content"), PathPart::Index(index)] =
                    member.path
                {
                    by_part.entry(*index).or_default().push(*member);
                }
            }
            for (index, part) in item.parts.iter().enumerate() {
                if index != 0 {
                    object.out.extend_from_slice(b",");
                }
                let Part::Text { text, kind } = part else {
                    return None;
                };
                object.out.extend_from_slice(b"{");
                let mut content = Object {
                    out: object.out,
                    first: true,
                };
                content.field("type", kind)?;
                let key = match *kind {
                    "text" | "output_text" => "text",
                    "audio" | "output_audio" => "transcript",
                    "refusal" => "refusal",
                    _ => return None,
                };
                content.field(key, text)?;
                content.extensions(
                    by_part.get(&index).map_or(&[], Vec::as_slice),
                    &[
                        PathPart::Member("item"),
                        PathPart::Member("content"),
                        PathPart::Index(index),
                    ],
                    &["type", key],
                )?;
                content.out.extend_from_slice(b"}");
            }
            object.out.extend_from_slice(b"]");
            &["type", "id", "role", "content"]
        };
        object.extensions(extensions, &[PathPart::Member("item")], modeled)?;
        object.out.extend_from_slice(b"}");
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
    replaced_root: Option<&str>,
    supports_path: impl Fn(&[PathPart<'_>]) -> bool,
    fields: impl FnOnce(&mut Object<'_>) -> Option<()>,
) -> Option<()> {
    if event.origin.dialect != Dialect("openai_realtime") {
        return None;
    }
    if !event.origin.bytes.is_empty() {
        out.extend_from_slice(event.origin.bytes);
        return Some(());
    }
    if event
        .unmodeled
        .iter()
        .any(|member| !member.path.is_empty() && !supports_path(member.path))
    {
        return None;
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
        for member in event
            .unmodeled
            .iter()
            .filter(|member| member.path.is_empty() && Some(member.name) != replaced_root)
        {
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
    render(
        event,
        out,
        None,
        |_| false,
        |object| {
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
        },
    )
}

/// Append a provider event, preserving unknown root members as borrowed spans.
pub fn down(event: &Event<'_, Down<'_>>, out: &mut BytesMut) -> Option<()> {
    let supports_path = |path: &[PathPart<'_>]| match (&event.kind, path) {
        (Down::Error { .. }, [PathPart::Member("error")])
        | (Down::RespStart { .. }, [PathPart::Member("response")])
        | (Down::ItemAdded(_) | Down::ItemDone(_), [PathPart::Member("item")]) => true,
        (
            Down::ItemAdded(item) | Down::ItemDone(item),
            [PathPart::Member("item"), PathPart::Member("content"), PathPart::Index(index)],
        ) => matches!(item.parts.get(*index), Some(Part::Text { .. })),
        _ => false,
    };
    // A null predecessor is kept raw until the typed field supplies a replacement.
    let replaced_root = match event.kind {
        Down::Committed {
            previous_id: Some(_),
            ..
        } => Some("previous_item_id"),
        _ => None,
    };
    render(event, out, replaced_root, supports_path, |object| {
        match &event.kind {
            Down::Error {
                class,
                code,
                message,
                client_event_id,
            } => {
                object.nested(
                    "error",
                    event.unmodeled,
                    &[
                        Some("type"),
                        Some("message"),
                        code.map(|_| "code"),
                        client_event_id.map(|_| "event_id"),
                    ],
                    |nested| {
                        if let Some(class) = class {
                            nested.field("type", class)?;
                        }
                        if let Some(code) = code {
                            nested.field("code", code)?;
                        }
                        nested.field("message", message)?;
                        if let Some(id) = client_event_id {
                            nested.field("event_id", id)?;
                        }
                        Some(())
                    },
                )?;
            }
            Down::RespStart { id } => {
                object.nested("response", event.unmodeled, &[id.map(|_| "id")], |nested| {
                    if let Some(id) = id {
                        nested.field("id", id)?;
                    }
                    Some(())
                })?;
            }
            Down::ItemAdded(item) | Down::ItemDone(item) => object.item(item, event.unmodeled)?,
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
