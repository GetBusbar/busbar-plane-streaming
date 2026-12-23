// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! Flat, dialect-neutral session configuration, translated directly to GA wire bytes without a DOM.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;

use bumpalo::Bump;
use serde::de::{DeserializeSeed, Error as _, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::value::RawValue;

use crate::codec::ir::codec::peek::decimal::Decimal;
use crate::codec::ir::codec::peek::{Lite, NUMBER_TOKEN};
use crate::codec::ir::media::AudioFormat;
use crate::json_wire::{self, Arr, Obj};

/// Deserializes a present key into `Some(_)` so `Option<Option<T>>` distinguishes absent from explicit `null`.
fn deserialize_some<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
    d: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

/// Opaque pre-validated JSON value stored as compact raw wire bytes (no `serde_json::Value` DOM).
#[derive(Debug, Clone)]
pub struct RawJson(Box<RawValue>);

impl RawJson {
    /// The compact JSON text of this value.
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.0.get()
    }

    /// The compact JSON bytes of this value.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        self.0.get().as_bytes()
    }

    /// Wraps a test [`serde_json::Value`] as compact raw JSON bytes.
    #[cfg(test)]
    #[must_use]
    pub fn from_value(value: &serde_json::Value) -> Self {
        Self(serde_json::value::to_raw_value(value).expect("Value is valid JSON"))
    }
}

impl PartialEq for RawJson {
    fn eq(&self, other: &Self) -> bool {
        if self.0.get() == other.0.get() {
            return true;
        }
        let arena = Bump::new();
        let (Some(a), Some(b)) = (
            Lite::read_in(self.as_bytes(), &arena),
            Lite::read_in(other.as_bytes(), &arena),
        ) else {
            return false;
        };
        json_wire::lite_eq(&a, &b)
    }
}

impl Eq for RawJson {}

impl Serialize for RawJson {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(s)
    }
}

struct RawJsonKey;

impl<'de> DeserializeSeed<'de> for RawJsonKey {
    type Value = Option<String>;

    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        d.deserialize_option(self)
    }
}

impl<'de> Visitor<'de> for RawJsonKey {
    type Value = Option<String>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON object key or an internal number token")
    }

    fn visit_some<D: Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        String::deserialize(d).map(Some)
    }

    fn visit_str<E: serde::de::Error>(self, marker: &str) -> Result<Self::Value, E> {
        if marker == NUMBER_TOKEN {
            Ok(None)
        } else {
            Err(E::custom("unrecognized JSON parser token"))
        }
    }
}

struct RawJsonSeed<'a> {
    out: &'a mut Vec<u8>,
    depth: usize,
}

impl<'de> DeserializeSeed<'de> for RawJsonSeed<'_> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
        if self.depth > busbar_plugin_sdk::json::MAX_JSON_DEPTH {
            return Err(D::Error::custom("JSON nesting depth exceeds limit"));
        }
        d.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for RawJsonSeed<'_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("any valid JSON value")
    }

    fn visit_unit<E: serde::de::Error>(self) -> Result<(), E> {
        json_wire::put_null(self.out);
        Ok(())
    }

    fn visit_none<E: serde::de::Error>(self) -> Result<(), E> {
        json_wire::put_null(self.out);
        Ok(())
    }

    fn visit_bool<E: serde::de::Error>(self, v: bool) -> Result<(), E> {
        json_wire::put_bool(self.out, v);
        Ok(())
    }

    fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<(), E> {
        json_wire::put_i64(self.out, v);
        Ok(())
    }

    fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<(), E> {
        json_wire::put_u64(self.out, v);
        Ok(())
    }

    fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<(), E> {
        if !v.is_finite() {
            return Err(E::custom("non-finite float"));
        }
        serde_json::to_writer(&mut *self.out, &v).map_err(E::custom)
    }

    fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<(), E> {
        json_wire::put_str(self.out, v);
        Ok(())
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        self.out.push(b'[');
        let mut first = true;
        while seq
            .next_element_seed(SeqElemSeed {
                out: self.out,
                depth: self.depth + 1,
                first: &mut first,
            })?
            .is_some()
        {}
        self.out.push(b']');
        Ok(())
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        let mut first = true;
        let mut entries: BTreeMap<String, Vec<u8>> = BTreeMap::new();
        while let Some(key) = map.next_key_seed(RawJsonKey)? {
            match key {
                None if first => {
                    let digits: String = map.next_value()?;
                    self.out.extend_from_slice(digits.as_bytes());
                    return Ok(());
                }
                None => return Err(A::Error::custom("invalid JSON parser number token")),
                Some(name) => {
                    first = false;
                    let mut val = Vec::new();
                    map.next_value_seed(RawJsonSeed {
                        out: &mut val,
                        depth: self.depth + 1,
                    })?;
                    entries.insert(name, val);
                }
            }
        }
        self.out.push(b'{');
        for (i, (name, val)) in entries.into_iter().enumerate() {
            if i > 0 {
                self.out.push(b',');
            }
            json_wire::put_str(self.out, &name);
            self.out.push(b':');
            self.out.extend_from_slice(&val);
        }
        self.out.push(b'}');
        Ok(())
    }
}

struct SeqElemSeed<'a> {
    out: &'a mut Vec<u8>,
    depth: usize,
    first: &'a mut bool,
}

impl<'de> DeserializeSeed<'de> for SeqElemSeed<'_> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
        if !*self.first {
            self.out.push(b',');
        }
        *self.first = false;
        RawJsonSeed {
            out: self.out,
            depth: self.depth,
        }
        .deserialize(d)
    }
}

impl<'de> Deserialize<'de> for RawJson {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let mut buf = Vec::new();
        RawJsonSeed {
            out: &mut buf,
            depth: 0,
        }
        .deserialize(d)?;
        let text = String::from_utf8(buf).map_err(D::Error::custom)?;
        RawValue::from_string(text)
            .map(RawJson)
            .map_err(D::Error::custom)
    }
}

/// OpenAI GA `max_output_tokens` setting: an explicit token cap or the `"inf"` sentinel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MaxOutputTokens {
    /// Explicit per-response output token ceiling.
    Limit(u32),
    /// Uncapped (`"inf"`).
    Inf,
}

const REALTIME_MIN_OUTPUT_TOKENS: u32 = 1;

// OpenAI Realtime GA rejects values above 4096 along with the entire enclosing session.update.
pub(crate) const REALTIME_MAX_OUTPUT_TOKENS: u32 = 4096;

