// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! Read once into Lite; all payloads and unknown spans borrow the frame/arena.

use super::{Fact, Frame, Piece, SourceMime, UsageCount, UsageShape};
use crate::codec::ir::codec::{
    gemini::usage::{Split, UsageMetadata},
    peek::{proto_field_matches as field_matches, Lite},
};
use crate::codec::ir::usage::{read_gemini_count, IrDuplexUsage};
use crate::ir::event::*;
use bumpalo::{collections::Vec as ArenaVec, Bump};

#[derive(Clone, Copy)]
pub(crate) struct Node<'f> {
    pub(crate) value: &'f Lite<'f>,
    pub(crate) raw: &'f [u8],
    offset: usize,
    members: &'f [(&'f str, Node<'f>)],
}

// Lite has validated structure and depth. Read each raw byte once while pairing
// every typed value with its original span. Strings can contain escaped delimiters.
fn string_end(bytes: &[u8], at: usize) -> usize {
    crate::spans::string_end(bytes, at).unwrap_or(bytes.len())
}

fn skip(bytes: &[u8], at: &mut usize, separator: u8) {
    while bytes[*at].is_ascii_whitespace() || bytes[*at] == separator {
        *at += 1;
    }
}

impl<'f> Node<'f> {
    pub(crate) fn string(self) -> Option<&'f str> {
        match self.value {
            Lite::Str(s) => Some(s.as_ref()),
            _ => None,
        }
    }
    fn index(value: &'f Lite<'f>, bytes: &'f [u8], at: &mut usize, arena: &'f Bump) -> Self {
        let offset = *at;
        let mut children = ArenaVec::new_in(arena);
        match value {
            // Arbitrary-precision numbers use an object inside Lite. Only the
            // wire delimiter distinguishes that representation from a real object
            // with a similarly named member.
            Lite::Obj(values) if bytes[*at] == b'{' => {
                *at += 1;
                for (key, value) in *values {
                    skip(bytes, at, b',');
                    *at = string_end(bytes, *at);
                    skip(bytes, at, b':');
                    children.push((key.as_ref(), Self::index(value, bytes, at, arena)));
                }
                skip(bytes, at, b',');
                *at += 1;
            }
            Lite::Arr(values) => {
                *at += 1;
                for value in *values {
                    skip(bytes, at, b',');
                    children.push(("", Self::index(value, bytes, at, arena)));
                }
                skip(bytes, at, b',');
                *at += 1;
            }
            Lite::Str(_) => *at = string_end(bytes, *at),
            _ => {
                while bytes
                    .get(*at)
                    .is_some_and(|b| !b.is_ascii_whitespace() && !matches!(b, b',' | b'}' | b']'))
                {
                    *at += 1;
                }
            }
        }
        Self {
            value,
            raw: &bytes[offset..*at],
            offset,
            members: children.into_bump_slice(),
        }
    }
    pub(crate) fn children(self) -> &'f [(&'f str, Self)] {
        self.members
    }
    pub(crate) fn get(self, name: &str) -> Option<Self> {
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

/// What a read keeps beside the facts it models.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Keep {
    /// The facts alone, for a frame no one writes back.
    Facts,
    /// The members no fact models too, which a session's configuration reports as losses.
    Unmodeled,
    /// Every span of the source too, for [`super::write`].
    Layout,
}

