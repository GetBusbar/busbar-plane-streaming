// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! Read once into Lite; all payloads and unknown spans borrow the frame/arena.

use super::{Fact, Frame, Piece};
use crate::codec::ir::codec::peek::Lite;
use crate::codec::ir::usage::{read_count_u64, IrDuplexUsage};
use crate::ir::event::*;
use bumpalo::{collections::Vec as ArenaVec, Bump};

#[derive(Clone, Copy)]
pub(crate) struct Node<'f> {
    pub(crate) value: &'f Lite<'f>,
    pub(crate) raw: &'f [u8],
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
    pub(crate) fn string(self) -> Option<&'f str> {
        match self.value {
            Lite::Str(s) => Some(s.as_ref()),
            _ => None,
        }
    }
    fn index(mut self, arena: &'f Bump) -> Self {
        let mut out = ArenaVec::new_in(arena);
        let mut at = 1;
        match self.value {
            // Arbitrary-precision numbers use an object inside Lite. Only the
            // wire delimiter distinguishes that representation from a real object
            // with a similarly named member.
            Lite::Obj(values) if self.raw.first() == Some(&b'{') => {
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
    pub(crate) fn children(self) -> &'f [(&'f str, Self)] {
        self.members
    }
    pub(crate) fn get(self, name: &str) -> Option<Self> {
        self.children()
            .iter()
            .find(|(key, _)| *key == name)
            .map(|(_, node)| *node)
    }
}

struct Bound {
    start: usize,
    end: usize,
    event: usize,
    field: Fact,
}
struct Reader<'f> {
    arena: &'f Bump,
    bound: ArenaVec<'f, Bound>,
    unknown: ArenaVec<'f, RawMember<'f>>,
}
impl<'f> Reader<'f> {
    fn new(arena: &'f Bump) -> Self {
        Self {
            arena,
            bound: ArenaVec::new_in(arena),
            unknown: ArenaVec::new_in(arena),
        }
    }