impl MaxOutputTokens {
    /// Clamps explicit limits to `1..=`[`REALTIME_MAX_OUTPUT_TOKENS`] for OpenAI Realtime.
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

struct MaxOutputTokensVisitor;

impl<'de> Visitor<'de> for MaxOutputTokensVisitor {
    type Value = MaxOutputTokens;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a u32 integer or \"inf\"")
    }

    fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
        if v == "inf" {
            Ok(MaxOutputTokens::Inf)
        } else {
            Err(E::custom(format!(
                "max_output_tokens must be a u32 or \"inf\", got \"{v}\""
            )))
        }
    }

    fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Self::Value, E> {
        u32::try_from(v)
            .map(MaxOutputTokens::Limit)
            .map_err(|_| E::custom("max_output_tokens out of u32 range"))
    }

    fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Self::Value, E> {
        u32::try_from(v)
            .map(MaxOutputTokens::Limit)
            .map_err(|_| E::custom("max_output_tokens out of u32 range"))
    }

    fn visit_f64<E: serde::de::Error>(self, _v: f64) -> Result<Self::Value, E> {
        Err(E::custom("max_output_tokens out of u32 range"))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        match map.next_key_seed(RawJsonKey)? {
            Some(None) => {
                let digits: String = map.next_value()?;
                digits
                    .parse::<u32>()
                    .map(MaxOutputTokens::Limit)
                    .map_err(|_| A::Error::custom("max_output_tokens out of u32 range"))
            }
            _ => Err(A::Error::custom(
                "max_output_tokens must be a u32 or \"inf\"",
            )),
        }
    }
}

impl<'de> Deserialize<'de> for MaxOutputTokens {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_any(MaxOutputTokensVisitor)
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

pub(crate) mod opt_audio_fmt {
    use super::AudioFormat;
    use serde::{Deserialize, Deserializer, Serializer};

    pub(crate) fn serialize<S: Serializer>(
        v: &Option<AudioFormat>,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        match v {
            Some(f) => s.serialize_str(f.wire_name()),
            None => s.serialize_none(),
        }
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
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
    /// Negotiated output (downlink) audio format; used for audio truncation math.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "opt_audio_fmt"
    )]
    pub output_audio_format: Option<AudioFormat>,
    /// Three-state VAD config: `None` omits the key (preserves existing session VAD),
    /// `Some(None)` sends explicit `null` (disables server VAD), and `Some(Some(vad))` sets it.
    /// Uses `deserialize_some` so serde does not collapse wire `null` into outer `None`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_some"
    )]
    pub turn_detection: Option<Option<IrVad>>,
    /// Locked tool definitions; function tools are translated per provider, others pass verbatim.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<RawJson>,
    /// Opaque tool-choice policy (`"auto"`, `"none"`, `"required"`, or forced-call object).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<RawJson>,
    /// Per-response output-token ceiling, or `"inf"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<MaxOutputTokens>,
    /// Token basis for provider history-management thresholds after reserving output tokens.
    #[serde(skip)]
    pub context_window_tokens: Option<u32>,
    /// Runtime-only flag set when core attaches an output gate (requests Gemini output transcription).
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

    /// Writes the GA session JSON object directly into `out` in canonical key order.
    pub(crate) fn write_ga_session(&self, include_model: bool, out: &mut Vec<u8>) {
        let mut o = Obj::open(out);
        let has_input = self.input_audio_format.is_some() || self.turn_detection.is_some();
        let has_output = self.output_audio_format.is_some() || self.voice.is_some();
        if has_input || has_output {
            o.field_obj("audio", |audio| {
                if has_input {
                    audio.field_obj("input", |input| {
                        if let Some(format) = self.input_audio_format {
                            input.field_obj("format", |fmt| write_ga_format_fields(format, fmt));
                        }
                        if let Some(vad) = &self.turn_detection {
                            match vad {
                                None => input.field_null("turn_detection"),
                                Some(vad) => {
                                    input.field_obj("turn_detection", |v| {
                                        write_ga_vad_fields(vad, v);
                                    });
                                }
                            }
                        }
                    });
                }
                if has_output {
                    audio.field_obj("output", |output| {
                        if let Some(format) = self.output_audio_format {
                            output.field_obj("format", |fmt| write_ga_format_fields(format, fmt));
                        }
                        if let Some(voice) = &self.voice {
                            write_voice_field(output, "voice", voice);
                        }
                    });
                }
            });
        }
        if let Some(instructions) = &self.instructions {
            o.field_str("instructions", instructions);
        }
        let max_output = self.max_output_tokens.map(MaxOutputTokens::realtime);
        if let Some(max) = max_output {
            match max {
                MaxOutputTokens::Limit(n) => o.field_u32("max_output_tokens", n),
                MaxOutputTokens::Inf => o.field_str("max_output_tokens", "inf"),
            }
        }
        if include_model {
            if let Some(model) = &self.model {
                o.field_str("model", model);
            }
        }
        if !self.modalities.is_empty() {
            o.field_arr("output_modalities", |arr| {
                for m in &self.modalities {
                    arr.elem_str(m);
                }
            });
        }
        if let Some(choice) = &self.tool_choice {
            o.field_raw("tool_choice", choice.as_bytes());
        }
        if !self.tools.is_empty() {
            o.field_arr("tools", |arr| write_realtime_tools_elems(&self.tools, arr));
        }
        if let Some(limit) = self.context_window_tokens {
            let out_reserve = match max_output {
                Some(MaxOutputTokens::Limit(n)) => n,
                _ => 0,
            };
            o.field_obj("truncation", |tr| {
                tr.field_raw("retention_ratio", b"1.0");
                tr.field_obj("token_limits", |tl| {
                    tl.field_u32("post_instructions", limit.saturating_sub(out_reserve));
                });
                tr.field_str("type", "retention_ratio");
            });
        }
        o.field_str("type", "realtime");
        o.close();
    }

    /// Test-only DOM view of [`Self::write_ga_session`].
    #[cfg(test)]
    #[must_use]
    pub fn ga_session(&self) -> serde_json::Map<String, serde_json::Value> {
        let mut out = Vec::new();
        self.write_ga_session(true, &mut out);
        match serde_json::from_slice(&out).expect("ga_session is a JSON object") {
            serde_json::Value::Object(map) => map,
            _ => unreachable!("ga_session always writes a JSON object"),
        }
    }
}

/// Semantic VAD end-of-turn eagerness setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Eagerness {
    /// Waits longest before closing a turn.
    Low,
    /// Balanced end-of-turn latency.
    Medium,
    /// Closes turns quickly.
    High,
    /// Model-selected eagerness.
    Auto,
}

impl Eagerness {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Auto => "auto",
        }
    }
}

pub(crate) fn default_threshold() -> serde_json::Number {
    serde_json::Number::from_f64(0.5).expect("0.5 is finite")
}
fn default_prefix_padding_ms() -> u32 {
    300
}
fn default_silence_duration_ms() -> u32 {
    500
}
fn default_true() -> bool {
    true
}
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

/// Server or semantic voice-activity detector settings.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum IrVad {
    /// Server-side amplitude-threshold VAD.
    ServerVad {
        /// Activation threshold (0.0-1.0).
        threshold: serde_json::Number,
        /// Audio (ms) retained before detected speech.
        prefix_padding_ms: u32,
        /// Trailing silence (ms) that ends a turn.
        silence_duration_ms: u32,
        /// Whether the server auto-issues `response.create` at end-of-turn.
        create_response: bool,
        /// Whether detected speech interrupts an in-flight response.
        interrupt_response: bool,
        /// Idle timeout (ms) before prompting the model; `None` disables it.
        #[serde(skip_serializing_if = "Option::is_none")]
        idle_timeout_ms: Option<u32>,
    },
    /// Model-judged end-of-turn detection.
    SemanticVad {
        /// End-of-turn eagerness (defaults to `auto`).
        eagerness: Eagerness,
        /// Whether the server auto-issues `response.create` at end-of-turn.
        create_response: bool,
        /// Whether detected speech interrupts an in-flight response.
        interrupt_response: bool,
        /// Idle timeout (ms) before prompting the model; `None` disables it.
        #[serde(skip_serializing_if = "Option::is_none")]
        idle_timeout_ms: Option<u32>,
    },
}

