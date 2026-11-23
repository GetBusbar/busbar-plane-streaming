// SPDX-License-Identifier: Apache-2.0

use super::openai_realtime::read::{output_item, text_or_call};
use super::output::{control_text, fields, unique, Delivery, LIMIT};
use crate::codec::ir::codec::peek::Lite;
use crate::ir::event::{Down, Item, Part, ToolCall};
use bumpalo::Bump;
use std::collections::BTreeMap;

#[derive(Debug, Default)]
pub(crate) struct Items {
    pending: BTreeMap<String, Held>,
    bytes: usize,
}

#[derive(Debug, Default)]
struct Held {
    frames: Vec<Vec<u8>>,
    bytes: usize,
    parts: BTreeMap<u64, Partial>,
    function: Option<String>,
    call_id: Option<String>,
    arguments: Partial,
}

#[derive(Debug, Default)]
struct Partial {
    delta: String,
    // added and done events can themselves contain text independently of the deltas.
    snapshots: Vec<String>,
    final_text: Option<String>,
    audio: bool,
}

impl Partial {
    fn complete(&mut self, text: &str) -> Option<()> {
        if !self.agrees(text) {
            return None;
        }
        self.final_text = Some(text.to_owned());
        Some(())
    }

    fn agrees(&self, whole: &str) -> bool {
        whole.starts_with(&self.delta)
            && self.snapshots.iter().all(|s| whole.starts_with(s))
            && self.final_text.as_deref().is_none_or(|s| s == whole)
    }
}

fn string<'a>(node: &'a Lite<'_>, name: &str) -> Option<&'a str> {
    match node.get(name)? {
        Lite::Str(s) => Some(s.as_ref()),
        _ => None,
    }
}

fn known_item<'f>(node: &'f Lite<'f>, arena: &'f Bump, done: bool) -> Option<Item<'f>> {
    if ["id", "role", "object", "status", "call_id", "name"]
        .iter()
        .any(|key| node.get(key).is_some_and(|v| !matches!(v, Lite::Str(_))))
    {
        return None;
    }
    let item = output_item(node, arena, done)?;
    match string(node, "type")? {
        "message" => {
            fields(node, &["id", "object", "type", "role", "status", "content"])?;
            let Lite::Arr(parts) = node.get("content")? else {
                return None;
            };
            for part in *parts {
                part_text(part)?;
            }
        }
        "function_call" => fields(
            node,
            &[
                "id",
                "object",
                "type",
                "status",
                "call_id",
                "name",
                "arguments",
            ],
        )?,
        _ => return None,
    }
    Some(item)
}

fn part_text<'a>(part: &'a Lite<'_>) -> Option<&'a str> {
    let key = match string(part, "type")? {
        "text" | "output_text" => "text",
        "refusal" => "refusal",
        "audio" | "output_audio" => "transcript",
        _ => return None,
    };
    fields(part, &["type", key])?;
    string(part, key)
}

impl Held {
    fn function(&mut self, name: Option<&str>, id: Option<&str>) -> Option<()> {
        for (slot, value) in [(&mut self.function, name), (&mut self.call_id, id)] {
            if let Some(value) = value {
                if slot.as_deref().is_some_and(|old| old != value) {
                    return None;
                }
                if slot.is_none() {
                    *slot = Some(value.to_owned());
                }
            }
        }
        Some(())
    }

    fn snapshot(&mut self, item: &Item<'_>, done: bool) -> Option<()> {
        match item.parts {
            [Part::ToolCall(call)] => {
                if !self.parts.is_empty() {
                    return None;
                }
                self.function(call.name, call.call_id)?;
                if done {
                    if !self.arguments.agrees(call.arguments?) {
                        return None;
                    }
                } else if let Some(args) = call.arguments {
                    self.arguments.snapshots.push(args.to_owned());
                }
            }
            parts => {
                if self.function.is_some()
                    || self.call_id.is_some()
                    || !self.arguments.delta.is_empty()
                {
                    return None;
                }
                for (index, part) in parts.iter().enumerate() {
                    let Part::Text { text, kind } = part else {
                        return None;
                    };
                    let state = self.parts.entry(u64::try_from(index).ok()?).or_default();
                    if done {
                        if !state.agrees(text)
                            || (state.audio
                                && (text.trim().is_empty()
                                    || !matches!(*kind, "audio" | "output_audio")))
                        {
                            return None;
                        }
                    } else {
                        state.snapshots.push((*text).to_owned());
                    }
                }
                if done && self.parts.keys().any(|i| *i >= parts.len() as u64) {
                    return None;
                }
            }
        }
        Some(())
    }
}

