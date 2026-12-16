// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! THE CHECKER the streaming plane's vendor-document tests share: `tests/vendor_spec.rs` (the golden
//! fixtures against the documents) and the plane's own `src/tests/vendor_spec.rs` (the frames the plane
//! writes against the same documents) both include this file, so one reading of each document holds
//! both. It reads only the pinned documents kept beside it; a case states what a document says and the
//! plane is held to it, never the other way round.
//!
//! - OpenAI Realtime: the client and server event schemas, extracted unchanged from the openai-openapi
//!   document plane-llm pins (`openai-realtime-schemas.json`, extraction in `openai-realtime-extraction.txt`).
//!   The checker validates each event against its documented schema. For the overlapping
//!   `response.create` conversation alternatives it uses the enum named by the field's prose.
//! - Gemini Live: the Live API WebSockets reference (`gemini-live-websockets-api.md`). Its data models
//!   are tables of field names; a message is valid when every member it carries is a field the
//!   document names for that message, down through every nested type the document itself defines.
//! - Twilio Media Streams: the WebSocket messages reference
//!   (`twilio-media-streams-websocket-messages.md`). Each message is a table of property paths; a frame
//!   carries only documented paths, and a frame sent to Twilio carries exactly them.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Write as _;
use std::process::{Command, Stdio};

use serde_json::Value;

/// openai-openapi `openapi.yaml` at 91cc0564f0e7ea0c53890061f1847162cf93cea7: the Realtime schema closure.
const OPENAI_SCHEMAS: &[u8] = include_bytes!("openai-realtime-schemas.json");
/// Its SHA-256 (the extraction's own digest, recorded in `openai-realtime-extraction.txt`).
const OPENAI_SCHEMAS_SHA256: &str =
    "503ba34bf63f8ab9a46939497bdaadd7e17b3e819c7745bf8788da2c310fa7e1";
/// The openai-openapi document the closure was extracted from: the SHA-256 plane-llm pins for it.
const OPENAI_SOURCE_SHA256: &str =
    "5f2358ee412d4220e5673068c02fc34c36653cdc60e18f72bddc707caec587ae";
/// The extraction record kept beside the closure.
const OPENAI_EXTRACTION: &[u8] = include_bytes!("openai-realtime-extraction.txt");

/// ai.google.dev/api/live, as served on 19 Nov 2026.
const GEMINI_DOC: &[u8] = include_bytes!("gemini-live-websockets-api.md");
/// Its SHA-256, taken when it was fetched.
const GEMINI_DOC_SHA256: &str = "9064b020b88a8aca0e435761ece7ab740bc9a12191570a8033949e62bcce7689";

/// twilio.com/docs/voice/media-streams/websocket-messages, as served on 19 Nov 2026.
pub const TWILIO_DOC: &[u8] = include_bytes!("twilio-media-streams-websocket-messages.md");
/// Its SHA-256, taken when it was fetched.
const TWILIO_DOC_SHA256: &str = "d0a0e79629f3cebd1484558f22e5f872e392dea6a93d05e3587fe897c0e22b2c";

/// The SHA-256 of `bytes`, in lower-case hex, via system `sha256sum` or `shasum -a 256`.
fn sha256_hex(bytes: &[u8]) -> String {
    let spawn = |prog: &str, args: &[&str]| {
        Command::new(prog)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
    };
    let mut child = match spawn("sha256sum", &[]) {
        Ok(child) => child,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            spawn("shasum", &["-a", "256"]).expect("run shasum -a 256")
        }
        Err(e) => panic!("run sha256sum: {e}"),
    };
    child
        .stdin
        .take()
        .expect("stdin pipe")
        .write_all(bytes)
        .expect("write bytes to sha256 tool");
    let output = child.wait_with_output().expect("wait for sha256 tool");
    assert!(
        output.status.success(),
        "sha256 tool failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let hex = String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .next()
        .expect("sha256 hex digest")
        .to_ascii_lowercase();
    assert_eq!(hex.len(), 64, "sha256 digest must be 64 hex chars: {hex}");
    hex
}

