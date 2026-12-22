// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! The `streams:` configuration grammar and validation.

use std::fmt;

use bumpalo::Bump;
use serde::de::{Error as _, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};

use crate::codec::ir::codec::peek::Lite;
use crate::codec::ir::config::{
    deserialize_ir_vad_map, opt_audio_fmt, IrVad, MaxOutputTokens, SessionConfig, Voice,
};

/// Maximum live session duration in seconds (matches OpenAI Realtime's 60-minute session limit).
pub const SESSION_CEILING_SECS: u32 = 3600;

fn default_context_window_tokens() -> u32 {
    32_768
}
fn default_max_output_tokens() -> u32 {
    4096
}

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

struct StrictVoice(Option<Voice>);

impl<'de> Deserialize<'de> for StrictVoice {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct VoiceVisitor;

        impl<'de> Visitor<'de> for VoiceVisitor {
            type Value = StrictVoice;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a voice name, custom voice object, or null")
            }

            fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(StrictVoice(None))
            }

            fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(StrictVoice(None))
            }

            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(StrictVoice(Some(Voice::Name(v.to_owned()))))
            }

            fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(StrictVoice(Some(Voice::Name(v))))
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut id: Option<String> = None;
                while let Some(key) = map.next_key::<String>()? {
                    if key == "id" {
                        if id.is_some() {
                            return Err(A::Error::duplicate_field("id"));
                        }
                        id = Some(map.next_value()?);
                    } else {
                        return Err(A::Error::custom(format!(
                            "streams.session.voice.{key}: not a key of the locked session"
                        )));
                    }
                }
                let id = id.ok_or_else(|| A::Error::missing_field("id"))?;
                Ok(StrictVoice(Some(Voice::Custom { id })))
            }
        }

        d.deserialize_any(VoiceVisitor)
    }
}

struct OptAudioFmt(Option<crate::codec::ir::media::AudioFormat>);

impl<'de> Deserialize<'de> for OptAudioFmt {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        opt_audio_fmt::deserialize(d).map(OptAudioFmt)
    }
}

struct StrictTurnDetection {
    vad: Option<IrVad>,
    authored: Vec<&'static str>,
}

impl<'de> Deserialize<'de> for StrictTurnDetection {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct TdVisitor;

        impl<'de> Visitor<'de> for TdVisitor {
            type Value = StrictTurnDetection;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a turn_detection object or null")
            }

            fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(StrictTurnDetection {
                    vad: None,
                    authored: Vec::new(),
                })
            }

            fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(StrictTurnDetection {
                    vad: None,
                    authored: Vec::new(),
                })
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                let mut authored = Vec::new();
                let vad = deserialize_ir_vad_map(map, Some(&mut authored))?;
                Ok(StrictTurnDetection {
                    vad: Some(vad),
                    authored,
                })
            }
        }

        d.deserialize_any(TdVisitor)
    }
}

/// Incremental builder shared between `StreamsCfg`'s `strict_session` and `settings::read`.
#[derive(Default)]
pub(crate) struct StrictSessionBuilder {
    session: SessionConfig,
    seen: [bool; 9],
    authored_vad: Vec<&'static str>,
}

impl StrictSessionBuilder {
    /// Reads one session member directly from `map`, rejecting unmodeled keys.
    pub(crate) fn feed<'de, A: MapAccess<'de>>(
        &mut self,
        key: &str,
        map: &mut A,
    ) -> Result<(), A::Error> {
        match key {
            "modalities" => {
                self.seen[0] = true;
                self.session.modalities = map.next_value()?;
            }
            "instructions" => {
                self.seen[1] = true;
                self.session.instructions = map.next_value()?;
            }
            "voice" => {
                self.seen[2] = true;
                self.session.voice = map.next_value::<StrictVoice>()?.0;
            }
            "input_audio_format" => {
                self.seen[3] = true;
                self.session.input_audio_format = map.next_value::<OptAudioFmt>()?.0;
            }
            "output_audio_format" => {
                self.seen[4] = true;
                self.session.output_audio_format = map.next_value::<OptAudioFmt>()?.0;
            }
            "turn_detection" => {
                self.seen[5] = true;
                let td = map.next_value::<StrictTurnDetection>()?;
                self.session.turn_detection = Some(td.vad);
                self.authored_vad = td.authored;
            }
            "tools" => {
                self.seen[6] = true;
                self.session.tools = map.next_value()?;
            }
            "tool_choice" => {
                self.seen[7] = true;
                self.session.tool_choice = map.next_value()?;
            }
            "max_output_tokens" => {
                self.seen[8] = true;
                self.session.max_output_tokens = map.next_value()?;
            }
            other => {
                return Err(A::Error::custom(format!(
                    "streams.session.{other}: not a key of the locked session"
                )));
            }
        }
        Ok(())
    }

