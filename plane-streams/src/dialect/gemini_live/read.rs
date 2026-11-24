// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! Read once into Lite; all payloads and unknown spans borrow the frame/arena.

use super::{Fact, Frame, Piece, SourceMime, UsageCount, UsageShape};
use crate::codec::ir::codec::peek::Lite;
use crate::codec::ir::usage::{read_gemini_count, IrDuplexUsage};
use crate::ir::event::*;
use bumpalo::{collections::Vec as ArenaVec, Bump};

#[derive(Clone, Copy)]
struct Node<'f> {
    value: &'f Lite<'f>,
    raw: &'f [u8],
    offset: usize,
    members: &'f [(&'f str, Node<'f>)],
}

// The JSON has already been validated by Lite. This walker only locates spans;
// it never decodes or allocates a second representation of a value.
fn end(bytes: &[u8], mut at: usize) -> usize {
    match bytes[at] {
        b'"' => {
            at += 1;
            while at < bytes.len() {
                match bytes[at] {
                    b'\\' => at += 2,
                    b'"' => return at + 1,
                    _ => at += 1,
                }
            }
            at
        }
        b'{' | b'[' => {
            let close = if bytes[at] == b'{' { b'}' } else { b']' };
            at += 1;
            while bytes[at] != close {
                if bytes[at].is_ascii_whitespace() || matches!(bytes[at], b',' | b':') {
                    at += 1;
                } else {
                    at = end(bytes, at);
                }
            }
            at + 1
        }
        _ => {
            while at < bytes.len()
                && !bytes[at].is_ascii_whitespace()
                && !matches!(bytes[at], b',' | b'}' | b']')
            {
                at += 1;
            }
            at
        }
    }
}

