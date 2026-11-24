// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! Same-dialect reconstruction into the session's reusable output buffer.

use crate::ir::event::*;
use bytes::{BufMut, BytesMut};
use serde::Serialize;

struct Object<'a> {
    out: &'a mut BytesMut,
    first: bool,
}
impl Object<'_> {
    fn field(&mut self, key: &str, value: impl Serialize) -> Option<()> {
        self.key(key)?;
        self.serial(value)
    }
    fn serial(&mut self, value: impl Serialize) -> Option<()> {
        serde_json::to_writer((&mut *self.out).writer(), &value).ok()
    }
    fn verbatim(&mut self, value: RawJson<'_>) -> Option<()> {
        self.out.extend_from_slice(value.0);
        Some(())
    }
    fn setting<T>(
        &mut self,
        key: &str,
        field: Field<T>,
        emit: impl FnOnce(&mut Self, T) -> Option<()>,
    ) -> Option<()> {
        match field {
            Field::Absent => Some(()),
            Field::Null => self.field(key, ()),
            Field::Value(value) => {
                self.key(key)?;
                emit(self, value)
            }
        }
    }
    fn object(&mut self, fields: impl FnOnce(&mut Object<'_>) -> Option<()>) -> Option<()> {
        self.out.extend_from_slice(b"{");
        fields(&mut Object {
            out: self.out,
            first: true,
        })?;
        self.out.extend_from_slice(b"}");
        Some(())
    }
    fn key(&mut self, key: &str) -> Option<()> {
        if !self.first {
            self.out.extend_from_slice(b",");
        }
        self.first = false;
        serde_json::to_writer((&mut *self.out).writer(), key).ok()?;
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
    fn audio(&mut self, key: &str, chunk: &Chunk<'_>) -> Option<()> {
        audio_mime(chunk.format)?;
        let Payload::Base64(data) = chunk.payload else {
            return None;
        };
        self.field(key, data)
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

    fn extensions(&mut self, members: &[RawMember<'_>], path: &[PathPart<'_>]) -> Option<()> {
        self.extensions_checked(members, path, &[], None)
    }

    fn extensions_except(
        &mut self,
        members: &[RawMember<'_>],
        path: &[PathPart<'_>],
        skip: Option<&str>,
    ) -> Option<()> {
        self.extensions_checked(members, path, &[], skip)
    }

    /// Extensions at `path`, refusing any that collides with a `modeled` member just written.
    fn extensions_modeled(
        &mut self,
        members: &[RawMember<'_>],
        path: &[PathPart<'_>],
        modeled: &[&str],
    ) -> Option<()> {
        self.extensions_checked(members, path, modeled, None)
    }

    fn extensions_checked(
        &mut self,
        members: &[RawMember<'_>],
        path: &[PathPart<'_>],
        modeled: &[&str],
        skip: Option<&str>,
    ) -> Option<()> {
        for member in members
            .iter()
            .filter(|m| m.path == path && Some(m.name) != skip)
        {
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
            let mut by_part = foldhash::HashMap::<usize, Vec<RawMember<'_>>>::default();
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
                content.extensions_modeled(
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
        object.extensions_modeled(extensions, &[PathPart::Member("item")], modeled)?;
        object.out.extend_from_slice(b"}");
        Some(())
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

fn writable_path(nested: Option<&str>, path: &[PathPart<'_>]) -> bool {
    use PathPart::{Index, Member};
    match path {
        [] => true,
        [Member(name)] => Some(*name) == nested,
        [Member("item"), Member("content"), Index(_)] => nested == Some("item"),
        [Member("session"), Member("tools"), Index(_)] => nested == Some("session"),
        _ => {
            nested == Some("session")
                && [
                    super::AUDIO,
                    super::INPUT,
                    super::OUTPUT,
                    super::VOICE,
                    super::INPUT_FORMAT,
                    super::OUTPUT_FORMAT,
                ]
                .contains(&path)
        }
    }
}

/// Write a translated audio chunk after the session has accounted for the source envelope.
pub fn append_audio(chunk: &Chunk<'_>, out: &mut BytesMut) -> Option<()> {
    let start = out.len();
    out.extend_from_slice(br#"{"type":"input_audio_buffer.append""#);
    let mut object = Object { out, first: false };
    if object.audio("audio", chunk).is_none() {
        object.out.truncate(start);
        return None;
    }
    object.out.extend_from_slice(b"}");
    Some(())
}

/// Append a caller event, or refuse a variant this dialect cannot represent.
pub fn up(event: &Event<'_, Up<'_>>, out: &mut BytesMut) -> Option<()> {
    let nested = matches!(event.kind, Up::Configure(_)).then_some("session");
    let supports_path = |path: &[PathPart<'_>]| writable_path(nested, path);
    render(event, out, None, supports_path, |object| {
        match &event.kind {
            Up::Configure(patch) => session(object, patch, event.unmodeled)?,
            Up::Commit | Up::Clear => {}
            Up::Audio(chunk) => object.audio("audio", chunk)?,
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
    let supports_path = |path: &[PathPart<'_>]| match (&event.kind, path) {
        (Down::Ready(_), path) => writable_path(Some("session"), path),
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
            Down::Ready(patch) => session(object, patch, event.unmodeled)?,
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
                object.position(position)?;
                object.audio("delta", chunk)?;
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

fn audio_mime(format: AudioFormat<'_>) -> Option<&'static str> {
    if format == super::PCM {
        Some("audio/pcm")
    } else if format == super::PCMU {
        Some("audio/pcmu")
    } else if format == super::PCMA {
        Some("audio/pcma")
    } else {
        None
    }
}

fn had_member(patch: &SessionPatch<'_>, parent: &[PathPart<'_>], key: &str) -> bool {
    patch.wire_paths.iter().any(|path| {
        path.split_last()
            .is_some_and(|(part, rest)| rest == parent && *part == PathPart::Member(key))
    })
}

fn session(object: &mut Object<'_>, patch: &SessionPatch<'_>, raw: &[RawMember<'_>]) -> Option<()> {
    object.key("session")?;
    object.object(|s| {
        s.setting("model", patch.model, |o, v| o.serial(v))?;
        s.setting("instructions", patch.instructions, |o, v| o.serial(v))?;
        s.setting("output_modalities", patch.modalities, |o, v| o.serial(v))?;
        s.setting("tool_choice", patch.tool_choice, |o, v| o.verbatim(v))?;
        s.setting("max_output_tokens", patch.max_output_tokens, |o, v| {
            o.verbatim(v)
        })?;
        s.setting("tools", patch.tools, |o, declarations| {
            session_tools(o, declarations, patch, raw)
        })?;
        session_audio(s, patch, raw)?;
        s.extensions(raw, super::SESSION)
    })
}

fn session_tools(
    o: &mut Object<'_>,
    declarations: &[ToolDeclaration<'_>],
    patch: &SessionPatch<'_>,
    raw: &[RawMember<'_>],
) -> Option<()> {
    o.out.extend_from_slice(b"[");
    for (index, declaration) in declarations.iter().enumerate() {
        if index != 0 {
            o.out.extend_from_slice(b",");
        }
        match declaration {
            ToolDeclaration::Native(value) => o.verbatim(*value)?,
            ToolDeclaration::Function(tool) => o.object(|f| {
                if tool.source_path.is_empty() || had_member(patch, tool.source_path, "type") {
                    f.field("type", "function")?;
                }
                f.field("name", tool.name)?;
                if let Some(description) = tool.description {
                    f.field("description", description)?;
                }
                if let Some(parameters) = tool.parameters {
                    f.key("parameters")?;
                    f.verbatim(parameters)?;
                }
                if !tool.source_path.is_empty() {
                    f.extensions_except(
                        raw,
                        tool.source_path,
                        tool.description.map(|_| "description"),
                    )?;
                }
                Some(())
            })?,
        }
    }
    o.out.extend_from_slice(b"]");
    Some(())
}

fn session_audio(
    s: &mut Object<'_>,
    patch: &SessionPatch<'_>,
    raw: &[RawMember<'_>],
) -> Option<()> {
    let input = patch.wire_paths.contains(&super::INPUT)
        || patch.input_audio != Field::Absent
        || patch.turn_detection != Field::Absent;
    let output = patch.wire_paths.contains(&super::OUTPUT)
        || patch.output_audio != Field::Absent
        || patch.voice != Field::Absent;
    if input || output || patch.wire_paths.contains(&super::AUDIO) {
        s.key("audio")?;
        s.object(|audio| {
            if input {
                audio.key("input")?;
                audio.object(|i| {
                    i.setting("format", patch.input_audio, |o, fmt| {
                        session_format(o, fmt, patch, raw, super::INPUT_FORMAT)
                    })?;
                    i.setting("turn_detection", patch.turn_detection, |o, v| o.verbatim(v))?;
                    i.extensions(raw, super::INPUT)
                })?;
            }
            if output {
                audio.key("output")?;
                audio.object(|out| {
                    out.setting("format", patch.output_audio, |o, fmt| {
                        session_format(o, fmt, patch, raw, super::OUTPUT_FORMAT)
                    })?;
                    out.setting("voice", patch.voice, |o, voice| {
                        if patch.wire_paths.contains(&super::VOICE) {
                            o.object(|custom| {
                                custom.field("id", voice)?;
                                custom.extensions(raw, super::VOICE)
                            })
                        } else {
                            o.serial(voice)
                        }
                    })?;
                    out.extensions(raw, super::OUTPUT)
                })?;
            }
            audio.extensions(raw, super::AUDIO)
        })?;
    }
    Some(())
}

fn session_format(
    object: &mut Object<'_>,
    fmt: AudioFormat<'_>,
    patch: &SessionPatch<'_>,
    raw: &[RawMember<'_>],
    path: &[PathPart<'_>],
) -> Option<()> {
    let mime = audio_mime(fmt)?;
    object.object(|f| {
        f.field("type", mime)?;
        if fmt == super::PCM {
            if !patch.wire_paths.contains(&path) || had_member(patch, path, "rate") {
                f.field("rate", fmt.rate)?;
            }
            f.extensions_except(raw, path, Some("rate"))
        } else {
            f.extensions(raw, path)
        }
    })
}
