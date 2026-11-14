// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! THE STREAMING PLANE DOOR'S ROOT CELLS, as the composition root's door-cells row reads them: this

/// Actual plane composition cases that scan source refusals at the caller boundary.
#[cfg(linked_section_streams)]
mod secret_source;

pub(crate) fn secret_source_driven() -> Vec<String> {
    #[cfg(linked_section_streams)]
    {
        session_door::name().into_iter().collect()
    }
    #[cfg(not(linked_section_streams))]
    {
        Vec::new()
    }
}

use crate::root::serve::{
    door_tests::{independent_case_done, independent_cases},
    metrics_fixture::metrics_routes,
};
include!("session_door.rs");

/// The owner's minimal valid section for composition-root coverage fixtures.
pub(crate) fn minimal_valid_config() -> (&'static str, serde_json::Value) {
    (
        "streams",
        serde_json::json!({"context_window_tokens": 32768}),
    )
}
