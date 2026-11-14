// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! The voice duplex codecs: the pure half of the voice protocol plugin.

/// The registry key the streaming plane is known by: the string the composition root flips on when registering this plane.
pub const PLANE_KEY: &str = "streaming";

pub mod ir;

/// The one topology module that is a GRAMMAR rather than a dial: it keeps its `topology::` parent for the carrier envelope.
// (allow_attributes is not denied here: dev's own wrong_self_convention allowance on
// `TwilioBridge::from_caller` stays as on dev.)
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
        clippy::needless_pass_by_value
    )
)]
pub mod topology {
    pub mod twilio;
}
