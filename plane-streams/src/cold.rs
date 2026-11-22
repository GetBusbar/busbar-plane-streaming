// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! The allocations made once per failure, refusal or open (a minted ticket, a placed call), never
//! per frame: an error body, event or ticket record serialized once, failure words or a placed
//! call's form and location formatted once, and a short text copied once.
//!
//! The sanctioned cold module: a sibling of the request-path modules, never marked itself; every
//! fn is `#[cold]`, so the request path calls it out of line.

use std::fmt;

/// `value` as the one JSON document an error body or event is, or `None` where it cannot be.
#[cold]
pub fn json<T: serde::Serialize + ?Sized>(value: &T) -> Option<Vec<u8>> {
    serde_json::to_vec(value).ok()
}

/// The failure words `args` spell.
#[cold]
pub fn words(args: fmt::Arguments<'_>) -> String {
    fmt::format(args)
}

/// An owned copy of `text`, kept by a refusal or an opened instance.
#[cold]
pub fn owned(text: &str) -> String {
    text.to_owned()
}

/// The record a minted ticket is stored with: the locked session `value` as one JSON document,
/// or the words a failed mint is told in. Once per mint.
#[cold]
pub fn locked_record<T: serde::Serialize + ?Sized>(value: &T) -> Result<Vec<u8>, String> {
    serde_json::to_vec(value)
        .map_err(|e| words(format_args!("the locked session did not serialize: {e}")))
}