impl<'f> Node<'f> {
    fn string(self) -> Option<&'f str> {
        match self.value {
            Lite::Str(s) => Some(s.as_ref()),
            _ => None,
        }
    }
    fn index(mut self, arena: &'f Bump) -> Self {
        let mut out = ArenaVec::new_in(arena);
        let mut at = 1;
        match self.value {
            Lite::Obj(values) if self.value.as_number().is_none() => {
                for (key, value) in *values {
                    while self.raw[at].is_ascii_whitespace() || self.raw[at] == b',' {
                        at += 1;
                    }
                    at = end(self.raw, at);
                    while self.raw[at].is_ascii_whitespace() || self.raw[at] == b':' {
                        at += 1;
                    }
                    let stop = end(self.raw, at);
                    out.push((
                        key.as_ref(),
                        Self {
                            value,
                            raw: &self.raw[at..stop],
                            offset: self.offset + at,
                            members: &[],
                        }
                        .index(arena),
                    ));
                    at = stop;
                }
            }
            Lite::Arr(values) => {
                for value in *values {
                    while self.raw[at].is_ascii_whitespace() || self.raw[at] == b',' {
                        at += 1;
                    }
                    let stop = end(self.raw, at);
                    out.push((
                        "",
                        Self {
                            value,
                            raw: &self.raw[at..stop],
                            offset: self.offset + at,
                            members: &[],
                        }
                        .index(arena),
                    ));
                    at = stop;
                }
            }
            _ => {}
        }
        self.members = out.into_bump_slice();
        self
    }
    fn children(self) -> &'f [(&'f str, Self)] {
        self.members
    }
    fn get(self, name: &str) -> Option<Self> {
        self.children()
            .iter()
            .rfind(|(key, _)| field_matches(key, name))
            .map(|(_, node)| *node)
    }
    // Blob fields follow the native ProtoJSON string rule: any non-string value
    // other than a single null invalidates the field, even before a later alias.
    fn blob_string(self, name: &str) -> Option<Option<Self>> {
        let mut last: Option<Self> = None;
        for (_, node) in self
            .children()
            .iter()
            .filter(|(key, _)| field_matches(key, name))
        {
            let null = matches!(node.value, Lite::Null);
            if !(null || matches!(node.value, Lite::Str(_)))
                || last.is_some_and(|previous| null || matches!(previous.value, Lite::Null))
            {
                return None;
            }
            last = Some(*node);
        }
        Some(last.filter(|node| !matches!(node.value, Lite::Null)))
    }
    // Dispatch the last spelling of each schema field in source order. Distinct fields
    // may coexist. A null and a second occurrence are ambiguous to the native decoder.
    fn fields<const N: usize>(
        self,
        names: [&'static str; N],
    ) -> Option<impl Iterator<Item = (&'static str, Self)>> {
        let mut selected = [None::<(&'static str, Self)>; N];
        for (key, node) in self.children() {
            if let Some(i) = names.iter().position(|name| field_matches(key, name)) {
                if selected[i].is_some_and(|(_, old)| {
                    matches!(old.value, Lite::Null) || matches!(node.value, Lite::Null)
                }) {
                    return None;
                }
                selected[i] = Some((names[i], *node));
            }
        }
        selected.sort_unstable_by_key(|entry| entry.map(|(_, node)| node.offset));
        Some(
            selected
                .into_iter()
                .flatten()
                .filter(|(_, node)| !matches!(node.value, Lite::Null)),
        )
    }
}

// Compare a known lowerCamelCase schema field to either ProtoJSON spelling.
// Unknown names and arbitrary JSON values never pass through a case conversion.
fn field_matches(wire: &str, name: &str) -> bool {
    if wire == name {
        return true;
    }
    if !wire.as_bytes().contains(&b'_') {
        return false;
    }
    let mut bytes = wire.bytes();
    name.bytes().all(|letter| {
        (!letter.is_ascii_uppercase() || bytes.next() == Some(b'_'))
            && bytes.next() == Some(letter.to_ascii_lowercase())
    }) && bytes.next().is_none()
}

struct Bound<'f> {
    start: usize,
    end: usize,
    event: usize,
    field: Fact<'f>,
}
struct Reader<'f> {
    arena: &'f Bump,
    bound: ArenaVec<'f, Bound<'f>>,
    unknown: ArenaVec<'f, RawMember<'f>>,
}
impl<'f> Reader<'f> {
    fn bind(&mut self, node: Node<'f>, event: usize, field: Fact<'f>) {
        self.bound.push(Bound {
            start: node.offset,
            end: node.offset + node.raw.len(),
            event,
            field,
        });
    }
    fn bind_open(&mut self, node: Node<'f>, event: usize, field: Fact<'f>) {
        self.bound.push(Bound {
            start: node.offset,
            end: node.offset + 1,
            event,
            field,
        });
    }
    fn text(&mut self, node: Node<'f>, event: usize, field: Fact<'f>) -> Option<&'f str> {
        let text = node.string()?;
        self.bind(node, event, field);
        Some(text)
    }
    fn chunk(&mut self, node: Node<'f>, event: usize, field: Fact<'f>) -> Option<Chunk<'f>> {
        let mime = node.blob_string("mimeType")??;
        let text = mime.string()?;
        let rate = crate::codec::ir::media::pcm_rate_parameter(text)?
            .parse::<u32>()
            .ok()
            .filter(|rate| *rate != 0)?;
        let (payload, has_data) = match node.blob_string("data")? {
            None => ("", false),
            Some(data) => (self.text(data, event, field)?, true),
        };
        let source = SourceMime {
            text,
            rate,
            has_data,
        };
        let mime_field = match field {
            Fact::Audio => Fact::AudioMime(source),
            Fact::PartAudio(i) => Fact::PartAudioMime(i, source),
            _ => return None,
        };
        self.bind(mime, event, mime_field);
        Some(Chunk {
            format: AudioFormat {
                encoding: "pcm_s16le",
                rate,
                channels: 1,
            },
            payload: Payload::Base64(payload),
        })
    }
    fn media(&mut self, node: Node<'f>, event: usize, part: Option<usize>) -> Option<Blob<'f>> {
        let mime = node.blob_string("mimeType")??;
        let mime_type = mime.string()?;
        if super::is_audio(mime_type) {
            return None;
        }
        let payload = match node.blob_string("data")? {
            None => None,
            Some(data) => Some(Payload::Base64(self.text(
                data,
                event,
                part.map_or(Fact::Video, Fact::PartMedia),
            )?)),
        };
        let has_data = payload.is_some();
        self.bind(
            mime,
            event,
            match part {
                Some(i) => Fact::PartMediaMime(i, has_data),
                None => Fact::VideoMime { has_data },
            },
        );
        Some(Blob {
            mime_type,
            payload,
            uri: None,
        })
    }
    fn call(&mut self, node: Node<'f>, index: usize, part: Option<usize>) -> Option<ToolCall<'f>> {
        let name_field = part.map_or(Fact::CallName, Fact::PartName);
        let args_field = part.map_or(Fact::CallArgs, Fact::PartArgs);
        let call_id = node
            .get("id")
            .and_then(|n| self.text(n, index, part.map_or(Fact::CallId, Fact::PartId)));
        let name = node
            .get("name")
            .and_then(|n| self.text(n, index, name_field));
        let structured_arguments = node.get("args").map(|n| {
            self.bind(n, index, args_field);
            RawJson(n.raw)
        });
        Some(ToolCall {
            call_id,
            name,
            arguments: None,
            structured_arguments,
            done: true,
        })
    }
    fn result(
        &mut self,
        node: Node<'f>,
        index: usize,
        part: Option<usize>,
    ) -> Option<ToolResult<'f>> {
        let id = node.get("id")?;
        let call_id = self.text(id, index, part.map_or(Fact::ResultId, Fact::PartResultId))?;
        let name = node.get("name").and_then(|n| {
            self.text(
                n,
                index,
                part.map_or(Fact::ResultName, Fact::PartResultName),
            )
        });
        let structured_output = node.get("response").map(|n| {
            self.bind(
                n,
                index,
                part.map_or(Fact::ResultOutput, Fact::PartResultOutput),
            );
            RawJson(n.raw)
        });
        Some(ToolResult {
            call_id,
            name,
            output: None,
            structured_output,
        })
    }
    fn item(&mut self, node: Node<'f>, index: usize) -> Option<Item<'f>> {
        let mut parts = ArenaVec::new_in(self.arena);
        if let Some(array) = node.get("parts") {
            for (_, part) in array.children() {
                for (key, value) in part.children() {
                    let canonical = ["text", "inlineData", "functionCall", "functionResponse"]
                        .into_iter()
                        .find(|name| field_matches(key, name));
                    if canonical.is_some_and(|name| {
                        part.get(name).is_some_and(|n| n.offset != value.offset)
                    }) {
                        continue;
                    }
                    let at = parts.len();
                    let fact = match canonical.unwrap_or(key) {
                        "text" => Part::Text {
                            text: self.text(*value, index, Fact::PartText(at))?,
                            kind: "text",
                        },
                        "inlineData" => match self.chunk(*value, index, Fact::PartAudio(at)) {
                            Some(chunk) => Part::Audio {
                                chunk,
                                transcript: None,
                            },
                            None => Part::Media(self.media(*value, index, Some(at))?),
                        },
                        "functionCall" => Part::ToolCall(self.call(*value, index, Some(at))?),
                        "functionResponse" => {
                            Part::ToolResult(self.result(*value, index, Some(at))?)
                        }
                        _ => Part::Native {
                            kind: key,
                            value: RawJson(value.raw),
                        },
                    };
                    parts.push(fact);
                }
            }
        }
        Some(Item {
            id: None,
            role: node
                .get("role")
                .and_then(|n| self.text(n, index, Fact::Role)),
            parts: parts.into_bump_slice(),
            previous_id: Field::Absent,
        })
    }
    fn instructions(&mut self, setup: Node<'f>, event: usize) -> Field<&'f str> {
        let mut paragraphs = ArenaVec::new_in(self.arena);
        if let Some(parts) = setup.get("systemInstruction").and_then(|n| n.get("parts")) {
            for (_, part) in parts.children() {
                if let Some((node, text)) = part.get("text").and_then(|n| Some((n, n.string()?))) {
                    paragraphs.push((node, text));
                }
            }
        }
        let joined = match paragraphs.as_slice() {
            [] => {
                if setup.raw.first() == Some(&b'{') {
                    self.bind_open(setup, event, Fact::AbsentInstructions);
                }
                return Field::Absent;
            }
            [(_, text)] => *text,
            _ => {
                let mut joined = bumpalo::collections::String::new_in(self.arena);
                for (i, (_, text)) in paragraphs.iter().enumerate() {
                    if i > 0 {
                        joined.push_str("\n\n");
                    }
                    joined.push_str(text);
                }
                joined.into_bump_str()
            }
        };
        let len = paragraphs.len();
        for (i, (node, _)) in paragraphs.into_iter().enumerate() {
            self.bind(
                node,
                event,
                Fact::Instructions {
                    joined,
                    raw: node.raw,
                    first: i == 0,
                    last: i + 1 == len,
                },
            );
        }
        Field::Value(joined)
    }
    fn patch(&mut self, node: Node<'f>, index: usize) -> SessionPatch<'f> {
        let model = node.get("model").map_or(Field::Absent, |n| {
            if matches!(n.value, Lite::Null) {
                Field::Null
            } else {
                self.text(n, index, Fact::Model)
                    .map_or(Field::Absent, Field::Value)
            }
        });
        let generation = node.get("generationConfig");
        let mut modalities = Field::Absent;
        let mut voice = Field::Absent;
        let mut max_output_tokens = Field::Absent;
        if let Some(generation) = generation {
            if let Some(array) = generation.get("responseModalities") {
                let mut names = ArenaVec::new_in(self.arena);
                for (_, name) in array.children() {
                    if let Some(name) = self.text(*name, index, Fact::Modality(names.len())) {
                        names.push(name);
                    }
                }
                modalities = Field::Value(&*names.into_bump_slice());
            }
            if let Some(n) = generation
                .get("speechConfig")
                .and_then(|n| n.get("voiceConfig"))
                .and_then(|n| n.get("prebuiltVoiceConfig"))
                .and_then(|n| n.get("voiceName"))
            {
                voice = self
                    .text(n, index, Fact::Voice)
                    .map_or(Field::Absent, Field::Value);
            }
            if let Some(n) = generation.get("maxOutputTokens") {
                self.bind(n, index, Fact::MaxTokens);
                max_output_tokens = Field::Value(RawJson(n.raw));
            }
        }
        let instructions = self.instructions(node, index);
        let turn_detection = node.get("realtimeInputConfig").map_or(Field::Absent, |n| {
            self.bind(n, index, Fact::TurnDetection);
            Field::Value(RawJson(n.raw))
        });
        let mut tools = Field::Absent;
        if let Some(array) = node.get("tools") {
            let mut functions = ArenaVec::new_in(self.arena);
            for (_, tool) in array.children() {
                if let Some(declarations) = tool.get("functionDeclarations") {
                    for (_, declaration) in declarations.children() {
                        let at = functions.len();
                        if let Some(name) = declaration
                            .get("name")
                            .and_then(|n| self.text(n, index, Fact::ToolName(at)))
                        {
                            let description = declaration
                                .get("description")
                                .and_then(|n| self.text(n, index, Fact::ToolDescription(at)));
                            let parameters = declaration
                                .get("parameters")
                                .or_else(|| declaration.get("parametersJsonSchema"))
                                .map(|n| {
                                    self.bind(n, index, Fact::ToolSchema(at));
                                    RawJson(n.raw)
                                });
                            functions.push(Tool {
                                name,
                                description,
                                parameters,
                            });
                        }
                    }
                }
            }
            tools = Field::Value(&*functions.into_bump_slice());
        }
        SessionPatch {
            model,
            instructions,
            modalities,
            voice,
            input_audio: Field::Absent,
            output_audio: Field::Absent,
            turn_detection,
            tools,
            tool_choice: Field::Absent,
            max_output_tokens,
        }
    }
    fn collect_unknown(&mut self, node: Node<'f>, path: &mut ArenaVec<'f, PathPart<'f>>) {
        let array = matches!(node.value, Lite::Arr(_));
        for (index, (key, child)) in node.children().iter().enumerate() {
            let stop = child.offset + child.raw.len();
            if self
                .bound
                .iter()
                .any(|bound| bound.start <= child.offset && bound.end >= stop)
            {
                continue;
            }
            if self
                .bound
                .iter()
                .any(|bound| bound.start < stop && bound.end > child.offset)
            {
                path.push(if array {
                    PathPart::Index(index)
                } else {
                    PathPart::Member(key)
                });
                self.collect_unknown(*child, path);
                path.pop();
            } else {
                if array {
                    path.push(PathPart::Index(index));
                }
                self.unknown.push(RawMember {
                    path: self.arena.alloc_slice_copy(path),
                    name: key,
                    value: RawJson(child.raw),
                });
                if array {
                    path.pop();
                }
            }
        }
    }
    fn finish<T>(
        mut self,
        bytes: &'f [u8],
        root: Node<'f>,
        original_events: &'f [T],
        batch: impl FnOnce(&'f [T]) -> T,
    ) -> Option<Frame<'f, T>> {
        self.bound.sort_by_key(|bound| bound.start);
        self.unknown.clear();
        let mut path = ArenaVec::new_in(self.arena);
        self.collect_unknown(root, &mut path);
        let mut pieces = ArenaVec::new_in(self.arena);
        let mut at = 0;
        for bound in self.bound {
            if bound.start < at {
                return None;
            }
            pieces.push(Piece::Raw(&bytes[at..bound.start]));
            pieces.push(Piece::Fact {
                event: bound.event,
                field: bound.field,
            });
            at = bound.end;
        }
        pieces.push(Piece::Raw(&bytes[at..]));
        Some(Frame {
            event: Event {
                origin: Origin {
                    dialect: Dialect("gemini_live"),
                    bytes,
                },
                wire_kind: "batch",
                event_id: None,
                kind: batch(original_events),
                unmodeled: self.unknown.into_bump_slice(),
            },
            pieces: pieces.into_bump_slice(),
            original_events,
        })
    }
}

fn root<'f>(bytes: &'f [u8], arena: &'f Bump) -> Option<Node<'f>> {
    let value = arena.alloc(Lite::read_in(bytes, arena)?);
    if !matches!(value, Lite::Obj(_)) {
        return None;
    }
    let start = bytes.iter().position(|b| !b.is_ascii_whitespace())?;
    Some(
        Node {
            value,
            raw: &bytes[start..end(bytes, start)],
            offset: start,
            members: &[],
        }
        .index(arena),
    )
}

/// Read caller facts in member/turn/part order. Unknown fields remain borrowed.
pub fn up<'f>(bytes: &'f [u8], arena: &'f Bump) -> Option<Frame<'f, Up<'f>>> {
    let root = root(bytes, arena)?;
    let mut reader = Reader {
        arena,
        bound: ArenaVec::new_in(arena),
        unknown: ArenaVec::new_in(arena),
    };
    let mut events = ArenaVec::new_in(arena);
    for (key, node) in root.fields(["setup", "clientContent", "realtimeInput", "toolResponse"])? {
        match key {
            "setup" => {
                let patch = reader.patch(node, events.len());
                events.push(Up::Configure(patch));
            }
            "clientContent" => {
                for (key, node) in node.fields(["turns", "turnComplete"])? {
                    match key {
                        "turns" => {
                            for (_, turn) in node.children() {
                                events.push(Up::Item(reader.item(*turn, events.len())?));
                            }
                        }
                        "turnComplete" if matches!(node.value, Lite::Bool(true)) => {
                            reader.bind(node, events.len(), Fact::Flag);
                            events.push(Up::Respond(ResponseCreate {
                                out_of_band: false,
                                overrides: None,
                                input: None,
                                metadata: Field::Absent,
                            }))
                        }
                        _ => {}
                    }
                }
            }
            "realtimeInput" => {
                for (key, node) in node.fields([
                    "text",
                    "audio",
                    "mediaChunks",
                    "video",
                    "activityStart",
                    "activityEnd",
                    "audioStreamEnd",
                    "mediaResolution",
                ])? {
                    let index = events.len();
                    match key {
                        "text" => events.push(Up::Text(reader.text(node, index, Fact::Text)?)),
                        "audio" => {
                            events.push(Up::Audio(reader.chunk(node, index, Fact::Audio)?))
                        }
                        "mediaChunks" => {
                            for (_, blob) in node.children() {
                                if let Some(chunk) = reader.chunk(*blob, events.len(), Fact::Audio)
                                {
                                    events.push(Up::Audio(chunk));
                                } else {
                                    events.push(Up::Video(reader.media(
                                        *blob,
                                        events.len(),
                                        None,
                                    )?));
                                }
                            }
                        }
                        "video" => {
                            let video = reader.media(node, index, None)?;
                            events.push(Up::Video(video));
                        }
                        "activityStart" => events.push(Up::ActivityStart),
                        "activityEnd" => events.push(Up::ActivityEnd),
                        "audioStreamEnd" if matches!(node.value, Lite::Bool(true)) => {
                            reader.bind(node, index, Fact::Flag);
                            events.push(Up::AudioStreamEnd);
                        }
                        "mediaResolution" => {
                            events.push(Up::Native("realtimeInput.mediaResolution"))
                        }
                        _ => {}
                    }
                }
            }
            "toolResponse" => {
                if let Some(responses) = node.get("functionResponses") {
                    for (_, response) in responses.children() {
                        events.push(Up::ToolResult(reader.result(
                            *response,
                            events.len(),
                            None,
                        )?));
                    }
                }
            }
            _ => {}
        }
    }
    reader.finish(bytes, root, events.into_bump_slice(), Up::Batch)
}

const POSITION: Position<'static> = Position {
    response_id: None,
    item_id: None,
    output_index: None,
    content_index: None,
};

/// Read server facts without selecting away coexisting usage or VAD messages.
pub fn down<'f>(bytes: &'f [u8], arena: &'f Bump) -> Option<Frame<'f, Down<'f>>> {
    let root = root(bytes, arena)?;
    let mut reader = Reader {
        arena,
        bound: ArenaVec::new_in(arena),
        unknown: ArenaVec::new_in(arena),
    };
    let mut events = ArenaVec::new_in(arena);
    for (key, node) in root.fields([
        "setupComplete",
        "serverContent",
        "toolCall",
        "toolCallCancellation",
        "goAway",
        "voiceActivity",
        "sessionResumptionUpdate",
        "usageMetadata",
    ])? {
        let index = events.len();
        match key {
            "setupComplete" => {
                let patch = reader.patch(node, index);
                events.push(Down::Ready(patch));
            }
            "serverContent" => {
                for (key, node) in node.fields([
                    "modelTurn",
                    "inputTranscription",
                    "interimInputTranscription",
                    "outputTranscription",
                    "generationComplete",
                    "turnComplete",
                    "interrupted",
                    "groundingMetadata",
                    "urlContextMetadata",
                    "waitingForInput",
                    "interactionStatus",
                ])? {
                    let index = events.len();
                    match key {
                        "modelTurn" => events.push(Down::ItemAdded(reader.item(node, index)?)),
                        "inputTranscription"
                        | "interimInputTranscription"
                        | "outputTranscription" => {
                            if let Some(text) = node.get("text") {
                                events.push(Down::TranscriptDelta {
                                    position: POSITION,
                                    text: Some(reader.text(text, index, Fact::Text)?),
                                    input: key != "outputTranscription",
                                });
                            }
                        }
                        "generationComplete" if matches!(node.value, Lite::Bool(true)) => {
                            reader.bind(node, index, Fact::Flag);
                            events.push(Down::GenerationComplete);
                        }
                        "turnComplete" if matches!(node.value, Lite::Bool(true)) => {
                            reader.bind(node, index, Fact::Flag);
                            events.push(Down::TurnComplete);
                        }
                        "interrupted" if matches!(node.value, Lite::Bool(true)) => {
                            reader.bind(node, index, Fact::Flag);
                            events.push(Down::Interrupted);
                        }
                        "groundingMetadata" => {
                            events.push(Down::Native("serverContent.groundingMetadata"))
                        }
                        "urlContextMetadata" => {
                            events.push(Down::Native("serverContent.urlContextMetadata"))
                        }
                        "waitingForInput" => {
                            events.push(Down::Native("serverContent.waitingForInput"))
                        }
                        "interactionStatus" => {
                            events.push(Down::Native("serverContent.interactionStatus"))
                        }
                        _ => {}
                    }
                }
            }
            "toolCall" => {
                if let Some(calls) = node.get("functionCalls") {
                    for (_, call) in calls.children() {
                        events.push(Down::ToolCall {
                            position: POSITION,
                            call: reader.call(*call, events.len(), None)?,
                        });
                    }
                }
            }
            "toolCallCancellation" => {
                let mut ids = ArenaVec::new_in(arena);
                if let Some(array) = node.get("ids") {
                    for (_, id) in array.children() {
                        ids.push(reader.text(*id, index, Fact::CancelId(ids.len()))?);
                    }
                }
                events.push(Down::ToolCancel(ids.into_bump_slice()));
            }
            "goAway" => events.push(Down::GoAway {
                time_left: reader.text(node.get("timeLeft")?, index, Fact::GoAway)?,
            }),
            "voiceActivity" => match node.get("type").and_then(Node::string) {
                Some("ACTIVITY_START") => {
                    reader.bind(node.get("type")?, index, Fact::Vad);
                    events.push(Down::SpeechStarted { ms: None });
                }
                Some("ACTIVITY_END") => {
                    reader.bind(node.get("type")?, index, Fact::Vad);
                    events.push(Down::SpeechStopped { ms: None });
                }
                _ => {}
            },
            "sessionResumptionUpdate" => events.push(Down::Native("sessionResumptionUpdate")),
            "usageMetadata" => events.push(Down::Usage(reader.usage(node, index)?)),
            _ => {}
        }
    }
    reader.finish(bytes, root, events.into_bump_slice(), Down::Batch)
}

