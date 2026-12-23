// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

use crate::codec::ir::config::Voice;
use crate::door::Door;
use crate::provider::{GEMINI_LIVE, OPENAI_REALTIME};
use serde::Deserialize;
use std::collections::BTreeMap;

/// Configured entry names and the two spellings by which a client can select them.
#[derive(Debug, Default)]
pub(crate) struct Selection {
    models: BTreeMap<String, Member>,
    doors: Doors,
    voices: Option<BTreeMap<String, Voice>>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct Member {
    provider: Option<String>,
    #[serde(alias = "dialect")]
    protocol: Option<String>,
    upstream_model: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Doors {
    realtime: Option<String>,
    gemini: Option<String>,
    twilio: Option<String>,
    sdp: Option<String>,
}

impl Doors {
    fn entry(&self, door: Door) -> Option<&str> {
        match door {
            Door::Realtime => &self.realtime,
            Door::Gemini => &self.gemini,
            Door::Twilio => &self.twilio,
            Door::Mint | Door::Sideband | Door::Sdp => &self.sdp,
        }
        .as_deref()
    }
}

fn name_in<'a>(protocol: Option<&str>, name: &'a str) -> &'a str {
    if protocol == Some(GEMINI_LIVE) {
        name.strip_prefix("models/").unwrap_or(name)
    } else {
        name
    }
}

pub(crate) fn legacy_voices(voice: &Voice) -> BTreeMap<String, Voice> {
    let mut map = BTreeMap::new();
    map.insert(OPENAI_REALTIME.to_owned(), voice.clone());
    map.insert(GEMINI_LIVE.to_owned(), voice.clone());
    map
}

impl Selection {
    pub(crate) fn read(
        mut models: BTreeMap<String, Member>,
        doors: Option<Doors>,
        voices: Option<BTreeMap<String, Voice>>,
        legacy: Option<&str>,
    ) -> Result<Self, String> {
        let doors = match (doors, legacy) {
            (Some(_), Some(_)) => {
                return Err("streams.session.model has been replaced by streams.doors".into())
            }
            (Some(doors), None) => doors,
            (None, Some(entry)) => {
                if !models.contains_key(entry) {
                    return Err(format!(
                        "streams.session.model: `{entry}` is not a member of `streams.models`"
                    ));
                }
                // Preserve the request-time protocol check of older single-member settings.
                Doors {
                    realtime: Some(entry.into()),
                    gemini: Some(entry.into()),
                    twilio: Some(entry.into()),
                    sdp: Some(entry.into()),
                }
            }
            (None, None) => Doors::default(),
        };
        if let Some(map) = &voices {
            for (protocol, voice) in map {
                if ![OPENAI_REALTIME, GEMINI_LIVE].contains(&protocol.as_str())
                    || voice.as_str().is_empty()
                {
                    return Err(format!("streams.session.voice.{protocol}: expected a voice for a streams provider protocol"));
                }
            }
        }
        // Core checks every authored member protocol against its provider. A configured
        // door also constrains every member using the same provider to one far protocol.
        // The upstream callback separately checks core's actual target on every dial.
        let mut required = BTreeMap::new();
        let mut constrain = |provider: &str, protocol: &str| -> Result<(), String> {
            if ![OPENAI_REALTIME, GEMINI_LIVE].contains(&protocol) {
                return Err(format!(
                    "streams.models: unsupported protocol `{protocol}` for `{provider}`"
                ));
            }
            if required
                .insert(provider.to_owned(), protocol.to_owned())
                .is_some_and(|old| old != protocol)
            {
                return Err(format!("streams.models: provider `{provider}` is required to speak conflicting protocols"));
            }
            Ok(())
        };
        for member in models.values() {
            if let (Some(provider), Some(protocol)) = (&member.provider, &member.protocol) {
                constrain(provider, protocol)?;
            }
        }
        if legacy.is_none() {
            for door in Door::ALL {
                // A translating door no longer establishes which protocol its provider speaks.
                if matches!(door, Door::Realtime | Door::Twilio | Door::Gemini) {
                    continue;
                }
                if let Some((provider, protocol)) = doors
                    .entry(door)
                    .and_then(|name| models.get(name))
                    .and_then(|m| m.provider.as_deref())
                    .zip(door.provider())
                {
                    constrain(provider, protocol)?;
                }
            }
        }
        for member in models.values_mut() {
            if let Some(protocol) = member.provider.as_deref().and_then(|p| required.get(p)) {
                member.protocol = Some(protocol.clone());
            }
        }
        let selection = Self {
            models,
            doors,
            voices,
        };
        for door in Door::ALL {
            let Some(name) = selection.default_entry(door) else {
                continue;
            };
            let member = selection
                .models
                .get(name)
                .ok_or_else(|| format!("streams.doors: {door:?} names unknown entry `{name}`"))?;
            if legacy.is_none()
                && member
                    .protocol
                    .as_deref()
                    .is_some_and(|protocol| !crate::dialect::speaks(door, protocol))
            {
                return Err(format!(
                    "streams.doors: {door:?} cannot serve the protocol of `{name}`"
                ));
            }
            if selection.voices.is_some() && selection.voice_for_member(door, member).is_none() {
                return Err(format!(
                    "streams.session.voice: missing voice for {door:?} entry `{name}`"
                ));
            }
        }
        if let Some(map) = &selection.voices {
            if selection.default_entry(Door::Realtime).is_some() {
                for (name, m) in &selection.models {
                    if m.protocol.as_deref().is_some_and(|p| {
                        crate::dialect::speaks(Door::Realtime, p) && !map.contains_key(p)
                    }) || (m.protocol.is_none()
                        && [OPENAI_REALTIME, GEMINI_LIVE]
                            .iter()
                            .any(|p| !map.contains_key(*p)))
                    {
                        return Err(format!("streams.session.voice: missing far-protocol voice for Realtime entry `{name}`"));
                    }
                }
            }
        }
        selection.validate_aliases()?;
        Ok(selection)
    }

