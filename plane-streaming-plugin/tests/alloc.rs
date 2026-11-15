// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! A TICKETED SDP CROSSING HAS A PER-CALL ZERO-FILL BUDGET.
//!
//! The counting-allocator tests core carried for this plane (`crates/busbar-plane-streaming/tests/
//! alloc_gate.rs`, `codec_alloc_gate.rs`) were removed when the plane moved to its own repo. This is
//! that test brought back, in the same form: its own test binary, a per-thread counter behind a
//! counting `#[global_allocator]` that forwards to `System`, one warm call outside the window, the
//! measured numbers in every failure message, and committed budgets. A raise is the regression
//! unless the commit says in words why. It lives beside `both_ways.rs` because the loader is this
//! crate's dev-dependency, never the logic crate's.
//!
//! WHAT IS MEASURED: one inline `project` of an SDP offer on the linked door, on the test thread,
//! whose unit a ticket admitted: the plane takes the ticket (`ticket.take`) and answers the session
//! the ticket's 512-byte record locks. Call 1 (unit 50) is warm and outside the window; call 2
//! (unit 51) is measured. The frames are built before the window.
//!
//! WHAT THE COUNTER SEES: heap calls only (`alloc`, `alloc_zeroed`, `realloc`). A `vec![0; N]` room
//! lowers to `alloc_zeroed` and shows in `zeroed` and `largest`.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::mem::zeroed;
use std::sync::Arc;

use busbar_contract::abi::hook::{MessageView, SignalEntry};
use busbar_contract::abi::mechanism::call::{AbiStr, Blob, Outcome, Span};
use busbar_contract::abi::mechanism::lifecycle::slot as life;
use busbar_contract::abi::plane::{
    slot, PlaneOpenIn, PlaneOpenOut, ProjectIn, ProjectOut, SPAN_ABSENT,
};
use busbar_contract::services::{
    Caller, DiskDest, HookAsk, Later, NestAsk, Ran, Reading, RecordsList, Snapshot, Stored,
    TrustKeyRef,
};
use busbar_plane_streaming::door;
use busbar_plugin_loader::dispatch::kinds::plane::Plane;
use busbar_plugin_loader::dispatch::{
    in_head, load_linked, out_head, Bind, DispatchConfig, Dispatcher, Frame, LinkedRow, LoadedDoor,
    NoSink, Plugin,
};

// ── the counter ──────────────────────────────────────────────────────────────────────────────

thread_local! {
    /// Whether this thread's allocations are being counted.
    static ARMED: Cell<bool> = const { Cell::new(false) };
    /// `alloc` + `alloc_zeroed` + `realloc` calls.
    static ALLOCS: Cell<u64> = const { Cell::new(0) };
    /// `layout.size()` of each, `new_size` for a `realloc`.
    static BYTES: Cell<u64> = const { Cell::new(0) };
    /// `alloc_zeroed` sizes only.
    static ZEROED: Cell<u64> = const { Cell::new(0) };
    /// The largest single size.
    static LARGEST: Cell<u64> = const { Cell::new(0) };
}

/// The system allocator, counting the armed thread's heap calls.
struct Counting;

fn note(size: usize, zeroed: bool) {
    // `try_with`: an allocation during thread teardown must never panic inside the allocator.
    let _ = ARMED.try_with(|armed| {
        if !armed.get() {
            return;
        }
        let size = size as u64;
        let _ = ALLOCS.try_with(|c| c.set(c.get() + 1));
        let _ = BYTES.try_with(|c| c.set(c.get() + size));
        if zeroed {
            let _ = ZEROED.try_with(|c| c.set(c.get() + size));
        }
        let _ = LARGEST.try_with(|c| c.set(c.get().max(size)));
    });
}

// SAFETY: every call is forwarded verbatim to the system allocator; the counters are thread-local
// `Cell`s of plain values, touched only on the allocating thread, and never read or write the memory
// being handed out.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        note(layout.size(), false);
        // SAFETY: forwarded as given.
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        note(layout.size(), true);
        // SAFETY: forwarded as given.
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: forwarded as given.
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        note(new_size, false);
        // SAFETY: forwarded as given.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

