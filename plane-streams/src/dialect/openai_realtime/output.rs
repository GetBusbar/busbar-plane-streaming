// SPDX-License-Identifier: Apache-2.0

use super::openai_realtime::read::{output_item, text_or_call};
use super::output::{control_text, fields, unique, Delivery, LIMIT};
use crate::codec::ir::codec::peek::{reset_frame_arena, Lite};
use crate::ir::event::{Down, Field, Item, Part, ToolCall, ToolResult};
use bumpalo::Bump;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

const COMPLETED_AUDIO_LIMIT: usize = 64 * 1024;
const COMPLETED_CALL_LIMIT: usize = 64 * 1024;

#[derive(Debug, Default)]
pub(crate) struct Items {
    pending: BTreeMap<String, Held>,
    /// Final audio part transcripts keyed by `item_id` for items completed via
    /// `conversation.item.done` / `response.output_item.done` whose snapshot may be re-sent in a
    /// subsequent completion or `response.done` with an omitted/null audio transcript. Bounded
    /// separately from `self.bytes` so delivered items never starve the pending-frame budget.
    completed: BTreeMap<String, CompletedAudio>,
    /// Item IDs of completed audio grouped by `response_id` for O(k) cleanup on `response.done`.
    completed_responses: BTreeMap<Option<Arc<str>>, BTreeSet<String>>,
    completed_bytes: usize,
    /// Completed function call identity and arguments keyed by `item_id`, retained through
    /// `response.done` so subsequent snapshots cannot contradict delivered calls.
    completed_calls: BTreeMap<String, CompletedCall>,
    /// Item IDs of completed function calls grouped by `response_id` for O(k) cleanup on
    /// `response.done`.
    completed_call_responses: BTreeMap<Option<Arc<str>>, BTreeSet<String>>,
    completed_call_bytes: usize,
    input: BTreeMap<(String, u64), InputTranscript>,
    bytes: usize,
    /// Pending items bound to no response yet.
    unbound: usize,
    /// Pending items per response they are bound to (no zero entry is kept).
    responses: BTreeMap<String, usize>,
    /// The arena every frame is read in, reset for each read.
    arena: Bump,
    /// The arena a held frame is read again in.
    scratch: Bump,
}

#[derive(Debug)]
struct CompletedAudio {
    response: Option<Arc<str>>,
    text: String,
    ranges: Vec<Option<(usize, usize)>>,
}

#[derive(Debug)]
struct CompletedCall {
    response: Option<Arc<str>>,
    call_id: Option<String>,
    name: String,
    arguments: String,
}

impl CompletedCall {
    fn matches(&self, call: &ToolCall<'_>) -> bool {
        call.name == Some(self.name.as_str())
            && call.arguments == Some(self.arguments.as_str())
            && call.call_id == self.call_id.as_deref()
    }
}

#[derive(Debug, Default)]
struct InputTranscript {
    text: String,
    frames: Vec<Vec<u8>>,
    bytes: usize,
}

#[derive(Debug, Default)]
struct Held {
    response: Option<String>,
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
    // added and done events can themselves contain text independently of the deltas. Every
    // snapshot must be a prefix of the final text: they are kept as the longest one seen, and
    // whether two seen were incompatible (neither a prefix of the other).
    longest: String,
    incompatible: bool,
    final_text: Option<String>,
    audio: bool,
}

impl Partial {
    fn complete(&mut self, text: &str) -> Option<()> {
        if !self.agrees(text) {
            return None;
        }
        self.final_text = Some(String::from(text));
        Some(())
    }

    /// Reconcile a completion whose transcript was omitted or null against the
    /// transcript already observed for this part, returning the observed transcript.
    ///
    /// If audio was emitted on this part and no non-empty transcript has been
    /// observed, refuse (fail closed) so unscreenable audio is never accepted.
    fn complete_omitted(&self) -> Option<&str> {
        if self.incompatible {
            return None;
        }
        let observed = if let Some(final_text) = self.final_text.as_deref() {
            if !self.agrees(final_text) {
                return None;
            }
            final_text
        } else if self.delta.starts_with(self.longest.as_str()) {
            self.delta.as_str()
        } else if self.longest.starts_with(self.delta.as_str()) {
            self.longest.as_str()
        } else {
            return None;
        };
        if self.audio && observed.trim().is_empty() {
            return None;
        }
        Some(observed)
    }

    /// Reconcile a terminal item snapshot (`response.output_item.done` / `response.done`) whose
    /// audio `transcript` was omitted or null. Requires a previously observed, non-empty
    /// transcript so a standalone completed item with no observed transcript still fails closed.
    fn reconcile_omitted_item(&self) -> Option<&str> {
        let observed = self.complete_omitted()?;
        if observed.trim().is_empty() {
            return None;
        }
        Some(observed)
    }

