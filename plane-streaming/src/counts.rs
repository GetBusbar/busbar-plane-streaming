// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! Test-only occurrence counters. Each is per test thread, so tests running in parallel do not
//! see each other's counts. A test that counts reads a counter before and after the work.

use std::cell::Cell;

thread_local! {
    /// [`crate::codec::ir::codec::peek::Head::read_naming`] calls (every head read).
    pub(crate) static HEAD_READS: Cell<usize> = const { Cell::new(0) };
    /// [`crate::codec::ir::codec::peek::Lite::read`] calls.
    pub(crate) static LITE_READS: Cell<usize> = const { Cell::new(0) };
    /// [`crate::codec::ir::codec::peek::base64_len`] calls.
    pub(crate) static BASE64_LENS: Cell<usize> = const { Cell::new(0) };
    /// JSON escapes of the Twilio `streamSid`.
    pub(crate) static SID_ESCAPES: Cell<usize> = const { Cell::new(0) };
}

/// Count one occurrence on `counter`.
pub(crate) fn bump(counter: &'static std::thread::LocalKey<Cell<usize>>) {
    counter.with(|c| c.set(c.get() + 1));
}

/// The occurrences counted on `counter` so far on this thread.
pub(crate) fn get(counter: &'static std::thread::LocalKey<Cell<usize>>) -> usize {
    counter.with(Cell::get)
}