fn count(node: Node<'_>) -> Option<u64> {
    read_gemini_count(node.value)
}

// The production projection only exposes the cached scalar. A same-dialect
// edit must also respect every cache token that the untouched native rows retain.
fn cache_detail_count(array: Node<'_>) -> Option<u64> {
    if !matches!(array.value, Lite::Arr(_)) {
        return None;
    }
    array.children().iter().try_fold(0u64, |sum, (_, row)| {
        let (_, tokens) = row.fields(["tokenCount"])?.next()?;
        sum.checked_add(count(tokens)?)
    })
}

#[derive(Default)]
struct TokenDetails {
    audio: u64,
    image: u64,
    video: u64,
    total: u64,
}

impl<'f> Reader<'f> {
    fn detail_counts(&mut self, array: Node<'f>, event: usize) -> Option<TokenDetails> {
        if !matches!(array.value, Lite::Arr(_)) {
            return None;
        }
        let mut counts = TokenDetails::default();
        for (_, row) in array.children() {
            if !matches!(row.value, Lite::Obj(_)) || row.value.as_number().is_some() {
                return None;
            }
            let mut modality = "";
            let mut tokens = 0;
            for (key, node) in row.fields(["modality", "tokenCount"])? {
                match key {
                    "modality" => modality = node.string().unwrap_or(""),
                    _ => tokens = count(node)?,
                }
                self.bind(node, event, Fact::UsageSource(node.raw));
            }
            counts.total = counts.total.saturating_add(tokens);
            if modality.eq_ignore_ascii_case("AUDIO") {
                counts.audio = counts.audio.saturating_add(tokens);
            } else if modality.eq_ignore_ascii_case("IMAGE") {
                counts.image = counts.image.saturating_add(tokens);
            } else if modality.eq_ignore_ascii_case("VIDEO") {
                counts.video = counts.video.saturating_add(tokens);
            }
        }
        Some(counts)
    }

