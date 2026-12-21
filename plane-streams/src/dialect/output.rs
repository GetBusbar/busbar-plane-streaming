// SPDX-License-Identifier: Apache-2.0

//! The per-attempt output gate. Only a requested gate owns an item hold.
//! The host screens one JSON text sequence alongside all client frames in a delivery.
//!
//! The gate owns its delivery: a read fills it and lends it until the next read, which takes its
//! frame buffers back (a bounded number of ordinary-sized ones) for the frames it builds or holds
//! next. A read that refuses its input ends the gate: every later read refuses too.
use super::{live_output, realtime_output};
use crate::codec::ir::codec::peek::{reset_frame_arena, Lite};
use crate::door::Door;
use crate::ir::event::{Item, Part, ToolCall};
use bumpalo::Bump;
use serde::Serialize;

pub(crate) const CONTENT_TYPE: &str = "streams.output+json-seq";
// The ABI maximum for one OUTPUT. Held wire and projected facts must each fit a delivery.
pub(crate) const LIMIT: usize = 4 * 1024 * 1024;
/// The most cleared frame buffers a gate keeps for reuse.
const SPARE_FRAMES: usize = 64;
/// The largest frame buffer a gate keeps for reuse; a larger one is freed after its delivery.
const RETAINED_FRAME_BYTES: usize = 64 * 1024;

#[derive(Debug)]
enum Dialect {
    Realtime(realtime_output::Items),
    Live(live_output::Turn),
}

#[derive(Debug)]
pub(crate) struct Gate {
    dialect: Dialect,
    /// The delivery the last read filled, lent until the next read reclaims it.
    retired: Delivery,
    /// A read refused its input: the gate refuses every later read.
    ended: bool,
}

impl Gate {
    pub(crate) fn new(door: Door) -> Self {
        let dialect = if door == Door::Gemini {
            Dialect::Live(Default::default())
        } else {
            Dialect::Realtime(Default::default())
        };
        Self {
            dialect,
            retired: Delivery::default(),
            ended: false,
        }
    }

    pub(crate) fn caller(&mut self, bytes: &[u8]) {
        if let Dialect::Live(turn) = &mut self.dialect {
            turn.setup(bytes, &mut self.retired);
        }
    }

    /// Read the frame `bytes`: what it delivers, lent until the next read, or `None` when the
    /// frame is refused (and with it every later frame).
    pub(crate) fn read(&mut self, bytes: &[u8]) -> Option<&Delivery> {
        self.retired.reclaim();
        if self.ended || bytes.len() > LIMIT {
            self.ended = true;
            return None;
        }
        let read = match &mut self.dialect {
            Dialect::Realtime(items) => items.read(bytes, &mut self.retired),
            Dialect::Live(turn) => turn.read(bytes, &mut self.retired),
        };
        if read.is_none() {
            self.ended = true;
            self.retired.reclaim();
            return None;
        }
        Some(&self.retired)
    }

    pub(crate) fn incomplete(&self) -> bool {
        match &self.dialect {
            Dialect::Realtime(items) => items.incomplete(),
            Dialect::Live(turn) => turn.incomplete(),
        }
    }
}

#[derive(Default, Debug)]
pub(crate) struct Delivery {
    /// Frames held back earlier that this read delivers, in order.
    pub(crate) frames: Vec<Vec<u8>>,
    /// The frame just read follows `frames` as it arrived, uncopied.
    pub(crate) current: bool,
    pub(crate) facts: Document,
    pub(crate) unread: bool,
    pub(crate) checkpoint: bool,
    /// Cleared frame buffers, kept for the next frames the gate builds or holds.
    spare: Vec<Vec<u8>>,
}

impl Delivery {
    /// The frames to deliver for the read of `input`: the held ones, then `input` itself when it
    /// is delivered as it arrived.
    pub(crate) fn each<'a>(&'a self, input: &'a [u8]) -> impl Iterator<Item = &'a [u8]> {
        self.frames
            .iter()
            .map(Vec::as_slice)
            .chain(self.current.then_some(input))
    }

    /// Whether any frame is delivered.
    pub(crate) fn delivers(&self) -> bool {
        self.current || !self.frames.is_empty()
    }

    /// An empty frame buffer: a reclaimed one where the gate kept one.
    pub(super) fn buffer(&mut self) -> Vec<u8> {
        self.spare.pop().unwrap_or_default()
    }

    /// Keep `frame`'s buffer for reuse, when it is an ordinary size and the spares have room.
    pub(super) fn recycle(&mut self, mut frame: Vec<u8>) {
        if self.spare.len() < SPARE_FRAMES && frame.capacity() <= RETAINED_FRAME_BYTES {
            frame.clear();
            self.spare.push(frame);
        }
    }