    /// A snapshot of the text so far.
    fn snapshot(&mut self, text: &str) {
        if self.longest.starts_with(text) {
            return;
        }
        if text.starts_with(self.longest.as_str()) {
            self.longest.clear();
            self.longest.push_str(text);
        } else {
            self.incompatible = true;
        }
    }

    fn agrees(&self, whole: &str) -> bool {
        whole.starts_with(&self.delta)
            && !self.incompatible
            && whole.starts_with(self.longest.as_str())
            && self.final_text.as_deref().is_none_or(|s| s == whole)
    }
}

/// One pending item fewer bound to `response` (`None`: to no response), in the counts.
fn count_released(
    unbound: &mut usize,
    responses: &mut BTreeMap<String, usize>,
    response: Option<&str>,
) {
    let Some(response) = response else {
        *unbound = unbound.saturating_sub(1);
        return;
    };
    let last = match responses.get_mut(response) {
        Some(count) => {
            *count = count.saturating_sub(1);
            *count == 0
        }
        None => false,
    };
    if last {
        responses.remove(response);
    }
}

fn string<'a>(node: &'a Lite<'_>, name: &str) -> Option<&'a str> {
    match node.get(name)? {
        Lite::Str(s) => Some(s.as_ref()),
        _ => None,
    }
}

fn known_item<'f>(
    node: &'f Lite<'f>,
    arena: &'f Bump,
    done: bool,
) -> Option<(Item<'f>, &'f [bool])> {
    if ["id", "role", "object", "status", "call_id", "name"]
        .iter()
        .any(|key| node.get(key).is_some_and(|v| !matches!(v, Lite::Str(_))))
    {
        return None;
    }
    match string(node, "type")? {
        "message" => {
            fields(node, &["id", "object", "type", "role", "status", "content"])?;
            let Lite::Arr(content) = node.get("content")? else {
                return None;
            };
            let mut parts = bumpalo::collections::Vec::new_in(arena);
            let mut omitted = bumpalo::collections::Vec::with_capacity_in(content.len(), arena);
            for part in *content {
                let kind = string(part, "type")?;
                let text = part_text(part)?;
                omitted.push(text.is_none());
                parts.push(Part::Text {
                    text: text.unwrap_or(""),
                    kind,
                });
            }
            Some((
                Item {
                    id: string(node, "id"),
                    role: string(node, "role"),
                    parts: parts.into_bump_slice(),
                    previous_id: Field::Absent,
                },
                omitted.into_bump_slice(),
            ))
        }
        "function_call" => {
            fields(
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
            )?;
            Some((output_item(node, arena, done)?, &[]))
        }
        _ => None,
    }
}

/// Replace omitted audio-part transcripts in `item` with their reconciled observed text.
fn fill_omitted<'f>(
    item: &mut Item<'f>,
    omitted: &[bool],
    resolved: &[Option<&'f str>],
    arena: &'f Bump,
) -> Option<()> {
    if !omitted.iter().any(|&o| o) {
        return Some(());
    }
    let mut parts = bumpalo::collections::Vec::with_capacity_in(item.parts.len(), arena);
    for (index, part) in item.parts.iter().enumerate() {
        let Part::Text { text, kind } = part else {
            return None;
        };
        if omitted.get(index).copied().unwrap_or(false) {
            let reconciled = resolved.get(index).copied().flatten()?;
            parts.push(Part::Text {
                text: reconciled,
                kind,
            });
        } else {
            parts.push(Part::Text { text, kind });
        }
    }
    item.parts = parts.into_bump_slice();
    Some(())
}

/// A completed function call the provider cut short (a barge-in, a token limit): its arguments
/// stop mid-document, so there is no call for the caller to run.
fn cut_call<'a, 'f>(node: &Lite<'_>, item: &'a Item<'f>) -> Option<&'a ToolCall<'f>> {
    let [Part::ToolCall(call)] = item.parts else {
        return None;
    };
    (string(node, "status") == Some("incomplete") && !call.arguments.is_some_and(is_json))
        .then_some(call)
}

fn is_json(text: &str) -> bool {
    serde_json::from_str::<serde::de::IgnoredAny>(text).is_ok()
}

/// Take the item `id` out of its response's completed items, keeping no empty set.
fn unlist(
    groups: &mut BTreeMap<Option<Arc<str>>, BTreeSet<String>>,
    response: &Option<Arc<str>>,
    id: &str,
) {
    if let Some(ids) = groups.get_mut(response) {
        ids.remove(id);
        if ids.is_empty() {
            groups.remove(response);
        }
    }
}

fn completed_entry_cost(item_id: &str, entry: &CompletedAudio) -> usize {
    entry.response.as_deref().map_or(0, str::len)
        + item_id.len()
        + std::mem::size_of_val(entry.ranges.as_slice())
        + entry.text.len()
}