/// Parses an [`IrVad`] directly from a JSON object without serde's tagged-enum `Content` buffer.
/// When `strict_out` is `Some`, validates all keys against [`crate::config::VAD_KEYS`] and records
/// authored non-null keys in canonical order.
pub(crate) fn deserialize_ir_vad_map<'de, A: MapAccess<'de>>(
    mut map: A,
    strict_out: Option<&mut Vec<&'static str>>,
) -> Result<IrVad, A::Error> {
    let mut kind: Option<String> = None;
    let mut threshold: Option<RawJson> = None;
    let mut prefix_padding_ms: Option<RawJson> = None;
    let mut silence_duration_ms: Option<RawJson> = None;
    let mut eagerness: Option<RawJson> = None;
    let mut create_response: Option<RawJson> = None;
    let mut interrupt_response: Option<RawJson> = None;
    let mut idle_timeout_ms: Option<RawJson> = None;
    let mut unknown_keys: Vec<String> = Vec::new();

    while let Some(key) = map.next_key::<String>()? {
        match key.as_str() {
            "type" => {
                if kind.is_some() {
                    return Err(A::Error::duplicate_field("type"));
                }
                kind = Some(map.next_value()?);
            }
            "threshold" => {
                if threshold.is_some() {
                    return Err(A::Error::duplicate_field("threshold"));
                }
                threshold = Some(map.next_value()?);
            }
            "prefix_padding_ms" => {
                if prefix_padding_ms.is_some() {
                    return Err(A::Error::duplicate_field("prefix_padding_ms"));
                }
                prefix_padding_ms = Some(map.next_value()?);
            }
            "silence_duration_ms" => {
                if silence_duration_ms.is_some() {
                    return Err(A::Error::duplicate_field("silence_duration_ms"));
                }
                silence_duration_ms = Some(map.next_value()?);
            }
            "eagerness" => {
                if eagerness.is_some() {
                    return Err(A::Error::duplicate_field("eagerness"));
                }
                eagerness = Some(map.next_value()?);
            }
            "create_response" => {
                if create_response.is_some() {
                    return Err(A::Error::duplicate_field("create_response"));
                }
                create_response = Some(map.next_value()?);
            }
            "interrupt_response" => {
                if interrupt_response.is_some() {
                    return Err(A::Error::duplicate_field("interrupt_response"));
                }
                interrupt_response = Some(map.next_value()?);
            }
            "idle_timeout_ms" => {
                if idle_timeout_ms.is_some() {
                    return Err(A::Error::duplicate_field("idle_timeout_ms"));
                }
                idle_timeout_ms = Some(map.next_value()?);
            }
            other => {
                if strict_out.is_some() {
                    unknown_keys.push(other.to_owned());
                }
                let _ = map.next_value::<IgnoredAny>()?;
            }
        }
    }

    if let Some(authored) = strict_out {
        if let Some(ty) = kind.as_deref() {
            if let Some((_, allowed)) = crate::config::VAD_KEYS.iter().find(|(t, _)| *t == ty) {
                for (name, present) in [
                    ("threshold", threshold.is_some()),
                    ("prefix_padding_ms", prefix_padding_ms.is_some()),
                    ("silence_duration_ms", silence_duration_ms.is_some()),
                    ("eagerness", eagerness.is_some()),
                    ("create_response", create_response.is_some()),
                    ("interrupt_response", interrupt_response.is_some()),
                    ("idle_timeout_ms", idle_timeout_ms.is_some()),
                ] {
                    if present && !allowed.contains(&name) {
                        return Err(A::Error::custom(format!(
                            "streams.session.turn_detection.{name}: not a key of the locked session"
                        )));
                    }
                }
                if let Some(bad) = unknown_keys.first() {
                    return Err(A::Error::custom(format!(
                        "streams.session.turn_detection.{bad}: not a key of the locked session"
                    )));
                }
            }
        }
        for (name, raw) in [
            ("threshold", threshold.as_ref()),
            ("create_response", create_response.as_ref()),
            ("eagerness", eagerness.as_ref()),
            ("idle_timeout_ms", idle_timeout_ms.as_ref()),
        ] {
            if raw.is_some_and(|r| r.as_str() != "null") {
                authored.push(name);
            }
        }
    }

    let parse_opt = |raw: Option<RawJson>| -> Result<Option<u32>, A::Error> {
        match raw {
            None => Ok(None),
            Some(r) => serde_json::from_str::<Option<u32>>(r.as_str()).map_err(A::Error::custom),
        }
    };
    let parse_bool = |raw: Option<RawJson>, default: bool| -> Result<bool, A::Error> {
        match raw {
            None => Ok(default),
            Some(r) => serde_json::from_str::<bool>(r.as_str()).map_err(A::Error::custom),
        }
    };

    match kind.as_deref() {
        Some("server_vad") => Ok(IrVad::ServerVad {
            threshold: match threshold {
                None => default_threshold(),
                Some(r) => serde_json::from_str::<serde_json::Number>(r.as_str())
                    .map_err(A::Error::custom)?,
            },
            prefix_padding_ms: match prefix_padding_ms {
                None => default_prefix_padding_ms(),
                Some(r) => serde_json::from_str::<u32>(r.as_str()).map_err(A::Error::custom)?,
            },
            silence_duration_ms: match silence_duration_ms {
                None => default_silence_duration_ms(),
                Some(r) => serde_json::from_str::<u32>(r.as_str()).map_err(A::Error::custom)?,
            },
            create_response: parse_bool(create_response, default_true())?,
            interrupt_response: parse_bool(interrupt_response, default_true())?,
            idle_timeout_ms: parse_opt(idle_timeout_ms)?,
        }),
        Some("semantic_vad") => Ok(IrVad::SemanticVad {
            eagerness: match eagerness {
                None => default_eagerness(),
                Some(r) => {
                    serde_json::from_str::<Eagerness>(r.as_str()).map_err(A::Error::custom)?
                }
            },
            create_response: parse_bool(create_response, default_true())?,
            interrupt_response: parse_bool(interrupt_response, default_true())?,
            idle_timeout_ms: parse_opt(idle_timeout_ms)?,
        }),
        Some(other) => Err(A::Error::unknown_variant(
            other,
            &["server_vad", "semantic_vad"],
        )),
        None => Err(A::Error::missing_field("type")),
    }
}

struct IrVadVisitor;

impl<'de> Visitor<'de> for IrVadVisitor {
    type Value = IrVad;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a turn_detection object")
    }

    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
        deserialize_ir_vad_map(map, None)
    }
}

impl<'de> Deserialize<'de> for IrVad {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_map(IrVadVisitor)
    }
}

/// Returns locked VAD keys that Gemini Live `setup` cannot express, so callers can warn/audit them.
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

