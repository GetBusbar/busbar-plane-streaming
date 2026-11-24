// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! THE `streams:` SECTION — the voice plane's config grammar, and the one place its values are read.

use crate::codec::ir::config::{IrVad, MaxOutputTokens, SessionConfig};
use serde::{Deserialize, Deserializer, Serialize};

/// THE PLANE'S SESSION CEILING, in seconds: the longest a live session of this plane lives. The value
/// is the provider's specification: OpenAI's Realtime guide, "Session lifecycle": "The maximum
/// duration of a Realtime session is 60 minutes."
/// (<https://developers.openai.com/api/docs/guides/realtime-conversations>, read 19 Nov 2026). Every
/// socket door's far end speaks OpenAI Realtime except Gemini Live, whose own (shorter) limit its
/// server enforces by ending the session itself; so 60 minutes is the longest any session the plane
/// relays can live. The plane states it to the engine (`D_SESSION_CEILING_S`), which enforces it.
pub const SESSION_CEILING_SECS: u32 = 3600;

/// Default basis for the provider's history management threshold (32768 tokens).
fn default_context_window_tokens() -> u32 {
    32_768
}
/// Per-response output-token ceiling default — 4096 tokens.
fn default_max_output_tokens() -> u32 {
    4096
}

/// The locked session defaults an absent `streams.session:` opens with.
fn default_session() -> SessionConfig {
    SessionConfig {
        turn_detection: Some(Some(IrVad::default())),
        ..SessionConfig::default()
    }
}

/// The flat session keys the plane models and translates into provider wire settings.
pub(crate) const SESSION_KEYS: &[&str] = &[
    "modalities",
    "instructions",
    "voice",
    "input_audio_format",
    "output_audio_format",
    "turn_detection",
    "tools",
    "tool_choice",
    "max_output_tokens",
];

/// The keys a `streams.session.turn_detection` of each `type` may name ([`IrVad`]).
pub(crate) const VAD_KEYS: &[(&str, &[&str])] = &[
    (
        "server_vad",
        &[
            "type",
            "threshold",
            "prefix_padding_ms",
            "silence_duration_ms",
            "create_response",
            "interrupt_response",
            "idle_timeout_ms",
        ],
    ),
    (
        "semantic_vad",
        &[
            "type",
            "eagerness",
            "create_response",
            "interrupt_response",
            "idle_timeout_ms",
        ],
    ),
];

/// The first key under `streams.session` the plane does not model, as its path; `None` when
/// every key is one it models.
fn unknown_session_key(session: &serde_json::Value) -> Option<String> {
    let session = session.as_object()?;
    if let Some(key) = session.keys().find(|k| !SESSION_KEYS.contains(&k.as_str())) {
        return Some(format!("session.{key}"));
    }
    if let Some(key) = session
        .get("voice")
        .and_then(serde_json::Value::as_object)
        .and_then(|voice| voice.keys().find(|key| key.as_str() != "id"))
    {
        return Some(format!("session.voice.{key}"));
    }
    let vad = session.get("turn_detection")?.as_object()?;
    let ty = vad.get("type")?.as_str()?;
    let (_, keys) = VAD_KEYS.iter().find(|(t, _)| *t == ty)?;
    vad.keys()
        .find(|k| !keys.contains(&k.as_str()))
        .map(|key| format!("session.turn_detection.{key}"))
}

/// `streams.session`, read strictly: a key the plane does not model is refused with its path,
/// never dropped.
fn strict_session<'de, D: Deserializer<'de>>(d: D) -> Result<SessionConfig, D::Error> {
    use serde::de::Error as _;
    let value = serde_json::Value::deserialize(d)?;
    let object = value
        .as_object()
        .ok_or_else(|| D::Error::custom("streams.session: expected an object"))?;
    if let Some(path) = unknown_session_key(&value) {
        return Err(D::Error::custom(format!(
            "streams.{path}: not a key of the locked session"
        )));
    }
    let default_vad = !object.contains_key("turn_detection");
    let authored_vad = value
        .get("turn_detection")
        .and_then(serde_json::Value::as_object)
        .map(|vad| {
            [
                "threshold",
                "create_response",
                "eagerness",
                "idle_timeout_ms",
            ]
            .into_iter()
            .filter(|key| vad.contains_key(*key) && !vad[*key].is_null())
            .collect()
        });
    let written = SESSION_KEYS
        .iter()
        .copied()
        .filter(|k| value.get(*k).is_some())
        .collect();
    let mut session = SessionConfig::deserialize(value).map_err(D::Error::custom)?;
    session.written = written;
    session.authored_vad = Some(authored_vad.unwrap_or_default());
    if default_vad {
        session.turn_detection = default_session().turn_detection;
    }

    if session.max_output_tokens == Some(MaxOutputTokens::Limit(0)) {
        return Err(D::Error::custom(
            "streams.session.max_output_tokens: 0 is refused (a response capped at no token \
             cannot answer)",
        ));
    }
    if let Some(at) = session
        .tools
        .iter()
        .position(|t| t.get("type").and_then(serde_json::Value::as_str) == Some("mcp"))
    {
        return Err(D::Error::custom(format!(
            "streams.session.tools[{at}]: a provider-executed \"mcp\" tool is refused (the \
             provider runs it outside the plane, so its calls pass the lock unmetered)"
        )));
    }
    let one = matches!(session.modalities.as_slice(), [m] if m == "audio" || m == "text");
    if !session.modalities.is_empty() && !one {
        return Err(D::Error::custom(format!(
            "streams.session.modalities: {:?} is not one of [\"audio\"] or [\"text\"] (a realtime \
             session answers in one modality)",
            session.modalities
        )));
    }
    Ok(session)
}