fn completed_call_cost(item_id: &str, entry: &CompletedCall) -> usize {
    entry.response.as_deref().map_or(0, str::len)
        + item_id.len()
        + entry.call_id.as_deref().map_or(0, str::len)
        + entry.name.len()
        + entry.arguments.len()
}

/// Extract a content part's text/transcript.
///
/// Returns `None` for malformed or disallowed parts (including non-null inline
/// audio payloads), `Some(None)` for audio parts whose `transcript` is omitted
/// or `null`, and `Some(Some(s))` when an explicit string (including `""`) is
/// present.
fn part_text<'a>(part: &'a Lite<'_>) -> Option<Option<&'a str>> {
    match string(part, "type")? {
        "text" | "output_text" => {
            fields(part, &["type", "text"])?;
            Some(Some(string(part, "text")?))
        }
        "refusal" => {
            fields(part, &["type", "refusal"])?;
            Some(Some(string(part, "refusal")?))
        }
        "audio" | "output_audio" => {
            fields(part, &["type", "transcript", "audio"])?;
            if !matches!(part.get("audio"), None | Some(Lite::Null)) {
                return None;
            }
            match part.get("transcript") {
                None | Some(Lite::Null) => Some(None),
                Some(Lite::Str(s)) => Some(Some(s.as_ref())),
                _ => None,
            }
        }
        _ => None,
    }
}

// A conversation echo is a completed caller-authored item. Realtime need not
// send a subsequent response.output_item.done for it.
fn history_item<'f>(node: &'f Lite<'f>, arena: &'f Bump) -> Option<(Item<'f>, bool)> {
    let mut parts = bumpalo::collections::Vec::new_in(arena);
    let mut unread = false;
    let role = string(node, "role");
    match string(node, "type")? {
        "message" if matches!(role, Some("system" | "user")) => {
            fields(node, &["type", "id", "object", "status", "role", "content"])?;
            let Lite::Arr(content) = node.get("content")? else {
                return None;
            };
            for part in *content {
                let kind = string(part, "type")?;
                let text = match kind {
                    "input_text" => {
                        fields(part, &["type", "text"])?;
                        string(part, "text")?
                    }
                    "input_audio" if role == Some("user") => {
                        fields(part, &["type", "audio", "transcript"])?;
                        if part.get("audio").is_some() {
                            crate::codec::ir::codec::peek::base64_len(string(part, "audio")?)?;
                            unread = true;
                        }
                        match part.get("transcript") {
                            None | Some(Lite::Null) => "",
                            _ => string(part, "transcript")?,
                        }
                    }
                    // The caller's own image: no text policy reads it, like its audio.
                    "input_image" if role == Some("user") => {
                        fields(part, &["type", "image_url", "detail"])?;
                        if part.get("detail").is_some() {
                            string(part, "detail")?;
                        }
                        unread = true;
                        match part.get("image_url") {
                            None | Some(Lite::Null) => "",
                            // Inline bytes are no text; a link is.
                            _ => Some(string(part, "image_url")?)
                                .filter(|url| !url.starts_with("data:"))
                                .unwrap_or_default(),
                        }
                    }
                    _ => return None,
                };
                parts.push(Part::Text { text, kind });
            }
        }
        "function_call_output" => {
            fields(
                node,
                &["type", "id", "object", "status", "call_id", "output"],
            )?;
            parts.push(Part::ToolResult(ToolResult {
                call_id: string(node, "call_id")?,
                name: None,
                output: Some(string(node, "output")?),
                structured_output: None,
            }));
        }
        _ => return None,
    }
    for key in ["status", "object"] {
        if node.get(key).is_some() {
            string(node, key)?;
        }
    }
    Some((
        Item {
            id: Some(string(node, "id")?),
            role,
            parts: parts.into_bump_slice(),
            previous_id: Field::Absent,
        },
        unread,
    ))
}

impl Held {
    /// Bind the item to `response`. `Some(true)` when this binds it first; `None` when it is
    /// bound to another.
    fn bind_response(&mut self, response: Option<&str>) -> Option<bool> {
        let Some(id) = response else {
            return Some(false);
        };
        match self.response.as_deref() {
            Some(old) if old != id => None,
            Some(_) => Some(false),
            None => {
                self.response = Some(String::from(id));
                Some(true)
            }
        }
    }

    fn function(&mut self, name: Option<&str>, id: Option<&str>) -> Option<()> {
        if let Some(name) = name {
            if self.function.as_deref().is_some_and(|old| old != name) {
                return None;
            }
            if self.function.is_none() {
                self.function = Some(String::from(name));
            }
        }
        if let Some(id) = id {
            if self.call_id.as_deref().is_some_and(|old| old != id) {
                return None;
            }
            if self.call_id.is_none() {
                self.call_id = Some(String::from(id));
            }
        }
        Some(())
    }

