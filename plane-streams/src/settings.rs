// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! The plane's settings.
//!
//! The bag is the `streams:` section itself (the locked `session`, its ceilings), with core's
//! `public_url` written at `/public_url` by core, and the section's `models`: the plane's members at
//! its declared member path ([`MEMBER_PATH`]), which core reads with its own member grammar and the
//! plane passes over (they stay in the bag as written). Streaming is new in 1.6.0: no older shape is
//! read or converted, and a key the section does not own is refused.

use crate::config::StreamsCfg;

/// The key core writes its top-level `public_url` under (D_PUBLIC_URL_PATH is `/public_url`).
const PUBLIC_URL_KEY: &str = "public_url";

/// The one root config key this plane owns (`D_ROOT_TERM`): core hands the plane the whole
/// `streams:` block, opaque.
pub const ROOT_TERM: &str = crate::plane::ROOT_TERM;

/// The key of the section's member map: core's, read at [`MEMBER_PATH`].
const MEMBERS_KEY: &str = "models";

/// Where this plane's members sit in its block (`D_UPSTREAM_PATH`, RFC 6901): every entry of the
/// section's `models` map is one member, read by core with its member grammar and served on this
/// plane alone (ROOT-TERM-CUT G4).
pub const MEMBER_PATH: &str = "/models/*";

/// Where this plane's member sets sit in its block (`D_GROUP_PATH`, RFC 6901): every entry of the
/// section's `pools` map is one set. Disjoint from [`MEMBER_PATH`].
pub const GROUP_PATH: &str = "/pools/*";

/// `D_METRIC_LABEL` (plane kind, 1.6 growth): the `(slot, word)` pairs this plane states, the label keys core
/// publishes a member set and a member under and the nouns it speaks them in.
pub const METRIC_WORDS: &[(&str, &str)] = &[
    ("member_set_label", "pool"),
    ("member_label", "model"),
    ("noun.member_set", "pool"),
    ("noun.member_sets", "pools"),
    ("noun.member", "model"),
    ("noun.members", "models"),
];

/// The plane's settings, read.
#[derive(Debug)]
pub struct Read {
    /// The section the plane runs on.
    pub cfg: StreamsCfg,
    pub(crate) selection: crate::selection::Selection,
}

/// Judge `settings` with the plane's grammar; an empty bag is the default section.
///
/// # Errors
/// The words the operator is refused in, naming the setting.
pub fn read(settings: &[u8]) -> Result<Read, String> {
    if settings.is_empty() {
        return Ok(Read {
            cfg: StreamsCfg::default(),
            selection: crate::selection::Selection::default(),
        });
    }
    let serde_json::Value::Object(mut bag) =
        serde_json::from_slice::<serde_json::Value>(settings).map_err(|e| e.to_string())?
    else {
        return Err("streams settings: must be an object".to_owned());
    };
    // Core's value: the plane never reads it from the operator's bag, but the bag still holds to the
    // grammar the schema states for it (a string or null).
    check_public_url(bag.remove(PUBLIC_URL_KEY).as_ref(), PUBLIC_URL_KEY)?;
    let mut section = serde_json::Value::Object(bag);
    // The section's members are core's: it reads each with its member grammar (MEMBER_PATH), so the
    // plane reads the provider, entry name and upstream name for selection.
    let mut members = None;
    if let serde_json::Value::Object(keys) = &mut section {
        if let Some(map) = keys.remove(MEMBERS_KEY) {
            match map {
                serde_json::Value::Object(map) => members = Some(map),
                serde_json::Value::Null => {}
                _ => {
                    return Err(format!(
                        "streams settings: `{ROOT_TERM}.{MEMBERS_KEY}` must be a map of members"
                    ));
                }
            }
        }
    }
    let doors = section
        .as_object_mut()
        .and_then(|keys| keys.remove("doors"));
    let mut session = section
        .get_mut("session")
        .and_then(serde_json::Value::as_object_mut);
    // Only the legacy reader accepts session.model. The request-time session lock
    // receives its model from selection or a redeemed ticket.
    let legacy_model = session.as_deref_mut().and_then(|s| s.remove("model"));
    if doors.is_some() && legacy_model.is_some() {
        return Err("streams.session.model has been replaced by streams.doors".into());
    }
    let legacy_model: Option<String> = legacy_model
        .map(serde_json::from_value)
        .transpose()
        .map_err(|e| format!("streams.session.model: {e}"))?
        .flatten();
    let voices = match session.and_then(|s| s.remove("voice")) {
        None | Some(serde_json::Value::Null) => None,
        Some(value) if value.as_object().is_some_and(|m| !m.contains_key("id")) => Some(value),
        Some(value) if doors.is_none() => {
            let voice = value
                .as_str()
                .or_else(|| {
                    value
                        .as_object()
                        .filter(|m| m.len() == 1)?
                        .get("id")?
                        .as_str()
                })
                .ok_or("streams.session.voice: expected a voice name")?;
            Some(crate::selection::legacy_voices(voice))
        }
        Some(_) => {
            return Err(
                "streams.session.voice: expected a map of provider protocols to voices".into(),
            )
        }
    };
    let cfg = serde_json::from_value::<StreamsCfg>(section).map_err(|e| e.to_string())?;
    if let Some(reason) = cfg.ceilings_conflict() {
        return Err(reason);
    }
    let selection =
        crate::selection::Selection::read(members, doors, voices, legacy_model.as_deref())?;
    if selection.can_reach_live() {
        crate::dialect::validate_lock(&cfg.session).map_err(String::from)?;
    }
    Ok(Read { selection, cfg })
}

/// Check the schema's grammar for a core-owned public URL.
fn check_public_url(value: Option<&serde_json::Value>, path: &str) -> Result<(), String> {
    if value.is_some_and(|url| !(url.is_string() || url.is_null())) {
        return Err(format!(
            "streams settings: `{path}` must be a string or null"
        ));
    }
    Ok(())
}

#[cfg(test)]
#[path = "tests/settings_tests.rs"]
mod tests;
