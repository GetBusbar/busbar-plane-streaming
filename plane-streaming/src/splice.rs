// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! The governed splice: the one edit a same-dialect relay makes to a caller's bytes.

use busbar_contract::spans::{self, value_end};
use serde_json::{Map, Value};

use crate::codec::ir::codec::gemini::{setup_from_session_config, setup_locked, GeminiLiveCodec};
use crate::codec::ir::codec::OpenAiRealtimeCodec;
use crate::codec::ir::config::{MaxOutputTokens, SessionConfig};
use crate::codec::ir::media::AudioFormat;

/// Where in a dialect's caller frame the governed object sits, and what is done to it.
#[derive(Debug)]
pub struct Rule {
    /// The top-level member holding the governed object.
    pub at: &'static str,
    /// The keys a caller never authors there.
    pub cut: Vec<&'static str>,
    /// The keys a caller never authors deeper down, each by its path from the governed object
    /// (`["audio", "input", "transcription"]`: two objects down, then the key).
    pub cut_under: Vec<&'static [&'static str]>,
    /// The locked members put in, each over the caller's own (an object over an object is merged
    /// member by member).
    pub set: Map<String, Value>,
    /// The far end reads the object as protobuf JSON, which takes a field under its original
    /// snake_case name as well as its lowerCamelCase JSON name (`system_instruction` is
    /// `systemInstruction`): every key is compared under the lowerCamelCase name, so each spelling
    /// of a governed field is governed.
    pub proto_names: bool,
    /// The numeric members capped at the session's ceiling ([`Cap`]).
    pub caps: Vec<Cap>,
}

/// A numeric member a rule caps: written once, as the lower of the caller's own value and
/// `ceiling`, and as `ceiling` where the caller wrote one that is not a whole number (`"inf"`) or
/// one above it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cap {
    /// The objects, from the governed one down, the member sits in (`[]`: the governed object's
    /// own member).
    pub path: &'static [&'static str],
    /// The member's key.
    pub key: &'static str,
    /// The ceiling.
    pub ceiling: u64,
    /// Whether the member is written at `ceiling` where the caller wrote none; otherwise a frame
    /// that does not name the key is left without it.
    pub when_absent: bool,
}

/// The dialect's governed keys: which caller frames a session's lock splices, and how.
pub trait LockedKeys {
    /// Every top-level member a rule governs or a check below reads: a JSON object naming none of
    /// them passes every rule and every check as it came.
    const GOVERNED: &'static [&'static str];
    /// The rule for the object that configures the session (`session.update`'s `session`, `setup`),
    /// locked to `locked`.
    fn configure_rule(&self, locked: &SessionConfig) -> Rule;
    /// The rule for the object that asks for one response under its own settings, capped at the
    /// output ceiling `locked` states; `None` for a dialect with no such object.
    fn response_rule(&self, locked: &SessionConfig) -> Option<Rule>;
    /// The frame that tells the far end the session is locked to `locked`, in the shape its
    /// socket reads, for a caller-side envelope that configures nothing itself (the telephony
    /// carrier).
    fn locked_frame(&self, locked: &SessionConfig) -> Option<Vec<u8>>;
    /// The error frame that tells the caller why the plane ends the session (`code`, `message`);
    /// `None` for a dialect with no in-band error.
    fn ceiling_frame(&self, code: &str, message: &str) -> Option<Vec<u8>>;
    /// Whether `frame` carries an item the caller may never author: a conversation item, or a
    /// per-response input item, in a role that instructs the model (`system`, `developer`). Such a
    /// frame goes nowhere. A frame whose bytes cannot be read here is answered `true`.
    fn authors_instructions(&self, frame: &[u8]) -> bool;
    /// The uplink audio format `frame` configures the session to (`Ok(None)`: it names none), read
    /// from every key the dialect's far end reads one from. `Err` when it names one the plane
    /// cannot meter, or names two that disagree: such a frame goes nowhere, because the far end
    /// would read audio at a rate the plane does not count it at.
    fn uplink_format(&self, frame: &[u8]) -> Result<Option<AudioFormat>, Unmeterable>;
}

