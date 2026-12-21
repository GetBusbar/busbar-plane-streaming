// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! Ledger micro-unit constants and unread markers (`LEDGER` rows report cumulative totals per thing).

pub(crate) use busbar_plugin_sdk::typed::plane::{LU_TRUNCATED, LU_UNREADABLE, MICROS};

#[cfg(test)]
#[path = "tests/ledger_words.rs"]
mod words;
#[cfg(test)]
pub(crate) use words::{decl, row, valid_thing, D_LEDGER, D_LEDGER_SUM, LEDGER};
