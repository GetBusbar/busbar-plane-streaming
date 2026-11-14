// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! The plane's generation lifecycle, on the control lane: the settings blob read (its open,
//! validate and refresh), each generation built from the deployment's public URL as it is
//! published, and a generation retired. Nothing here runs for a request.

use busbar_contract::abi::sdk::publish::SnapshotSpec;

use crate::config::StreamsCfg;
use crate::plane_door::{
    Route, GEMINI_PROVIDER, METADATA_PATH, MODELS_SECTION, MOUNT_PATH, PROVIDERS_SECTION, ROUTES,
    SECTION, UPSTREAM_MODEL_KEY,
};

/// Judge a settings blob with the plane's grammar; an empty blob is the default section.
pub fn read_settings(settings: &[u8]) -> Result<StreamsCfg, String> {
    if settings.is_empty() {
        return Ok(StreamsCfg::default());
    }
    checked(serde_json::from_slice::<StreamsCfg>(settings).map_err(|e| e.to_string())?)
}

/// THE SECTION'S OWN RULE, on whichever form handed it: its two token ceilings must both hold.
fn checked(cfg: StreamsCfg) -> Result<StreamsCfg, String> {
    match cfg.ceilings_conflict() {
        Some(reason) => Err(reason),
        None => Ok(cfg),
    }
}

/// The settings the host hands, read: the plane's grammar over its own `streams:` section, with
/// the session model's provider wire model resolved from the `models` section beside it.
pub fn read_dealt(settings: &[u8]) -> Result<StreamsCfg, String> {
    let Ok(serde_json::Value::Object(mut keyed)) =
        serde_json::from_slice::<serde_json::Value>(settings)
    else {
        return read_settings(settings);
    };
    let Some(section) = keyed.remove(SECTION) else {
        if keyed.contains_key(PROVIDERS_SECTION) || keyed.contains_key(MODELS_SECTION) {
            return Err(format!(
                "the settings name the `{PROVIDERS_SECTION}`/`{MODELS_SECTION}` sections the \
                 plane reads but no `{SECTION}` section"
            ));
        }
        return read_settings(settings);
    };
    let mut cfg = if section.is_null() {
        StreamsCfg::default()
    } else {
        checked(serde_json::from_value::<StreamsCfg>(section).map_err(|e| e.to_string())?)?
    };
    cfg.upstream_model = cfg
        .session
        .model
        .as_deref()
        .and_then(|model| {
            keyed
                .get(MODELS_SECTION)?
                .get(model)?
                .get(UPSTREAM_MODEL_KEY)
        })
        .and_then(serde_json::Value::as_str)
        .filter(|wire| !wire.is_empty())
        .map(str::to_owned);
    cfg.provider_protocol = cfg
        .session
        .model
        .as_deref()
        .and_then(|model| keyed.get(MODELS_SECTION)?.get(model)?.get("provider"))
        .and_then(serde_json::Value::as_str)
        .and_then(|provider| {
            keyed
                .get(PROVIDERS_SECTION)
                .and_then(|providers| providers.get(provider))
                .and_then(|entry| entry.get("protocol"))
                .and_then(serde_json::Value::as_str)
                .or_else(|| matches!(provider, "openai" | "gemini").then_some(provider))
        })
        .map(str::to_owned);
    cfg.catalogued = cfg.session.model.as_deref().is_some_and(|model| {
        keyed
            .get(MODELS_SECTION)
            .and_then(|m| m.get(model))
            .is_some()
    });
    if cfg.provider_protocol.as_deref() == Some(GEMINI_PROVIDER) {
        cfg.session.validate_gemini().map_err(str::to_owned)?;
    }
    Ok(cfg)
}

/// ONE READING of the public base URL: parse it and REPLACE the path wholesale, dropping query
/// and fragment, so a public URL with a path of its own cannot produce a second spelling.
#[must_use]
pub fn absolute(public_url: &str, path: &str) -> Option<String> {
    let mut u = url::Url::parse(public_url).ok()?;
    u.set_path(path);
    u.set_query(None);
    u.set_fragment(None);
    Some(u.to_string())
}

/// One generation's answer: the strings its snapshot names, read once from the public base URL.
pub struct Generation {
    generation: u64,
    pub(crate) audience: String,
    resource_metadata: String,
}

impl Generation {
    /// The generation `generation` of a plane whose deployment states `public_url`.
    #[must_use]
    pub fn build(generation: u64, public_url: Option<&str>) -> Self {
        let (audience, resource_metadata) = public_url
            .and_then(|p| Some((absolute(p, MOUNT_PATH)?, absolute(p, METADATA_PATH)?)))
            .unwrap_or_default();
        Generation {
            generation,
            audience,
            resource_metadata,
        }
    }

    /// Its generation.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Its snapshot as the plane publishes it: every door claimed and the audience and metadata
    /// URL bound, or, with no receiving side, nothing claimed.
    #[must_use]
    pub fn snapshot(&self) -> SnapshotSpec {
        if self.audience.is_empty() {
            return SnapshotSpec::default();
        }
        SnapshotSpec {
            claims: ROUTES.iter().map(Route::claim).collect(),
            audience: Some(self.audience.clone()),
            resource_metadata: Some(self.resource_metadata.clone()),
            ..SnapshotSpec::default()
        }
    }
}

/// Generation `generation` retires: its row is dropped from the live generations.
pub fn retire<C, L>(generations: &mut Vec<(C, L, Generation)>, generation: u64) {
    generations.retain(|(_, _, g)| g.generation() != generation);
}