/// The OpenAI Realtime member a response's output ceiling is written in.
const MAX_OUTPUT_TOKENS: &str = "max_output_tokens";
/// The pre-GA spelling of a session's per-response output ceiling, which a far end may still read.
const MAX_RESPONSE_OUTPUT_TOKENS: &str = "max_response_output_tokens";

/// Gemini Live's `setup` member holding the output ceiling.
const GENERATION_CONFIG: &str = "generationConfig";
/// The path to Gemini Live's output ceiling under `setup`.
const GENERATION_CONFIG_PATH: &[&str] = &[GENERATION_CONFIG];
/// Gemini Live's output ceiling, under `setup.generationConfig`.
const MAX_OUTPUT_TOKENS_LIVE: &str = "maxOutputTokens";

/// The output ceiling `locked` states, as a whole number; `None` for none (or `"inf"`).
fn output_ceiling(locked: &SessionConfig) -> Option<u64> {
    match locked.max_output_tokens {
        Some(MaxOutputTokens::Limit(n)) => Some(u64::from(n)),
        _ => None,
    }
}

/// [`output_ceiling`] as OpenAI Realtime takes it: within the range its GA socket accepts.
fn realtime_ceiling(locked: &SessionConfig) -> Option<u64> {
    match locked.max_output_tokens.map(MaxOutputTokens::realtime) {
        Some(MaxOutputTokens::Limit(n)) => Some(u64::from(n)),
        _ => None,
    }
}

/// OpenAI Realtime: `session.update`'s `session`, and `response.create`'s `response`. A stored
/// prompt (`prompt`) carries its own instructions and tools, so it is cut with them.
const REALTIME_CUT: &[&str] = &["instructions", "tools", "prompt"];
/// The input transcription a caller may not switch on: the locked session models none, and the
/// provider bills a transcription model the plane does not meter (the GA spelling, by its path).
const TRANSCRIPTION_PATH: &[&str] = &["audio", "input", "transcription"];
/// The pre-GA spelling of the input transcription.
const LEGACY_TRANSCRIPTION: &str = "input_audio_transcription";
/// The members the lock writes whole: a tagged union (`turn_detection`) merged member by member
/// would mix two variants' members.
const WHOLE: &[&str] = &["turn_detection"];
/// Gemini Live: `setup`'s system instruction and tools.
const LIVE_CUT: &[&str] = &["systemInstruction", "tools"];
/// The roles an item instructs the model in: never the caller's to author.
const INSTRUCTING_ROLES: &[&str] = &["system", "developer"];

