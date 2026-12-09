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
    /// [`crate::codec::ir::codec::peek::base64_len_any_alphabet`] calls (a Gemini blob's data walked).
    pub(crate) static BLOB_LENS: Cell<usize> = const { Cell::new(0) };
    /// JSON escapes of the Twilio `streamSid`.
    pub(crate) static SID_ESCAPES: Cell<usize> = const { Cell::new(0) };
    /// A mint's entry read again off the unit's config, where core lends the entry it resolved.
    pub(crate) static MINT_ENTRY_READS: Cell<usize> = const { Cell::new(0) };
    /// `entitlement.check` asks the mint door makes over the pool scope.
    pub(crate) static MINT_GRANT_ASKS: Cell<usize> = const { Cell::new(0) };
    /// A session's dial route (verb, target, fields) stated on a far-bound frame.
    pub(crate) static SESSION_ROUTES: Cell<usize> = const { Cell::new(0) };
    /// A brokered caller's row count judged against [`crate::calls::MAX_CALLS_PER_SUBJECT`].
    pub(crate) static CALLER_CAP_CHECKS: Cell<usize> = const { Cell::new(0) };
    /// Object walks by the raw governed-frame scanner.
    pub(crate) static GOVERNED_OBJECT_SCANS: Cell<usize> = const { Cell::new(0) };
    /// Copies of a caller frame's bytes made while its governed objects are spliced.
    pub(crate) static SPLICE_COPIES: Cell<usize> = const { Cell::new(0) };
    /// Copies of a frame the realtime output gate made (a held frame waits for its item; a frame
    /// delivered as it arrived needs none).
    pub(crate) static GATE_FRAME_COPIES: Cell<usize> = const { Cell::new(0) };
    /// Arenas the realtime output gate built to read a frame.
    pub(crate) static GATE_ARENAS: Cell<usize> = const { Cell::new(0) };
    /// Heap allocations made to keep a bridged frame for screening (one per frame, or a buffer grown).
    pub(crate) static RENDER_ALLOCS: Cell<usize> = const { Cell::new(0) };
}

/// Count one occurrence on `counter`.
pub(crate) fn bump(counter: &'static std::thread::LocalKey<Cell<usize>>) {
    counter.with(|c| c.set(c.get() + 1));
}

/// The occurrences counted on `counter` so far on this thread.
pub(crate) fn get(counter: &'static std::thread::LocalKey<Cell<usize>>) -> usize {
    counter.with(Cell::get)
}