    /// Take the last read's frames back as spares and clear what it stated.
    fn reclaim(&mut self) {
        let mut frames = std::mem::take(&mut self.frames);
        for frame in frames.drain(..) {
            self.recycle(frame);
        }
        self.frames = frames;
        self.facts.clear();
        self.current = false;
        self.unread = false;
        self.checkpoint = false;
    }
}

#[derive(Default, Debug)]
pub(crate) struct Document {
    bytes: Vec<u8>,
    /// The text of an item's parts together, reused for each item.
    combined: String,
    /// Bounded scratch arena for parsing tool call arguments, reused across calls.
    pub(crate) arena: Bump,
}

impl Document {
    pub(crate) fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub(crate) fn clear(&mut self) {
        self.bytes.clear();
    }

    /// `other`'s records after this document's, when the whole still fits one OUTPUT.
    pub(crate) fn append(&mut self, other: &Document) -> Option<()> {
        if other.bytes.len() > LIMIT.saturating_sub(self.bytes.len()) {
            return None;
        }
        self.bytes.extend_from_slice(&other.bytes);
        Some(())
    }

    pub(super) fn record(&mut self, fact: &impl Serialize) -> Option<()> {
        self.bytes.push(0x1e);
        serde_json::to_writer(&mut self.bytes, fact).ok()?;
        self.bytes.push(b'\n');
        (self.bytes.len() <= LIMIT).then_some(())
    }

    pub(super) fn text(&mut self, kind: &str, text: &str) -> Option<()> {
        #[derive(Serialize)]
        struct Text<'a> {
            kind: &'a str,
            text: &'a str,
        }
        self.record(&Text { kind, text })
    }

    pub(crate) fn call(&mut self, call: &ToolCall<'_>) -> Option<()> {
        let mut arena = std::mem::take(&mut self.arena);
        reset_frame_arena(&mut arena);
        let stated = self.call_in(call, &arena);
        reset_frame_arena(&mut arena);
        self.arena = arena;
        stated
    }

    fn call_in(&mut self, call: &ToolCall<'_>, arena: &Bump) -> Option<()> {
        let name = call.name.filter(|s| !s.is_empty())?;
        let arguments = match (call.arguments, call.structured_arguments) {
            (Some(s), None) => s,
            (None, Some(raw)) => std::str::from_utf8(raw.0).ok()?,
            _ => return None,
        };
        // Keep the object as JSON, including exact numeric lexemes. The hook
        // can traverse arguments by name without parsing a JSON-encoded string.
        let args = Lite::read_in(arguments.as_bytes(), arena)?;
        if !matches!(args, Lite::Obj(_))
            || !arguments.trim_start().starts_with('{')
            || !unique(&args)
        {
            return None;
        }
        #[derive(Serialize)]
        struct Function<'a> {
            kind: &'static str,
            name: &'a str,
            arguments: &'a serde_json::value::RawValue,
        }
        self.record(&Function {
            kind: "function_call",
            name,
            arguments: serde_json::from_str(arguments).ok()?,
        })?;
        if arguments.contains('\\') {
            argument_strings(&args, self)?;
        }
        Some(())
    }

    pub(super) fn item(&mut self, item: &Item<'_>) -> Option<()> {
        // The combined text is the document's own scratch, lent out and put back on every path.
        let mut combined = std::mem::take(&mut self.combined);
        combined.clear();
        let stated = self.item_with(item, &mut combined);
        self.combined = combined;
        stated
    }

    fn item_with(&mut self, item: &Item<'_>, combined: &mut String) -> Option<()> {
        if item.parts.is_empty() {
            return self.text("item", "");
        }
        for part in item.parts {
            match part {
                Part::Text { text, kind } => {
                    if matches!(*kind, "audio" | "output_audio") && text.trim().is_empty() {
                        return None;
                    }
                    self.text(kind, text)?;
                    if item.parts.len() > 1 {
                        combined.push_str(text);
                    }
                }
                Part::ToolCall(call) => self.call(call)?,
                Part::ToolResult(result) => self.text("tool_result", result.output?)?,
                _ => return None,
            }
        }
        if !combined.is_empty() {
            self.text("item_text", combined)?;
        }
        Some(())
    }
}

// Also state decoded strings when the provider used JSON escapes. This lets a
// text-only policy see the same words as a hook that reads the argument object.
fn argument_strings(node: &Lite<'_>, facts: &mut Document) -> Option<()> {
    match node {
        Lite::Obj(members) => {
            for (name, value) in *members {
                facts.text("argument_key", name)?;
                argument_strings(value, facts)?;
            }
        }
        Lite::Arr(items) => {
            for value in *items {
                argument_strings(value, facts)?;
            }
        }
        Lite::Str(text) => facts.text("argument_value", text)?,
        _ => {}
    }
    Some(())
}