impl LockedKeys for OpenAiRealtimeCodec {
    const GOVERNED: &'static [&'static str] = &["session", "response", "item"];

    /// The locked keys in the GA `session` shape the GA socket reads; each locked key's pre-GA
    /// spelling is cut, so neither spelling of it is the caller's, and so is input transcription.
    fn configure_rule(&self, locked: &SessionConfig) -> Rule {
        let mut set = locked.ga_session();
        set.remove(MAX_OUTPUT_TOKENS);
        // Model is set on the connection, not on session.update — including it would make every
        // caller session.update carry a model the provider rejects (same strip as locked_frame).
        set.remove("model");
        let mut cut = REALTIME_CUT.to_vec();
        cut.push("model");
        cut.push(LEGACY_TRANSCRIPTION);
        for (key, is_locked) in [
            ("voice", locked.voice.is_some()),
            ("modalities", !locked.modalities.is_empty()),
            ("turn_detection", locked.turn_detection.is_some()),
            ("input_audio_format", locked.input_audio_format.is_some()),
            ("output_audio_format", locked.output_audio_format.is_some()),
        ] {
            if is_locked {
                cut.push(key);
            }
        }
        let caps = realtime_ceiling(locked)
            .map(|ceiling| {
                vec![
                    Cap {
                        path: &[],
                        key: MAX_OUTPUT_TOKENS,
                        ceiling,
                        when_absent: true,
                    },
                    Cap {
                        path: &[],
                        key: MAX_RESPONSE_OUTPUT_TOKENS,
                        ceiling,
                        when_absent: false,
                    },
                ]
            })
            .unwrap_or_default();
        Rule {
            at: "session",
            cut,
            cut_under: vec![TRANSCRIPTION_PATH],
            set,
            proto_names: false,
            caps,
        }
    }

    /// `response.create`'s `response`: a caller's own `max_output_tokens` never lifts the
    /// ceiling, and a response is spoken in the locked voice and output format (each spelling).
    fn response_rule(&self, locked: &SessionConfig) -> Option<Rule> {
        let mut cut = REALTIME_CUT.to_vec();
        let mut output = Map::new();
        if let Some(voice) = &locked.voice {
            cut.push("voice");
            output.insert("voice".into(), Value::from(voice.as_str()));
        }
        if let Some(format) = locked.output_audio_format {
            cut.push("output_audio_format");
            output.insert("format".into(), format.ga_format());
        }
        let mut set = Map::new();
        if !locked.modalities.is_empty() {
            cut.push("modalities");
            set.insert(
                "output_modalities".into(),
                serde_json::json!(locked.modalities),
            );
        }
        if let Some(choice) = &locked.tool_choice {
            set.insert("tool_choice".into(), choice.clone());
        }
        if !output.is_empty() {
            let mut audio = Map::new();
            audio.insert("output".into(), Value::Object(output));
            set.insert("audio".into(), Value::Object(audio));
        }
        Some(Rule {
            at: "response",
            cut,
            cut_under: Vec::new(),
            set,
            proto_names: false,
            caps: realtime_ceiling(locked)
                .map(|ceiling| Cap {
                    path: &[],
                    key: MAX_OUTPUT_TOKENS,
                    ceiling,
                    when_absent: true,
                })
                .into_iter()
                .collect(),
        })
    }

    /// A GA `session.update` carrying the locked session ([`SessionConfig::ga_session`]).
    fn locked_frame(&self, locked: &SessionConfig) -> Option<Vec<u8>> {
        let mut session = locked.ga_session();
        session.remove("model");
        serde_json::to_vec(&serde_json::json!({
            "type": "session.update",
            "session": Value::Object(session),
        }))
        .ok()
    }

    /// An `error` event naming `code` and `message`.
    fn ceiling_frame(&self, code: &str, message: &str) -> Option<Vec<u8>> {
        serde_json::to_vec(&serde_json::json!({
            "type": "error",
            "error": { "type": "invalid_request_error", "code": code, "message": message },
        }))
        .ok()
    }

    /// `conversation.item.create`'s `item`, and `response.create`'s `response.input` items,
    /// read wherever they sit at the top level.
    fn authors_instructions(&self, frame: &[u8]) -> bool {
        let Some((top, _)) = members(frame, ws(frame, 0)) else {
            return true;
        };
        for m in &top {
            let verdict = match m.key.as_str() {
                "item" => instructs(frame, m.value.0),
                "response" => input_instructs(frame, m.value.0),
                _ => Some(false),
            };
            if verdict != Some(false) {
                return true;
            }
        }
        false
    }

    /// The legacy `session.input_audio_format` and the GA `session.audio.input.format`, every
    /// spelling of each the frame carries.
    fn uplink_format(&self, frame: &[u8]) -> Result<Option<AudioFormat>, Unmeterable> {
        let (top, _) = members(frame, ws(frame, 0)).ok_or(Unmeterable)?;
        let mut named = Named::default();
        for session in top.iter().filter(|m| m.key == "session") {
            if frame.get(session.value.0) != Some(&b'{') {
                continue;
            }
            let (keys, _) = members(frame, session.value.0).ok_or(Unmeterable)?;
            for m in &keys {
                match m.key.as_str() {
                    "input_audio_format" => {
                        named.add(legacy_format(&frame[m.value.0..m.value.1])?)?
                    }
                    "audio" => {
                        for input in nested(frame, m.value.0, "input")? {
                            for format in nested(frame, input, "format")? {
                                named.add(ga_format(frame, format)?)?;
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        Ok(named.0)
    }
}

/// A caller frame names an uplink audio format the plane cannot meter, or two that disagree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unmeterable;

/// The one format a frame's keys name, or none; a second that disagrees is refused.
#[derive(Default)]
struct Named(Option<AudioFormat>);

impl Named {
    fn add(&mut self, format: Option<AudioFormat>) -> Result<(), Unmeterable> {
        match (self.0, format) {
            (_, None) => Ok(()),
            (None, Some(f)) => {
                self.0 = Some(f);
                Ok(())
            }
            (Some(a), Some(b)) if a == b => Ok(()),
            _ => Err(Unmeterable),
        }
    }
}

/// The objects at every `key` member of the object at `b[open]` (none when `b[open]` is not an
/// object: the far end refuses that shape itself).
fn nested(b: &[u8], open: usize, key: &str) -> Result<Vec<usize>, Unmeterable> {
    if b.get(open) != Some(&b'{') {
        return Ok(Vec::new());
    }
    let (keys, _) = members(b, open).ok_or(Unmeterable)?;
    Ok(keys
        .iter()
        .filter(|m| m.key == key)
        .map(|m| m.value.0)
        .collect())
}

/// A legacy format token (`"pcm16"`, `"g711_ulaw"`); `null` names none.
fn legacy_format(value: &[u8]) -> Result<Option<AudioFormat>, Unmeterable> {
    match serde_json::from_slice::<Option<String>>(value).map_err(|_| Unmeterable)? {
        None => Ok(None),
        Some(token) => AudioFormat::from_wire(&token).map(Some).ok_or(Unmeterable),
    }
}

/// A GA format object (`{"type":"audio/pcm","rate":24000}`, `{"type":"audio/pcmu"}`), or a
/// legacy token where one is written in its place; `null` names none.
fn ga_format(b: &[u8], at: usize) -> Result<Option<AudioFormat>, Unmeterable> {
    let end = value_end(b, at).ok_or(Unmeterable)?;
    if b.get(at) != Some(&b'{') {
        return legacy_format(&b[at..end]);
    }
    let (keys, _) = members(b, at).ok_or(Unmeterable)?;
    let mut named = Named::default();
    let mut pcm = false;
    for m in keys.iter().filter(|m| m.key == "type") {
        let token: String =
            serde_json::from_slice(&b[m.value.0..m.value.1]).map_err(|_| Unmeterable)?;
        match token.as_str() {
            "audio/pcm" => pcm = true,
            "audio/pcmu" => named.add(Some(AudioFormat::G711Ulaw))?,
            _ => return Err(Unmeterable),
        }
    }
    if pcm {
        for m in keys.iter().filter(|m| m.key == "rate") {
            let rate: u64 =
                serde_json::from_slice(&b[m.value.0..m.value.1]).map_err(|_| Unmeterable)?;
            if rate != 24_000 {
                return Err(Unmeterable);
            }
        }
        named.add(Some(AudioFormat::Pcm16))?;
    }
    match named.0 {
        Some(f) => Ok(Some(f)),

        None => Err(Unmeterable),
    }
}

/// Whether the item at `b[at]` is in an instructing role: `Some(true)` when any `role` it
/// carries is one, `Some(false)` when none is (or it is not an object), `None` when it cannot
/// be read.
fn instructs(b: &[u8], at: usize) -> Option<bool> {
    if b.get(at) != Some(&b'{') {
        return Some(false);
    }
    let (keys, _) = members(b, at)?;
    for m in keys.iter().filter(|m| m.key == "role") {
        if let Ok(role) = serde_json::from_slice::<String>(&b[m.value.0..m.value.1]) {
            if INSTRUCTING_ROLES
                .iter()
                .any(|r| r.eq_ignore_ascii_case(role.trim()))
            {
                return Some(true);
            }
        }
    }
    Some(false)
}

/// Whether the response object at `b[at]` carries, in any `input` array, an item in an
/// instructing role.
fn input_instructs(b: &[u8], at: usize) -> Option<bool> {
    if b.get(at) != Some(&b'{') {
        return Some(false);
    }
    let (keys, _) = members(b, at)?;
    for m in keys.iter().filter(|m| m.key == "input") {
        for item in elements(b, m.value.0)? {
            if instructs(b, item)? {
                return Some(true);
            }
        }
    }
    Some(false)
}

/// Where each element of the array at `b[open]` starts; none when it is not an array.
fn elements(b: &[u8], open: usize) -> Option<Vec<usize>> {
    if b.get(open) != Some(&b'[') {
        return Some(Vec::new());
    }
    let mut out = Vec::new();
    let mut i = ws(b, open + 1);
    if b.get(i) == Some(&b']') {
        return Some(out);
    }
    loop {
        let end = value_end(b, i)?;
        out.push(i);
        let next = ws(b, end);
        match b.get(next)? {
            b',' => i = ws(b, next + 1),
            b']' => return Some(out),
            _ => return None,
        }
    }
}

impl LockedKeys for GeminiLiveCodec {
    const GOVERNED: &'static [&'static str] = &["setup"];

    /// `setup`, locked to `locked`.
    fn configure_rule(&self, locked: &SessionConfig) -> Rule {
        let mut set = setup_locked(locked);
        let emptied = match set.get_mut(GENERATION_CONFIG) {
            Some(Value::Object(config)) => {
                config.remove(MAX_OUTPUT_TOKENS_LIVE);
                config.is_empty()
            }
            _ => false,
        };
        if emptied {
            set.remove(GENERATION_CONFIG);
        }
        Rule {
            at: "setup",
            cut: LIVE_CUT.to_vec(),
            cut_under: Vec::new(),
            set,
            proto_names: true,
            caps: output_ceiling(locked)
                .map(|ceiling| Cap {
                    path: GENERATION_CONFIG_PATH,
                    key: MAX_OUTPUT_TOKENS_LIVE,
                    ceiling,
                    when_absent: true,
                })
                .into_iter()
                .collect(),
        }
    }

    fn response_rule(&self, _locked: &SessionConfig) -> Option<Rule> {
        None
    }

    /// A `setup` carrying the locked session.
    fn locked_frame(&self, locked: &SessionConfig) -> Option<Vec<u8>> {
        serde_json::to_vec(&setup_from_session_config(locked)).ok()
    }

    /// Gemini Live has no in-band error message: it reports errors with the socket's close.
    fn ceiling_frame(&self, _code: &str, _message: &str) -> Option<Vec<u8>> {
        None
    }

    /// Gemini Live's conversation turns are `user` and `model`: no item instructs the model.
    fn authors_instructions(&self, _frame: &[u8]) -> bool {
        false
    }

    /// Gemini Live states each uplink blob's format on the blob itself (its `mimeType`), and
    /// each blob is metered at the format it states: `setup` configures none.
    fn uplink_format(&self, _frame: &[u8]) -> Result<Option<AudioFormat>, Unmeterable> {
        Ok(None)
    }
}

/// `frame` with `rule` applied to every top-level `rule.at` object; the frame unchanged, borrowed
/// and not copied, when it holds none.
#[must_use]
pub fn splice<'f>(frame: &'f [u8], rule: &Rule) -> Option<std::borrow::Cow<'f, [u8]>> {
    let open = ws(frame, 0);
    let (members, close) = members(frame, open)?;
    if ws(frame, close) != frame.len() {
        return None;
    }
    if members.iter().filter(|m| m.key == rule.at).nth(1).is_some() {
        return None;
    }
    if !members
        .iter()
        .any(|m| m.key == rule.at && frame.get(m.value.0) == Some(&b'{'))
    {
        return Some(std::borrow::Cow::Borrowed(frame));
    }
    #[cfg(test)]
    crate::counts::bump(&crate::counts::SPLICE_COPIES);
    let mut out = Vec::with_capacity(frame.len() + 64);
    let mut at = 0;
    for m in members.iter().filter(|m| m.key == rule.at) {
        if frame.get(m.value.0) != Some(&b'{') {
            continue;
        }
        let edited = object(
            frame,
            m.value.0,
            Cuts {
                here: &rule.cut,
                under: &rule.cut_under,
            },
            &rule.set,
            rule.proto_names,
            &rule.caps,
        )?;
        out.extend_from_slice(&frame[at..m.value.0]);
        out.extend_from_slice(&edited);
        at = m.value.1;
    }
    out.extend_from_slice(&frame[at..]);
    Some(std::borrow::Cow::Owned(out))
}

/// One member of an object: its key as the far end reads it, where it starts and its value's span.
struct JsonMember {
    key: String,
    start: usize,
    value: (usize, usize),
}

/// `key` as a protobuf JSON reader resolves it when `proto` (its lowerCamelCase JSON name: an
/// underscore is dropped and the letter after it raised), else as written.
fn field_name(key: &str, proto: bool) -> std::borrow::Cow<'_, str> {
    if !proto || !key.contains('_') {
        return std::borrow::Cow::Borrowed(key);
    }
    let mut out = String::with_capacity(key.len());
    let mut raise = false;
    for c in key.chars() {
        if c == '_' {
            raise = true;
        } else if raise {
            out.extend(c.to_uppercase());
            raise = false;
        } else {
            out.push(c);
        }
    }
    std::borrow::Cow::Owned(out)
}

/// The keys cut from one object: its own (`here`), and those deeper down, by their paths.
#[derive(Clone, Copy)]
struct Cuts<'c> {
    here: &'c [&'static str],
    under: &'c [&'static [&'static str]],
}