/// A pinned document as UTF-8 text.
pub fn text(document: &'static [u8]) -> &'static str {
    core::str::from_utf8(document).expect("a pinned document is UTF-8")
}

/// Every pinned document is the one whose digest is recorded here, and the OpenAI extraction record
/// states the digests of the source and of the closure it produced.
pub fn assert_pinned() {
    for (name, bytes, digest) in [
        (
            "openai-realtime-schemas.json",
            OPENAI_SCHEMAS,
            OPENAI_SCHEMAS_SHA256,
        ),
        (
            "gemini-live-websockets-api.md",
            GEMINI_DOC,
            GEMINI_DOC_SHA256,
        ),
        (
            "twilio-media-streams-websocket-messages.md",
            TWILIO_DOC,
            TWILIO_DOC_SHA256,
        ),
    ] {
        assert_eq!(
            sha256_hex(bytes),
            digest,
            "{name} is not the pinned document"
        );
    }
    let record = text(OPENAI_EXTRACTION);
    for digest in [OPENAI_SCHEMAS_SHA256, OPENAI_SOURCE_SHA256] {
        assert!(
            record.contains(digest),
            "the extraction record states {digest}"
        );
    }
}

// ---------------------------------------------------------------------------------------------
// OpenAI Realtime
// ---------------------------------------------------------------------------------------------

/// Which way a Realtime event travels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    /// From the client to the server (the document's `RealtimeClientEvent*`).
    Client,
    /// From the server to the client (the document's `RealtimeServerEvent*`).
    Server,
}

/// The OpenAI Realtime event schemas, with one compiled validator per schema used.
pub struct OpenAi {
    components: Value,
    validators: RefCell<HashMap<String, jsonschema::Validator>>,
}

impl OpenAi {
    pub fn new() -> Self {
        let mut doc: Value = serde_json::from_slice(OPENAI_SCHEMAS).expect("the closure is JSON");
        // At this pin the GA conversation enum overlaps a plain string in oneOf. Both
        // documented choices match twice, while an unsupported string matches once.
        // Keep the enumerated branch only when these exact two alternatives are present.
        let alternatives = doc
            .pointer_mut(
                "/components/schemas/RealtimeResponseCreateParams/properties/conversation/oneOf",
            )
            .and_then(Value::as_array_mut);
        if let Some(options) = alternatives {
            if options.as_slice()
                == [
                    serde_json::json!({"type":"string"}),
                    serde_json::json!({"type":"string","default":"auto","enum":["auto","none"]}),
                ]
            {
                options.remove(0);
            }
        }
        Self {
            components: doc["components"].take(),
            validators: RefCell::new(HashMap::new()),
        }
    }

    fn schemas(&self) -> &serde_json::Map<String, Value> {
        self.components["schemas"]
            .as_object()
            .expect("the closure has components.schemas")
    }

    /// Members of this side's GA event union whose discriminator matches `event_type`.
    pub fn candidates(&self, side: Side, event_type: &str) -> Vec<String> {
        let union = match side {
            Side::Client => "RealtimeClientEvent",
            Side::Server => "RealtimeServerEvent",
        };
        let schemas = self.schemas();
        schemas[union]["anyOf"]
            .as_array()
            .expect("GA event union has anyOf members")
            .iter()
            .filter_map(|member| {
                let name = member["$ref"]
                    .as_str()
                    .and_then(|reference| reference.strip_prefix("#/components/schemas/"))
                    .expect("GA event union member references a local schema");
                let types = schemas[name]["properties"]["type"]["enum"]
                    .as_array()
                    .expect("GA event schema enumerates its type");
                types
                    .iter()
                    .any(|t| t == event_type)
                    .then(|| name.to_owned())
            })
            .collect()
    }

