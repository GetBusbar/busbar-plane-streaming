// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! Settings parser for the `streams:` configuration section.

use std::collections::BTreeMap;
use std::fmt;

use bumpalo::Bump;
use serde::de::{MapAccess, Visitor};
use serde::{Deserialize, Deserializer};

use crate::codec::ir::codec::peek::Lite;
use crate::codec::ir::config::{RawJson, SessionConfig, Voice};
use crate::config::{StreamsCfg, StrictSessionBuilder};
use crate::selection::{Doors, Member};

const PUBLIC_URL_KEY: &str = "public_url";

/// Root configuration key owned by this plane (`D_ROOT_TERM`).
pub const ROOT_TERM: &str = crate::plane::ROOT_TERM;

const MEMBERS_KEY: &str = "models";

/// RFC 6901 pointer to this plane's members (`D_UPSTREAM_PATH`).
pub const MEMBER_PATH: &str = "/models/*";

/// Metric label keys and member nouns declared via `D_METRIC_LABEL`.
pub const METRIC_WORDS: &[(&str, &str)] = &[
    ("member_set_label", "pool"),
    ("member_label", "model"),
    ("noun.member", "model"),
    ("noun.members", "models"),
];

/// Parsed `streams:` settings and resolved model/voice selection.
#[derive(Debug)]
pub struct Read {
    /// Validated `streams:` configuration.
    pub cfg: StreamsCfg,
    pub(crate) selection: crate::selection::Selection,
}

fn deserialize_present<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
    d: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

struct SessionParts {
    session: SessionConfig,
    legacy_model: Option<RawJson>,
    voice: Option<RawJson>,
}

impl<'de> Deserialize<'de> for SessionParts {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct PartsVisitor;

        impl<'de> Visitor<'de> for PartsVisitor {
            type Value = SessionParts;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("streams.session: expected an object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut builder = StrictSessionBuilder::default();
                let mut legacy_model = None;
                let mut voice = None;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "model" => legacy_model = Some(map.next_value::<RawJson>()?),
                        "voice" => voice = Some(map.next_value::<RawJson>()?),
                        _ => builder.feed(&key, &mut map)?,
                    }
                }
                Ok(SessionParts {
                    session: builder.finish()?,
                    legacy_model,
                    voice,
                })
            }
        }

        d.deserialize_map(PartsVisitor)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSettings {
    #[serde(default, deserialize_with = "deserialize_present")]
    public_url: Option<RawJson>,
    #[serde(default, deserialize_with = "deserialize_present")]
    models: Option<RawJson>,
    #[serde(default, deserialize_with = "deserialize_present")]
    doors: Option<RawJson>,
    #[serde(default, deserialize_with = "deserialize_present")]
    session: Option<SessionParts>,
    #[serde(default)]
    session_max_secs: Option<std::num::NonZeroU32>,
    #[serde(default)]
    bridge: crate::ir::bridge::Limits,
    #[serde(default, deserialize_with = "deserialize_present")]
    context_window_tokens: Option<u32>,
    #[serde(default, deserialize_with = "deserialize_present")]
    max_output_tokens: Option<u32>,
}

