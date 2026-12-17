// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! Flat, dialect-neutral session configuration, translated to GA wire objects by `ga_session`.

use crate::codec::ir::codec::peek::decimal::Decimal;
use crate::codec::ir::media::AudioFormat;
use serde::{Deserialize, Deserializer, Serialize};

/// Deserialize a PRESENT key into `Some(_)`, so an `Option<Option<T>>` field can tell an absent key from an explicit null.
fn deserialize_some<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
    d: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

/// THE GA `max_output_tokens` FIELD — either an explicit cap or the `"inf"` sentinel (uncapped). A
/// bespoke (de)serialize keeps the int-or-string wire union without dragging an untagged-enum null
/// ambiguity into the config.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MaxOutputTokens {
    /// An explicit output-token ceiling for a response.
    Limit(u32),
    /// The `"inf"` sentinel — no plane-imposed ceiling.
    Inf,
}

/// The smallest explicit output-token limit OpenAI Realtime accepts.
const REALTIME_MIN_OUTPUT_TOKENS: u32 = 1;

/// The most output tokens OpenAI Realtime's GA socket takes for one response (`1` to `4096`, or
/// `"inf"`): a higher figure is refused there, with every other key of the update it rides in.
pub(crate) const REALTIME_MAX_OUTPUT_TOKENS: u32 = 4096;

impl MaxOutputTokens {
    /// The ceiling as OpenAI Realtime takes it: a limit within `1..=`[`REALTIME_MAX_OUTPUT_TOKENS`]
    /// (a higher one is told as the socket's own maximum, never sent as a refused figure).
    #[must_use]
    pub fn realtime(self) -> Self {
        match self {
            MaxOutputTokens::Limit(n) => MaxOutputTokens::Limit(
                n.clamp(REALTIME_MIN_OUTPUT_TOKENS, REALTIME_MAX_OUTPUT_TOKENS),
            ),
            MaxOutputTokens::Inf => MaxOutputTokens::Inf,
        }
    }
}

impl Serialize for MaxOutputTokens {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            MaxOutputTokens::Limit(n) => s.serialize_u32(*n),
            MaxOutputTokens::Inf => s.serialize_str("inf"),
        }
    }
}

impl<'de> Deserialize<'de> for MaxOutputTokens {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        use serde::de::Error as _;
        match serde_json::Value::deserialize(d)? {
            serde_json::Value::String(s) if s == "inf" => Ok(MaxOutputTokens::Inf),
            serde_json::Value::Number(n) => n
                .as_u64()
                .and_then(|v| u32::try_from(v).ok())
                .map(MaxOutputTokens::Limit)
                .ok_or_else(|| D::Error::custom("max_output_tokens out of u32 range")),
            other => Err(D::Error::custom(format!(
                "max_output_tokens must be a u32 or \"inf\", got {other}"
            ))),
        }
    }
}

/// A synthesis voice as OpenAI Realtime names it: a bare name or a custom voice id object.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Voice {
    /// A bare synthesis voice name, such as "marin".
    Name(String),
    /// A custom synthesis voice, identified by id.
    Custom {
        /// The provider's custom voice id.
        id: String,
    },
}

impl Voice {
    /// The underlying name or id for providers that take a string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Name(name) | Self::Custom { id: name } => name,
        }
    }
}

impl From<String> for Voice {
    fn from(name: String) -> Self {
        Self::Name(name)
    }
}

impl From<&str> for Voice {
    fn from(name: &str) -> Self {
        Self::Name(name.to_owned())
    }
}

/// serde glue for the optional negotiated audio formats — the enum carries its own dialect tokens for serialization.
mod opt_audio_fmt {
    use super::AudioFormat;
    use serde::{Deserialize, Deserializer, Serializer};