impl Items {
    pub(crate) fn incomplete(&self) -> bool {
        !self.pending.is_empty()
    }

    fn hold(&mut self, id: &str, bytes: &[u8]) -> Option<&mut Held> {
        self.bytes = self.bytes.checked_add(bytes.len())?;
        if self.bytes > LIMIT || id.is_empty() {
            return None;
        }
        let held = self.pending.entry(id.to_owned()).or_default();
        held.bytes += bytes.len();
        held.frames.push(bytes.to_vec());
        Some(held)
    }

    pub(crate) fn read(&mut self, bytes: &[u8]) -> Option<Delivery> {
        let arena = Bump::new();
        let top = Lite::read_in(bytes, &arena)?;
        if !unique(&top) {
            return None;
        }
        // A nested payload cannot masquerade as correlation or a position on an
        // otherwise readable frame.
        if ["event_id", "response_id", "item_id", "call_id", "name"]
            .iter()
            .any(|k| top.get(k).is_some_and(|v| !matches!(v, Lite::Str(_))))
            || ["content_index", "output_index"].iter().any(|k| {
                top.get(k)
                    .is_some_and(|v| v.as_number().and_then(|n| n.0).is_none())
            })
            || top
                .get("previous_item_id")
                .is_some_and(|v| !matches!(v, Lite::Null | Lite::Str(_)))
        {
            return None;
        }
        let kind = string(&top, "type")?;
        let mut out = Delivery::default();
        let item_id = || string(&top, "item_id");
        let index = || match top.get("content_index") {
            Some(v) => v.as_number()?.0,
            None => Some(0),
        };
        match kind {
            "rate_limits.updated" => return Some(out),
            "response.output_item.added"
            | "response.output_item.done"
            | "conversation.item.added"
            | "conversation.item.created"
            | "conversation.item.done"
            | "conversation.item.retrieved" => {
                fields(
                    &top,
                    &[
                        "type",
                        "event_id",
                        "response_id",
                        "output_index",
                        "previous_item_id",
                        "item",
                    ],
                )?;
                let node = top.get("item")?;
                let id = string(node, "id")?;
                let done = kind.ends_with(".done") || kind.ends_with(".retrieved");
                let item = known_item(node, &arena, done)?;
                let held = self.hold(id, bytes)?;
                held.snapshot(&item, done)?;
                if done {
                    out.facts.item(&item)?;
                    out.checkpoint = true;
                    let held = self.pending.remove(id)?;
                    self.bytes -= held.bytes;
                    out.frames = held.frames;
                }
                return Some(out);
            }
            "response.audio.delta" | "response.output_audio.delta" => {
                fields(
                    &top,
                    &[
                        "type",
                        "event_id",
                        "response_id",
                        "output_index",
                        "content_index",
                        "item_id",
                        "delta",
                    ],
                )?;
                let audio = string(&top, "delta")?;
                crate::codec::ir::codec::peek::base64_len(audio)?;
                let id = item_id()?;
                if !self.pending.contains_key(id) {
                    // Only identity is retained for audio: playback never waits for a transcript.
                    self.bytes = self.bytes.checked_add(id.len() + 1)?;
                    if self.bytes > LIMIT {
                        return None;
                    }
                    self.pending.entry(id.to_owned()).or_default().bytes = id.len() + 1;
                }
                let held = self.pending.get_mut(id)?;
                let index = index()?;
                if !held.parts.contains_key(&index) {
                    self.bytes += std::mem::size_of::<Partial>();
                    held.bytes += std::mem::size_of::<Partial>();
                    if self.bytes > LIMIT {
                        return None;
                    }
                }
                held.parts.entry(index).or_default().audio = true;
                out.unread = true;
            }
            "response.content_part.added" | "response.content_part.done" => {
                fields(
                    &top,
                    &[
                        "type",
                        "event_id",
                        "response_id",
                        "output_index",
                        "content_index",
                        "item_id",
                        "part",
                    ],
                )?;
                let part = part_text(top.get("part")?)?;
                let state = self
                    .hold(item_id()?, bytes)?
                    .parts
                    .entry(index()?)
                    .or_default();
                if kind.ends_with(".done") {
                    state.complete(part)?;
                } else {
                    state.snapshots.push(part.to_owned());
                }
                return Some(out);
            }
            "response.output_text.delta"
            | "response.output_text.done"
            | "response.text.delta"
            | "response.text.done"
            | "response.output_audio_transcript.delta"
            | "response.output_audio_transcript.done"
            | "response.audio_transcript.delta"
            | "response.audio_transcript.done"
            | "response.refusal.delta"
            | "response.refusal.done" => {
                let delta = kind.ends_with(".delta");
                let member = if delta {
                    "delta"
                } else if kind.contains("transcript") {
                    "transcript"
                } else if kind.contains("refusal") {
                    "refusal"
                } else {
                    "text"
                };
                fields(
                    &top,
                    &[
                        "type",
                        "event_id",
                        "response_id",
                        "output_index",
                        "content_index",
                        "item_id",
                        member,
                    ],
                )?;
                let text = match text_or_call(&top, kind)?.0 {
                    Down::TextDelta { text, .. }
                    | Down::TextDone { text, .. }
                    | Down::TranscriptDelta {
                        text: Some(text), ..
                    }
                    | Down::TranscriptDone { text, .. } => text,
                    _ => return None,
                };
                let part = self
                    .hold(item_id()?, bytes)?
                    .parts
                    .entry(index()?)
                    .or_default();
                if delta {
                    part.delta.push_str(text);
                } else {
                    part.complete(text)?;
                }
                return Some(out);
            }
            "response.function_call_arguments.delta" | "response.function_call_arguments.done" => {
                let delta = kind.ends_with(".delta");
                let member = if delta { "delta" } else { "arguments" };
                fields(
                    &top,
                    &[
                        "type",
                        "event_id",
                        "response_id",
                        "output_index",
                        "item_id",
                        "call_id",
                        "name",
                        member,
                    ],
                )?;
                let id = item_id()?;
                let held = self.hold(id, bytes)?;
                let Down::ToolCall { call, .. } = text_or_call(&top, kind)?.0 else {
                    return None;
                };
                held.function(call.name, Some(call.call_id?))?;
                if !held.parts.is_empty() {
                    return None;
                }
                let args = call.arguments?;
                if delta {
                    held.arguments.delta.push_str(args);
                } else {
                    held.arguments.complete(args)?;
                    if let Some(name) = held.function.as_deref() {
                        let call = ToolCall {
                            call_id: held.call_id.as_deref(),
                            name: Some(name),
                            arguments: Some(args),
                            structured_arguments: None,
                            done: true,
                        };
                        out.facts.call(&call)?;
                        out.checkpoint = true;
                        let held = self.pending.remove(id)?;
                        self.bytes -= held.bytes;
                        out.frames = held.frames;
                    }
                }
                return Some(out);
            }
            "response.created" | "response.done" => {
                fields(&top, &["type", "event_id", "response"])?;
                let response = top.get("response")?;
                fields(
                    response,
                    &[
                        "audio",
                        "conversation_id",
                        "id",
                        "max_output_tokens",
                        "metadata",
                        "object",
                        "output",
                        "output_modalities",
                        "modalities",
                        "status",
                        "status_details",
                        "usage",
                        "voice",
                        "output_audio_format",
                        "temperature",
                    ],
                )?;
                if let Some(output) = response.get("output") {
                    let Lite::Arr(items) = output else {
                        return None;
                    };
                    for node in *items {
                        let item = known_item(node, &arena, true)?;
                        out.facts.item(&item)?;
                        if let Some(mut held) = item.id.and_then(|id| self.pending.remove(id)) {
                            held.snapshot(&item, true)?;
                            self.bytes -= held.bytes;
                            out.frames.append(&mut held.frames);
                        }
                        out.checkpoint = true;
                    }
                }
                if kind == "response.done" && self.incomplete() {
                    return None;
                }
                out.facts.text("control", kind)?;
                if let Some(details) = response.get("status_details") {
                    control_text(details, &mut out.facts)?;
                }
            }
            "session.created"
            | "session.updated"
            | "conversation.created"
            | "error"
            | "input_audio_buffer.speech_started"
            | "input_audio_buffer.speech_stopped"
            | "input_audio_buffer.committed"
            | "input_audio_buffer.cleared"
            | "conversation.item.truncated"
            | "conversation.item.deleted"
            | "response.output_audio.done"
            | "response.audio.done"
            | "output_audio_buffer.started"
            | "output_audio_buffer.stopped"
            | "output_audio_buffer.cleared"
            | "conversation.item.input_audio_transcription.delta"
            | "conversation.item.input_audio_transcription.completed" => {
                control_text(&top, &mut out.facts)?;
            }
            _ => return None,
        }
        out.frames.push(bytes.to_vec());
        Some(out)
    }
}