// Sorted alphabetically to match canonical JSON key order.
const DECLARATION_KEYS: [&str; 3] = ["description", "name", PARAMETERS];
const PARAMETERS: &str = "parameters";

/// A declaration's schema, in any spelling the Live API takes.
fn declared_parameters<'l, 'a>(function: &'l Lite<'a>) -> Option<&'l Lite<'a>> {
    [PARAMETERS, "parametersJsonSchema", "parameters_json_schema"]
        .iter()
        .find_map(|key| function.get(key))
}

/// The other tools a function-declarations object carries, which only the Live API runs.
fn undeclared_members(tool: &Lite<'_>) -> usize {
    let Lite::Obj(members) = tool else {
        return 0;
    };
    members
        .iter()
        .filter(|(key, value)| {
            !matches!(
                key.as_ref(),
                "functionDeclarations" | "function_declarations"
            ) && !matches!(value, Lite::Null)
        })
        .count()
}

fn live_declarations_lite<'l, 'a>(tool: &'l Lite<'a>) -> Option<&'l [Lite<'a>]> {
    if tool.get("type").is_some() {
        return None;
    }
    match tool
        .get("functionDeclarations")
        .or_else(|| tool.get("function_declarations"))?
    {
        Lite::Arr(items) => Some(items),
        _ => None,
    }
}

fn realtime_function_lite(tool: &Lite<'_>) -> bool {
    matches!(tool.get("type"), Some(Lite::Str(s)) if s.as_ref() == "function")
}

/// Function declaration extracted from locked tools for bridged setups without building a DOM.
pub(crate) struct DeclaredFunction {
    pub name: String,
    pub description: Option<String>,
    pub parameters: Option<Box<RawValue>>,
}

/// Writes a [`Lite`] value in canonical sorted-key compact JSON (O(n log n), last-wins duplicates).
pub(crate) fn put_lite_canonical(out: &mut Vec<u8>, value: &Lite<'_>) {
    match value {
        Lite::Null => json_wire::put_null(out),
        Lite::Bool(b) => json_wire::put_bool(out, *b),
        Lite::Num(n) => json_wire::put_num(out, *n),
        Lite::Str(s) => json_wire::put_str(out, s),
        Lite::Arr(items) => {
            out.push(b'[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                put_lite_canonical(out, item);
            }
            out.push(b']');
        }
        Lite::Obj(members) => put_lite_obj_canonical(out, members, None),
    }
}

/// Writes a [`Lite::Obj`] member slice in canonical sorted-key compact JSON (O(n log n),
/// last-wins duplicates), inserting `default_str` when its key is absent.
pub(crate) fn put_lite_obj_canonical(
    out: &mut Vec<u8>,
    members: &[(Cow<'_, str>, Lite<'_>)],
    default_str: Option<(&str, &str)>,
) {
    let mut sorted: BTreeMap<&str, Option<&Lite<'_>>> = BTreeMap::new();
    for (k, v) in members {
        sorted.insert(k.as_ref(), Some(v));
    }
    if let Some((extra_key, _)) = default_str {
        sorted.entry(extra_key).or_insert(None);
    }
    out.push(b'{');
    for (i, (k, value)) in sorted.into_iter().enumerate() {
        if i > 0 {
            out.push(b',');
        }
        json_wire::put_str(out, k);
        out.push(b':');
        match value {
            Some(v) => put_lite_canonical(out, v),
            None => {
                if let Some((_, extra_val)) = default_str {
                    json_wire::put_str(out, extra_val);
                }
            }
        }
    }
    out.push(b'}');
}

fn extract_declared_function(
    tool: &Lite<'_>,
    check_type: bool,
    raw_buf: &mut Vec<u8>,
) -> Option<DeclaredFunction> {
    if check_type && matches!(tool.get("type"), Some(Lite::Str(s)) if s.as_ref() != "function") {
        return None;
    }
    let Lite::Str(name) = tool.get("name")? else {
        return None;
    };
    let description = match tool.get("description") {
        Some(Lite::Str(desc)) => Some(desc.as_ref().to_owned()),
        _ => None,
    };
    let parameters = declared_parameters(tool).and_then(|params| {
        raw_buf.clear();
        put_lite_canonical(raw_buf, params);
        let text = std::str::from_utf8(raw_buf).ok()?.to_owned();
        RawValue::from_string(text).ok()
    });
    Some(DeclaredFunction {
        name: name.as_ref().to_owned(),
        description,
        parameters,
    })
}

/// Translates shared tool configs to bridged Realtime function declarations and counts dropped tools.
pub(crate) fn realtime_functions(tools: &[RawJson]) -> (Vec<DeclaredFunction>, usize) {
    let mut out = Vec::new();
    let mut lost = 0usize;
    let mut arena = Bump::new();
    let mut raw_buf = Vec::new();

    for tool in tools {
        arena.reset();
        let Some(parsed) = Lite::read_in(tool.as_bytes(), &arena) else {
            lost += 1;
            continue;
        };
        if let Some(declared) = live_declarations_lite(&parsed) {
            lost += undeclared_members(&parsed);
            for function in declared {
                match extract_declared_function(function, false, &mut raw_buf) {
                    Some(decl) => out.push(decl),
                    None => lost += 1,
                }
            }
        } else {
            match extract_declared_function(&parsed, true, &mut raw_buf) {
                Some(decl) => out.push(decl),
                None => lost += 1,
            }
        }
    }
    (out, lost)
}

fn write_realtime_tools_elems(tools: &[RawJson], arr: &mut Arr<'_>) {
    let mut arena = Bump::new();
    let mut raw_buf = Vec::new();
    for tool in tools {
        arena.reset();
        if let Some(parsed) = Lite::read_in(tool.as_bytes(), &arena) {
            if let Some(declared) = live_declarations_lite(&parsed) {
                for function in declared {
                    arr.elem_obj(|o| {
                        for key in DECLARATION_KEYS {
                            let value = if key == PARAMETERS {
                                declared_parameters(function)
                            } else {
                                function.get(key)
                            };
                            if let Some(value) = value {
                                raw_buf.clear();
                                put_lite_canonical(&mut raw_buf, value);
                                o.field_raw(key, &raw_buf);
                            }
                        }
                        o.field_str("type", "function");
                    });
                }
                continue;
            }
        }
        arr.elem_raw(tool.as_bytes());
    }
}

fn write_live_tools_elems(tools: &[RawJson], arr: &mut Arr<'_>) {
    let mut arena = Bump::new();
    let mut raw_buf = Vec::new();
    let mut has_realtime_fn = false;
    for tool in tools {
        arena.reset();
        if Lite::read_in(tool.as_bytes(), &arena).is_some_and(|p| realtime_function_lite(&p)) {
            has_realtime_fn = true;
            break;
        }
    }
    if has_realtime_fn {
        arr.elem_obj(|o| {
            o.field_arr("functionDeclarations", |decls| {
                for tool in tools {
                    arena.reset();
                    if let Some(parsed) = Lite::read_in(tool.as_bytes(), &arena) {
                        if realtime_function_lite(&parsed) {
                            decls.elem_obj(|f| {
                                for key in DECLARATION_KEYS {
                                    if let Some(value) = parsed.get(key) {
                                        raw_buf.clear();
                                        put_lite_canonical(&mut raw_buf, value);
                                        f.field_raw(key, &raw_buf);
                                    }
                                }
                            });
                        }
                    }
                }
            });
        });
    }
    for tool in tools {
        arena.reset();
        let is_rt_fn =
            Lite::read_in(tool.as_bytes(), &arena).is_some_and(|p| realtime_function_lite(&p));
        if !is_rt_fn {
            arr.elem_raw(tool.as_bytes());
        }
    }
}