    pub(super) fn serialize<S: Serializer>(
        v: &Option<AudioFormat>,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        match v {
            Some(f) => s.serialize_str(f.wire_name()),
            None => s.serialize_none(),
        }
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<Option<AudioFormat>, D::Error> {
        use serde::de::Error as _;
        match Option::<String>::deserialize(d)? {
            None => Ok(None),
            Some(s) => AudioFormat::from_wire(&s)
                .filter(|f| f.session_negotiable())
                .map(Some)
                .ok_or_else(|| D::Error::custom(format!("unknown audio format: {s}"))),
        }
    }
}

/// Flat operator session settings. Absent top-level members retain their defaults.
/// A supplied VAD object receives defaults for its omitted members. An explicit
/// null turn detector disables detection, while omission leaves it unspecified.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct SessionConfig {
    /// Session keys explicitly locked by the operator.
    #[serde(skip)]
    pub written: Vec<&'static str>,
    /// Operator-authored VAD members; absent for a programmatically constructed IR.
    #[serde(skip)]
    pub authored_vad: Option<Vec<&'static str>>,
    /// The resolved provider model travels in an OpenAI mint or SDP placement
    /// and in Gemini setup. A live OpenAI socket selects it in the handshake.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The requested output modality, one of `["audio"]` or `["text"]` (a realtime session answers
    /// in one; the operator's section is refused any other list).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub modalities: Vec<String>,
    /// System instructions the plane locks (the browser cannot override them).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    /// The synthesis voice, preserving the configured name or custom object.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice: Option<Voice>,
    /// Negotiated INPUT (uplink) audio format.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "opt_audio_fmt"
    )]
    pub input_audio_format: Option<AudioFormat>,
    /// Negotiated OUTPUT (downlink) audio format — the format the truncate math measures against.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "opt_audio_fmt"
    )]
    pub output_audio_format: Option<AudioFormat>,
    /// Voice-activity-detection config — THREE-STATE, because the GA wire gives each state a
    /// different meaning and a partial `session.update` patches only what it names:
    ///
    /// - `None` — the key was ABSENT. The patch says nothing about turn detection, so re-encoding
    ///   omits the key and whatever the session already had keeps applying.
    /// - `Some(None)` — the key was an explicit `null`. That is GA's "disable VAD"; the client
    ///   drives turn boundaries. Re-encoded as `null`.
    /// - `Some(Some(vad))` — a configured detector, re-encoded verbatim.
    ///
    /// Collapsing absent and `null` into one `None` (which is what a plain `Option` does) makes a
    /// patch that merely renames the voice re-frame upstream with `"turn_detection": null`, which
    /// silently DISABLES server VAD — the upstream then waits for a client-driven turn that a
    /// VAD-expecting client never sends, and the model never answers. The `deserialize_some` shim is
    /// required: serde maps a wire `null` onto the OUTER `Option` by default, which would collapse
    /// the two states again no matter how the field is typed.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_some"
    )]
    pub turn_detection: Option<Option<IrVad>>,
    /// The tool set, opaque JSON the plane locks. A function, written in either provider's shape, is
    /// told each provider in its own (`realtime_tools`, `live_tools`); every other tool is carried
    /// verbatim.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<serde_json::Value>,
    /// Tool-choice policy (`"auto"` / `"none"` / `"required"` / a forced-call object), opaque.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<serde_json::Value>,
    /// Per-response output-token ceiling, or `"inf"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<MaxOutputTokens>,
    /// The configured basis for a provider's history management threshold, in tokens.
    /// Dialects project it after reserving output tokens into OpenAI Realtime's post-instructions
    /// truncation threshold or Gemini Live's pre-turn compression trigger.
    #[serde(skip)]
    pub context_window_tokens: Option<u32>,
    /// Core attached an output gate to this request. This is runtime authority, never a
    /// caller session key or a ticket claim. OpenAI audio responses always carry transcripts;
    /// Gemini requires the explicit setup member emitted below.
    #[serde(skip)]
    pub output_transcription: bool,
}