impl Cuts<'_> {
    /// Whether a key under the member `name` is cut.
    fn reaches(&self, name: &str) -> bool {
        self.under.iter().any(|p| p.first() == Some(&name))
    }

    /// The cuts of the object under the member `name`: `(its own keys, those deeper down)`.
    fn below(&self, name: &str) -> (Vec<&'static str>, Vec<&'static [&'static str]>) {
        let mut here = Vec::new();
        let mut under = Vec::new();
        for &path in self.under.iter().filter(|p| p.first() == Some(&name)) {
            match &path[1..] {
                [key] => here.push(*key),
                [] => {}
                deeper => under.push(deeper),
            }
        }
        (here, under)
    }
}

/// The object at `b[open]`, rebuilt: the caller's members not cut, not set and not capped, in
/// order and byte for byte; then each `set` member (merged into the caller's when both are
/// objects); then each object a cap reaches into that no `set` member names (the caller's
/// object, rebuilt under its caps, or a new one in place of whatever else the caller wrote
/// there, `null` included, or where a cap is written in the caller's absence); then each cap on
/// this object's own members ([`Cap`]).
fn object(
    b: &[u8],
    open: usize,
    cut: Cuts<'_>,
    set: &Map<String, Value>,
    proto: bool,
    caps: &[Cap],
) -> Option<Vec<u8>> {
    let (members, _) = members(b, open)?;
    let here: Vec<Cap> = caps.iter().filter(|c| c.path.is_empty()).copied().collect();
    let mut under: Vec<&str> = caps
        .iter()
        .filter_map(|c| c.path.first().copied())
        .collect();
    under.sort_unstable();
    under.dedup();
    let below = |parent: &str| -> Vec<Cap> {
        caps.iter()
            .filter(|c| c.path.first() == Some(&parent))
            .map(|c| {
                let path: &'static [&'static str] = c.path;
                Cap {
                    path: &path[1..],
                    ..*c
                }
            })
            .collect()
    };
    let capped = |name: &str| here.iter().any(|c| c.key == name);
    let reaches = |name: &str| under.contains(&name);
    let is_object = |m: &JsonMember| b.get(m.value.0) == Some(&b'{');
    let mut out = vec![b'{'];
    let mut first = true;
    let mut sep = |out: &mut Vec<u8>| {
        if !std::mem::take(&mut first) {
            out.push(b',');
        }
    };
    for m in &members {
        let name = field_name(&m.key, proto);
        if cut.here.contains(&&*name) || set.contains_key(&*name) || capped(&name) || reaches(&name)
        {
            continue;
        }
        sep(&mut out);
        if cut.reaches(&name) && is_object(m) {
            // A key is cut deeper down: the member is rebuilt where the caller wrote it.
            let (sub_here, sub_under) = cut.below(&name);
            let sub = Cuts {
                here: &sub_here,
                under: &sub_under,
            };
            out.extend_from_slice(&b[m.start..m.value.0]);
            out.extend_from_slice(&object(b, m.value.0, sub, &Map::new(), proto, &[])?);
        } else {
            out.extend_from_slice(&b[m.start..m.value.1]);
        }
    }

    let theirs = |key: &str| {
        members
            .iter()
            .rev()
            .find(|m| field_name(&m.key, proto) == key && is_object(m))
    };
    for (key, value) in set {
        sep(&mut out);
        out.extend_from_slice(&serde_json::to_vec(key).ok()?);
        out.push(b':');
        let sub = below(key);
        let (sub_here, sub_under) = cut.below(key);
        let sub_cut = Cuts {
            here: &sub_here,
            under: &sub_under,
        };
        match (value, theirs(key)) {
            (Value::Object(locked), Some(m)) if !WHOLE.contains(&key.as_str()) => {
                out.extend_from_slice(&object(b, m.value.0, sub_cut, locked, proto, &sub)?);
            }
            (Value::Object(locked), _) => {
                out.extend_from_slice(&serde_json::to_vec(&fresh(locked, &sub)).ok()?);
            }
            _ => out.extend_from_slice(&serde_json::to_vec(value).ok()?),
        }
    }
    for parent in under.iter().copied().filter(|p| !set.contains_key(*p)) {
        let sub = below(parent);
        let (sub_here, sub_under) = cut.below(parent);
        let sub_cut = Cuts {
            here: &sub_here,
            under: &sub_under,
        };
        let rebuilt = match theirs(parent) {
            Some(m) => object(b, m.value.0, sub_cut, &Map::new(), proto, &sub)?,

            None if sub.iter().any(|c| c.when_absent)
                || members.iter().any(|m| field_name(&m.key, proto) == parent) =>
            {
                serde_json::to_vec(&fresh(&Map::new(), &sub)).ok()?
            }
            None => continue,
        };
        sep(&mut out);
        out.extend_from_slice(&serde_json::to_vec(parent).ok()?);
        out.push(b':');
        out.extend_from_slice(&rebuilt);
    }
    for Cap {
        key,
        ceiling,
        when_absent,
        ..
    } in here
    {
        let written: Vec<&JsonMember> = members
            .iter()
            .filter(|m| field_name(&m.key, proto) == key)
            .collect();
        if when_absent || !written.is_empty() {
            let asked = written
                .iter()
                .map(|m| serde_json::from_slice::<u64>(&b[m.value.0..m.value.1]).unwrap_or(ceiling))
                .fold(ceiling, u64::min);
            sep(&mut out);
            out.extend_from_slice(&serde_json::to_vec(key).ok()?);
            out.push(b':');
            out.extend_from_slice(asked.to_string().as_bytes());
        }
    }
    out.push(b'}');
    Some(out)
}