struct Bound<'f> {
    start: usize,
    end: usize,
    event: usize,
    field: Fact<'f>,
}
struct Reader<'f> {
    arena: &'f Bump,
    /// A caller's message: a part it cannot read stays a fact of its own, so the bridge drops that
    /// part alone. A provider's is refused, for the meter and the output gate judge the whole frame.
    caller: bool,
    bound: ArenaVec<'f, Bound<'f>>,
    unknown: ArenaVec<'f, RawMember<'f>>,
}
impl<'f> Reader<'f> {
    fn new(arena: &'f Bump) -> Self {
        Self {
            arena,
            caller: false,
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
        if !matches!(node.value, Lite::Obj(_)) {
            return None;
        }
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
        let id = node
            .get("id")
            .and_then(|id| self.text(id, index, part.map_or(Fact::ResultId, Fact::PartResultId)));
        // A caller's result without its call's id answers nothing: the bridge drops it alone.
        let call_id = match id {
            None if self.caller => "",
            id => id?,
        };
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
        const PART_FIELDS: [&str; 4] = ["text", "inlineData", "functionCall", "functionResponse"];
        let mut parts = ArenaVec::new_in(self.arena);
        if let Some(array) = node.get("parts") {
            for (_, part) in array.children() {
                let thought = part
                    .get("thought")
                    .is_some_and(|n| matches!(n.value, Lite::Bool(true)));
                let mut last = [None::<usize>; 4];
                for (key, value) in part.children() {
                    if let Some(slot) = PART_FIELDS.iter().position(|name| field_matches(key, name))
                    {
                        last[slot] = Some(value.offset);
                    }
                }
                for (key, value) in part.children() {
                    let slot = PART_FIELDS.iter().position(|name| field_matches(key, name));
                    if slot.is_some_and(|i| last[i] != Some(value.offset)) {
                        continue;
                    }
                    let at = parts.len();
                    let fact = match slot.map_or(*key, |i| PART_FIELDS[i]) {
                        "text" => Part::Text {
                            text: self.text(*value, index, Fact::PartText(at))?,
                            // The model's reasoning is never its answer.
                            kind: if thought { "thought" } else { "text" },
                        },
                        "inlineData" => match self.chunk(*value, index, Fact::PartAudio(at)) {
                            Some(chunk) => Part::Audio {
                                chunk,
                                transcript: None,
                            },
                            None => match self.media(*value, index, Some(at)) {
                                Some(blob) => Part::Media(blob),
                                None if self.caller => Part::Native {
                                    kind: key,
                                    value: RawJson(value.raw),
                                },
                                None => return None,
                            },
                        },
                        "functionCall" => {
                            if matches!(value.value, Lite::Null) {
                                continue;
                            }
                            Part::ToolCall(self.call(*value, index, Some(at))?)
                        }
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
                modalities = Field::Value(names.into_bump_slice());
            }
            if let Some(n) = generation
                .get("speechConfig")
                .and_then(|n| n.get("voiceConfig"))
                .and_then(|n| {
                    n.get("voice")
                        .or_else(|| n.get("prebuiltVoiceConfig")?.get("voiceName"))
                })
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
            tools = Field::Value(functions.into_bump_slice());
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
            // Valid bindings are sorted and nonoverlapping. A zero-width
            // insertion inside a child still makes that child's path modeled.
            let first = self
                .bound
                .partition_point(|bound| bound.end <= child.offset);
            let overlap = self.bound.get(first).filter(|bound| bound.start < stop);
            if overlap.is_some_and(|bound| bound.start <= child.offset && bound.end >= stop) {
                continue;
            }
            if overlap.is_some() {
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
        keep: Keep,
    ) -> Option<Frame<'f, T>> {
        self.bound.sort_unstable_by_key(|bound| bound.start);
        if self
            .bound
            .windows(2)
            .any(|pair| pair[0].end > pair[1].start)
        {
            return None;
        }
        self.unknown.clear();
        if keep != Keep::Facts {
            let mut path = ArenaVec::new_in(self.arena);
            self.collect_unknown(root, &mut path);
        }
        let mut pieces = ArenaVec::new_in(self.arena);
        if keep == Keep::Layout {
            let mut at = 0;
            for bound in self.bound {
                pieces.push(Piece::Raw(&bytes[at..bound.start]));
                pieces.push(Piece::Fact {
                    event: bound.event,
                    field: bound.field,
                });
                at = bound.end;
            }
            pieces.push(Piece::Raw(&bytes[at..]));
        }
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

pub(crate) fn root<'f>(bytes: &'f [u8], arena: &'f Bump) -> Option<Node<'f>> {
    rooted(arena.alloc(Lite::read_in(bytes, arena)?), bytes, arena)
}

/// The root of `bytes` already parsed as `value`.
fn rooted<'f>(value: &'f Lite<'f>, bytes: &'f [u8], arena: &'f Bump) -> Option<Node<'f>> {
    if !matches!(value, Lite::Obj(_)) {
        return None;
    }
    let mut at = bytes.iter().position(|b| !b.is_ascii_whitespace())?;
    Some(Node::index(value, bytes, &mut at, arena))
}

/// Read caller facts in member/turn/part order, completing client content after its turns whatever
/// the members' order. Unknown fields remain borrowed.
pub fn up<'f>(bytes: &'f [u8], arena: &'f Bump) -> Option<Frame<'f, Up<'f>>> {
    caller(bytes, arena, true)
}

/// [`up`] for a frame that is never written back: only a setup's unmodeled members are kept.
pub(crate) fn up_facts<'f>(bytes: &'f [u8], arena: &'f Bump) -> Option<Frame<'f, Up<'f>>> {
    caller(bytes, arena, false)
}

fn caller<'f>(bytes: &'f [u8], arena: &'f Bump, layout: bool) -> Option<Frame<'f, Up<'f>>> {
    let root = root(bytes, arena)?;
    let mut reader = Reader::new(arena);
    reader.caller = true;
    let mut events = ArenaVec::new_in(arena);
    for (key, node) in root.fields(["setup", "clientContent", "realtimeInput", "toolResponse"])? {
        match key {
            "setup" => {
                let patch = reader.patch(node, events.len());
                events.push(Up::Configure(patch));
            }
            "clientContent" => {
                let mut complete = None;
                for (key, node) in node.fields(["turns", "turnComplete"])? {
                    match key {
                        "turns" => {
                            for (_, turn) in node.children() {
                                events.push(Up::Item(reader.item(*turn, events.len())?));
                            }
                        }
                        "turnComplete" if matches!(node.value, Lite::Bool(true)) => {
                            complete = Some(node);
                        }
                        _ => {}
                    }
                }
                // The turn completes after the history it carries, in either member order.
                if let Some(node) = complete {
                    reader.bind(node, events.len(), Fact::Flag);
                    events.push(Up::Respond(ResponseCreate {
                        out_of_band: false,
                        overrides: None,
                        input: None,
                        metadata: Field::Absent,
                    }));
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
                            // Only the first legacy chunk reaches the provider. Preserve the
                            // remaining wire entries as extensions during reconstruction.
                            if let Some((_, blob)) = node.children().first() {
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
    let configures = events.iter().any(|event| matches!(event, Up::Configure(_)));
    let keep = match (layout, configures) {
        (true, _) => Keep::Layout,
        (false, true) => Keep::Unmodeled,
        (false, false) => Keep::Facts,
    };
    reader.finish(bytes, root, events.into_bump_slice(), Up::Batch, keep)
}

const POSITION: Position<'static> = Position {
    response_id: None,
    item_id: None,
    output_index: None,
    content_index: None,
};

/// Read server facts without selecting away coexisting usage or VAD messages. Every frame the
/// whole-frame reader (`whole`) refuses, whatever the refusal's cause (its size: too many nodes for
/// the bounded reader; or its shape: a `goAway` without `timeLeft`, an ambiguous or ill-typed member),
/// is read as the direct door's meter reads it (`projected`): equality is the rule, not the
/// refusal's cause (designer 1A, 24 Nov 22:15, p1).
pub fn down<'f>(bytes: &'f [u8], arena: &'f Bump) -> Option<Frame<'f, Down<'f>>> {
    whole(bytes, arena).or_else(|| projected(bytes, arena))
}

/// [`down`] for a frame that is never written back. `tree` is the frame already parsed, if it was.
pub(crate) fn down_facts<'f>(
    bytes: &'f [u8],
    tree: Option<&'f Lite<'f>>,
    arena: &'f Bump,
) -> Option<Frame<'f, Down<'f>>> {
    let root = match tree {
        Some(tree) => rooted(tree, bytes, arena),
        None => root(bytes, arena),
    };
    root.and_then(|root| server(bytes, root, arena, Keep::Facts))
        .or_else(|| projected(bytes, arena))
}

/// The whole-frame reader of a server message: every fact it models, bound to its wire span. `None`
/// for a frame it refuses (too many nodes, or a shape it does not model); [`down`] reads those as the
/// meter does. The writer re-reads its own output with this reader, never the meter's projection.
pub(super) fn whole<'f>(bytes: &'f [u8], arena: &'f Bump) -> Option<Frame<'f, Down<'f>>> {
    server(bytes, root(bytes, arena)?, arena, Keep::Layout)
}

fn server<'f>(
    bytes: &'f [u8],
    root: Node<'f>,
    arena: &'f Bump,
    keep: Keep,
) -> Option<Frame<'f, Down<'f>>> {
    let mut reader = Reader::new(arena);
    let mut events = ArenaVec::new_in(arena);
    for (key, node) in root.fields([
        "error",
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
                let patch = reader.patch(node, index);
                events.push(Down::Ready(patch));
            }
            "serverContent" => {
                let mut complete = None;
                let mut idle = false;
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
                            if node.get("text").is_some() {
                                events.push(reader.transcript(
                                    node,
                                    index,
                                    key != "outputTranscription",
                                )?);
                            }
                        }
                        "generationComplete" if matches!(node.value, Lite::Bool(true)) => {
                            reader.bind(node, index, Fact::Flag);
                            events.push(Down::GenerationComplete);
                        }
                        "turnComplete" if matches!(node.value, Lite::Bool(true)) => {
                            complete = Some(node);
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
                            if node.string() == Some("IDLE")
                                || node.get("status").and_then(Node::string) == Some("IDLE")
                            {
                                idle = true;
                            } else {
                                events.push(Down::Native("serverContent.interactionStatus"));
                            }
                        }
                        _ => {}
                    }
                }
                // The turn ends after the content it closes, in either member order; an idle
                // status beside `turnComplete` is the same one turn end.
                if let Some(node) = complete {
                    reader.bind(node, events.len(), Fact::Flag);
                    events.push(Down::TurnComplete);
                } else if idle {
                    events.push(Down::TurnComplete);
                }
            }
            "toolCall" => {
                if let Some(calls) = node.get("functionCalls") {
                    match calls.value {
                        Lite::Null => {}
                        Lite::Arr(entries) if entries.iter().all(|e| matches!(e, Lite::Obj(_))) => {
                            for (_, call) in calls.children() {
                                events.push(Down::ToolCall {
                                    position: POSITION,
                                    call: reader.call(*call, events.len(), None)?,
                                });
                            }
                        }
                        _ => events.push(Down::UsageUnread),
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
            // Unreadable usage marks the session unread while keeping other frame facts intact.
            "usageMetadata" if matches!(node.value, Lite::Null) => {}
            "usageMetadata" => {
                let bound = reader.bound.len();
                match reader.usage(node, index) {
                    Some(usage) => events.push(Down::Usage(usage)),
                    None => {
                        reader.bound.truncate(bound);
                        events.push(Down::UsageUnread);
                    }
                }
            }
            _ => {}
        }
    }
    reader.finish(bytes, root, events.into_bump_slice(), Down::Batch, keep)
}

// Fallback projection for frames rejected by the whole-frame reader so direct and bridged
// doors extract identical metering facts (usage, unread marks, turn boundaries, tool opens).
fn projected<'f>(bytes: &'f [u8], arena: &'f Bump) -> Option<Frame<'f, Down<'f>>> {
    use crate::codec::ir::codec::{gemini::GeminiLiveCodec, DuplexReader, Metered};
    // The facts land in the frame's own arena, read with that same arena.
    let mut metered = ArenaVec::<Metered>::new_in(arena);
    let head = GeminiLiveCodec::provider_head(bytes, arena);
    GeminiLiveCodec.meter_head_in(head.as_ref(), bytes, &mut metered, arena);
    let mut events = ArenaVec::new_in(arena);
    for fact in metered {
        match fact {
            Metered::Usage(usage) => events.push(Down::Usage(usage)),
            Metered::Unread(_) => events.push(Down::UsageUnread),
            Metered::TurnEnd => events.push(Down::TurnComplete),
            Metered::ToolOpens(count) => events.push(Down::ToolOpens(count)),
        }
    }
    if events.is_empty() {
        return None;
    }
    let events = events.into_bump_slice();
    let mut pieces = ArenaVec::new_in(arena);
    pieces.push(Piece::Raw(bytes));
    Some(Frame {
        event: Event {
            origin: Origin {
                dialect: Dialect("gemini_live"),
                bytes,
            },
            wire_kind: "batch",
            event_id: None,
            kind: Down::Batch(events),
            unmodeled: &[],
        },
        pieces: pieces.into_bump_slice(),
        original_events: events,
    })
}

fn count(node: Node<'_>) -> Option<u64> {
    read_gemini_count(node.value)
}

// A same-dialect edit must be bounded by every count retained in the native cache rows.
fn cache_detail_count(array: Node<'_>) -> Option<u64> {
    if !matches!(array.value, Lite::Arr(_)) {
        return None;
    }
    array.children().iter().try_fold(0u64, |sum, (_, row)| {
        let (_, tokens) = row.fields(["tokenCount"])?.next()?;
        sum.checked_add(count(tokens)?)
    })
}

fn detail_counts<'f>(array: Node<'f>, mut bind: impl FnMut(Node<'f>)) -> Option<Split> {
    if !matches!(array.value, Lite::Arr(_)) {
        return None;
    }
    let mut split = Split::default();
    for (_, row) in array.children() {
        if !matches!(row.value, Lite::Obj(_)) || row.value.as_number().is_some() {
            return None;
        }
        let mut modality = "";
        let mut tokens = 0;
        for (key, node) in row.fields(["modality", "tokenCount"])? {
            bind(node);
            if key == "modality" {
                modality = node.string().unwrap_or("");
            } else {
                tokens = count(node)?;
            }
        }
        split.record(modality, tokens);
    }
    Some(split)
}

impl<'f> Reader<'f> {
    fn usage(&mut self, report: Node<'f>, event: usize) -> Option<IrDuplexUsage> {
        if !matches!(report.value, Lite::Obj(_)) || report.value.as_number().is_some() {
            return None;
        }
        let mut native = UsageMetadata::default();
        let mut has_prompt_details = false;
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
                "promptTokensDetails" | "toolUsePromptTokensDetails" | "responseTokensDetails" => {
                    let split = detail_counts(node, |value| {
                        self.bind(value, event, Fact::UsageSource(value.raw))
                    })?;
                    match key {
                        "promptTokensDetails" => {
                            has_prompt_details = true;
                            input_breakdown = true;
                            native.prompt = split;
                        }
                        "toolUsePromptTokensDetails" => {
                            input_breakdown = true;
                            native.tool = split;
                        }
                        _ => {
                            output_breakdown = true;
                            native.response = split;
                        }
                    }
                    continue;
                }
                "toolUsePromptTokenCount" => {
                    input_breakdown = true;
                    native.tool_count = Some(count(node)?);
                    self.bind(node, event, Fact::UsageSource(node.raw));
                    continue;
                }
                "thoughtsTokenCount" => {
                    output_breakdown = true;
                    native.thoughts = count(node)?;
                    self.bind(node, event, Fact::UsageSource(node.raw));
                    continue;
                }
                "promptTokenCount" => (&mut native.prompt_count, UsageCount::Prompt),
                "responseTokenCount" => (&mut native.response_count, UsageCount::Response),
                "cachedContentTokenCount" => (&mut native.cached_count, UsageCount::Cached),
                _ => (&mut native.total_count, UsageCount::Total),
            };
            *field.0 = Some(count(node)?);
            scalars.push((node, field.1));
        }
        let (cache_detail_count, editable_cached) = match report
            .fields(["cacheTokensDetails"])
            .map(|mut fields| fields.next())
        {
            Some(None) => (Some(0), native.cached_count.is_some()),
            Some(Some((_, array))) => {
                native.cache = detail_counts(array, |_| {}).unwrap_or_default();
                (cache_detail_count(array), false)
            }
            None => (None, false),
        };
        // Inconsistent reports fail closed as unread, matching the direct meter.
        let original = native.classes()?;
        let input = original.text_in + original.audio_in + original.image_in + original.video_in;
        let output = original.text_out + original.audio_out;
        // The stated total closes against the itemized counts, the tool-use prompt tokens (their own
        // class beside the prompt) among them: nothing is left unitemized.
        let consistent_total = native.total_count.is_none()
            || native.total_count
                == input
                    .checked_add(output)
                    .and_then(|n| n.checked_add(original.tool_use_prompt));
        // New cache counts need independent prompt evidence. A cache-only report
        // can lower its scalar, along with the corresponding input class.
        let residual_prompt = native.total_count.map(|n| {
            n.saturating_sub(output)
                .saturating_sub(native.tool_tokens())
        });
        let reported_prompt = native
            .prompt_count
            .or_else(|| has_prompt_details.then_some(native.prompt.total));
        let prompt_limit = match (reported_prompt, residual_prompt) {
            (Some(prompt), Some(residual)) => prompt.min(residual),
            (Some(limit), None) | (None, Some(limit)) => limit,
            (None, None) => original.cached,
        };
        let shape = self.arena.alloc(UsageShape {
            original,
            native,
            prompt_limit,
            cache_detail_count,
            editable_input: !input_breakdown
                && consistent_total
                && (native.prompt_count == Some(input)
                    || (native.prompt_count.is_none() && native.total_count.is_some())),
            editable_output: !output_breakdown
                && consistent_total
                && (native.response_count == Some(output)
                    || (native.response_count.is_none()
                        && native.prompt_count.is_some()
                        && native.total_count.is_some())),
            editable_cached,
        });
        self.bind_open(report, event, Fact::UsageObject(shape));
        for (node, field) in scalars {
            self.bind(node, event, Fact::UsageCount(shape, field, node.raw));
        }
        Some(original)
    }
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

#[cfg(test)]
#[path = "../../tests/gemini_idle_turn.rs"]
mod idle_tests;