impl SessionConfig {
    /// Refuse policies Gemini Live cannot express rather than silently dropping the lock.
    /// PCM16 input is checked on each consumed blob. Native output passes through, and the
    /// provider's AUDIO_L16 setting does not establish the lock's little-endian mono layout.
    pub fn validate_gemini(&self) -> Result<(), &'static str> {
        if self.tool_choice.is_some() {
            return Err("streams.session.tool_choice is not supported by Gemini Live; omit it");
        } else if self
            .input_audio_format
            .is_some_and(|format| format != AudioFormat::Pcm16)
        {
            return Err(
                "streams.session.input_audio_format must be pcm16 or omitted for Gemini Live",
            );
        } else if self.output_audio_format.is_some() {
            return Err("streams.session.output_audio_format cannot be locked for native Gemini Live output; omit it");
        }
        if matches!(self.max_output_tokens, Some(MaxOutputTokens::Limit(n)) if i32::try_from(n).is_err())
        {
            return Err("streams.session.max_output_tokens must fit int32 for Gemini Live");
        }
        if let Some(Some(IrVad::ServerVad {
            prefix_padding_ms,
            silence_duration_ms,
            ..
        })) = &self.turn_detection
        {
            if i32::try_from(*prefix_padding_ms).is_err() {
                return Err("streams.session.turn_detection.prefix_padding_ms must fit int32 for Gemini Live");
            }
            if i32::try_from(*silence_duration_ms).is_err() {
                return Err("streams.session.turn_detection.silence_duration_ms must fit int32 for Gemini Live");
            }
        }
        Ok(())
    }

    /// Validate the turn detector the operator locked for OpenAI Realtime.
    pub(crate) fn validate_openai(&self) -> Result<(), &'static str> {
        match self.turn_detection.as_ref().and_then(Option::as_ref) {
            Some(IrVad::ServerVad { threshold, .. }) if !Decimal::parse(threshold.as_str()).is_some_and(|n| n.in_unit_interval()) => {
                Err("streams.session.turn_detection.threshold must be between 0.0 and 1.0 for OpenAI Realtime")
            }
            Some(IrVad::ServerVad { idle_timeout_ms: Some(timeout), .. })
                if !(5_000..=30_000).contains(timeout) =>
            {
                Err("streams.session.turn_detection.idle_timeout_ms must be between 5000 and 30000 for OpenAI Realtime")
            }
            Some(IrVad::SemanticVad { idle_timeout_ms: Some(_), .. }) => {
                Err("streams.session.turn_detection.idle_timeout_ms requires server_vad on OpenAI Realtime; omit it with semantic_vad")
            }
            _ => Ok(()),
        }
    }

    /// The GA session settings for mint and call creation, including the wire model.
    /// WebSocket session updates omit the model selected at connection time.
    #[must_use]
    pub fn ga_session(&self) -> serde_json::Map<String, serde_json::Value> {
        use serde_json::{json, Map, Value};
        let mut s = Map::new();
        s.insert("type".into(), json!("realtime"));
        if let Some(model) = &self.model {
            s.insert("model".into(), json!(model));
        }
        if !self.modalities.is_empty() {
            s.insert("output_modalities".into(), json!(self.modalities));
        }
        if let Some(instructions) = &self.instructions {
            s.insert("instructions".into(), json!(instructions));
        }
        let mut input = Map::new();
        if let Some(format) = self.input_audio_format {
            input.insert("format".into(), format.ga_format());
        }
        if let Some(vad) = &self.turn_detection {
            let mut wire = serde_json::to_value(vad).unwrap_or(Value::Null);
            if let (Some(IrVad::SemanticVad { .. }), Value::Object(fields)) = (vad, &mut wire) {
                fields.remove("idle_timeout_ms");
            }
            input.insert("turn_detection".into(), wire);
        }
        let mut output = Map::new();
        if let Some(format) = self.output_audio_format {
            output.insert("format".into(), format.ga_format());
        }
        if let Some(voice) = &self.voice {
            output.insert("voice".into(), json!(voice));
        }
        let mut audio = Map::new();
        if !input.is_empty() {
            audio.insert("input".into(), Value::Object(input));
        }
        if !output.is_empty() {
            audio.insert("output".into(), Value::Object(output));
        }
        if !audio.is_empty() {
            s.insert("audio".into(), Value::Object(audio));
        }
        if !self.tools.is_empty() {
            s.insert("tools".into(), Value::Array(realtime_tools(&self.tools)));
        }
        if let Some(choice) = &self.tool_choice {
            s.insert("tool_choice".into(), choice.clone());
        }
        let max_output = self.max_output_tokens.map(MaxOutputTokens::realtime);
        if let Some(max) = max_output {
            s.insert(
                "max_output_tokens".into(),
                serde_json::to_value(max).unwrap_or(Value::Null),
            );
        }
        if let Some(limit) = self.context_window_tokens {
            let out = match max_output {
                Some(MaxOutputTokens::Limit(n)) => n,
                _ => 0,
            };
            s.insert(
                "truncation".into(),
                json!({
                    "type": "retention_ratio",
                    "retention_ratio": 1.0,
                    "token_limits": { "post_instructions": limit.saturating_sub(out) },
                }),
            );
        }
        s
    }
}