    fn snapshot<'f>(
        &mut self,
        item: &Item<'_>,
        omitted: &[bool],
        done: bool,
        arena: &'f Bump,
    ) -> Option<&'f [Option<&'f str>]> {
        let mut resolved: bumpalo::collections::Vec<'f, Option<&'f str>> =
            bumpalo::collections::Vec::new_in(arena);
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
                    self.arguments.snapshot(args);
                }
            }
            parts => {
                if self.function.is_some()
                    || self.call_id.is_some()
                    || !self.arguments.delta.is_empty()
                {
                    return None;
                }
                resolved.resize(parts.len(), None);
                for (index, part) in parts.iter().enumerate() {
                    let Part::Text { text, kind } = part else {
                        return None;
                    };
                    let is_omitted = omitted.get(index).copied().unwrap_or(false);
                    let state = self.parts.entry(u64::try_from(index).ok()?).or_default();
                    if done {
                        if is_omitted {
                            if !matches!(*kind, "audio" | "output_audio") {
                                return None;
                            }
                            let observed = state.reconcile_omitted_item()?;
                            resolved[index] = Some(arena.alloc_str(observed));
                        } else if !state.agrees(text)
                            || (state.audio
                                && (text.trim().is_empty()
                                    || !matches!(*kind, "audio" | "output_audio")))
                        {
                            return None;
                        }
                    } else if !is_omitted {
                        state.snapshot(text);
                    }
                }
                // The parts are keyed in order: past the end exactly when the greatest key is.
                if done
                    && self
                        .parts
                        .last_key_value()
                        .is_some_and(|(index, _)| *index >= parts.len() as u64)
                {
                    return None;
                }
            }
        }
        Some(resolved.into_bump_slice())
    }
}

impl Items {
    pub(crate) fn incomplete(&self) -> bool {
        !self.pending.is_empty() || !self.input.is_empty()
    }

    fn hold(
        &mut self,
        id: &str,
        response: Option<&str>,
        bytes: &[u8],
        out: &mut Delivery,
    ) -> Option<&mut Held> {
        self.hold_frame(id, response, bytes, Some(out))
    }

    /// Hold the item `id` for the frame `bytes`; the frame is kept with it (in a buffer of `out`'s)
    /// only when `keep` is given.
    fn hold_frame(
        &mut self,
        id: &str,
        response: Option<&str>,
        bytes: &[u8],
        keep: Option<&mut Delivery>,
    ) -> Option<&mut Held> {
        self.bytes = self.bytes.checked_add(bytes.len())?;
        if self.bytes > LIMIT || id.is_empty() {
            return None;
        }
        if !self.pending.contains_key(id) {
            self.unbound += 1;
        }
        let held = self.pending.entry(String::from(id)).or_default();
        if held.bind_response(response)? {
            self.unbound = self.unbound.saturating_sub(1);
            let response = response.unwrap_or_default();
            match self.responses.get_mut(response) {
                Some(count) => *count += 1,
                None => {
                    self.responses.insert(String::from(response), 1);
                }
            }
        }
        held.bytes += bytes.len();
        if let Some(out) = keep {
            let mut frame = out.buffer();
            frame.extend_from_slice(bytes);
            #[cfg(test)]
            crate::counts::bump(&crate::counts::GATE_FRAME_COPIES);
            held.frames.push(frame);
        }
        Some(held)
    }

    /// The completed audio kept for the item `id`. A frame that names no response, or audio that
    /// completed under none, still agrees; two different responses do not.
    fn completed_audio(&self, response: Option<&str>, id: &str) -> Option<&CompletedAudio> {
        self.completed.get(id).filter(|entry| {
            response.is_none() || entry.response.is_none() || entry.response.as_deref() == response
        })
    }

    fn take_completed(&mut self, id: &str) -> Option<CompletedAudio> {
        let entry = self.completed.remove(id)?;
        let cost = completed_entry_cost(id, &entry);
        self.completed_bytes = self.completed_bytes.saturating_sub(cost);
        unlist(&mut self.completed_responses, &entry.response, id);
        Some(entry)
    }

    fn drain_completed_audio(&mut self, response: Option<&str>) {
        let key = response.map(Arc::<str>::from);
        if let Some(ids) = self.completed_responses.remove(&key) {
            for item_id in ids {
                if self
                    .completed
                    .get(&item_id)
                    .is_some_and(|entry| entry.response.as_deref() == response)
                {
                    self.take_completed(&item_id);
                }
            }
        }
    }

    fn take_completed_call(&mut self, id: &str) -> Option<CompletedCall> {
        let entry = self.completed_calls.remove(id)?;
        let cost = completed_call_cost(id, &entry);
        self.completed_call_bytes = self.completed_call_bytes.saturating_sub(cost);
        unlist(&mut self.completed_call_responses, &entry.response, id);
        Some(entry)
    }