/// Parses and validates the `streams:` settings JSON; an empty slice returns defaults.
///
/// # Errors
/// Returns an operator-facing message naming the invalid setting.
pub fn read(settings: &[u8]) -> Result<Read, String> {
    if settings.is_empty() {
        return Ok(Read {
            cfg: StreamsCfg::default(),
            selection: crate::selection::Selection::default(),
        });
    }
    if settings.trim_ascii_start().first() != Some(&b'{') {
        return Err("streams settings: must be an object".to_owned());
    }
    let raw: RawSettings = serde_json::from_slice(settings).map_err(|e| e.to_string())?;
    check_public_url(raw.public_url.as_ref(), PUBLIC_URL_KEY)?;

    let members: BTreeMap<String, Member> = match raw.models {
        None => BTreeMap::new(),
        Some(models) if models.as_str() == "null" => BTreeMap::new(),
        Some(models) if models.as_bytes().first() == Some(&b'{') => {
            serde_json::from_str(models.as_str()).map_err(|e| format!("streams.models: {e}"))?
        }
        Some(_) => {
            return Err(format!(
                "streams settings: `{ROOT_TERM}.{MEMBERS_KEY}` must be a map of members"
            ));
        }
    };

    let doors_present = raw.doors.is_some();
    let doors: Option<Doors> = raw
        .doors
        .map(|d| serde_json::from_str(d.as_str()).map_err(|e| format!("streams.doors: {e}")))
        .transpose()?;

    let (session, legacy_model_raw, voice_raw) = match raw.session {
        Some(parts) => (parts.session, parts.legacy_model, parts.voice),
        None => (StreamsCfg::default().session, None, None),
    };

    if doors_present && legacy_model_raw.is_some() {
        return Err("streams.session.model has been replaced by streams.doors".into());
    }
    let legacy_model: Option<String> = legacy_model_raw
        .map(|m| {
            serde_json::from_str::<Option<String>>(m.as_str())
                .map_err(|e| format!("streams.session.model: {e}"))
        })
        .transpose()?
        .flatten();

    let voices = parse_voices(voice_raw.as_ref(), doors_present)?;

    let defaults = StreamsCfg::default();
    let cfg = StreamsCfg {
        session,
        session_max_secs: raw.session_max_secs,
        bridge: raw.bridge,
        context_window_tokens: raw
            .context_window_tokens
            .unwrap_or(defaults.context_window_tokens),
        max_output_tokens: raw.max_output_tokens.unwrap_or(defaults.max_output_tokens),
    };
    if let Some(reason) = cfg.ceilings_conflict() {
        return Err(reason);
    }
    let selection =
        crate::selection::Selection::read(members, doors, voices, legacy_model.as_deref())?;
    if selection.can_reach_live() {
        crate::dialect::validate_live_lock(&cfg.session).map_err(String::from)?;
    }
    if selection.can_reach_realtime() {
        crate::dialect::validate_realtime_lock(&cfg.session).map_err(String::from)?;
    }
    Ok(Read { selection, cfg })
}

fn parse_voices(
    voice_raw: Option<&RawJson>,
    doors_present: bool,
) -> Result<Option<BTreeMap<String, Voice>>, String> {
    let Some(raw) = voice_raw else {
        return Ok(None);
    };
    if raw.as_str() == "null" {
        return Ok(None);
    }
    let arena = Bump::new();
    let parsed = Lite::read_in(raw.as_bytes(), &arena)
        .ok_or_else(|| "streams.session.voice: expected a voice name".to_owned())?;
    if matches!(parsed, Lite::Obj(_)) && parsed.get("id").is_none() {
        let map: BTreeMap<String, String> = serde_json::from_str(raw.as_str())
            .map_err(|e| format!("streams.session.voice: {e}"))?;
        let named = map.into_iter().map(|(p, name)| (p, Voice::Name(name)));
        return Ok(Some(named.collect()));
    }
    if !doors_present {
        let legacy = match &parsed {
            Lite::Str(s) => Some(Voice::Name(s.to_string())),
            Lite::Obj(members) if members.len() == 1 && members[0].0 == "id" => {
                match &members[0].1 {
                    Lite::Str(s) => Some(Voice::Custom { id: s.to_string() }),
                    _ => None,
                }
            }
            _ => None,
        }
        .ok_or("streams.session.voice: expected a voice name")?;
        return Ok(Some(crate::selection::legacy_voices(&legacy)));
    }
    Err("streams.session.voice: expected a map of provider protocols to voices".into())
}

/// Check the schema's grammar for a core-owned public URL.
fn check_public_url(value: Option<&RawJson>, path: &str) -> Result<(), String> {
    if value.is_some_and(|url| {
        let bytes = url.as_bytes();
        !(bytes == b"null" || bytes.first() == Some(&b'"'))
    }) {
        return Err(format!(
            "streams settings: `{path}` must be a string or null"
        ));
    }
    Ok(())
}

#[cfg(test)]
#[path = "tests/settings_tests.rs"]
mod tests;
