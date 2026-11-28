// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! Reading the test-only occurrence counters (see [`crate::counts`]).

use std::cell::Cell;

/// The occurrences counted on `counter` so far on this thread.
pub(crate) fn get(counter: &'static std::thread::LocalKey<Cell<usize>>) -> usize {
    counter.with(Cell::get)
}