    /// The side the document gives `event_type` to; `None` when it documents it for neither or both.
    pub fn side_of(&self, event_type: &str) -> Option<Side> {
        let client = !self.candidates(Side::Client, event_type).is_empty();
        let server = !self.candidates(Side::Server, event_type).is_empty();
        match (client, server) {
            (true, false) => Some(Side::Client),
            (false, true) => Some(Side::Server),
            _ => None,
        }
    }

    fn valid_against(&self, schema: &str, event: &Value) -> Result<(), String> {
        let mut cache = self.validators.borrow_mut();
        if !cache.contains_key(schema) {
            let root = serde_json::json!({
                "$ref": format!("#/components/schemas/{schema}"),
                "components": self.components,
            });
            let validator = jsonschema::validator_for(&root)
                .unwrap_or_else(|e| panic!("the documented schema {schema} compiles: {e}"));
            cache.insert(schema.to_owned(), validator);
        }
        let errors: Vec<String> = cache[schema]
            .iter_errors(event)
            .map(|e| e.to_string())
            .take(3)
            .collect();
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }

    /// `Ok(schema name)` when `event` is an instance of a schema the document gives its `type` on
    /// `side`; otherwise why it is not.
    pub fn check(&self, side: Side, event: &Value) -> Result<String, String> {
        let event_type = event["type"]
            .as_str()
            .ok_or_else(|| "the event has no string `type`".to_owned())?;
        let candidates = self.candidates(side, event_type);
        if candidates.is_empty() {
            return Err(format!(
                "the document has no {side:?} event with type `{event_type}`"
            ));
        }
        let mut why = Vec::new();
        for schema in &candidates {
            match self.valid_against(schema, event) {
                Ok(()) => return Ok(schema.clone()),
                Err(e) => why.push(format!("{schema}: {e}")),
            }
        }
        Err(why.join(" | "))
    }

    /// The strict reading (STREAMS-P3-S3-COVERAGE): `Ok(schema name)` when `event` is an instance of
    /// a documented GA schema of its `type` on `side` and carries no member that schema does not
    /// name, at any depth. The plane speaks the GA Realtime interface only (`type: "realtime"`
    /// sessions, `audio.input`/`audio.output`, `output_audio` content), on its doors and to its
    /// members, so the frames it synthesizes are held to the GA schemas, never to the document's
    /// `RealtimeBeta*` ones, whose sessions name neither `type` nor `audio`.
    pub fn check_strict(&self, side: Side, event: &Value) -> Result<String, String> {
        let event_type = event["type"]
            .as_str()
            .ok_or_else(|| "the event has no string `type`".to_owned())?;
        let candidates: Vec<String> = self
            .candidates(side, event_type)
            .into_iter()
            .filter(|name| !name.starts_with("RealtimeBeta"))
            .collect();
        if candidates.is_empty() {
            return Err(format!(
                "the document has no GA {side:?} event with type `{event_type}`"
            ));
        }
        let mut why = Vec::new();
        for schema in &candidates {
            if let Err(e) = self.valid_against(schema, event) {
                why.push(format!("{schema}: {e}"));
                continue;
            }
            let extra = self.undocumented(schema, event);
            if extra.is_empty() {
                return Ok(schema.clone());
            }
            why.push(format!(
                "{schema}: members the document does not name {extra:?}"
            ));
        }
        Err(why.join(" | "))
    }