/// SEMANTIC-VAD EAGERNESS — how eagerly the model judges end-of-turn. The GA `semantic_vad` knob,
/// a closed set of dialect tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Eagerness {
    /// Waits longest before closing a turn.
    Low,
    /// The middle setting.
    Medium,
    /// Closes a turn quickly.
    High,
    /// Let the model pick.
    Auto,
}

pub(crate) fn default_threshold() -> serde_json::Number {
    serde_json::Number::from_f64(0.5).expect("0.5 is finite")
}
fn default_prefix_padding_ms() -> u32 {
    300
}
/// OpenAI's default trailing-silence window: 500 milliseconds.
fn default_silence_duration_ms() -> u32 {
    500
}
fn default_true() -> bool {
    true
}
/// GA's default `semantic_vad` eagerness.
fn default_eagerness() -> Eagerness {
    Eagerness::Auto
}

impl Default for IrVad {
    fn default() -> Self {
        Self::ServerVad {
            threshold: default_threshold(),
            prefix_padding_ms: default_prefix_padding_ms(),
            silence_duration_ms: default_silence_duration_ms(),
            create_response: default_true(),
            interrupt_response: default_true(),
            idle_timeout_ms: None,
        }
    }
}

/// The server or semantic detector settings. The enclosing session represents
/// explicit disablement as `Some(None)` and omission as `None`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum IrVad {
    /// Server-side voice-activity detection with amplitude threshold and silence windows.
    ServerVad {
        /// Activation threshold (0.0–1.0).
        #[serde(default = "default_threshold")]
        threshold: serde_json::Number,
        /// Audio (ms) retained BEFORE detected speech, folded into the turn.
        #[serde(default = "default_prefix_padding_ms")]
        prefix_padding_ms: u32,
        /// Trailing silence (ms) that ends a turn.
        #[serde(default = "default_silence_duration_ms")]
        silence_duration_ms: u32,
        /// Whether the server auto-issues `response.create` at end-of-turn.
        #[serde(default = "default_true")]
        create_response: bool,
        /// Whether a new detected turn interrupts an in-flight response (barge-in).
        #[serde(default = "default_true")]
        interrupt_response: bool,
        /// Idle time (ms) after which the server prompts the model; absent = never.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        idle_timeout_ms: Option<u32>,
    },
    /// Semantic (model-judged) end-of-turn detection with an eagerness knob.
    SemanticVad {
        /// How eagerly the model closes a turn; GA's default, `auto`, where none is written.
        #[serde(default = "default_eagerness")]
        eagerness: Eagerness,
        /// Whether the server auto-issues `response.create` at end-of-turn.
        #[serde(default = "default_true")]
        create_response: bool,
        /// Whether a new detected turn interrupts an in-flight response (barge-in).
        #[serde(default = "default_true")]
        interrupt_response: bool,
        /// Idle time (ms) after which the server prompts the model; absent = never.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        idle_timeout_ms: Option<u32>,
    },
}

/// The `setup` members a session locked to `cfg` states, as the governed splice puts them over a caller setup.
#[must_use]
pub(crate) fn setup_locked(cfg: &SessionConfig) -> serde_json::Map<String, serde_json::Value> {
    use serde_json::Value;
    match setup_from_session_config(cfg) {
        Value::Object(mut m) => match m.remove(GEMINI_SETUP) {
            Some(Value::Object(setup)) => setup,
            _ => serde_json::Map::new(),
        },
        _ => serde_json::Map::new(),
    }
}

/// The VAD knobs a Gemini Live `setup` cannot carry, which the locked session sets away from their
/// defaults: each is told to no one by [`setup_from_session_config`], so the caller of this names
/// them where it can be heard (a warning, an audit row) rather than dropping them silently.
#[must_use]
pub(crate) fn gemini_dropped_vad(cfg: &SessionConfig) -> Vec<&'static str> {
    if let Some(authored) = &cfg.authored_vad {
        return authored.clone();
    }
    let mut dropped = Vec::new();
    match &cfg.turn_detection {
        Some(Some(IrVad::ServerVad {
            threshold,
            create_response,
            idle_timeout_ms,
            ..
        })) => {
            if !Decimal::equivalent(threshold, &default_threshold()) {
                dropped.push("threshold");
            }
            if !*create_response {
                dropped.push("create_response");
            }
            if idle_timeout_ms.is_some() {
                dropped.push("idle_timeout_ms");
            }
        }
        Some(Some(IrVad::SemanticVad {
            eagerness,
            create_response,
            idle_timeout_ms,
            ..
        })) => {
            if *eagerness != default_eagerness() {
                dropped.push("eagerness");
            }
            if !*create_response {
                dropped.push("create_response");
            }
            if idle_timeout_ms.is_some() {
                dropped.push("idle_timeout_ms");
            }
        }
        _ => {}
    }
    dropped
}

