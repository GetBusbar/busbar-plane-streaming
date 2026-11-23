// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! The voice duplex codecs: the pure half of the voice protocol plugin.

pub mod ir;

/// Session state connecting the carrier and provider codecs.
pub mod topology {
    pub mod twilio;
    pub(crate) use twilio::{CallerStep, TwilioBridge as MediaBridge};
}