    fn validate_aliases(&self) -> Result<(), String> {
        let mut names = BTreeMap::new();
        for (entry, member) in &self.models {
            let name = name_in(member.protocol.as_deref(), entry);
            if let Some(other) = names.insert(name, entry) {
                return Err(format!(
                    "streams.models: normalized entry names `{entry}` and `{other}` are ambiguous"
                ));
            }
        }
        let mut seen = BTreeMap::new();
        for (entry, member) in &self.models {
            let protocol = member.protocol.as_deref();
            let wire = member.upstream_model.as_ref().unwrap_or(entry);
            let alias = name_in(protocol, wire);
            if let Some(other) = names.get(alias).copied().filter(|other| *other != entry) {
                return Err(format!(
                    "streams.models: entry `{other}` collides with upstream model of `{entry}`"
                ));
            }
            // Protocol scopes a wire name. Where only a provider reference is visible,
            // two entries naming that provider are necessarily in the same scope.
            let namespace = match protocol {
                Some(p) => (Some(p), None),
                None => (None, member.provider.as_deref()),
            };
            if let Some(other) = seen.insert((namespace, alias), entry) {
                return Err(format!("streams.models: entries `{other}` and `{entry}` share upstream model `{alias}`"));
            }
        }
        Ok(())
    }

    pub(crate) fn wire_name<'a>(&'a self, entry: &'a str) -> &'a str {
        self.models
            .get(entry)
            .and_then(|m| m.upstream_model.as_deref())
            .unwrap_or(entry)
    }

    pub(crate) fn default_entry(&self, door: Door) -> Option<&str> {
        self.doors.entry(door)
    }

    pub(crate) fn resolve(&self, door: Door, asked: &str) -> Option<&str> {
        if asked.is_empty() {
            return None;
        }
        let mut matches = self.models.iter().filter(|(name, member)| {
            let protocol = member.protocol.as_deref().or(door.provider());
            let asked = name_in(protocol, asked);
            member
                .protocol
                .as_deref()
                .is_none_or(|p| crate::dialect::speaks(door, p))
                && (name_in(protocol, name) == asked
                    || member
                        .upstream_model
                        .as_deref()
                        .is_some_and(|wire| name_in(protocol, wire) == asked))
        });
        let (entry, _) = matches.next()?;
        matches.next().is_none().then_some(entry.as_str())
    }

    fn voice_for_member(&self, door: Door, member: &Member) -> Option<&Voice> {
        self.voices
            .as_ref()?
            .get(member.protocol.as_deref().or(door.provider())?)
    }
    /// The protocol the configuration states for `entry`'s member, where it states one.
    pub(crate) fn protocol(&self, entry: &str) -> Option<&str> {
        self.models.get(entry)?.protocol.as_deref()
    }
    /// Whether a configured door reaches a member stated to speak `protocol`.
    fn reaches(&self, protocol: &str) -> bool {
        Door::ALL.into_iter().any(|door| {
            self.default_entry(door).is_some()
                && crate::dialect::speaks(door, protocol)
                && self
                    .models
                    .values()
                    .any(|m| m.protocol.as_deref() == Some(protocol))
        })
    }
    pub(crate) fn can_reach_realtime(&self) -> bool {
        self.reaches(OPENAI_REALTIME)
    }
    pub(crate) fn can_reach_live(&self) -> bool {
        // The Live door no longer fixes its member's protocol (it bridges a Realtime member), so
        // its entry stating none may still be a Live member, as it was when the door fixed it.
        let unstated = self
            .default_entry(Door::Gemini)
            .and_then(|name| self.models.get(name))
            .is_some_and(|m| m.protocol.is_none());
        unstated || self.reaches(GEMINI_LIVE)
    }
    pub(crate) fn voice(&self, door: Door) -> Option<&Voice> {
        self.voices.as_ref()?.get(door.provider()?)
    }

    pub(crate) fn requested(
        &self,
        door: Door,
        name: Option<&str>,
    ) -> Result<&str, busbar_plugin_sdk::fail::Fail> {
        use busbar_plugin_sdk::fail::{refused, Fail};
        let default = self
            .default_entry(door)
            .ok_or_else(|| Fail::refused(refused::R_NOT_FOUND))?;
        match name {
            None => Ok(default),
            Some(name) => self.resolve(door, name).ok_or_else(|| {
                Fail::refused_because(refused::R_INVALID, "unknown model for this door")
            }),
        }
    }
}

pub(crate) fn query_model(
    query: &str,
) -> Result<Option<std::borrow::Cow<'_, str>>, busbar_plugin_sdk::fail::Fail> {
    let mut names = url::form_urlencoded::parse(query.trim_start_matches('?').as_bytes())
        .filter(|(key, _)| key == "model")
        .map(|(_, value)| value);
    let name = names.next();
    if names.next().is_some() {
        return Err(busbar_plugin_sdk::fail::Fail::refused_because(
            busbar_plugin_sdk::fail::refused::R_INVALID,
            "duplicate model parameter",
        ));
    }
    Ok(name)
}