/// The members of a function declaration both providers read alike.
const DECLARATION_KEYS: [&str; 3] = ["name", "description", "parameters"];

/// The `functionDeclarations` of a locked tool written in Gemini Live's shape (it names no `type`).
fn live_declarations(tool: &serde_json::Value) -> Option<&Vec<serde_json::Value>> {
    if tool.get("type").is_some() {
        return None;
    }
    tool.get("functionDeclarations")
        .or_else(|| tool.get("function_declarations"))?
        .as_array()
}

/// Whether a locked tool is written as an OpenAI Realtime function tool.
fn realtime_function(tool: &serde_json::Value) -> bool {
    tool.get("type").and_then(serde_json::Value::as_str) == Some("function")
}

/// The members of `function` both providers read alike, as one object.
fn declaration(function: &serde_json::Value) -> serde_json::Map<String, serde_json::Value> {
    DECLARATION_KEYS
        .iter()
        .filter_map(|&key| Some((String::from(key), function.get(key)?.clone())))
        .collect()
}

/// The locked tools as OpenAI Realtime reads them. `streams.session.tools` is one list every door
/// shares, its functions written in either provider's shape: each Gemini Live function declaration
/// becomes an OpenAI function tool; every other tool is carried verbatim.
pub(crate) fn realtime_tools(tools: &[serde_json::Value]) -> Vec<serde_json::Value> {
    let mut out = Vec::with_capacity(tools.len());
    for tool in tools {
        match live_declarations(tool) {
            Some(declared) => out.extend(declared.iter().map(|function| {
                let mut function = declaration(function);
                function.insert("type".into(), serde_json::Value::from("function"));
                serde_json::Value::Object(function)
            })),
            None => out.push(tool.clone()),
        }
    }
    out
}

/// The locked tools as Gemini Live reads them: the OpenAI function tools become one tool's
/// `functionDeclarations`, first; every other tool is carried verbatim.
fn live_tools(tools: &[serde_json::Value]) -> Vec<serde_json::Value> {
    let declared: Vec<serde_json::Value> = tools
        .iter()
        .filter(|tool| realtime_function(tool))
        .map(|function| serde_json::Value::Object(declaration(function)))
        .collect();
    let mut out = Vec::with_capacity(tools.len());
    if !declared.is_empty() {
        out.push(serde_json::json!({ "functionDeclarations": declared }));
    }
    out.extend(
        tools
            .iter()
            .filter(|tool| !realtime_function(tool))
            .cloned(),
    );
    out
}

/// The Gemini Live message member the locked setup is told in.
const GEMINI_SETUP: &str = "setup";