    /// The members of `event` (JSON pointers) the schema `schema` does not name. An object schema
    /// with no `properties`, or whose `additionalProperties` admits more, is free-form and names
    /// every member; the branches of `allOf`, `anyOf` and `oneOf` name the union of theirs.
    fn undocumented(&self, schema: &str, event: &Value) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(root) = self.schemas().get(schema) {
            self.unnamed(&[root], event, "", &mut out);
        }
        out
    }

    /// `schema` with its references followed and its composed branches flattened.
    fn branches<'s>(&'s self, schema: &'s Value, into: &mut Vec<&'s Value>) {
        if let Some(target) = schema["$ref"].as_str() {
            if let Some(found) = target
                .strip_prefix("#/components/schemas/")
                .and_then(|name| self.schemas().get(name))
            {
                self.branches(found, into);
            }
            return;
        }
        into.push(schema);
        for key in ["allOf", "anyOf", "oneOf"] {
            if let Some(list) = schema[key].as_array() {
                for branch in list {
                    self.branches(branch, into);
                }
            }
        }
    }

    fn unnamed(&self, schemas: &[&Value], value: &Value, path: &str, out: &mut Vec<String>) {
        let mut flat = Vec::new();
        for schema in schemas {
            self.branches(schema, &mut flat);
        }
        match value {
            Value::Object(members) => {
                let free = flat.iter().any(|b| {
                    let more = &b["additionalProperties"];
                    let composed = ["allOf", "anyOf", "oneOf"]
                        .iter()
                        .any(|key| b.get(*key).is_some());
                    (!more.is_null() && *more != Value::Bool(false))
                        || (b["type"] == "object" && b.get("properties").is_none() && !composed)
                });
                let named: Vec<&serde_json::Map<String, Value>> = flat
                    .iter()
                    .filter_map(|b| b["properties"].as_object())
                    .collect();
                if free || named.is_empty() {
                    return;
                }
                for (key, member) in members {
                    let at = format!("{path}/{key}");
                    let subs: Vec<&Value> = named.iter().filter_map(|p| p.get(key)).collect();
                    if subs.is_empty() {
                        out.push(at);
                    } else {
                        self.unnamed(&subs, member, &at, out);
                    }
                }
            }
            Value::Array(items) => {
                let subs: Vec<&Value> = flat.iter().filter_map(|b| b.get("items")).collect();
                if subs.is_empty() {
                    return;
                }
                for (i, item) in items.iter().enumerate() {
                    self.unnamed(&subs, item, &format!("{path}/{i}"), out);
                }
            }
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Gemini Live
// ---------------------------------------------------------------------------------------------

/// The Live API data models: each `### Name {% id="Id" %}` section and the fields of its tables.
/// A field maps to the id of the section defining its type when the document links one in the page
/// itself, else to `None` (a scalar, or a type another page defines).
pub struct GeminiDoc {
    sections: BTreeMap<String, BTreeMap<String, Option<String>>>,
}

impl GeminiDoc {
    /// The pinned Live API reference.
    pub fn pinned() -> Self {
        Self::parse(text(GEMINI_DOC))
    }

    fn parse(markdown: &str) -> Self {
        #[derive(Clone, Copy, PartialEq)]
        enum Row {
            Idle,
            AfterRule,
            AfterName,
        }
        let mut sections: BTreeMap<String, BTreeMap<String, Option<String>>> = BTreeMap::new();
        let mut current: Option<String> = None;
        let mut row = Row::Idle;
        let mut name = String::new();
        for line in markdown.lines() {
            if let Some(rest) = line.strip_prefix("### ") {
                let id = rest
                    .split_once("id=\"")
                    .and_then(|(_, after)| after.split_once('"'))
                    .map(|(id, _)| id.to_owned());
                if let Some(id) = &id {
                    sections.entry(id.clone()).or_default();
                }
                current = id;
                row = Row::Idle;
                continue;
            }
            if line.starts_with("## ") {
                current = None;
                continue;
            }
            let Some(section) = &current else { continue };
            if line.trim() == "---" {
                row = Row::AfterRule;
                continue;
            }
            match row {
                Row::AfterRule => {
                    if line.trim().is_empty() {
                        continue;
                    }
                    let field = line
                        .trim_end()
                        .strip_prefix("  * `")
                        .and_then(|f| f.strip_suffix('`'))
                        .map(|f| f.strip_suffix("[]").unwrap_or(f))
                        .filter(|f| f.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'));
                    row = match field {
                        Some(f) => {
                            f.clone_into(&mut name);
                            Row::AfterName
                        }
                        None => Row::Idle,
                    };
                }
                Row::AfterName => {
                    if line.starts_with("  * ") {
                        let linked = line
                            .split_once("(/api-reference/live#")
                            .and_then(|(_, after)| after.split_once(')'))
                            .map(|(id, _)| id.to_owned());
                        sections
                            .get_mut(section)
                            .expect("the section was opened")
                            .insert(name.clone(), linked);
                        row = Row::Idle;
                    }
                }
                Row::Idle => {}
            }
        }
        Self { sections }
    }

    /// The fields the document gives the data model `id`.
    pub fn fields(&self, id: &str) -> Option<&BTreeMap<String, Option<String>>> {
        self.sections.get(id)
    }

    /// The data model a client message member names: `setup` is `BidiGenerateContentSetup`, and so for
    /// every `BidiGenerateContent<Name>` section that is a client message, the member being the name
    /// with a lower-case first letter (the document's own convention: `setupComplete`, `serverContent`,
    /// `toolCall` on the server side name `BidiGenerateContentSetupComplete`, `...ServerContent`,
    /// `...ToolCall`).
    pub fn client_messages(&self) -> BTreeMap<String, String> {
        ["Setup", "ClientContent", "RealtimeInput", "ToolResponse"]
            .into_iter()
            .filter_map(|n| {
                let id = format!("BidiGenerateContent{n}");
                self.sections.contains_key(&id).then(|| {
                    let mut member = n.to_owned();
                    member[..1].make_ascii_lowercase();
                    (member, id)
                })
            })
            .collect()
    }

    /// The members a server message may carry: `BidiGenerateContentServerMessage`'s fields.
    pub fn server_messages(&self) -> BTreeMap<String, Option<String>> {
        self.fields("BidiGenerateContentServerMessage")
            .cloned()
            .unwrap_or_default()
    }

    /// Every member of `value` (an instance of the data model `id`) the document does not name, as
    /// paths. Descends through each member whose type the document itself defines.
    fn undocumented(&self, id: &str, value: &Value, path: &str, out: &mut Vec<String>) {
        let Some(fields) = self.fields(id) else {
            out.push(format!("{path}: the document has no data model {id}"));
            return;
        };
        match value {
            Value::Array(items) => {
                for (i, item) in items.iter().enumerate() {
                    self.undocumented(id, item, &format!("{path}[{i}]"), out);
                }
            }
            Value::Object(members) => {
                for (key, member) in members {
                    match fields.get(key) {
                        None => out.push(format!("{path}.{key}: not a field of {id}")),
                        Some(Some(linked)) => {
                            self.undocumented(linked, member, &format!("{path}.{key}"), out);
                        }
                        Some(None) => {}
                    }
                }
            }
            _ => {}
        }
    }

    /// Check the documented fields and message union for the side sending the message.
    pub fn check(&self, side: Side, message: &Value) -> Result<(), String> {
        let Some(top) = message.as_object() else {
            return Err("a message is a JSON object".to_owned());
        };
        let mut out = Vec::new();
        match side {
            Side::Client => {
                let known = self.client_messages();
                if top.len() != 1 {
                    return Err(
                        "a client message carries exactly one of its message members".into(),
                    );
                }
                for (key, value) in top {
                    match known.get(key) {
                        Some(id) => self.undocumented(id, value, key, &mut out),
                        None => out.push(format!("{key}: not a client message")),
                    }
                }
            }
            Side::Server => {
                let known = self.server_messages();
                // The reference lists usageMetadata and voiceActivity outside messageType.
                let message_types = top
                    .keys()
                    .filter(|key| {
                        !matches!(key.as_str(), "usageMetadata" | "voiceActivity")
                            && known.contains_key(*key)
                    })
                    .count();
                if message_types > 1 {
                    return Err("a server message carries at most one messageType member".into());
                }
                for (key, value) in top {
                    match known.get(key) {
                        Some(Some(id)) => self.undocumented(id, value, key, &mut out),
                        Some(None) => {}
                        None => out.push(format!("{key}: not a server message member")),
                    }
                }
            }
        }
        if out.is_empty() {
            Ok(())
        } else {
            Err(out.join("; "))
        }
    }

    /// The side a message is sent from: client when it carries only client message members.
    pub fn side_of(&self, message: &Value) -> Side {
        let known = self.client_messages();
        match message.as_object() {
            Some(top) if !top.is_empty() && top.keys().all(|k| known.contains_key(k)) => {
                Side::Client
            }
            _ => Side::Server,
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Twilio Media Streams
// ---------------------------------------------------------------------------------------------

/// The WebSocket messages reference: each `### Title` section's property paths.
pub struct TwilioDoc {
    messages: BTreeMap<String, BTreeSet<String>>,
}

/// The one documented member whose children are the caller's own: the custom parameters set when the
/// Stream is defined ("An object containing the custom parameters that were set when defining the Stream").
const FREE_FORM: &str = "start.customParameters";

impl TwilioDoc {
    /// The pinned WebSocket messages reference.
    pub fn pinned() -> Self {
        Self::parse(text(TWILIO_DOC))
    }

    fn parse(markdown: &str) -> Self {
        let mut messages: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut current: Option<String> = None;
        for line in markdown.lines() {
            if let Some(title) = line.strip_prefix("### ") {
                current = Some(title.trim().to_owned());
                messages.entry(title.trim().to_owned()).or_default();
            } else if line.starts_with("## ") {
                current = None;
            } else if let (Some(title), Some(row)) = (&current, line.strip_prefix("| `")) {
                if let Some((property, _)) = row.split_once('`') {
                    messages
                        .get_mut(title)
                        .expect("the section was opened")
                        .insert(property.to_owned());
                }
            }
        }
        Self { messages }
    }

    /// The property paths the document gives the message titled `title`.
    pub fn properties(&self, title: &str) -> Option<&BTreeSet<String>> {
        self.messages.get(title)
    }

    /// The section title of the message `event`, sent from Twilio (`from_twilio`) or to it.
    pub fn title(from_twilio: bool, event: &str) -> Option<&'static str> {
        Some(match (from_twilio, event) {
            (true, "connected") => "Connected message",
            (true, "start") => "Start message",
            (true, "media") => "Media message",
            (true, "dtmf") => "DTMF message",
            (true, "mark") => "Mark message",
            (true, "stop") => "Stop message",
            (false, "media") => "Send a media message",
            (false, "mark") => "Send a mark message",
            (false, "clear") => "Send a clear message",
            _ => return None,
        })
    }

    /// `Ok` when `frame` carries only documented property paths; a frame sent to Twilio (`exact`)
    /// carries every documented path too.
    pub fn check(&self, from_twilio: bool, frame: &Value, exact: bool) -> Result<(), String> {
        let event = frame["event"]
            .as_str()
            .ok_or_else(|| "the frame has no string `event`".to_owned())?;
        let title = Self::title(from_twilio, event).ok_or_else(|| {
            let way = if from_twilio { "from" } else { "to" };
            format!("the document has no `{event}` message {way} Twilio")
        })?;
        let documented = self
            .properties(title)
            .ok_or_else(|| format!("the document has no section `{title}`"))?;
        let mut carried = BTreeSet::new();
        paths(frame, "", &mut carried);
        let extra: Vec<&String> = carried
            .iter()
            .filter(|p| !documented.contains(*p) && !p.starts_with(&format!("{FREE_FORM}.")))
            .collect();
        if !extra.is_empty() {
            return Err(format!("{title}: undocumented members {extra:?}"));
        }
        if exact {
            let missing: Vec<&String> = documented.difference(&carried).collect();
            if !missing.is_empty() {
                return Err(format!("{title}: documented members absent {missing:?}"));
            }
        }
        Ok(())
    }
}

/// Every member path of an object: `media`, `media.payload`.
fn paths(value: &Value, prefix: &str, out: &mut BTreeSet<String>) {
    if let Value::Object(members) = value {
        for (key, member) in members {
            let path = if prefix.is_empty() {
                key.clone()
            } else {
                format!("{prefix}.{key}")
            };
            out.insert(path.clone());
            paths(member, &path, out);
        }
    }
}