    /// Validates all cross-field invariants and produces the locked [`SessionConfig`].
    pub(crate) fn finish<E: serde::de::Error>(mut self) -> Result<SessionConfig, E> {
        let written: Vec<&'static str> = SESSION_KEYS
            .iter()
            .zip(self.seen)
            .filter_map(|(&k, present)| present.then_some(k))
            .collect();
        self.session.written = written;
        self.session.authored_vad = Some(self.authored_vad);
        if !self.seen[5] {
            self.session.turn_detection = default_session().turn_detection;
        }

        if self.session.max_output_tokens == Some(MaxOutputTokens::Limit(0)) {
            return Err(E::custom(
                "streams.session.max_output_tokens: 0 is refused (a response capped at no token \
                 cannot answer)",
            ));
        }
        let mut arena = Bump::new();
        for (at, tool) in self.session.tools.iter().enumerate() {
            arena.reset();
            let Some(parsed) = Lite::read_in(tool.as_bytes(), &arena) else {
                return Err(E::custom(format!(
                    "streams.session.tools[{at}]: tool exceeds the bounded JSON reader"
                )));
            };
            if matches!(parsed.get("type"), Some(Lite::Str(s)) if s == "mcp") {
                return Err(E::custom(format!(
                    "streams.session.tools[{at}]: a provider-executed \"mcp\" tool is refused (the \
                     provider runs it outside the plane, so its calls pass the lock unmetered)"
                )));
            }
        }
        let one = matches!(self.session.modalities.as_slice(), [m] if m == "audio" || m == "text");
        if !self.session.modalities.is_empty() && !one {
            return Err(E::custom(format!(
                "streams.session.modalities: {:?} is not one of [\"audio\"] or [\"text\"] (a realtime \
                 session answers in one modality)",
                self.session.modalities
            )));
        }
        Ok(self.session)
    }
}

/// Deserializes `streams.session` strictly, refusing unmodeled keys rather than dropping them.
fn strict_session<'de, D: Deserializer<'de>>(d: D) -> Result<SessionConfig, D::Error> {
    struct SessionVisitor;

    impl<'de> Visitor<'de> for SessionVisitor {
        type Value = SessionConfig;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("streams.session: expected an object")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut builder = StrictSessionBuilder::default();
            while let Some(key) = map.next_key::<String>()? {
                builder.feed(&key, &mut map)?;
            }
            builder.finish()
        }
    }

    d.deserialize_map(SessionVisitor)
}

/// The `streams:` configuration section: locked session defaults and resource ceilings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StreamsCfg {
    /// Locked session defaults for every live session (defaults to `server_vad`, 500 ms silence).
    #[serde(default = "default_session", deserialize_with = "strict_session")]
    pub session: SessionConfig,
    /// Optional wall-clock ceiling in seconds (must be in `1..=`[`SESSION_CEILING_SECS`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_max_secs: Option<std::num::NonZeroU32>,
    /// Per-session bridge bounds and configure timer.
    #[serde(default)]
    pub bridge: crate::ir::bridge::Limits,
    /// History-management token budget before subtracting `max_output_tokens` (default 32768).
    #[serde(default = "default_context_window_tokens")]
    pub context_window_tokens: u32,
    /// Output-token ceiling per response (default 4096).
    #[serde(default = "default_max_output_tokens")]
    pub max_output_tokens: u32,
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