    fn usage(&mut self, report: Node<'f>, event: usize) -> Option<IrDuplexUsage> {
        if !matches!(report.value, Lite::Obj(_)) || report.value.as_number().is_some() {
            return None;
        }
        let mut prompt = TokenDetails::default();
        let mut has_prompt_details = false;
        let mut tool = TokenDetails::default();
        let mut response = TokenDetails::default();
        let (mut prompt_count, mut response_count, mut cached, mut total) =
            (None, None, None, None);
        let (mut tool_count, mut thoughts) = (0, 0);
        let (mut input_breakdown, mut output_breakdown) = (false, false);
        let mut scalars = ArenaVec::new_in(self.arena);
        for (key, node) in report.fields([
            "promptTokenCount",
            "responseTokenCount",
            "cachedContentTokenCount",
            "totalTokenCount",
            "toolUsePromptTokenCount",
            "thoughtsTokenCount",
            "promptTokensDetails",
            "toolUsePromptTokensDetails",
            "responseTokensDetails",
        ])? {
            let field = match key {
                "promptTokensDetails" => {
                    has_prompt_details = true;
                    input_breakdown = true;
                    prompt = self.detail_counts(node, event)?;
                    continue;
                }
                "toolUsePromptTokensDetails" => {
                    input_breakdown = true;
                    tool = self.detail_counts(node, event)?;
                    continue;
                }
                "responseTokensDetails" => {
                    output_breakdown = true;
                    response = self.detail_counts(node, event)?;
                    continue;
                }
                "toolUsePromptTokenCount" => {
                    input_breakdown = true;
                    tool_count = count(node)?;
                    self.bind(node, event, Fact::UsageSource(node.raw));
                    continue;
                }
                "thoughtsTokenCount" => {
                    output_breakdown = true;
                    thoughts = count(node)?;
                    self.bind(node, event, Fact::UsageSource(node.raw));
                    continue;
                }
                "promptTokenCount" => (&mut prompt_count, UsageCount::Prompt),
                "responseTokenCount" => (&mut response_count, UsageCount::Response),
                "cachedContentTokenCount" => (&mut cached, UsageCount::Cached),
                _ => (&mut total, UsageCount::Total),
            };
            *field.0 = Some(count(node)?);
            scalars.push((node, field.1));
        }
        let output = response_count
            .unwrap_or(0)
            .max(response.total)
            .saturating_add(thoughts);
        let tool_tokens = tool_count.max(tool.total);
        let input = prompt_count
            .unwrap_or(0)
            .max(prompt.total)
            .saturating_add(tool_tokens)
            .max(total.unwrap_or(0).saturating_sub(output));
        let audio_in = prompt.audio.saturating_add(tool.audio);
        let image_in = prompt.image.saturating_add(tool.image);
        let video_in = prompt.video.saturating_add(tool.video);
        let original = IrDuplexUsage {
            audio_in,
            image_in,
            video_in,
            audio_out: response.audio,
            text_in: input
                .saturating_sub(audio_in)
                .saturating_sub(image_in)
                .saturating_sub(video_in),
            text_out: output.saturating_sub(response.audio),
            cached: cached.unwrap_or(0),
            floor: false,
        };
        let consistent_total = total.is_none() || total == input.checked_add(output);
        // A native prompt scalar and a total both constrain new cache counts.
        // In a partial report, use only attributed prompt tokens; the old cache
        // by itself supports a decrease but says nothing about room for growth.
        let residual_prompt = total.map(|n| n.saturating_sub(output).saturating_sub(tool_tokens));
        let reported_prompt = prompt_count.or(has_prompt_details.then_some(prompt.total));
        let prompt_limit = match (reported_prompt, residual_prompt) {
            (Some(prompt), Some(residual)) => prompt.min(residual),
            (Some(limit), None) | (None, Some(limit)) => limit,
            (None, None) => original.cached,
        };
        let (cache_detail_count, editable_cached) = match report
            .fields(["cacheTokensDetails"])
            .map(|mut fields| fields.next())
        {
            Some(None) => (Some(0), cached.is_some()),
            Some(Some((_, array))) => (cache_detail_count(array), false),
            None => (None, false),
        };
        let shape = self.arena.alloc(UsageShape {
            original,
            prompt_limit,
            cache_detail_count,
            // With no prompt count or breakdown the native total itself carries
            // the residual text input. A conflicting explicit prompt is ambiguous.
            editable_input: !input_breakdown
                && consistent_total
                && (prompt_count == Some(input) || (prompt_count.is_none() && total.is_some())),
            editable_output: !output_breakdown
                && consistent_total
                && response_count == Some(output),
            editable_cached,
        });
        self.bind_open(report, event, Fact::UsageObject(shape));
        for (node, field) in scalars {
            self.bind(node, event, Fact::UsageCount(shape, field, node.raw));
        }
        Some(original)
    }
}
