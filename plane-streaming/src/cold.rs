// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! The allocations made once per failure, refusal or open, never per frame: an error body or
//! event serialized once, failure words formatted once, and a short text copied once.
//! TODO(cold): these move to the central `cold` module once it is on dev; until then this module
//! is not request-path marked.

use std::fmt;

/// `value` as the one JSON document an error body or event is, or `None` where it cannot be.
pub fn json<T: serde::Serialize + ?Sized>(value: &T) -> Option<Vec<u8>> {
    serde_json::to_vec(value).ok()
}

/// The failure words `args` spell.
pub fn words(args: fmt::Arguments<'_>) -> String {
    fmt::format(args)
}

/// An owned copy of `text`, kept by a refusal or an opened instance.
pub fn owned(text: &str) -> String {
    text.to_owned()
}
