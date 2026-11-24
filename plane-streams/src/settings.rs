// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! The plane's settings, and the one place an older shape is converted: `open` is the migration
//! (MIN-3 round 31), keyed on the bag's own shape, on every load path.
//!
//! The canonical bag is the `streams:` section itself (the locked `session`, its ceilings), with core's
//! `public_url` written at `/public_url` by core, and the section's `models`: the plane's members at
//! its declared member path ([`MEMBER_PATH`]), which core reads with its own member grammar and the
//! plane passes over (they stay in the bag as written). Two older shapes are read and handed back through
//! `Open::settled`:
//!
//! - the 1.5 wrapper `{"streams": {..}, "models": .., "providers": ..}`: the section is lifted out; the
//!   `models` and `providers` sections are not the plane's and are dropped here, so a wrapped
//!   `session.model` that named one of those outer models (not a member of the section's own
//!   `models`) is refused naming `streams.models` (streaming is new in 1.6.0: nothing migrates).
//!   A `public_url` at either level is retained at the canonical path. If both levels specify it, the values must agree.
//! - a `media` key in the section (`{"listen": "ip:port"}`): the browser media listener is core route
//!   config now (`routes.<id>.media`), handed over once as `CORE_CFG(ROUTE_MEDIA)` for the SDP door's
//!   route and removed from the bag.

use crate::config::{MediaCfg, StreamsCfg};

/// The key core writes its top-level `public_url` under (D_PUBLIC_URL_PATH is `/public_url`).
const PUBLIC_URL_KEY: &str = "public_url";

/// The key a 1.5 section held the browser media listener under.
const MEDIA_KEY: &str = "media";

/// The one root config key this plane owns (`D_ROOT_TERM`): core hands the plane the whole
/// `streams:` block, opaque. It is also the key a 1.5 section wrapper held the section under.
pub const ROOT_TERM: &str = crate::plane::ROOT_TERM;

/// The key of the section's member map: core's, read at [`MEMBER_PATH`].
const MEMBERS_KEY: &str = "models";

/// Where this plane's members sit in its block (`D_UPSTREAM_PATH`, RFC 6901): every entry of the
/// section's `models` map is one member, read by core with its member grammar and served on this
/// plane alone (ROOT-TERM-CUT G4).
pub const MEMBER_PATH: &str = "/models/*";

/// The section a 1.5 settings blob carried beside the plane's own that a section never holds (its
/// `models` beside it was core's catalogue; a section's own `models` is its member map).
const HOST_PROVIDERS: &str = "providers";

/// The plane's settings, read.
#[derive(Debug)]
pub struct Read {
    /// The section the plane runs on.
    pub cfg: StreamsCfg,
    pub(crate) selection: crate::selection::Selection,
    /// The canonical bag, when the bag was an older shape (so `settled` can hand it back).
    pub canonical: Option<String>,
    /// The browser media listener an older bag named: core route config now.
    pub media: Option<MediaCfg>,
}

/// Judge `settings` (any supported shape) with the plane's grammar; an empty bag is the default
/// section. The canonical bag handed back for an older shape is the operator's own section as they
/// wrote it (minus `media`), never the plane's defaults filled in.
///
/// # Errors
/// The words the operator is refused in, naming the setting.
pub fn read(settings: &[u8]) -> Result<Read, String> {
    if settings.is_empty() {
        return Ok(Read {
            cfg: StreamsCfg::default(),
            selection: crate::selection::Selection::default(),
            canonical: None,
            media: None,
        });
    }
    let serde_json::Value::Object(mut bag) =
        serde_json::from_slice::<serde_json::Value>(settings).map_err(|e| e.to_string())?
    else {
        return Err("streams settings: must be an object".to_owned());
    };
    let outer_url = bag.remove(PUBLIC_URL_KEY);
    check_public_url(outer_url.as_ref(), PUBLIC_URL_KEY)?;
    let mut converted = false;
    let mut section = match bag.remove(ROOT_TERM) {
        Some(section) => {
            converted = true;
            if section.is_null() {
                serde_json::Value::Object(serde_json::Map::new())
            } else {
                section
            }
        }
        None => {
            if bag.contains_key(HOST_PROVIDERS) {
                return Err(format!(
                    "the settings name the `{HOST_PROVIDERS}` section the plane does not own, but \
                     no `{ROOT_TERM}` section"
                ));
            }
            serde_json::Value::Object(bag)
        }
    };
    let mut media = None;
    if let serde_json::Value::Object(keys) = &mut section {
        let nested_url = keys.get(PUBLIC_URL_KEY);
        check_public_url(nested_url, "streams.public_url")?;
        if let Some(outer_url) = outer_url {
            match nested_url {
                Some(url) if *url != outer_url => {
                    return Err(
                        "streams settings: `streams.public_url` conflicts with `public_url`"
                            .to_owned(),
                    );
                }
                Some(_) => {}
                None => {
                    keys.insert(PUBLIC_URL_KEY.to_owned(), outer_url);
                }
            }
        }

        // Lift the media listener into core route config, under its own grammar.
        if let Some(listener) = keys.remove(MEDIA_KEY) {
            converted = true;
            if !listener.is_null() {
                if !listener.is_object() {
                    return Err("streams.media must be an object or null".to_owned());
                }
                media = Some(
                    serde_json::from_value::<MediaCfg>(listener)
                        .map_err(|e| format!("streams.media: {e}"))?,
                );
            }
        }
    }
    let canonical = if converted {
        Some(serde_json::to_string(&section).map_err(|e| e.to_string())?)
    } else {
        None
    };
    // The section's members are core's: it reads each with its member grammar (MEMBER_PATH), so the
    // plane reads the provider, entry name and upstream name for selection.
    let mut members = None;
    if let serde_json::Value::Object(keys) = &mut section {
        keys.remove(PUBLIC_URL_KEY);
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
    Ok(Read {
        selection,
        cfg,
        canonical,
        media,
    })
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