/// The `streams:` section: flat session settings translated into each provider wire format,
/// together with the plane's resource ceilings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StreamsCfg {
    /// The locked session defaults every live session opens with (media formats, voice, instructions,
    /// turn_detection/VAD, tool set, per-response max_output_tokens). Absent ⇒ [`default_session`]
    /// (server_vad, 500ms silence).
    #[serde(default = "default_session", deserialize_with = "strict_session")]
    pub session: SessionConfig,
    /// Hard session wall-clock ceiling, in seconds. OPTIONAL, with no default: absent ⇒ the plane's
    /// own stated ceiling ([`SESSION_CEILING_SECS`]), which the engine enforces. Zero is refused at
    /// parse (a ceiling that closes every session at its open is not a ceiling), and so is a
    /// negative figure or one above [`SESSION_CEILING_SECS`] (the operator may shorten a session,
    /// never lift it past what the provider allows).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_max_secs: Option<std::num::NonZeroU32>,
    /// Per-session bridge bounds and configure timer.
    #[serde(default)]
    pub bridge: crate::ir::bridge::Limits,
    /// Basis for provider history management after reserving tokens for output. Default 32768.
    /// OpenAI Realtime limits the conversation after instructions and tool definitions. Gemini Live
    /// uses a compression trigger checked before a turn.
    #[serde(default = "default_context_window_tokens")]
    pub context_window_tokens: u32,
    /// Output-token ceiling per response. Default 4096.
    #[serde(default = "default_max_output_tokens")]
    pub max_output_tokens: u32,
}

/// `streams.media` of a 1.5 settings bag: the one datagram port busbar terminated the browser's media on. It is core route config now (`routes.<id>.media`): `settings` hands it over once as `CORE_CFG(ROUTE_MEDIA)` and the section no longer holds it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MediaCfg {
    /// The `ip:port` the port binds; the one candidate every association advertises, so never a
    /// wildcard.
    pub listen: String,
}

impl StreamsCfg {
    /// Why the configured limits are invalid, if any. Require a positive output cap and a
    /// positive history management threshold after reserving that cap.
    #[must_use]
    pub fn ceilings_conflict(&self) -> Option<String> {
        if let Some(secs) = self
            .session_max_secs
            .filter(|s| s.get() > SESSION_CEILING_SECS)
        {
            return Some(format!(
                "streams.session_max_secs: {secs} is above the plane's session ceiling of \
                 {SESSION_CEILING_SECS} s (the longest session OpenAI Realtime allows)"
            ));
        }
        if let Some(key) = self.bridge.zero_bound() {
            return Some(format!(
                "streams.bridge.{key}: 0 is refused (a translated session could hold or wait for \
                 nothing)"
            ));
        }
        if self.max_output_tokens == 0 {
            return Some(
                "streams.max_output_tokens: 0 is refused (a response capped at no token cannot \
                 answer)"
                    .to_string(),
            );
        }
        (self.max_output_tokens >= self.context_window_tokens).then(|| {
            format!(
                "streams.max_output_tokens ({}) must be below streams.context_window_tokens ({}): \
                 the output cap leaves no context window for the conversation",
                self.max_output_tokens, self.context_window_tokens
            )
        })
    }
}

impl Default for StreamsCfg {
    fn default() -> Self {
        StreamsCfg {
            session: default_session(),
            session_max_secs: None,
            bridge: Default::default(),
            context_window_tokens: default_context_window_tokens(),
            max_output_tokens: default_max_output_tokens(),
        }
    }
}

impl StreamsCfg {
    /// Apply the wire model supplied by core for this provider attempt.
    #[must_use]
    pub fn wire_session(&self, mut session: SessionConfig, wire: Option<&str>) -> SessionConfig {
        if let Some(wire) = wire.filter(|wire| !wire.is_empty()) {
            session.model = Some(wire.to_owned());
        }
        session
    }
}

#[cfg(test)]
#[path = "tests/config_tests.rs"]
mod tests;