    fn record_completed_call(
        &mut self,
        response: Option<&str>,
        id: &str,
        call_id: Option<String>,
        name: &str,
        arguments: &str,
    ) -> Option<()> {
        self.take_completed_call(id);
        let resp_arc = response.map(Arc::<str>::from);
        let entry = CompletedCall {
            response: resp_arc.as_ref().map(Arc::clone),
            call_id,
            name: String::from(name),
            arguments: String::from(arguments),
        };
        let cost = completed_call_cost(id, &entry);
        if self.completed_call_bytes.saturating_add(cost) > COMPLETED_CALL_LIMIT {
            // Calls bound to no response make room for this one.
            self.drain_completed_calls(None);
            if self.completed_call_bytes.saturating_add(cost) > COMPLETED_CALL_LIMIT {
                return None;
            }
        }
        self.completed_call_bytes += cost;
        self.completed_calls.insert(String::from(id), entry);
        self.completed_call_responses
            .entry(resp_arc)
            .or_default()
            .insert(String::from(id));
        Some(())
    }

    fn has_completed_call(&self, id: &str) -> bool {
        self.completed_calls.contains_key(id)
    }

    fn reconcile_completed_call(
        &self,
        response: Option<&str>,
        id: &str,
        call: &ToolCall<'_>,
    ) -> Option<bool> {
        let Some(prev) = self.completed_calls.get(id) else {
            return Some(false);
        };
        if response.is_some() && prev.response.is_some() && prev.response.as_deref() != response {
            return None;
        }
        if !prev.matches(call) {
            return None;
        }
        Some(true)
    }

    fn drain_completed_calls(&mut self, response: Option<&str>) {
        let key = response.map(Arc::<str>::from);
        if let Some(ids) = self.completed_call_responses.remove(&key) {
            for item_id in ids {
                if self
                    .completed_calls
                    .get(&item_id)
                    .is_some_and(|entry| entry.response.as_deref() == response)
                {
                    self.take_completed_call(&item_id);
                }
            }
        }
    }