const GEMINI_SETUP: &str = "setup";

fn write_ga_format_fields(format: AudioFormat, o: &mut Obj<'_>) {
    match format {
        AudioFormat::Pcm16 => {
            o.field_u32("rate", 24_000);
            o.field_str("type", "audio/pcm");
        }
        AudioFormat::G711Ulaw => {
            o.field_str("type", "audio/pcmu");
        }
        AudioFormat::G711Alaw => {
            o.field_str("type", "audio/pcma");
        }
        AudioFormat::Pcm16At16k => {
            o.field_u32("rate", 16_000);
            o.field_str("type", "audio/pcm");
        }
    }
}

fn write_ga_vad_fields(vad: &IrVad, o: &mut Obj<'_>) {
    match vad {
        IrVad::ServerVad {
            threshold,
            prefix_padding_ms,
            silence_duration_ms,
            create_response,
            interrupt_response,
            idle_timeout_ms,
        } => {
            o.field_bool("create_response", *create_response);
            if let Some(timeout) = idle_timeout_ms {
                o.field_u32("idle_timeout_ms", *timeout);
            }
            o.field_bool("interrupt_response", *interrupt_response);
            o.field_u32("prefix_padding_ms", *prefix_padding_ms);
            o.field_u32("silence_duration_ms", *silence_duration_ms);
            o.field_raw("threshold", threshold.as_str().as_bytes());
            o.field_str("type", "server_vad");
        }
        IrVad::SemanticVad {
            eagerness,
            create_response,
            interrupt_response,
            ..
        } => {
            o.field_bool("create_response", *create_response);
            o.field_str("eagerness", eagerness.as_str());
            o.field_bool("interrupt_response", *interrupt_response);
            o.field_str("type", "semantic_vad");
        }
    }
}

fn write_voice_field(o: &mut Obj<'_>, name: &str, voice: &Voice) {
    match voice {
        Voice::Name(s) => o.field_str(name, s),
        Voice::Custom { id } => o.field_obj(name, |v| v.field_str("id", id)),
    }
}

fn write_gemini_setup_fields(cfg: &SessionConfig, o: &mut Obj<'_>) {
    if let Some(window) = cfg.context_window_tokens {
        let trigger = match cfg.max_output_tokens {
            Some(MaxOutputTokens::Limit(n)) => window.saturating_sub(n),
            _ => window,
        };
        o.field_obj("contextWindowCompression", |cwc| {
            cwc.field_obj("slidingWindow", |_| {});
            cwc.field_u32("triggerTokens", trigger);
        });
    }
    let has_max = matches!(cfg.max_output_tokens, Some(MaxOutputTokens::Limit(_)));
    if !cfg.modalities.is_empty() || cfg.voice.is_some() || has_max {
        o.field_obj("generationConfig", |gc| {
            if let Some(MaxOutputTokens::Limit(n)) = cfg.max_output_tokens {
                gc.field_u32("maxOutputTokens", n);
            }
            if !cfg.modalities.is_empty() {
                gc.field_arr("responseModalities", |arr| {
                    for m in &cfg.modalities {
                        arr.elem_str_upper(m);
                    }
                });
            }
            if let Some(voice) = &cfg.voice {
                gc.field_obj("speechConfig", |sc| {
                    sc.field_obj("voiceConfig", |vc| match voice {
                        Voice::Name(name) => {
                            vc.field_obj("prebuiltVoiceConfig", |pvc| {
                                pvc.field_str("voiceName", name);
                            });
                        }
                        Voice::Custom { id } => vc.field_str("voice", id),
                    });
                });
            }
        });
    }
    if let Some(model) = &cfg.model {
        if model.contains('/') {
            o.field_str("model", model);
        } else {
            o.field_str_parts("model", &["models/", model]);
        }
    }
    if cfg.output_transcription {
        o.field_obj("outputAudioTranscription", |_| {});
    }
    match &cfg.turn_detection {
        None => {}
        Some(None) => {
            o.field_obj("realtimeInputConfig", |ric| {
                ric.field_obj("automaticActivityDetection", |aad| {
                    aad.field_bool("disabled", true);
                });
            });
        }
        Some(Some(IrVad::ServerVad {
            prefix_padding_ms,
            silence_duration_ms,
            interrupt_response,
            ..
        })) => {
            o.field_obj("realtimeInputConfig", |ric| {
                ric.field_str(
                    "activityHandling",
                    if *interrupt_response {
                        "START_OF_ACTIVITY_INTERRUPTS"
                    } else {
                        "NO_INTERRUPTION"
                    },
                );
                ric.field_obj("automaticActivityDetection", |aad| {
                    aad.field_bool("disabled", false);
                    aad.field_u32("prefixPaddingMs", *prefix_padding_ms);
                    aad.field_u32("silenceDurationMs", *silence_duration_ms);
                });
            });
        }
        Some(Some(IrVad::SemanticVad {
            interrupt_response, ..
        })) => {
            o.field_obj("realtimeInputConfig", |ric| {
                ric.field_str(
                    "activityHandling",
                    if *interrupt_response {
                        "START_OF_ACTIVITY_INTERRUPTS"
                    } else {
                        "NO_INTERRUPTION"
                    },
                );
                ric.field_obj("automaticActivityDetection", |aad| {
                    aad.field_bool("disabled", false);
                });
            });
        }
    }
    if let Some(instr) = &cfg.instructions {
        o.field_obj("systemInstruction", |si| {
            si.field_arr("parts", |parts| {
                parts.elem_obj(|part| part.field_str("text", instr));
            });
        });
    }
    if !cfg.tools.is_empty() {
        o.field_arr("tools", |arr| write_live_tools_elems(&cfg.tools, arr));
    }
}

pub(crate) fn write_gemini_setup(cfg: &SessionConfig, out: &mut Vec<u8>) {
    let mut root = Obj::open(out);
    root.field_obj(GEMINI_SETUP, |setup| write_gemini_setup_fields(cfg, setup));
    root.close();
}

#[cfg(test)]
pub(crate) fn setup_from_session_config(cfg: &SessionConfig) -> serde_json::Value {
    let mut out = Vec::new();
    write_gemini_setup(cfg, &mut out);
    serde_json::from_slice(&out).expect("gemini setup is JSON")
}

impl AudioFormat {
    /// Test-only GA format DOM object used by `audio.input.format` and `audio.output.format`.
    #[cfg(test)]
    #[must_use]
    pub fn ga_format(self) -> serde_json::Value {
        let mut out = Vec::new();
        let mut o = Obj::open(&mut out);
        write_ga_format_fields(self, &mut o);
        o.close();
        serde_json::from_slice(&out).expect("ga_format is JSON")
    }
}

