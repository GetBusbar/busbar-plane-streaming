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
    pub(crate) frames: Vec<Vec<u8>>,
    pub(crate) facts: Document,
    pub(crate) unread: bool,
    pub(crate) checkpoint: bool,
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
        // Normalize the complete JSON argument object, including escapes, so a
        // transcript policy reads the same names and string values as a tool.
        let arena = bumpalo::Bump::new();
        let args = Lite::read_in(arguments.as_bytes(), &arena)?;
        if !unique(&args) || !matches!(args, Lite::Obj(_)) || args.as_number().is_some() {
            return None;
        }
        #[derive(Serialize)]
        struct Function<'a> {
            kind: &'static str,
            name: &'a str,
            arguments: Json<'a>,
        }
        self.record(&Function {
            kind: "function_call",
            name,
            arguments: Json(&args),
        })
    }

    pub(super) fn item(&mut self, item: &Item<'_>) -> Option<()> {
        for part in item.parts {
            match part {
                Part::Text { text, kind } => self.text(kind, text)?,
                Part::ToolCall(call) => self.call(call)?,
                _ => return None,
            }
        }
        Some(())
    }
}

/// Serialize the decoded, borrowed tree. Arbitrary precision numbers retain
/// their original digits through the same Number adapter used by the reader.
#[derive(Clone, Copy)]
struct Json<'a>(&'a Lite<'a>);
impl Serialize for Json<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::{SerializeMap, SerializeSeq};
        match self.0 {
            Lite::Null => serializer.serialize_unit(),
            Lite::Bool(b) => serializer.serialize_bool(*b),
            Lite::Str(s) => serializer.serialize_str(s),
            Lite::Num(n) => n.serialize(serializer),
            Lite::Arr(items) => {
                let mut array = serializer.serialize_seq(Some(items.len()))?;
                for value in *items {
                    array.serialize_element(&Json(value))?;
                }
                array.end()
            }
            Lite::Obj(members) => {
                let mut object = serializer.serialize_map(Some(members.len()))?;
                for (key, value) in *members {
                    object.serialize_entry(key, &Json(value))?;
                }
                object.end()
            }
        }
    }
}

// Check uniqueness before a gated reader or writer chooses a member. This also
// protects coexisting and nested members in a same-dialect relay.
pub(super) fn unique(node: &Lite<'_>) -> bool {
    match node {
        Lite::Obj(members) => members
            .iter()
            .all(|(k, v)| node.only(k).is_ok() && unique(v)),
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
}
impl SocketOutput {
    pub(crate) fn new(door: Door) -> Self {
        Self {
            gate: Gate::new(door),
            fragment: None,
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
        if self.fragment.is_none() && last {
            return (bytes.len() <= LIMIT).then_some(Some(std::borrow::Cow::Borrowed(bytes)));
        }
        let held = self.fragment.get_or_insert_with(Vec::new);
        if bytes.len() > LIMIT.saturating_sub(held.len()) {
            return None;
        }
        held.extend_from_slice(bytes);
        Some(if last {
            self.fragment.take().map(std::borrow::Cow::Owned)
        } else {
            None
        })
    }
}