/// `locked` as a new object where the caller wrote none, with each cap that is written in the
/// caller's absence ([`Cap::when_absent`]) at its ceiling.
fn fresh(locked: &Map<String, Value>, caps: &[Cap]) -> Value {
    let mut m = locked.clone();
    'caps: for c in caps.iter().filter(|c| c.when_absent) {
        let mut at = &mut m;
        for p in c.path {
            let next = at
                .entry((*p).to_string())
                .or_insert_with(|| Value::Object(Map::new()));
            let Value::Object(o) = next else {
                continue 'caps;
            };
            at = o;
        }
        at.insert(c.key.to_string(), Value::from(c.ceiling));
    }
    Value::Object(m)
}

/// The index of the first byte at or after `i` that is not JSON whitespace.
fn ws(b: &[u8], mut i: usize) -> usize {
    while matches!(b.get(i), Some(b' ' | b'\t' | b'\n' | b'\r')) {
        i += 1;
    }
    i
}

/// The members of the object at `b[open]` (the contract's scanner, each key read as JSON), and
/// the index past its closing brace.
fn members(b: &[u8], open: usize) -> Option<(Vec<JsonMember>, usize)> {
    if b.get(open) != Some(&b'{') {
        return None;
    }
    let mut out = Vec::new();
    let mut keys = true;
    let (_, close) = spans::scan(b, open, |m| match serde_json::from_slice(m.raw_key) {
        Ok(key) => out.push(JsonMember {
            key,
            start: m.key_start,
            value: (m.value_start, m.value_end),
        }),
        Err(_) => keys = false,
    })?;
    keys.then_some((out, close + 1))
}

#[cfg(test)]
#[path = "tests/splice_tests.rs"]
mod tests;