use crate::splice::{Cap, CapMember, Node, Rule, SetMember, UnderMember};

const MAX_OUTPUT_TOKENS: &str = "max_output_tokens";
// Pre-GA spelling that a far end may still accept.
const MAX_RESPONSE_OUTPUT_TOKENS: &str = "max_response_output_tokens";

const GENERATION_CONFIG: &str = "generationConfig";
const GENERATION_CONFIG_PATH: &[&str] = &[GENERATION_CONFIG];
const MAX_OUTPUT_TOKENS_LIVE: &str = "maxOutputTokens";

// Stored `prompt` carries its own instructions/tools, so cut it alongside them.
const REALTIME_CUT: &[&str] = &["instructions", "tools", "prompt"];
// Cut input transcription because the provider bills an unmetered transcription model.
const TRANSCRIPTION_PATH: &[&str] = &["audio", "input", "transcription"];
const LEGACY_TRANSCRIPTION: &str = "input_audio_transcription";
// Replaced wholesale so partial merges cannot mix VAD variants or keep undeclared fields.
const WHOLE: &[&str] = &[
    "turn_detection",
    "voice",
    "tool_choice",
    "voiceConfig",
    "format",
];
const LIVE_CUT: &[&str] = &["systemInstruction", "tools", "inputAudioTranscription"];

fn output_ceiling(locked: &SessionConfig) -> Option<u64> {
    match locked.max_output_tokens {
        Some(MaxOutputTokens::Limit(n)) => Some(u64::from(n)),
        _ => None,
    }
}

fn realtime_ceiling(locked: &SessionConfig) -> Option<u64> {
    match locked.max_output_tokens.map(MaxOutputTokens::realtime) {
        Some(MaxOutputTokens::Limit(n)) => Some(u64::from(n)),
        _ => None,
    }
}