/// What one measured call cost on this thread.
#[derive(Debug, Clone, Copy)]
struct Cost {
    allocs: u64,
    bytes: u64,
    zeroed: u64,
    largest: u64,
}

/// The heap calls `f` makes on this thread.
fn measure(f: impl FnOnce()) -> Cost {
    for c in [&ALLOCS, &BYTES, &ZEROED, &LARGEST] {
        c.with(|c| c.set(0));
    }
    ARMED.with(|a| a.set(true));
    f();
    ARMED.with(|a| a.set(false));
    Cost {
        allocs: ALLOCS.with(Cell::get),
        bytes: BYTES.with(Cell::get),
        zeroed: ZEROED.with(Cell::get),
        largest: LARGEST.with(Cell::get),
    }
}

// ── the host: every unit is admitted by a ticket whose record is 512 bytes ──────────────────

/// The record each unit's ticket locks: a session config, padded to [`RECORD_LEN`] bytes.
const RECORD_LEN: usize = 512;

fn record() -> Vec<u8> {
    const HEAD: &str = r#"{"instructions":""#;
    const TAIL: &str = r#""}"#;
    let mut r = HEAD.as_bytes().to_vec();
    r.resize(RECORD_LEN - TAIL.len(), b'x');
    r.extend_from_slice(TAIL.as_bytes());
    r
}

struct RecordHost {
    record: Vec<u8>,
}