/// THE `setup` FRAME a session locked to `cfg` is told, with the locked session's members in Gemini's wire shape.
pub(crate) fn setup_from_session_config(cfg: &SessionConfig) -> serde_json::Value {
    use serde_json::{json, Value};
    let mut setup = serde_json::Map::new();
    if let Some(model) = &cfg.model {
        let model = if model.contains('/') {
            model.clone()
        } else {
            format!("models/{model}")
        };
        setup.insert("model".into(), json!(model));
    }
    if cfg.output_transcription {
        setup.insert("outputAudioTranscription".into(), json!({}));
    }
    let mut gc = serde_json::Map::new();
    if !cfg.modalities.is_empty() {
        let mods: Vec<Value> = cfg
            .modalities
            .iter()
            .map(|m| json!(m.to_ascii_uppercase()))
            .collect();
        gc.insert("responseModalities".into(), Value::Array(mods));
    }
    if let Some(voice) = &cfg.voice {
        let config = match voice {
            Voice::Name(name) => json!({"prebuiltVoiceConfig": {"voiceName": name}}),
            Voice::Custom { id } => json!({"voice": id}),
        };
        gc.insert("speechConfig".into(), json!({"voiceConfig": config}));
    }
    if let Some(MaxOutputTokens::Limit(n)) = cfg.max_output_tokens {
        gc.insert("maxOutputTokens".into(), json!(n));
    }
    if !gc.is_empty() {
        setup.insert("generationConfig".into(), Value::Object(gc));
    }
    if let Some(instr) = &cfg.instructions {
        setup.insert(
            "systemInstruction".into(),
            json!({ "parts": [{ "text": instr }] }),
        );
    }
    if !cfg.tools.is_empty() {
        setup.insert("tools".into(), Value::Array(live_tools(&cfg.tools)));
    }
    if let Some(window) = cfg.context_window_tokens {
        // Gemini checks the sliding-window compression trigger before a turn. Subtract the
        // configured output reserve when projecting the trigger.
        let trigger = match cfg.max_output_tokens {
            Some(MaxOutputTokens::Limit(n)) => window.saturating_sub(n),
            _ => window,
        };
        setup.insert(
            "contextWindowCompression".into(),
            json!({ "triggerTokens": trigger, "slidingWindow": {} }),
        );
    }

    match &cfg.turn_detection {
        None => {}
        Some(None) => {
            setup.insert(
                "realtimeInputConfig".into(),
                json!({ "automaticActivityDetection": { "disabled": true } }),
            );
        }
        Some(Some(IrVad::ServerVad {
            prefix_padding_ms,
            silence_duration_ms,
            interrupt_response,
            ..
        })) => {
            let mut config = json!({ "automaticActivityDetection": {
                "disabled": false,
                "prefixPaddingMs": prefix_padding_ms,
                "silenceDurationMs": silence_duration_ms,
            }});
            // These defaults must be explicit: setup is merged over the caller's object,
            // so omission would preserve a conflicting caller policy.
            config["activityHandling"] = json!(if *interrupt_response {
                "START_OF_ACTIVITY_INTERRUPTS"
            } else {
                "NO_INTERRUPTION"
            });
            setup.insert("realtimeInputConfig".into(), config);
        }
        Some(Some(IrVad::SemanticVad {
            interrupt_response, ..
        })) => {
            setup.insert(
                "realtimeInputConfig".into(),
                json!({
                    "automaticActivityDetection": { "disabled": false },
                    "activityHandling": if *interrupt_response {
                        "START_OF_ACTIVITY_INTERRUPTS"
                    } else {
                        "NO_INTERRUPTION"
                    },
                }),
            );
        }
    }
    json!({ GEMINI_SETUP: Value::Object(setup) })
}

impl AudioFormat {
    /// The GA format object used by `audio.input.format` and `audio.output.format`.
    #[must_use]
    pub fn ga_format(self) -> serde_json::Value {
        match self {
            AudioFormat::Pcm16 => serde_json::json!({ "type": "audio/pcm", "rate": 24_000 }),
            AudioFormat::G711Ulaw => serde_json::json!({ "type": "audio/pcmu" }),
            AudioFormat::G711Alaw => serde_json::json!({ "type": "audio/pcma" }),
            AudioFormat::Pcm16At16k => serde_json::json!({ "type": "audio/pcm", "rate": 16_000 }),
        }
    }
}

// ---------------------------------------------------------------------------------------------
// THE LOCK, COMPILED. A session's governed splices ([`crate::splice::Rule`]) and the frame that
// tells its far end the lock are built here once, at the session's open, from its locked config:
// every byte the per-frame splice writes that is not the caller's own is written now.

use crate::splice::{Cap, CapMember, Node, Rule, SetMember, UnderMember};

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

/// OpenAI Realtime: `session.update`'s `session`, and `response.create`'s `response`. A stored
/// prompt (`prompt`) carries its own instructions and tools, so it is cut with them.
const REALTIME_CUT: &[&str] = &["instructions", "tools", "prompt"];
/// The input transcription a caller may not switch on: the locked session models none, and the
/// provider bills a transcription model the plane does not meter (the GA spelling, by its path).
const TRANSCRIPTION_PATH: &[&str] = &["audio", "input", "transcription"];
/// The pre-GA spelling of the input transcription.
const LEGACY_TRANSCRIPTION: &str = "input_audio_transcription";
/// The members the lock writes whole. A partial merge can mix VAD variants or preserve
/// undeclared properties on a custom voice or opaque tool choice.
const WHOLE: &[&str] = &["turn_detection", "voice", "tool_choice", "voiceConfig"];
/// Gemini Live: the `setup` members the caller cannot author.
const LIVE_CUT: &[&str] = &["systemInstruction", "tools", "inputAudioTranscription"];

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