    fn transcript(&mut self, node: Node<'f>, index: usize, input: bool) -> Option<Down<'f>> {
        let text = match node.get("text") {
            Some(n) => Some(self.text(n, index, Fact::Text)?),
            None => None,
        };
        Some(Down::TranscriptDelta {
            position: POSITION,
            text,
            input,
        })
    }

    fn bind(&mut self, node: Node<'f>, event: usize, field: Fact) {
        self.bound.push(Bound {
            start: node.offset,
            end: node.offset + node.raw.len(),
            event,
            field,
        });
    }
    fn text(&mut self, node: Node<'f>, event: usize, field: Fact) -> Option<&'f str> {
        let text = node.string()?;
        self.bind(node, event, field);
        Some(text)
    }
    fn chunk(&mut self, node: Node<'f>, event: usize, field: Fact) -> Option<Chunk<'f>> {
        let mime = node.get("mimeType")?.string()?;
        let mut parameters = mime.split(';');
        if !parameters.next()?.trim().eq_ignore_ascii_case("audio/pcm") {
            return None;
        }
        let rate = parameters
            .find_map(|part| part.trim().strip_prefix("rate="))
            .map_or(Some(16000), |rate| rate.trim_matches('"').parse().ok())?;
        let data = node.get("data")?;
        Some(Chunk {
            format: AudioFormat {
                encoding: "pcm_s16le",
                rate,
                channels: 1,
            },
            payload: Payload::Base64(self.text(data, event, field)?),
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
                    let at = parts.len();
                    let fact = match *key {
                        "text" => Part::Text {
                            text: self.text(*value, index, Fact::PartText(at))?,
                            kind: "text",
                        },
                        "inlineData" => match self.chunk(*value, index, Fact::PartAudio(at)) {
                            Some(chunk) => Part::Audio {
                                chunk,
                                transcript: None,
                            },
                            None => Part::Media(Blob {
                                mime_type: value.get("mimeType")?.string()?,
                                payload: value
                                    .get("data")
                                    .and_then(|n| n.string())
                                    .map(Payload::Base64),
                                uri: None,
                            }),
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
        let instructions = node
            .get("systemInstruction")
            .and_then(|n| n.get("parts"))
            .and_then(|n| n.children().first().map(|(_, n)| *n))
            .and_then(|n| n.get("text"))
            .and_then(|n| self.text(n, index, Fact::Instructions))
            .map_or(Field::Absent, Field::Value);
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
                            functions.push(ToolDeclaration::Function(Tool {
                                name,
                                description,
                                parameters,
                                source_path: &[],
                            }));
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
            wire_paths: &[],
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
                self.unknown.push(RawMember {
                    path: self.arena.alloc_slice_copy(path),
                    name: key,
                    value: RawJson(child.raw),
                });
            }
        }
    }
    fn finish<T>(mut self, bytes: &'f [u8], root: Node<'f>, kind: T) -> Option<Frame<'f, T>> {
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
                kind,
                unmodeled: self.unknown.into_bump_slice(),
            },
            pieces: pieces.into_bump_slice(),
        })
    }
}

pub(crate) fn root<'f>(bytes: &'f [u8], arena: &'f Bump) -> Option<Node<'f>> {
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
    let mut reader = Reader::new(arena);
    let mut events = ArenaVec::new_in(arena);
    for (key, node) in root.children() {
        match *key {
            "setup" => {
                let patch = reader.patch(*node, events.len());
                events.push(Up::Configure(patch));
            }
            "clientContent" => {
                for (key, node) in node.children() {
                    match *key {
                        "turns" => {
                            for (_, turn) in node.children() {
                                events.push(Up::Item(reader.item(*turn, events.len())?));
                            }
                        }
                        "turnComplete" if matches!(node.value, Lite::Bool(true)) => {
                            reader.bind(*node, events.len(), Fact::Flag);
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
                for (key, node) in node.children() {
                    let index = events.len();
                    match *key {
                        "text" => events.push(Up::Text(reader.text(*node, index, Fact::Text)?)),
                        "audio" => {
                            events.push(Up::Audio(reader.chunk(*node, index, Fact::Audio)?))
                        }
                        "mediaChunks" => {
                            for (_, blob) in node.children() {
                                if let Some(chunk) = reader.chunk(*blob, events.len(), Fact::Audio)
                                {
                                    events.push(Up::Audio(chunk));
                                } else {
                                    events.push(Up::Video(Blob {
                                        mime_type: blob.get("mimeType")?.string()?,
                                        payload: blob
                                            .get("data")
                                            .and_then(Node::string)
                                            .map(Payload::Base64),
                                        uri: None,
                                    }));
                                }
                            }
                        }
                        "video" => {
                            let data = node.get("data")?;
                            events.push(Up::Video(Blob {
                                mime_type: node.get("mimeType")?.string()?,
                                payload: Some(Payload::Base64(reader.text(
                                    data,
                                    index,
                                    Fact::Video,
                                )?)),
                                uri: None,
                            }));
                        }
                        "activityStart" => events.push(Up::ActivityStart),
                        "activityEnd" => events.push(Up::ActivityEnd),
                        "audioStreamEnd" if matches!(node.value, Lite::Bool(true)) => {
                            reader.bind(*node, index, Fact::Flag);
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
    reader.finish(bytes, root, Up::Batch(events.into_bump_slice()))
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
    let mut reader = Reader::new(arena);
    let mut events = ArenaVec::new_in(arena);
    for (key, node) in root.children() {
        let index = events.len();
        match *key {
            "error" => events.push(Down::Error {
                class: None,
                code: None,
                message: node
                    .get("message")
                    .and_then(Node::string)
                    .unwrap_or("provider refused the session"),
                client_event_id: None,
            }),
            "setupComplete" => {
                let patch = reader.patch(*node, index);
                events.push(Down::Ready(patch));
            }
            "serverContent" => {
                for (key, node) in node.children() {
                    let index = events.len();
                    match *key {
                        "modelTurn" => events.push(Down::ItemAdded(reader.item(*node, index)?)),
                        "inputTranscription"
                        | "interimInputTranscription"
                        | "outputTranscription" => {
                            if node.get("text").is_some() {
                                events.push(reader.transcript(
                                    *node,
                                    index,
                                    *key != "outputTranscription",
                                )?);
                            }
                        }
                        "generationComplete" if matches!(node.value, Lite::Bool(true)) => {
                            reader.bind(*node, index, Fact::Flag);
                            events.push(Down::GenerationComplete);
                        }
                        "turnComplete" if matches!(node.value, Lite::Bool(true)) => {
                            reader.bind(*node, index, Fact::Flag);
                            events.push(Down::TurnComplete);
                        }
                        "interrupted" if matches!(node.value, Lite::Bool(true)) => {
                            reader.bind(*node, index, Fact::Flag);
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
                            if node.string() == Some("IDLE")
                                || node.get("status").and_then(Node::string) == Some("IDLE")
                            {
                                events.push(Down::TurnComplete);
                            } else {
                                events.push(Down::Native("serverContent.interactionStatus"));
                            }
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
            "usageMetadata" => events.push(Down::Usage(usage(node.value)?)),
            _ => {}
        }
    }
    reader.finish(bytes, root, Down::Batch(events.into_bump_slice()))
}

fn count(node: &Lite<'_>, name: &str) -> Option<u64> {
    match node.get(name) {
        None | Some(Lite::Null) => Some(0),
        Some(n) => read_count_u64(n),
    }
}
fn split(node: &Lite<'_>, key: &str) -> Option<(u64, u64, u64, u64)> {
    let mut out = (0u64, 0u64, 0u64, 0u64);
    let details = match node.get(key) {
        None | Some(Lite::Null) => return Some(out),
        Some(Lite::Arr(details)) => details,
        _ => return None,
    };
    for detail in *details {
        let n = count(detail, "tokenCount")?;
        out.3 = out.3.saturating_add(n);
        let modality = detail.str_at("modality");
        if modality.eq_ignore_ascii_case("AUDIO") {
            out.0 = out.0.saturating_add(n);
        } else if modality.eq_ignore_ascii_case("IMAGE") {
            out.1 = out.1.saturating_add(n);
        } else if modality.eq_ignore_ascii_case("VIDEO") {
            out.2 = out.2.saturating_add(n);
        }
    }
    Some(out)
}
fn usage(node: &Lite<'_>) -> Option<IrDuplexUsage> {
    if !matches!(node, Lite::Obj(_)) || node.as_number().is_some() {
        return None;
    }
    let prompt = split(node, "promptTokensDetails")?;
    let tool = split(node, "toolUsePromptTokensDetails")?;
    let response = split(node, "responseTokensDetails")?;
    let output = count(node, "responseTokenCount")?
        .max(response.3)
        .saturating_add(count(node, "thoughtsTokenCount")?);
    let input = count(node, "promptTokenCount")?
        .max(prompt.3)
        .saturating_add(count(node, "toolUsePromptTokenCount")?.max(tool.3))
        .max(count(node, "totalTokenCount")?.saturating_sub(output));
    let audio_in = prompt.0.saturating_add(tool.0);
    let image_in = prompt.1.saturating_add(tool.1);
    let video_in = prompt.2.saturating_add(tool.2);
    Some(IrDuplexUsage {
        audio_in,
        audio_out: response.0,
        text_in: input
            .saturating_sub(audio_in)
            .saturating_sub(image_in)
            .saturating_sub(video_in),
        text_out: output.saturating_sub(response.0),
        image_in,
        video_in,
        cached: count(node, "cachedContentTokenCount")?,
        floor: false,
    })
}

/// Borrow the same item and call facts for selective socket delivery.
pub(crate) fn model_item<'f>(node: Node<'f>, arena: &'f Bump) -> Option<Item<'f>> {
    let mut reader = Reader::new(arena);
    reader.item(node, 0)
}

pub(crate) fn function<'f>(node: Node<'f>, arena: &'f Bump) -> Option<ToolCall<'f>> {
    let mut reader = Reader::new(arena);
    reader.call(node, 0, None)
}

pub(crate) fn transcription<'f>(node: Node<'f>, arena: &'f Bump, input: bool) -> Option<Down<'f>> {
    Reader::new(arena).transcript(node, 0, input)
}