impl busbar_contract::services::HostServices for RecordHost {
    fn now(&self) -> Reading {
        Reading {
            wall_ns: 0,
            mono_ns: 0,
        }
    }
    fn dest_judge(&self, _dest: &str, _class: u32, _flags: u32, _later: Option<Later>) -> Ran {
        Ran::Now(Stored::refused(busbar_contract::services::UNSERVED))
    }
    fn records_get(&self, _caller: &Caller, _kind: &str, _key: &[u8], _later: Later) -> Ran {
        Ran::Now(Stored::refused(busbar_contract::services::UNSERVED))
    }
    fn records_list(&self, _caller: &Caller, _list: RecordsList, _later: Later) -> Ran {
        Ran::Now(Stored::refused(busbar_contract::services::UNSERVED))
    }
    fn records_claim(
        &self,
        _caller: &Caller,
        _kind: &str,
        _key: &[u8],
        _ttl_ms: u64,
        _later: Later,
    ) -> Ran {
        Ran::Now(Stored::refused(busbar_contract::services::UNSERVED))
    }
    fn sign(&self, _caller: &Caller, _data: &[u8]) -> Stored {
        Stored::refused(busbar_contract::services::UNSERVED)
    }
    fn trust_sight(
        &self,
        _caller: &Caller,
        _counterparty: &str,
        _hash: &str,
        _later: Later,
    ) -> Ran {
        Ran::Now(Stored::refused(busbar_contract::services::UNSERVED))
    }
    fn trust_unreached(&self, _caller: &Caller, _counterparty: &str) -> Stored {
        Stored::refused(busbar_contract::services::UNSERVED)
    }
    fn trust_sight_item(
        &self,
        _caller: &Caller,
        _counterparty: &str,
        _item: &str,
        _digest: &str,
        _later: Later,
    ) -> Ran {
        Ran::Now(Stored::refused(busbar_contract::services::UNSERVED))
    }
    fn trust_decide(
        &self,
        _caller: &Caller,
        _ticket: busbar_contract::abi::mechanism::ticket::Ticket,
        _key: TrustKeyRef<'_>,
        _expected: Option<&str>,
        _approve: bool,
        _later: Later,
    ) -> Ran {
        Ran::Now(Stored::refused(busbar_contract::services::UNSERVED))
    }
    fn trust_state(&self, _caller: &Caller, _counterparty: &str) -> Stored {
        Stored::refused(busbar_contract::services::UNSERVED)
    }
    fn trust_serves(
        &self,
        _caller: &Caller,
        _counterparty: &str,
        _item: Option<&str>,
        _digest: Option<&str>,
    ) -> Stored {
        Stored::refused(busbar_contract::services::UNSERVED)
    }
    fn trust_due(&self, _caller: &Caller) -> Stored {
        Stored::refused(busbar_contract::services::UNSERVED)
    }
    fn trust_verify(
        &self,
        _caller: &Caller,
        _counterparty: &str,
        _payload: &[u8],
        _signatures: &[u8],
    ) -> Stored {
        Stored::refused(busbar_contract::services::UNSERVED)
    }
    fn entitlement_check(&self, _caller: &Caller, _unit: Option<u64>, _target: &str) -> Stored {
        Stored::refused(busbar_contract::services::UNSERVED)
    }
    fn session_emit(&self, _caller: &Caller, _session: u64, _bytes: &[u8]) -> Stored {
        Stored::refused(busbar_contract::services::UNSERVED)
    }
    fn ticket_mint(
        &self,
        _caller: &Caller,
        _unit: Option<u64>,
        _ttl_secs: u64,
        _record: &[u8],
        _later: Later,
    ) -> Ran {
        Ran::Now(Stored::refused(busbar_contract::services::UNSERVED))
    }
    fn records_secret(&self, _kind: &str, _id: &str, _later: Later) -> Ran {
        Ran::Now(Stored::refused(busbar_contract::services::UNSERVED))
    }
    fn unit_nest(&self, _caller: &Caller, _unit: Option<u64>, _ask: NestAsk, _later: Later) -> Ran {
        Ran::Now(Stored::refused(busbar_contract::services::UNSERVED))
    }
    fn work_open(
        &self,
        _caller: &Caller,
        _unit: Option<u64>,
        _kind: &str,
        _record: &[u8],
        _later: Later,
    ) -> Ran {
        Ran::Now(Stored::refused(busbar_contract::services::UNSERVED))
    }
    fn work_find(
        &self,
        _caller: &Caller,
        _unit: Option<u64>,
        _reference: &[u8],
        _later: Later,
    ) -> Ran {
        Ran::Now(Stored::refused(busbar_contract::services::UNSERVED))
    }
    fn work_settle(
        &self,
        _caller: &Caller,
        _unit: Option<u64>,
        _handle: u64,
        _record: &[u8],
        _later: Later,
    ) -> Ran {
        Ran::Now(Stored::refused(busbar_contract::services::UNSERVED))
    }
    fn work_resume(
        &self,
        _caller: &Caller,
        _unit: Option<u64>,
        _handle: u64,
        _later: Later,
    ) -> Ran {
        Ran::Now(Stored::refused(busbar_contract::services::UNSERVED))
    }
    fn disk_append(&self, _dest: &DiskDest, _bytes: Vec<u8>, _later: Later) -> Ran {
        Ran::Now(Stored::refused(busbar_contract::services::UNSERVED))
    }
    fn verify_lookup(&self, _caller: &Caller, _key: &[u8], _later: Later) -> Ran {
        Ran::Now(Stored::refused(busbar_contract::services::UNSERVED))
    }
    fn verify_store(&self, _caller: &Caller, _key: &[u8], _entry: &[u8], _ttl_ms: u64) -> Stored {
        Stored::refused(busbar_contract::services::UNSERVED)
    }
    fn content_scan(
        &self,
        _caller: &Caller,
        _unit: Option<u64>,
        _content: &[u8],
        _later: Later,
    ) -> Ran {
        Ran::Now(Stored::refused(busbar_contract::services::UNSERVED))
    }
    fn hook_call(&self, _caller: &Caller, _unit: Option<u64>, _ask: HookAsk, _later: Later) -> Ran {
        Ran::Now(Stored::refused(busbar_contract::services::UNSERVED))
    }
    fn snapshot_read(&self, _caller: &Caller, _scope: u32, _later: Later) -> Ran {
        Ran::Now((Snapshot::Refused(busbar_contract::services::UNSERVED)).stored())
    }
    fn ticket_take(&self, _caller: &Caller, _unit: Option<u64>) -> Stored {
        use busbar_contract::abi::host::service::TICKET_TAKEN;
        let mut stored = Stored::ready(TICKET_TAKEN);
        stored.bytes.clone_from(&self.record);
        stored
    }
    fn random_fill(&self, _len: u64) -> Stored {
        Stored::refused(busbar_contract::services::UNSERVED)
    }
}

// ── the door ─────────────────────────────────────────────────────────────────────────────────

const SESSION: &[u8] = br#"{"session":{"model":"m-cap"}}"#;
const PUBLIC: &str = "https://gw.example.com/ignored?q=1#f";
/// The SDP door's claim.
const SDP: u32 = 1;