/// A governed splice as it is stated: where the governed object sits, the keys a caller never
/// authors there (`cut`) or deeper down (`cut_under`, each by its path from the governed object:
/// `["audio", "input", "transcription"]` is two objects down, then the key), the locked members
/// put in (`set`), whether keys are read as protobuf JSON names, and the numeric members capped.
#[derive(Debug)]
pub struct RuleSpec {
    /// The top-level member holding the governed object.
    pub at: &'static str,
    /// The keys a caller never authors there.
    pub cut: Vec<&'static str>,
    /// The keys a caller never authors deeper down, each by its path from the governed object.
    pub cut_under: Vec<&'static [&'static str]>,
    /// The locked members put in, each over the caller's own (an object over an object is merged
    /// member by member).
    pub set: serde_json::Map<String, serde_json::Value>,
    /// Keys are read under their lowerCamelCase protobuf JSON name.
    pub proto_names: bool,
    /// The numeric members capped at the session's ceiling ([`Cap`]).
    pub caps: Vec<Cap>,
}

impl RuleSpec {
    /// The rule compiled: every level it reaches, with the bytes it writes there.
    #[must_use]
    pub fn compile(&self) -> Rule {
        Rule {
            at: self.at,
            proto_names: self.proto_names,
            node: level(&self.cut, &self.cut_under, &self.set, &self.caps),
        }
    }
}

/// `key` as JSON, then its colon.
fn head(key: &str) -> Vec<u8> {
    let mut out = serde_json::to_vec(key).unwrap_or_default();
    out.push(b':');
    out
}

/// One compiled level: its own cuts, the cuts below it (by path), the locked members put in it,
/// and the caps from it down.
fn level(
    cut: &[&'static str],
    cut_under: &[&'static [&'static str]],
    set: &serde_json::Map<String, serde_json::Value>,
    caps: &[Cap],
) -> Node {
    let empty = serde_json::Map::new();
    let below_caps = |parent: &str| -> Vec<Cap> {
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
    let below_cuts = |name: &str| -> (Vec<&'static str>, Vec<&'static [&'static str]>) {
        let mut here = Vec::new();
        let mut under = Vec::new();
        for &path in cut_under.iter().filter(|p| p.first() == Some(&name)) {
            match &path[1..] {
                [key] => here.push(*key),
                [] => {}
                deeper => under.push(deeper),
            }
        }
        (here, under)
    };
    let mut node = Node {
        cut: cut.to_vec(),
        ..Node::default()
    };
    let child = |node: &mut Node, name: &str| -> usize {
        let (sub_cut, sub_under) = below_cuts(name);
        let sub_set = match set.get(name) {
            Some(serde_json::Value::Object(locked)) if !WHOLE.contains(&name) => locked,
            _ => &empty,
        };
        node.children
            .push(level(&sub_cut, &sub_under, sub_set, &below_caps(name)));
        node.children.len() - 1
    };
    for path in cut_under {
        if let Some(&name) = path.first() {
            if !node.reach.iter().any(|(n, _)| *n == name) {
                let at = child(&mut node, name);
                node.reach.push((name, at));
            }
        }
    }
    for (key, value) in set {
        let sub = below_caps(key.as_str());
        let (merge, whole) = match value {
            serde_json::Value::Object(locked) => (
                (!WHOLE.contains(&key.as_str())).then(|| child(&mut node, key.as_str())),
                serde_json::to_vec(&fresh(locked, &sub)).unwrap_or_default(),
            ),
            _ => (None, serde_json::to_vec(value).unwrap_or_default()),
        };
        node.set.push(SetMember {
            key: key.clone(),
            head: head(key),
            merge,
            whole,
        });
    }
    let mut under: Vec<&'static str> = caps
        .iter()
        .filter_map(|c| c.path.first().copied())
        .collect();
    under.sort();
    under.dedup();
    for parent in under.into_iter().filter(|p| !set.contains_key(*p)) {
        let sub = below_caps(parent);
        let at = child(&mut node, parent);
        node.under.push(UnderMember {
            key: parent,
            head: head(parent),
            child: at,
            when_absent: sub.iter().any(|c| c.when_absent),
            fresh: serde_json::to_vec(&fresh(&empty, &sub)).unwrap_or_default(),
        });
    }
    for c in caps.iter().filter(|c| c.path.is_empty()) {
        node.caps.push(CapMember {
            key: c.key,
            head: head(c.key),
            floor: c.floor,
            ceiling: c.ceiling,
            when_absent: c.when_absent,
        });
    }
    node
}

/// `locked` as a new object where the caller wrote none, with each cap that is written in the
/// caller's absence ([`Cap::when_absent`]) at its ceiling.
fn fresh(locked: &serde_json::Map<String, serde_json::Value>, caps: &[Cap]) -> serde_json::Value {
    use serde_json::{Map, Value};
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

/// OpenAI Realtime's `session.update` rule: the locked keys in the GA `session` shape the GA
/// socket reads; each locked key's pre-GA spelling is cut, so neither spelling of it is the
/// caller's, and so is input transcription.
pub(crate) fn realtime_configure_rule(locked: &SessionConfig) -> Rule {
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
                    floor: u64::from(REALTIME_MIN_OUTPUT_TOKENS),
                    ceiling,
                    when_absent: true,
                },
                Cap {
                    path: &[],
                    key: MAX_RESPONSE_OUTPUT_TOKENS,
                    floor: u64::from(REALTIME_MIN_OUTPUT_TOKENS),
                    ceiling,
                    when_absent: false,
                },
            ]
        })
        .unwrap_or_default();
    RuleSpec {
        at: "session",
        cut,
        cut_under: vec![TRANSCRIPTION_PATH],
        set,
        proto_names: false,
        caps,
    }
    .compile()
}

