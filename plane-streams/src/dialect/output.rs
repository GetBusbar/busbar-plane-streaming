// SPDX-License-Identifier: Apache-2.0

//! The per-attempt output gate. Only a requested gate owns an item hold.
//! The host screens one JSON text sequence alongside all client frames in a delivery.
use super::{live_output, realtime_output};
use crate::codec::ir::codec::peek::Lite;
use crate::door::Door;
use crate::ir::event::{Item, Part, ToolCall};
use serde::Serialize;

pub(crate) const CONTENT_TYPE: &str = "streams.output+json-seq";
// The ABI maximum for one OUTPUT. Held wire and projected facts must each fit a delivery.
pub(super) const LIMIT: usize = 4 * 1024 * 1024;

#[derive(Debug)]
pub(crate) enum Gate {
    Realtime(realtime_output::Items),
    Live(live_output::Turn),
}

impl Gate {
    pub(crate) fn new(door: Door) -> Self {
        if door == Door::Gemini {
            Self::Live(Default::default())
        } else {
            Self::Realtime(Default::default())
        }
    }

    pub(crate) fn caller(&mut self, bytes: &[u8]) {
        if let Self::Live(turn) = self {
            turn.setup(bytes);
        }
    }

    pub(crate) fn read(&mut self, bytes: &[u8]) -> Option<Delivery> {
        if bytes.len() > LIMIT {
            return None;
        }
        match self {
            Self::Realtime(items) => items.read(bytes),
            Self::Live(turn) => turn.read(bytes),
        }
    }

    pub(crate) fn incomplete(&self) -> bool {
        match self {
            Self::Realtime(items) => items.incomplete(),
            Self::Live(turn) => turn.incomplete(),
        }
    }
}

#[derive(Default)]
pub(crate) struct Delivery {
    /// Frames held back earlier that this read delivers, in order.
    pub(crate) frames: Vec<Vec<u8>>,
    /// The frame just read follows `frames` as it arrived, uncopied.
    pub(crate) current: bool,
    pub(crate) facts: Document,
    pub(crate) unread: bool,
    pub(crate) checkpoint: bool,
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
}

#[derive(Default, Debug)]
pub(crate) struct Document(Vec<u8>);

impl Document {
    pub(crate) fn bytes(&self) -> &[u8] {
        &self.0
    }

    pub(super) fn record(&mut self, fact: &impl Serialize) -> Option<()> {
        self.0.push(0x1e);
        serde_json::to_writer(&mut self.0, fact).ok()?;
        self.0.push(b'\n');
        (self.0.len() <= LIMIT).then_some(())
    }

    pub(super) fn text(&mut self, kind: &str, text: &str) -> Option<()> {
        #[derive(Serialize)]
        struct Text<'a> {
            kind: &'a str,
            text: &'a str,
        }
        self.record(&Text { kind, text })
    }

    pub(super) fn call(&mut self, call: &ToolCall<'_>) -> Option<()> {
        let name = call.name.filter(|s| !s.is_empty())?;
        let arguments = match (call.arguments, call.structured_arguments) {
            (Some(s), None) => s,
            (None, Some(raw)) => std::str::from_utf8(raw.0).ok()?,
            _ => return None,
        };
        // Keep the object as JSON, including exact numeric lexemes. The hook
        // can traverse arguments by name without parsing a JSON-encoded string.
        let arena = bumpalo::Bump::new();
        let args = Lite::read_in(arguments.as_bytes(), &arena)?;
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
        let mut combined = String::new();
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
            self.text("item_text", &combined)?;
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

// Check uniqueness before a gated reader or writer chooses a member. This also
// protects coexisting and nested members in a same-dialect relay.
pub(super) fn unique(node: &Lite<'_>) -> bool {
    match node {
        Lite::Obj(members) => {
            let mut names = std::collections::BTreeSet::<&str>::new();
            members
                .iter()
                .all(|(key, value)| names.insert(key.as_ref()) && unique(value))
        }
        Lite::Arr(items) => items.iter().all(unique),
        _ => true,
    }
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

#[derive(Debug)]
pub(crate) struct SocketOutput {
    pub(crate) gate: Gate,
    fragment: Option<Vec<u8>>,
    caller_fragment: Option<Vec<u8>>,
}
impl SocketOutput {
    pub(crate) fn new(door: Door) -> Self {
        Self {
            gate: Gate::new(door),
            fragment: None,
            caller_fragment: None,
        }
    }

    pub(crate) fn incomplete(&self) -> bool {
        self.fragment.is_some() || self.gate.incomplete()
    }

    pub(crate) fn message<'a>(
        &mut self,
        bytes: &'a [u8],
        last: bool,
    ) -> Option<Option<std::borrow::Cow<'a, [u8]>>> {
        Self::assemble(&mut self.fragment, bytes, last)
    }

    pub(crate) fn caller_message<'a>(
        &mut self,
        bytes: &'a [u8],
        last: bool,
    ) -> Option<Option<std::borrow::Cow<'a, [u8]>>> {
        Self::assemble(&mut self.caller_fragment, bytes, last)
    }

    fn assemble<'a>(
        fragment: &mut Option<Vec<u8>>,
        bytes: &'a [u8],
        last: bool,
    ) -> Option<Option<std::borrow::Cow<'a, [u8]>>> {
        if fragment.is_none() && last {
            return (bytes.len() <= LIMIT).then_some(Some(std::borrow::Cow::Borrowed(bytes)));
        }
        let held = fragment.get_or_insert_with(Vec::new);
        if bytes.len() > LIMIT.saturating_sub(held.len()) {
            return None;
        }
        held.extend_from_slice(bytes);
        Some(if last {
            fragment.take().map(std::borrow::Cow::Owned)
        } else {
            None
        })
    }
}