fn z<T>() -> T {
    // SAFETY: every `in`/`out` here is plain C data; all-zero is a valid value of each.
    unsafe { zeroed() }
}

fn linked(d: &Dispatcher) -> Plugin<Plane> {
    let door: busbar_contract::abi::mechanism::door::DoorFn = door;
    let row =
        LinkedRow::of_loaded(LoadedDoor::from(door)).expect("the streaming door states itself");
    let bind = Bind {
        instance: Arc::from("linked"),
        max_inflight_cap: 8,
        sink: Arc::new(NoSink),
        dispatcher: d.adopter(),
        conns: busbar_plugin_loader::dispatch::ConnTable::Probe,
    };
    load_linked::<Plane>(&row, bind).expect("the linked streaming door loads")
}

fn open(p: &Plugin<Plane>) {
    let mut i: PlaneOpenIn = z();
    i.open.head = in_head();
    i.open.generation = 1;
    i.open.settings = Blob::json(SESSION);
    i.public_url = AbiStr::of(PUBLIC);
    let mut o: PlaneOpenOut = z();
    o.open.head = out_head();
    let mut f = Frame::new(i, o);
    assert_eq!(p.call(life::OPEN, &mut f).outcome, Outcome::Ready);
}

/// One `project` of `unit`'s SDP offer, its buffers owned here and built before any window.
struct Projection {
    arena: Vec<u8>,
    _signals: Vec<SignalEntry>,
    _turns: Vec<MessageView>,
    frame: Frame<ProjectIn, ProjectOut>,
}

impl Projection {
    fn new(unit: u64) -> Self {
        let mut arena = vec![0u8; 4096];
        let mut signals: Vec<SignalEntry> = vec![z(); 4];
        let mut turns: Vec<MessageView> = vec![z(); 4];
        let mut frame: Frame<ProjectIn, ProjectOut> = Frame::new(z(), z());
        (frame.input.head, frame.out.head) = (in_head(), out_head());
        frame.input.claim = SDP;
        frame.input.unit = unit;
        frame.input.arena_buf = arena.as_mut_ptr();
        frame.input.arena_cap = arena.len();
        frame.input.signals_buf = signals.as_mut_ptr();
        frame.input.signals_cap = signals.len();
        frame.input.messages_buf = turns.as_mut_ptr();
        frame.input.messages_cap = turns.len();
        Self {
            arena,
            _signals: signals,
            _turns: turns,
            frame,
        }
    }

    fn call(&mut self, p: &Plugin<Plane>) -> Outcome {
        p.call(slot::PROJECT, &mut self.frame).outcome
    }

    /// The projected session params, read outside any window.
    fn body(&self) -> String {
        let s: Span = self.frame.out.body;
        assert_ne!(s.offset, SPAN_ABSENT, "a projected body");
        let at = s.offset as usize;
        String::from_utf8_lossy(&self.arena[at..at + s.len as usize]).into_owned()
    }
}

#[test]
fn a_ticketed_sdp_projection_zero_fills_no_ticket_room_per_call() {
    let host = Arc::new(RecordHost { record: record() });
    let d = Dispatcher::with_services(
        DispatchConfig::default(),
        host,
        busbar_contract::services::test_caller_binding(),
    );
    let p = linked(&d);
    open(&p);
    let (mut warm, mut measured) = (Projection::new(50), Projection::new(51));
    assert_eq!(warm.call(&p), Outcome::Ready, "the warm projection");
    let mut outcome = Outcome::Fault;
    let cost = measure(|| outcome = measured.call(&p));
    assert_eq!(outcome, Outcome::Ready, "the measured projection");
    let body = measured.body();
    assert!(
        body.contains("xxxxxxxx"),
        "the measured projection answers the ticket's session: {body}"
    );
    eprintln!(
        "[alloc] ticketed SDP project: allocs {} bytes {} zeroed {} largest {}",
        cost.allocs, cost.bytes, cost.zeroed, cost.largest
    );
    assert!(
        cost.zeroed <= 1_024 && cost.largest < 4_096,
        "a ticketed SDP project is over its budget (zeroed <= 1024, largest < 4096): \
         measured {cost:?}"
    );
}
