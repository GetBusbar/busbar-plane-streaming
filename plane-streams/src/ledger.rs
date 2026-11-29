// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! The generic ledger record (SDK rc.2, owner final): each `LEDGER` row is this request's total so far for one
//! thing, in millionths (1 token, 1 second, 1 session = 1_000_000). Core keeps the latest row per (request,
//! thing) and bills the last one, so a correction is a lower total and stating a total twice changes nothing.
//! The words are the engine's (`Sink::ledger`, `Sink::ledger_unread`, `Describe::ledger`); the tests read rows
//! back with the engine's layout (`tests/ledger_words.rs`).

pub(crate) use busbar_plugin_sdk::typed::plane::{LU_TRUNCATED, LU_UNREADABLE, MICROS};

#[cfg(test)]
#[path = "tests/ledger_words.rs"]
mod words;
#[cfg(test)]
pub(crate) use words::{decl, row, valid_thing, D_LEDGER, D_LEDGER_SUM, LEDGER, THING_MAX};