enum SpecVal {
    Leaf(Vec<u8>),
    Obj(Vec<(Cow<'static, str>, SpecVal)>),
}

fn leaf_str(s: &str) -> SpecVal {
    let mut out = Vec::new();
    json_wire::put_str(&mut out, s);
    SpecVal::Leaf(out)
}

fn leaf_u32(n: u32) -> SpecVal {
    let mut out = Vec::new();
    json_wire::put_u64(&mut out, u64::from(n));
    SpecVal::Leaf(out)
}

fn leaf_bool(b: bool) -> SpecVal {
    SpecVal::Leaf(if b {
        b"true".to_vec()
    } else {
        b"false".to_vec()
    })
}

fn format_spec(format: AudioFormat) -> SpecVal {
    match format {
        AudioFormat::Pcm16 => SpecVal::Obj(vec![
            (Cow::Borrowed("rate"), leaf_u32(24_000)),
            (Cow::Borrowed("type"), leaf_str("audio/pcm")),
        ]),
        AudioFormat::G711Ulaw => {
            SpecVal::Obj(vec![(Cow::Borrowed("type"), leaf_str("audio/pcmu"))])
        }
        AudioFormat::G711Alaw => {
            SpecVal::Obj(vec![(Cow::Borrowed("type"), leaf_str("audio/pcma"))])
        }
        AudioFormat::Pcm16At16k => SpecVal::Obj(vec![
            (Cow::Borrowed("rate"), leaf_u32(16_000)),
            (Cow::Borrowed("type"), leaf_str("audio/pcm")),
        ]),
    }
}

fn head(key: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(key.len() + 3);
    json_wire::put_str(&mut out, key);
    out.push(b':');
    out
}

fn write_fresh_spec(locked: &[(Cow<'static, str>, SpecVal)], caps: &[Cap], out: &mut Vec<u8>) {
    let mut keys: Vec<&str> = Vec::with_capacity(locked.len() + caps.len());
    for (k, _) in locked {
        keys.push(k.as_ref());
    }
    for c in caps.iter().filter(|c| c.when_absent) {
        if let Some(&first) = c.path.first() {
            keys.push(first);
        } else {
            keys.push(c.key);
        }
    }
    keys.sort();
    keys.dedup();

    out.push(b'{');
    let mut first = true;
    for key in keys {
        if !first {
            out.push(b',');
        }
        first = false;
        json_wire::put_str(out, key);
        out.push(b':');

        if let Some(direct) = caps
            .iter()
            .rev()
            .find(|c| c.when_absent && c.path.is_empty() && c.key == key)
        {
            json_wire::put_u64(out, direct.ceiling);
            continue;
        }
        let sub_caps: Vec<Cap> = caps
            .iter()
            .filter(|c| c.when_absent && c.path.first() == Some(&key))
            .map(|c| Cap {
                path: &c.path[1..],
                ..*c
            })
            .collect();
        match locked
            .iter()
            .find(|(k, _)| k.as_ref() == key)
            .map(|(_, v)| v)
        {
            Some(SpecVal::Obj(sub_locked)) => write_fresh_spec(sub_locked, &sub_caps, out),
            Some(SpecVal::Leaf(raw)) => out.extend_from_slice(raw),
            None => write_fresh_spec(&[], &sub_caps, out),
        }
    }
    out.push(b'}');
}

fn level_spec(
    cut: &[&'static str],
    cut_under: &[&'static [&'static str]],
    set: &[(Cow<'static, str>, SpecVal)],
    caps: &[Cap],
) -> Node {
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
        let sub_set = match set.iter().find(|(k, _)| k.as_ref() == name).map(|(_, v)| v) {
            Some(SpecVal::Obj(locked)) if !WHOLE.contains(&name) => locked.as_slice(),
            _ => &[],
        };
        node.children
            .push(level_spec(&sub_cut, &sub_under, sub_set, &below_caps(name)));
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
        let sub = below_caps(key.as_ref());
        let (merge, whole) = match value {
            SpecVal::Obj(locked) => {
                let mut whole = Vec::new();
                write_fresh_spec(locked, &sub, &mut whole);
                (
                    (!WHOLE.contains(&key.as_ref())).then(|| child(&mut node, key.as_ref())),
                    whole,
                )
            }
            SpecVal::Leaf(raw) => (None, raw.clone()),
        };
        node.set.push(SetMember {
            key: key.as_ref().to_owned(),
            head: head(key.as_ref()),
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
    for parent in under
        .into_iter()
        .filter(|p| !set.iter().any(|(k, _)| k.as_ref() == *p))
    {
        let sub = below_caps(parent);
        let at = child(&mut node, parent);
        let mut fresh_bytes = Vec::new();
        write_fresh_spec(&[], &sub, &mut fresh_bytes);
        node.under.push(UnderMember {
            key: parent,
            head: head(parent),
            child: at,
            when_absent: sub.iter().any(|c| c.when_absent),
            fresh: fresh_bytes,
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

#[cfg(test)]
fn spec_from_value(value: &serde_json::Value) -> SpecVal {
    match value {
        serde_json::Value::Object(map) => SpecVal::Obj(
            map.iter()
                .map(|(k, v)| (Cow::Owned(k.clone()), spec_from_value(v)))
                .collect(),
        ),
        other => SpecVal::Leaf(serde_json::to_vec(other).unwrap_or_default()),
    }
}

/// Declarative splice specification compiled into a [`Rule`] (test-only DOM builder).
#[cfg(test)]
#[derive(Debug)]
pub struct RuleSpec {
    /// Top-level member holding the governed object.
    pub at: &'static str,
    /// Keys stripped directly under `at`.
    pub cut: Vec<&'static str>,
    /// Nested key paths stripped under `at`.
    pub cut_under: Vec<&'static [&'static str]>,
    /// Locked members overlaid onto the caller object (objects merge per-key unless in `WHOLE`).
    pub set: serde_json::Map<String, serde_json::Value>,
    /// Match keys under lowerCamelCase protobuf JSON names.
    pub proto_names: bool,
    /// Numeric ceilings enforced on caller fields ([`Cap`]).
    pub caps: Vec<Cap>,
}

#[cfg(test)]
impl RuleSpec {
    /// Compiles this specification into a [`Rule`].
    #[must_use]
    pub fn compile(&self) -> Rule {
        let entries: Vec<(Cow<'static, str>, SpecVal)> = self
            .set
            .iter()
            .map(|(k, v)| (Cow::Owned(k.clone()), spec_from_value(v)))
            .collect();
        Rule {
            at: self.at,
            proto_names: self.proto_names,
            node: level_spec(&self.cut, &self.cut_under, &entries, &self.caps),
        }
    }
}

fn encode_voice(voice: &Voice) -> Vec<u8> {
    let mut out = Vec::new();
    match voice {
        Voice::Name(name) => json_wire::put_str(&mut out, name),
        Voice::Custom { id } => {
            let mut o = Obj::open(&mut out);
            o.field_str("id", id);
            o.close();
        }
    }
    out
}

fn encode_ga_vad(vad: &Option<IrVad>) -> Vec<u8> {
    let mut out = Vec::new();
    match vad {
        None => json_wire::put_null(&mut out),
        Some(vad) => {
            let mut o = Obj::open(&mut out);
            write_ga_vad_fields(vad, &mut o);
            o.close();
        }
    }
    out
}

fn encode_modalities(modalities: &[String]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut arr = Arr::open(&mut out);
    for m in modalities {
        arr.elem_str(m);
    }
    arr.close();
    out
}

fn realtime_configure_set(locked: &SessionConfig) -> Vec<(Cow<'static, str>, SpecVal)> {
    let mut set = Vec::new();
    let mut input = Vec::new();
    if let Some(format) = locked.input_audio_format {
        input.push((Cow::Borrowed("format"), format_spec(format)));
    }
    if let Some(vad) = &locked.turn_detection {
        input.push((
            Cow::Borrowed("turn_detection"),
            SpecVal::Leaf(encode_ga_vad(vad)),
        ));
    }
    let mut output = Vec::new();
    if let Some(format) = locked.output_audio_format {
        output.push((Cow::Borrowed("format"), format_spec(format)));
    }
    if let Some(voice) = &locked.voice {
        output.push((Cow::Borrowed("voice"), SpecVal::Leaf(encode_voice(voice))));
    }
    let mut audio = Vec::new();
    if !input.is_empty() {
        audio.push((Cow::Borrowed("input"), SpecVal::Obj(input)));
    }
    if !output.is_empty() {
        audio.push((Cow::Borrowed("output"), SpecVal::Obj(output)));
    }
    if !audio.is_empty() {
        set.push((Cow::Borrowed("audio"), SpecVal::Obj(audio)));
    }
    if let Some(instructions) = &locked.instructions {
        set.push((Cow::Borrowed("instructions"), leaf_str(instructions)));
    }
    if !locked.modalities.is_empty() {
        set.push((
            Cow::Borrowed("output_modalities"),
            SpecVal::Leaf(encode_modalities(&locked.modalities)),
        ));
    }
    if let Some(choice) = &locked.tool_choice {
        set.push((
            Cow::Borrowed("tool_choice"),
            SpecVal::Leaf(choice.as_bytes().to_vec()),
        ));
    }
    if !locked.tools.is_empty() {
        let mut tools_bytes = Vec::new();
        let mut arr = Arr::open(&mut tools_bytes);
        write_realtime_tools_elems(&locked.tools, &mut arr);
        arr.close();
        set.push((Cow::Borrowed("tools"), SpecVal::Leaf(tools_bytes)));
    }
    if let Some(limit) = locked.context_window_tokens {
        let out_reserve = match locked.max_output_tokens.map(MaxOutputTokens::realtime) {
            Some(MaxOutputTokens::Limit(n)) => n,
            _ => 0,
        };
        set.push((
            Cow::Borrowed("truncation"),
            SpecVal::Obj(vec![
                (
                    Cow::Borrowed("retention_ratio"),
                    SpecVal::Leaf(b"1.0".to_vec()),
                ),
                (
                    Cow::Borrowed("token_limits"),
                    SpecVal::Obj(vec![(
                        Cow::Borrowed("post_instructions"),
                        leaf_u32(limit.saturating_sub(out_reserve)),
                    )]),
                ),
                (Cow::Borrowed("type"), leaf_str("retention_ratio")),
            ]),
        ));
    }
    set.push((Cow::Borrowed("type"), leaf_str("realtime")));
    set
}

/// The locked output ceiling on both spellings of it: the GA one is always written, the legacy one
/// only where the caller wrote it.
fn realtime_caps(locked: &SessionConfig) -> Vec<Cap> {
    realtime_ceiling(locked)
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
        .unwrap_or_default()
}

pub(crate) fn realtime_configure_rule(locked: &SessionConfig) -> Rule {
    let set = realtime_configure_set(locked);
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
    let caps = realtime_caps(locked);
    Rule {
        at: "session",
        proto_names: false,
        node: level_spec(&cut, &[TRANSCRIPTION_PATH], &set, &caps),
    }
}

/// OpenAI Realtime's `response.create` rule: a caller's own `max_output_tokens` never lifts the
/// ceiling, and a response is spoken in the locked voice and output format (each spelling).
pub(crate) fn realtime_response_rule(locked: &SessionConfig) -> Rule {
    let mut cut = REALTIME_CUT.to_vec();
    let mut output = Vec::new();
    if let Some(format) = locked.output_audio_format {
        cut.push("output_audio_format");
        output.push((Cow::Borrowed("format"), format_spec(format)));
    }
    if let Some(voice) = &locked.voice {
        cut.push("voice");
        output.push((Cow::Borrowed("voice"), SpecVal::Leaf(encode_voice(voice))));
    }
    let mut set = Vec::new();
    if !output.is_empty() {
        set.push((
            Cow::Borrowed("audio"),
            SpecVal::Obj(vec![(Cow::Borrowed("output"), SpecVal::Obj(output))]),
        ));
    }
    if !locked.modalities.is_empty() {
        cut.push("modalities");
        set.push((
            Cow::Borrowed("output_modalities"),
            SpecVal::Leaf(encode_modalities(&locked.modalities)),
        ));
    }
    if let Some(choice) = &locked.tool_choice {
        set.push((
            Cow::Borrowed("tool_choice"),
            SpecVal::Leaf(choice.as_bytes().to_vec()),
        ));
    }
    let caps = realtime_caps(locked);
    Rule {
        at: "response",
        proto_names: false,
        node: level_spec(&cut, &[], &set, &caps),
    }
}

/// A GA `session.update` carrying the locked session directly to wire bytes.
pub(crate) fn realtime_locked_frame_into(
    locked: &SessionConfig,
    mut out: impl std::io::Write,
) -> Option<()> {
    let mut buf = Vec::new();
    let mut o = Obj::open(&mut buf);
    let mut session = Vec::new();
    locked.write_ga_session(false, &mut session);
    o.field_raw("session", &session);
    o.field_str("type", "session.update");
    o.close();
    out.write_all(&buf).ok()
}

fn gemini_configure_set(locked: &SessionConfig) -> Vec<(Cow<'static, str>, SpecVal)> {
    let mut set = Vec::new();
    if let Some(window) = locked.context_window_tokens {
        let trigger = match locked.max_output_tokens {
            Some(MaxOutputTokens::Limit(n)) => window.saturating_sub(n),
            _ => window,
        };
        set.push((
            Cow::Borrowed("contextWindowCompression"),
            SpecVal::Obj(vec![
                (Cow::Borrowed("slidingWindow"), SpecVal::Obj(Vec::new())),
                (Cow::Borrowed("triggerTokens"), leaf_u32(trigger)),
            ]),
        ));
    }
    // `maxOutputTokens` is enforced via `caps` rather than `set`, so omit it from `generationConfig`.
    let mut gc = Vec::new();
    if !locked.modalities.is_empty() {
        let mut mods = Vec::new();
        let mut arr = Arr::open(&mut mods);
        for m in &locked.modalities {
            arr.elem_str_upper(m);
        }
        arr.close();
        gc.push((Cow::Borrowed("responseModalities"), SpecVal::Leaf(mods)));
    }
    if let Some(voice) = &locked.voice {
        let mut vc = Vec::new();
        let mut o = Obj::open(&mut vc);
        match voice {
            Voice::Name(name) => {
                o.field_obj("prebuiltVoiceConfig", |pvc| {
                    pvc.field_str("voiceName", name);
                });
            }
            Voice::Custom { id } => o.field_str("voice", id),
        }
        o.close();
        gc.push((
            Cow::Borrowed("speechConfig"),
            SpecVal::Obj(vec![(Cow::Borrowed("voiceConfig"), SpecVal::Leaf(vc))]),
        ));
    }
    if !gc.is_empty() {
        set.push((Cow::Borrowed(GENERATION_CONFIG), SpecVal::Obj(gc)));
    }
    if let Some(model) = &locked.model {
        let mut raw = Vec::new();
        if model.contains('/') {
            json_wire::put_str(&mut raw, model);
        } else {
            json_wire::put_str_parts(&mut raw, &["models/", model]);
        }
        set.push((Cow::Borrowed("model"), SpecVal::Leaf(raw)));
    }
    if locked.output_transcription {
        set.push((
            Cow::Borrowed("outputAudioTranscription"),
            SpecVal::Obj(Vec::new()),
        ));
    }
    match &locked.turn_detection {
        None => {}
        Some(None) => {
            set.push((
                Cow::Borrowed("realtimeInputConfig"),
                SpecVal::Obj(vec![(
                    Cow::Borrowed("automaticActivityDetection"),
                    SpecVal::Obj(vec![(Cow::Borrowed("disabled"), leaf_bool(true))]),
                )]),
            ));
        }
        Some(Some(IrVad::ServerVad {
            prefix_padding_ms,
            silence_duration_ms,
            interrupt_response,
            ..
        })) => {
            let handling = if *interrupt_response {
                "START_OF_ACTIVITY_INTERRUPTS"
            } else {
                "NO_INTERRUPTION"
            };
            set.push((
                Cow::Borrowed("realtimeInputConfig"),
                SpecVal::Obj(vec![
                    (Cow::Borrowed("activityHandling"), leaf_str(handling)),
                    (
                        Cow::Borrowed("automaticActivityDetection"),
                        SpecVal::Obj(vec![
                            (Cow::Borrowed("disabled"), leaf_bool(false)),
                            (
                                Cow::Borrowed("prefixPaddingMs"),
                                leaf_u32(*prefix_padding_ms),
                            ),
                            (
                                Cow::Borrowed("silenceDurationMs"),
                                leaf_u32(*silence_duration_ms),
                            ),
                        ]),
                    ),
                ]),
            ));
        }
        Some(Some(IrVad::SemanticVad {
            interrupt_response, ..
        })) => {
            let handling = if *interrupt_response {
                "START_OF_ACTIVITY_INTERRUPTS"
            } else {
                "NO_INTERRUPTION"
            };
            set.push((
                Cow::Borrowed("realtimeInputConfig"),
                SpecVal::Obj(vec![
                    (Cow::Borrowed("activityHandling"), leaf_str(handling)),
                    (
                        Cow::Borrowed("automaticActivityDetection"),
                        SpecVal::Obj(vec![(Cow::Borrowed("disabled"), leaf_bool(false))]),
                    ),
                ]),
            ));
        }
    }
    if let Some(instr) = &locked.instructions {
        let mut parts = Vec::new();
        let mut arr = Arr::open(&mut parts);
        arr.elem_obj(|part| part.field_str("text", instr));
        arr.close();
        set.push((
            Cow::Borrowed("systemInstruction"),
            SpecVal::Obj(vec![(Cow::Borrowed("parts"), SpecVal::Leaf(parts))]),
        ));
    }
    if !locked.tools.is_empty() {
        let mut tools_bytes = Vec::new();
        let mut arr = Arr::open(&mut tools_bytes);
        write_live_tools_elems(&locked.tools, &mut arr);
        arr.close();
        set.push((Cow::Borrowed("tools"), SpecVal::Leaf(tools_bytes)));
    }
    set
}

/// Gemini Live's `setup` rule, locked to `locked`.
pub(crate) fn gemini_configure_rule(locked: &SessionConfig) -> Rule {
    let set = gemini_configure_set(locked);
    let cut_under: Vec<&'static [&'static str]> = if locked.voice.is_some() {
        vec![&[GENERATION_CONFIG, "speechConfig", "multiSpeakerVoiceConfig"]]
    } else {
        Vec::new()
    };
    let caps: Vec<Cap> = output_ceiling(locked)
        .map(|ceiling| Cap {
            path: GENERATION_CONFIG_PATH,
            key: MAX_OUTPUT_TOKENS_LIVE,
            floor: 1,
            ceiling,
            when_absent: true,
        })
        .into_iter()
        .collect();
    Rule {
        at: "setup",
        proto_names: true,
        node: level_spec(LIVE_CUT, &cut_under, &set, &caps),
    }
}

/// A Gemini Live `setup` carrying the locked session.
pub(crate) fn gemini_locked_frame_into(
    locked: &SessionConfig,
    mut out: impl std::io::Write,
) -> Option<()> {
    let mut buf = Vec::new();
    write_gemini_setup(locked, &mut buf);
    out.write_all(&buf).ok()
}

#[cfg(test)]
#[path = "config_tests.rs"]
mod tests;