const INLINE_UNIQUE_KEYS: usize = 16;

// Check uniqueness before a gated reader or writer chooses a member. This also
// protects coexisting and nested members in a same-dialect relay.
pub(crate) fn unique(node: &Lite<'_>) -> bool {
    match node {
        Lite::Obj(members) => match members {
            [] => true,
            [(_, value)] => unique(value),
            _ if members.len() <= INLINE_UNIQUE_KEYS => unique_inline(members),
            _ => unique_spill(members),
        },
        Lite::Arr(items) => items.iter().all(unique),
        _ => true,
    }
}

fn unique_inline(members: &[(std::borrow::Cow<'_, str>, Lite<'_>)]) -> bool {
    let mut seen = [""; INLINE_UNIQUE_KEYS];
    for (i, (key, value)) in members.iter().enumerate() {
        let name = key.as_ref();
        if seen[..i].contains(&name) || !unique(value) {
            return false;
        }
        seen[i] = name;
    }
    true
}

#[inline(never)]
fn unique_spill(members: &[(std::borrow::Cow<'_, str>, Lite<'_>)]) -> bool {
    let mut names = std::collections::BTreeSet::<&str>::new();
    members
        .iter()
        .all(|(key, value)| names.insert(key.as_ref()) && unique(value))
}

pub(super) fn fields(node: &Lite<'_>, allowed: &[&str]) -> Option<()> {
    node.keys()?.all(|k| allowed.contains(&k)).then_some(())
}
// Protocol control objects can carry text (e.g. a provider error message or
// negotiated instructions). Include their decoded string values in the document.
pub(super) fn control_text(node: &Lite<'_>, facts: &mut Document) -> Option<()> {
    match node {
        Lite::Obj(members) => {
            for (_, value) in *members {
                control_text(value, facts)?;
            }
        }
        Lite::Arr(items) => {
            for value in *items {
                control_text(value, facts)?;
            }
        }
        Lite::Str(s) => facts.text("control", s)?,
        _ => {}
    }
    Some(())
}

/// The screened facts of one answer: every delivery the answer sends adds its facts here, and
/// the answer states them once, as its one OUTPUT (and OUTPUT_UNREAD), after its client records.
#[derive(Default, Debug)]
pub(crate) struct Answer {
    facts: Document,
    unread: bool,
}

impl Answer {
    /// Add what `delivery` states, when it delivers a frame. `None` (nothing added) when the
    /// answer's facts would no longer fit one OUTPUT.
    pub(crate) fn note(&mut self, delivery: &Delivery) -> Option<()> {
        if delivery.delivers() {
            self.facts.append(&delivery.facts)?;
            self.unread |= delivery.unread;
        }
        Some(())
    }

    /// Add `facts` (a last word's), screened apart from the rest. `None` as for [`Self::note`].
    pub(crate) fn note_facts(&mut self, facts: &Document) -> Option<()> {
        self.facts.append(facts)
    }

    pub(crate) fn facts(&self) -> &[u8] {
        self.facts.bytes()
    }

    pub(crate) fn unread(&self) -> bool {
        self.unread
    }

    /// Ready for the next answer.
    pub(crate) fn clear(&mut self) {
        self.facts.clear();
        self.unread = false;
    }
}

/// The last words of a closing session, held until their facts are stated: one buffer of the
/// frames, back to back, and where each ends.
#[derive(Default, Debug)]
pub(crate) struct LastWords {
    bytes: Vec<u8>,
    ends: Vec<usize>,
}

impl LastWords {
    pub(crate) fn hold(&mut self, frame: &[u8]) {
        self.bytes.extend_from_slice(frame);
        self.ends.push(self.bytes.len());
    }

    /// The held frames, in the order they were held.
    pub(crate) fn each(&self) -> impl Iterator<Item = &[u8]> {
        let mut start = 0;
        self.ends.iter().map(move |&end| {
            let frame = self.bytes.get(start..end).unwrap_or_default();
            start = end;
            frame
        })
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.ends.is_empty()
    }

    pub(crate) fn clear(&mut self) {
        self.bytes.clear();
        self.ends.clear();
    }
}

#[derive(Debug)]
pub(crate) struct SocketOutput {
    pub(crate) gate: Gate,
    /// The facts the answer being written states once.
    pub(crate) answer: Answer,
    /// A closing session's last words, held while their facts are stated.
    pub(crate) last_words: LastWords,
}

impl SocketOutput {
    pub(crate) fn new(door: Door) -> Self {
        Self {
            gate: Gate::new(door),
            answer: Answer::default(),
            last_words: LastWords::default(),
        }
    }

    /// Whether the gate holds an item still incomplete (unfinished messages are the session's
    /// message assembly's to report).
    pub(crate) fn incomplete(&self) -> bool {
        self.gate.incomplete()
    }
}