/// OpenAI Realtime's `response.create` rule: a caller's own `max_output_tokens` never lifts the
/// ceiling, and a response is spoken in the locked voice and output format (each spelling).
pub(crate) fn realtime_response_rule(locked: &SessionConfig) -> Rule {
    use serde_json::{Map, Value};
    let mut cut = REALTIME_CUT.to_vec();
    let mut output = Map::new();
    if let Some(voice) = &locked.voice {
        cut.push("voice");
        output.insert("voice".into(), serde_json::json!(voice));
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
    RuleSpec {
        at: "response",
        cut,
        cut_under: Vec::new(),
        set,
        proto_names: false,
        caps: realtime_ceiling(locked)
            .map(|ceiling| Cap {
                path: &[],
                key: MAX_OUTPUT_TOKENS,
                floor: u64::from(REALTIME_MIN_OUTPUT_TOKENS),
                ceiling,
                when_absent: true,
            })
            .into_iter()
            .collect(),
    }
    .compile()
}

/// A GA `session.update` carrying the locked session ([`SessionConfig::ga_session`]).
pub(crate) fn realtime_locked_frame_into(
    locked: &SessionConfig,
    out: impl std::io::Write,
) -> Option<()> {
    let mut session = locked.ga_session();
    session.remove("model");
    serde_json::to_writer(
        out,
        &serde_json::json!({
            "type": "session.update",
            "session": serde_json::Value::Object(session),
        }),
    )
    .ok()
}

/// Gemini Live's `setup` rule, locked to `locked`.
pub(crate) fn gemini_configure_rule(locked: &SessionConfig) -> Rule {
    let mut set = setup_locked(locked);
    let emptied = match set.get_mut(GENERATION_CONFIG) {
        Some(serde_json::Value::Object(config)) => {
            config.remove(MAX_OUTPUT_TOKENS_LIVE);
            config.is_empty()
        }
        _ => false,
    };
    if emptied {
        set.remove(GENERATION_CONFIG);
    }
    RuleSpec {
        at: "setup",
        cut: LIVE_CUT.to_vec(),
        cut_under: if locked.voice.is_some() {
            vec![&[GENERATION_CONFIG, "speechConfig", "multiSpeakerVoiceConfig"]]
        } else {
            Vec::new()
        },
        set,
        proto_names: true,
        caps: output_ceiling(locked)
            .map(|ceiling| Cap {
                path: GENERATION_CONFIG_PATH,
                key: MAX_OUTPUT_TOKENS_LIVE,
                floor: 1,
                ceiling,
                when_absent: true,
            })
            .into_iter()
            .collect(),
    }
    .compile()
}

/// A Gemini Live `setup` carrying the locked session.
pub(crate) fn gemini_locked_frame_into(
    locked: &SessionConfig,
    out: impl std::io::Write,
) -> Option<()> {
    serde_json::to_writer(out, &setup_from_session_config(locked)).ok()
}

#[cfg(test)]
#[path = "config_tests.rs"]
mod tests;