    fn reconcile_completed_audio<'f>(
        &self,
        response: Option<&str>,
        id: &str,
        item: &Item<'f>,
        omitted: &[bool],
        arena: &'f Bump,
    ) -> Option<&'f [Option<&'f str>]> {
        let prev = self.completed_audio(response, id)?;
        if prev.ranges.len() != item.parts.len() {
            return None;
        }
        let mut resolved: bumpalo::collections::Vec<'_, Option<&str>> =
            bumpalo::collections::Vec::with_capacity_in(prev.ranges.len(), arena);
        for (index, part) in item.parts.iter().enumerate() {
            let Part::Text { text, kind } = part else {
                return None;
            };
            if omitted.get(index).copied().unwrap_or(false) {
                if !matches!(*kind, "audio" | "output_audio") {
                    return None;
                }
                let (start, end) = (*prev.ranges.get(index)?)?;
                let cached = prev.text.get(start..end)?;
                if cached.trim().is_empty() {
                    return None;
                }
                resolved.push(Some(arena.alloc_str(cached)));
            } else {
                if (*prev.ranges.get(index)?)
                    .is_some_and(|(start, end)| prev.text.get(start..end) != Some(*text))
                {
                    return None;
                }
                resolved.push(None);
            }
        }
        Some(resolved.into_bump_slice())
    }

    fn project_held_obfuscation(&mut self, frames: &[Vec<u8>], out: &mut Delivery) -> Option<()> {
        for frame in frames {
            self.scratch.reset();
            let old = Lite::read_in(frame, &self.scratch)?;
            if let Some(obfuscation) = old.get("obfuscation") {
                control_text(obfuscation, &mut out.facts)?;
            }
        }
        Some(())
    }

    /// Take the pending item `id` out, released from the response counts.
    fn release(&mut self, id: &str) -> Option<Held> {
        let held = self.pending.remove(id)?;
        count_released(
            &mut self.unbound,
            &mut self.responses,
            held.response.as_deref(),
        );
        Some(held)
    }

    pub(crate) fn read(&mut self, bytes: &[u8], out: &mut Delivery) -> Option<()> {
        let mut arena = std::mem::take(&mut self.arena);
        reset_frame_arena(&mut arena);
        let read = self.read_in(bytes, &arena, out);
        self.arena = arena;
        read
    }

    /// Read the frame `bytes` in `arena`, the gate's own.
    fn read_in(&mut self, bytes: &[u8], arena: &Bump, out: &mut Delivery) -> Option<()> {
        let top = Lite::read_in(bytes, arena)?;
        if !unique(&top) {
            return None;
        }
        // A nested payload cannot masquerade as correlation or a position on an
        // otherwise readable frame.
        if ["event_id", "response_id", "item_id", "call_id", "name"]
            .iter()
            .any(|k| top.get(k).is_some_and(|v| !matches!(v, Lite::Str(_))))
            || ["content_index", "output_index"].iter().any(|k| {
                top.get(k).is_some_and(|v| {
                    !matches!(v, Lite::Num(_)) || v.as_number().and_then(|n| n.0).is_none()
                })
            })
            || top
                .get("previous_item_id")
                .is_some_and(|v| !matches!(v, Lite::Null | Lite::Str(_)))
        {
            return None;
        }
        let kind = string(&top, "type")?;
        let item_id = || string(&top, "item_id");
        let response_id = string(&top, "response_id");
        let index = || match top.get("content_index") {
            Some(v) => v.as_number()?.0,
            None => Some(0),
        };
        match kind {
            "rate_limits.updated" => return Some(()),
            "conversation.item.input_audio_transcription.delta"
            | "conversation.item.input_audio_transcription.completed" => {
                let delta = kind.ends_with(".delta");
                let allowed: &[&str] = if delta {
                    &[
                        "type",
                        "event_id",
                        "item_id",
                        "content_index",
                        "delta",
                        "logprobs",
                    ]
                } else {
                    &[
                        "type",
                        "event_id",
                        "item_id",
                        "content_index",
                        "transcript",
                        "languages",
                        "logprobs",
                        "usage",
                    ]
                };
                fields(&top, allowed)?;
                let key = (String::from(item_id()?), index()?);
                let text = match text_or_call(&top, kind)?.0 {
                    Down::TranscriptDelta {
                        text: Some(text), ..
                    }
                    | Down::TranscriptDone { text, .. } => text,
                    _ => return None,
                };
                if delta {
                    self.bytes = self.bytes.checked_add(bytes.len())?;
                    if self.bytes > LIMIT {
                        return None;
                    }
                    let held = self.input.entry(key).or_default();
                    held.text.push_str(text);
                    let mut frame = out.buffer();
                    frame.extend_from_slice(bytes);
                    #[cfg(test)]
                    crate::counts::bump(&crate::counts::GATE_FRAME_COPIES);
                    held.frames.push(frame);
                    held.bytes += bytes.len();
                    return Some(());
                }
                if let Some(mut held) = self.input.remove(&key) {
                    if !text.starts_with(&held.text) {
                        return None;
                    }
                    self.bytes -= held.bytes;
                    out.frames.append(&mut held.frames);
                    for frame in &out.frames {
                        self.scratch.reset();
                        let old = Lite::read_in(frame, &self.scratch)?;
                        if let Some(logs) = old.get("logprobs") {
                            control_text(logs, &mut out.facts)?;
                        }
                    }
                }
                for name in ["languages", "logprobs", "usage"] {
                    if let Some(value) = top.get(name) {
                        control_text(value, &mut out.facts)?;
                    }
                }
                out.facts.text("input_transcript", text)?;
            }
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
                if kind.starts_with("conversation.")
                    && (matches!(string(node, "role"), Some("system" | "user"))
                        || string(node, "type") == Some("function_call_output"))
                {
                    if self.pending.contains_key(id) {
                        return None;
                    }
                    let (item, unread) = history_item(node, arena)?;
                    out.facts.item(&item)?;
                    out.unread = unread;
                    out.current = true;
                    return Some(());
                }
                // An item created already completed is history: no later event completes it.
                let done = kind.ends_with(".done")
                    || kind.ends_with(".retrieved")
                    || (kind == "conversation.item.created"
                        && string(node, "status") == Some("completed")
                        && !self.pending.contains_key(id));
                let (mut item, omitted) = known_item(node, arena, done)?;
                if done && !self.pending.contains_key(id) {
                    if let [Part::ToolCall(call)] = item.parts {
                        if self.reconcile_completed_call(response_id, id, call)? {
                            out.facts.item(&item)?;
                            out.checkpoint = true;
                            out.current = true;
                            return Some(());
                        }
                    } else if omitted.iter().any(|&o| o) {
                        let resolved =
                            self.reconcile_completed_audio(response_id, id, &item, omitted, arena)?;
                        fill_omitted(&mut item, omitted, resolved, arena)?;
                        out.facts.item(&item)?;
                        out.checkpoint = true;
                        out.current = true;
                        return Some(());
                    }
                }
                // The frame that completes its item is delivered as it arrived, not held.
                let held = self.hold_frame(id, response_id, bytes, (!done).then_some(&mut *out))?;
                let resolved = held.snapshot(&item, omitted, done, arena)?;
                if done && cut_call(node, &item).is_some() {
                    // No call came of it: the frames held for it are never delivered.
                    let held = self.release(id)?;
                    self.bytes -= held.bytes;
                    return Some(());
                }
                if done {
                    fill_omitted(&mut item, omitted, resolved, arena)?;
                    out.facts.item(&item)?;
                    out.checkpoint = true;
                    let mut held = self.release(id)?;
                    self.bytes -= held.bytes;
                    self.project_held_obfuscation(&held.frames, out)?;
                    if let [Part::ToolCall(call)] = item.parts {
                        if let (Some(name), Some(args)) = (call.name, call.arguments) {
                            self.record_completed_call(
                                held.response.as_deref(),
                                id,
                                call.call_id.map(String::from),
                                name,
                                args,
                            )?;
                        }
                    }
                    let mut has_audio = false;
                    let mut text_bytes = 0usize;
                    for p in item.parts {
                        if let Part::Text { text, kind } = p {
                            if matches!(*kind, "audio" | "output_audio") {
                                has_audio = true;
                                text_bytes += text.len();
                            }
                        }
                    }
                    // A newer snapshot supersedes the old transcript even if it cannot be cached.
                    let previous = self.take_completed(id);
                    if has_audio {
                        // A frame that names no response leaves the item under the one it had.
                        let response = held
                            .response
                            .as_deref()
                            .map(Arc::<str>::from)
                            .or_else(|| previous.and_then(|entry| entry.response));
                        let cost = response.as_deref().map_or(0, str::len)
                            + id.len()
                            + item.parts.len() * std::mem::size_of::<Option<(usize, usize)>>()
                            + text_bytes;
                        if self.completed_bytes.saturating_add(cost) > COMPLETED_AUDIO_LIMIT {
                            // Items bound to no response make room for this one.
                            self.drain_completed_audio(None);
                        }
                        if self.completed_bytes.saturating_add(cost) <= COMPLETED_AUDIO_LIMIT {
                            let mut entry = CompletedAudio {
                                response: response.as_ref().map(Arc::clone),
                                text: String::with_capacity(text_bytes),
                                ranges: Vec::with_capacity(item.parts.len()),
                            };
                            for p in item.parts {
                                if let Part::Text { text, kind } = p {
                                    if matches!(*kind, "audio" | "output_audio") {
                                        let start = entry.text.len();
                                        entry.text.push_str(text);
                                        entry.ranges.push(Some((start, entry.text.len())));
                                        continue;
                                    }
                                }
                                entry.ranges.push(None);
                            }
                            self.completed_bytes += cost;
                            self.completed_responses
                                .entry(response)
                                .or_default()
                                .insert(String::from(id));
                            self.completed.insert(String::from(id), entry);
                        }
                    }
                    out.frames.append(&mut held.frames);
                    out.current = true;
                }
                return Some(());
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
                    self.pending.entry(String::from(id)).or_default().bytes = id.len() + 1;
                    self.unbound += 1;
                }
                let held = self.pending.get_mut(id)?;
                if held.response.is_none() {
                    let size = response_id.map_or(0, str::len);
                    self.bytes = self.bytes.checked_add(size)?;
                    held.bytes += size;
                    if self.bytes > LIMIT {
                        return None;
                    }
                }
                if held.bind_response(response_id)? {
                    self.unbound = self.unbound.saturating_sub(1);
                    let response = response_id.unwrap_or_default();
                    match self.responses.get_mut(response) {
                        Some(count) => *count += 1,
                        None => {
                            self.responses.insert(String::from(response), 1);
                        }
                    }
                }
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
                    .hold(item_id()?, response_id, bytes, out)?
                    .parts
                    .entry(index()?)
                    .or_default();
                if kind.ends_with(".done") {
                    match part {
                        Some(text) => state.complete(text)?,
                        None => {
                            state.complete_omitted()?;
                        }
                    }
                } else if let Some(text) = part {
                    state.snapshot(text);
                }
                return Some(());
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
                if delta {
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
                            "obfuscation",
                        ],
                    )?;
                    if top
                        .get("obfuscation")
                        .is_some_and(|v| !matches!(v, Lite::Str(_)))
                    {
                        return None;
                    }
                } else {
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
                }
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
                    .hold(item_id()?, response_id, bytes, out)?
                    .parts
                    .entry(index()?)
                    .or_default();
                if delta {
                    part.delta.push_str(text);
                } else {
                    part.complete(text)?;
                }
                return Some(());
            }
            "response.function_call_arguments.delta" | "response.function_call_arguments.done" => {
                let delta = kind.ends_with(".delta");
                let member = if delta { "delta" } else { "arguments" };
                if delta {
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
                            "obfuscation",
                        ],
                    )?;
                    if top
                        .get("obfuscation")
                        .is_some_and(|v| !matches!(v, Lite::Str(_)))
                    {
                        return None;
                    }
                } else {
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
                }
                let id = item_id()?;
                if !self.pending.contains_key(id) && self.has_completed_call(id) {
                    return None;
                }
                let held = self.hold(id, response_id, bytes, out)?;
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
                    if !is_json(args) {
                        // Cut short, or malformed: the item's own status says which.
                        return Some(());
                    }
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
                        let mut held = self.release(id)?;
                        self.bytes -= held.bytes;
                        self.project_held_obfuscation(&held.frames, out)?;
                        if let Some(name) = held.function.as_deref() {
                            self.record_completed_call(
                                held.response.as_deref(),
                                id,
                                held.call_id,
                                name,
                                args,
                            )?;
                        }
                        out.frames.append(&mut held.frames);
                    }
                }
                return Some(());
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
                let closing = string(response, "id");
                if response.get("id").is_some() && closing.is_none() {
                    return None;
                }
                if let Some(output) = response.get("output") {
                    let Lite::Arr(items) = output else {
                        return None;
                    };
                    if kind == "response.created" && !items.is_empty() {
                        return None;
                    }
                    for node in *items {
                        let (mut item, omitted) = known_item(node, arena, true)?;
                        let has_omitted = omitted.iter().any(|&o| o);
                        if let Some(call) = cut_call(node, &item) {
                            if let Some(mut held) = item.id.and_then(|id| self.release(id)) {
                                held.bind_response(closing)?;
                                held.snapshot(&item, omitted, true, arena)?;
                                self.bytes -= held.bytes;
                            }
                            // The response still shows what was said of it.
                            for text in [call.name, call.arguments].into_iter().flatten() {
                                out.facts.text("argument_value", text)?;
                            }
                            out.checkpoint = true;
                            continue;
                        }
                        if let Some(mut held) = item.id.and_then(|id| self.release(id)) {
                            held.bind_response(closing)?;
                            let resolved = held.snapshot(&item, omitted, true, arena)?;
                            fill_omitted(&mut item, omitted, resolved, arena)?;
                            self.bytes -= held.bytes;
                            self.project_held_obfuscation(&held.frames, out)?;
                            out.frames.append(&mut held.frames);
                        } else if let [Part::ToolCall(call)] = item.parts {
                            if let Some(id) = item.id {
                                self.reconcile_completed_call(closing, id, call)?;
                            }
                        } else if has_omitted {
                            let id = item.id?;
                            let resolved =
                                self.reconcile_completed_audio(closing, id, &item, omitted, arena)?;
                            self.take_completed(id);
                            fill_omitted(&mut item, omitted, resolved, arena)?;
                        } else if let Some(id) = item.id {
                            if self.completed_audio(closing, id).is_some() {
                                self.take_completed(id);
                            }
                        }
                        out.facts.item(&item)?;
                        out.checkpoint = true;
                    }
                }
                // A response closes only with none of its items pending: none bound to it, and none
                // bound to no response yet (with no id, none at all).
                let open = match closing {
                    Some(id) => self.unbound > 0 || self.responses.contains_key(id),
                    None => !self.pending.is_empty(),
                };
                if kind == "response.done" && open {
                    return None;
                }
                if kind == "response.done" {
                    self.drain_completed_audio(closing);
                    self.drain_completed_calls(closing);
                    if closing.is_some() {
                        // No response closes the items bound to none: any that ends releases them.
                        self.drain_completed_audio(None);
                        self.drain_completed_calls(None);
                    }
                }
                out.facts.text("control", kind)?;
                if let Lite::Obj(members) = response {
                    for (name, value) in *members {
                        if name != "output" {
                            control_text(value, &mut out.facts)?;
                        }
                    }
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
            | "input_audio_buffer.timeout_triggered"
            | "conversation.item.truncated"
            | "conversation.item.deleted"
            | "response.output_audio.done"
            | "response.audio.done"
            | "output_audio_buffer.started"
            | "output_audio_buffer.stopped"
            | "output_audio_buffer.cleared" => {
                let payload: &[&str] = match kind {
                    "session.created" | "session.updated" => &["session"],
                    "conversation.created" => &["conversation"],
                    "error" => &["error"],
                    "input_audio_buffer.speech_started" => &["item_id", "audio_start_ms"],
                    "input_audio_buffer.speech_stopped" => &["item_id", "audio_end_ms"],
                    "input_audio_buffer.committed" => &["item_id", "previous_item_id"],
                    "input_audio_buffer.cleared" => &[],
                    "input_audio_buffer.timeout_triggered" => {
                        &["item_id", "audio_start_ms", "audio_end_ms"]
                    }
                    "conversation.item.truncated" => &["item_id", "audio_end_ms", "content_index"],
                    "conversation.item.deleted" => &["item_id"],
                    "response.output_audio.done" | "response.audio.done" => {
                        &["response_id", "item_id", "output_index", "content_index"]
                    }
                    _ => &["response_id"],
                };
                if !top
                    .keys()?
                    .all(|k| matches!(k, "type" | "event_id") || payload.contains(&k))
                {
                    return None;
                }
                for name in ["session", "conversation", "error"] {
                    if payload.contains(&name) && !matches!(top.get(name), Some(Lite::Obj(_))) {
                        return None;
                    }
                }
                control_text(&top, &mut out.facts)?;
            }
            _ => return None,
        }
        out.current = true;
        Some(())
    }
}

#[cfg(test)]
#[path = "../../tests/realtime_output_gate.rs"]
mod gate_tests;
