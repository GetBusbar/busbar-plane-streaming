// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! The voice duplex codecs: the pure half of the voice protocol plugin.

pub mod ir;

/// Session state connecting the carrier and provider codecs.
pub mod topology {
    // busbar:request-path
    #[cfg_attr(
        not(test),
        deny(
            clippy::disallowed_macros,
            clippy::disallowed_methods,
            clippy::disallowed_types,
            clippy::redundant_clone,
            clippy::format_push_string,
            clippy::needless_collect,
            clippy::or_fun_call,
            clippy::needless_pass_by_value,
            clippy::allow_attributes,
            clippy::allow_attributes_without_reason
        )
    )]
    pub mod twilio;
}
