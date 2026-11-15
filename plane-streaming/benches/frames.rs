// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! THE PER-FRAME COST OF A LIVE SESSION: allocations, bytes allocated and time per relayed frame,
//! through the plane's own session path (`session_door::Sessions` / `Live`) as `on_piece` drives it
//! for one piece: the ticket crossing, the session's read of the frame, the one answer it writes
//! (copied into a stand-in reply buffer), the units it reports, the target a far-bound frame dials.
//!
//! The library is `#![forbid(unsafe_code)]` and keeps its modules private, so this target compiles
//! the same source files as its own crate root (`#[path]`) and owns a counting global allocator.
//! No ABI frame is built: the crossing itself is the host's cost, measured in core.
//!
//! `cargo bench -p busbar-plane-streaming --bench frames`; `BUSBAR_BENCH_ONLY=<substring>` keeps the
//! matching cases, `BUSBAR_BENCH_LOOP=<n>` runs the first matching case `n` times for a profiler,
//! `BUSBAR_BENCH_DUMP=1` prints each case's checksum of every byte and unit the session answered.

// Cargo checks a `harness = false` target in test mode (`--all-targets`) with `--cfg test` but no
// test harness, which would bring in every source file's test module with none of its tests: the
// sources and the bench are compiled only outside that mode, where `main` has nothing to run.
//
// The crate root mirrors the library's (`src/lib.rs`): the same private modules and the same one
// public item, so what is live here is what is live in the library, plus what the bench drives.

// busbar:request-path (as `src/lib.rs` marks it)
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
        clippy::needless_pass_by_value,
        clippy::allow_attributes,
        clippy::allow_attributes_without_reason
    )
)]
#[cfg(not(test))]
#[path = "../src/claims.rs"]
mod claims;
#[cfg(not(test))]
#[path = "../src/codec/mod.rs"]
mod codec;
#[cfg(not(test))]
#[path = "../src/cold.rs"]
mod cold;
#[cfg(not(test))]
#[path = "../src/config.rs"]
mod config;
// busbar:request-path (as `src/lib.rs` marks it)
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
        clippy::needless_pass_by_value,
        clippy::allow_attributes,
        clippy::allow_attributes_without_reason
    )
)]
#[cfg(not(test))]
#[path = "../src/driven.rs"]
mod driven;
#[cfg(not(test))]
#[path = "../src/lifecycle.rs"]
mod lifecycle;
#[cfg(not(test))]
#[path = "../src/meta.rs"]
mod meta;
// busbar:request-path (as `src/lib.rs` marks it)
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
        clippy::needless_pass_by_value,
        clippy::allow_attributes,
        clippy::allow_attributes_without_reason
    )
)]
#[cfg(not(test))]
#[path = "../src/piece.rs"]
mod piece;
// busbar:request-path (as `src/lib.rs` marks it)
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
        clippy::needless_pass_by_value,
        clippy::allow_attributes,
        clippy::allow_attributes_without_reason
    )
)]
#[cfg(not(test))]
#[path = "../src/plane_door.rs"]
mod plane_door;
// busbar:request-path (as `src/lib.rs` marks it)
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
        clippy::needless_pass_by_value,
        clippy::allow_attributes,
        clippy::allow_attributes_without_reason
    )
)]
#[cfg(not(test))]
#[path = "../src/provider.rs"]
mod provider;
// busbar:request-path (as `src/lib.rs` marks it)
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
        clippy::needless_pass_by_value,
        clippy::allow_attributes,
        clippy::allow_attributes_without_reason
    )
)]
#[cfg(not(test))]
#[path = "../src/request_unit.rs"]
mod request_unit;
// busbar:request-path (as `src/lib.rs` marks it)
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
        clippy::needless_pass_by_value,
        clippy::allow_attributes,
        clippy::allow_attributes_without_reason
    )
)]
#[cfg(not(test))]
#[path = "../src/session.rs"]
mod session;
#[cfg(not(test))]
#[path = "../src/session_door.rs"]
mod session_door;
// busbar:request-path (as `src/lib.rs` marks it)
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
        clippy::needless_pass_by_value,
        clippy::allow_attributes,
        clippy::allow_attributes_without_reason
    )
)]
#[cfg(not(test))]
#[path = "../src/session_pump.rs"]
mod session_pump;
// busbar:request-path (as `src/lib.rs` marks it)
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
        clippy::needless_pass_by_value,
        clippy::allow_attributes,
        clippy::allow_attributes_without_reason
    )
)]
#[cfg(not(test))]
#[path = "../src/session_unit.rs"]
mod session_unit;
// busbar:request-path (as `src/lib.rs` marks it)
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
        clippy::needless_pass_by_value,
        clippy::allow_attributes,
        clippy::allow_attributes_without_reason
    )
)]
#[cfg(not(test))]
#[path = "../src/splice.rs"]
mod splice;
// busbar:request-path (as `src/lib.rs` marks it)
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
        clippy::needless_pass_by_value,
        clippy::allow_attributes,
        clippy::allow_attributes_without_reason
    )
)]
#[cfg(not(test))]
#[path = "../src/ticket.rs"]
mod ticket;

/// The library's one public item, as `src/lib.rs` exports it.
#[cfg(not(test))]
pub use plane_door::{door, MACRO_DOOR};

fn main() {
    #[cfg(not(test))]
    run::main();
}

/// The bench itself: the counting allocator, the cases and the timed loop.
#[cfg(not(test))]
mod run {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::hint::black_box;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::time::Instant;

    use busbar_contract::abi::mechanism::ticket::Ticket;
    use busbar_contract::media::base64_encode;

    use crate::config::StreamsCfg;
    use crate::driven::Door;
    use crate::session_door::{Sessions, Side};

    /// Counts allocations (and reallocations) while switched on.
    struct Counting;

    static ON: AtomicBool = AtomicBool::new(false);
    static ALLOCS: AtomicU64 = AtomicU64::new(0);
    static BYTES: AtomicU64 = AtomicU64::new(0);

    // SAFETY: every call is forwarded unchanged to `System`; the counters are plain atomics and never
    // allocate.
    unsafe impl GlobalAlloc for Counting {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            if ON.load(Ordering::Relaxed) {
                ALLOCS.fetch_add(1, Ordering::Relaxed);
                BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
            }
            // SAFETY: the caller's layout contract is passed through.
            unsafe { System.alloc(layout) }
        }
        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            // SAFETY: `ptr` came from `System` with `layout`.
            unsafe { System.dealloc(ptr, layout) }
        }
        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            if ON.load(Ordering::Relaxed) {
                ALLOCS.fetch_add(1, Ordering::Relaxed);
                BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
            }
            // SAFETY: the caller's layout contract is passed through.
            unsafe { System.alloc_zeroed(layout) }
        }
        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            if ON.load(Ordering::Relaxed) {
                ALLOCS.fetch_add(1, Ordering::Relaxed);
                BYTES.fetch_add(new_size as u64, Ordering::Relaxed);
            }
            // SAFETY: `ptr`/`layout` came from `System`; `new_size` is the caller's.
            unsafe { System.realloc(ptr, layout, new_size) }
        }
    }

    #[global_allocator]
    static GLOBAL: Counting = Counting;

    const STREAM: u64 = 7;
    const TICKET: Ticket = Ticket {
        slot: 3,
        generation: 1,
    };

    /// FNV-1a over everything a piece answered.
    #[derive(Clone, Copy)]
    struct Sum(u64);

    impl Sum {
        fn feed(&mut self, bytes: &[u8]) {
            for &b in bytes {
                self.0 ^= u64::from(b);
                self.0 = self.0.wrapping_mul(0x0100_0000_01b3);
            }
        }
    }

    /// One piece through the session, as `plane_door::session_piece` serves it once the session is
    /// open: the crossing, the read, the one answer (written into `reply`), the units, the dial target.
    fn piece(
        sessions: &mut Sessions,
        door: Door,
        near: bool,
        bytes: &[u8],
        reply: &mut Vec<u8>,
        sum: &mut Sum,
    ) {
        sessions.crossed(STREAM, TICKET);
        let live = sessions.get(STREAM).expect("the session is open");
        let emit = if near {
            live.answer_caller(bytes)
        } else {
            live.answer_far_end(bytes)
        };
        let floored = live.floored();
        for (class, amount) in live.unit_counts() {
            sum.feed(&class.to_le_bytes());
            sum.feed(&amount.to_le_bytes());
            sum.feed(&[u8::from(floored)]);
        }
        if let Some((side, frame)) = emit.frame {
            if side == Side::FarEnd {
                let attempt = door.route(None).expect("a session door dials");
                let target = live.dial_target(attempt.target);
                sum.feed(target.as_bytes());
            }
            reply.clear();
            reply.extend_from_slice(frame.bytes());
            sum.feed(&[side as u8]);
            sum.feed(reply);
        }
        sum.feed(&[u8::from(live.take_unreadable()), u8::from(live.ready())]);
    }

    /// A case: the door, the frames that open the session (each a caller piece when `true`), and the
    /// one piece measured.
    struct Case {
        name: &'static str,
        door: Door,
        opening: Vec<(bool, Vec<u8>)>,
        near: bool,
        frame: Vec<u8>,
    }

    fn b64(len: usize) -> String {
        let raw: Vec<u8> = (0..len).map(|i| (i * 31 + 7) as u8).collect();
        base64_encode(&raw)
    }

    const TWILIO_START: &str = r#"{"event":"start","sequenceNumber":"1","start":{"accountSid":"ACXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXX","streamSid":"MZXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXX","callSid":"CAXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXX","tracks":["inbound"],"mediaFormat":{"encoding":"audio/x-mulaw","sampleRate":8000,"channels":1},"customParameters":{"FirstName":"Jane"}},"streamSid":"MZXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXX"}"#;

    fn rt_append(raw: usize) -> Vec<u8> {
        format!(
            r#"{{"event_id":"evt_client_0042","type":"input_audio_buffer.append","audio":"{}"}}"#,
            b64(raw)
        )
        .into_bytes()
    }

    fn rt_audio_delta(raw: usize) -> Vec<u8> {
        format!(
        r#"{{"type":"response.output_audio.delta","event_id":"event_CQ2k9pQ1n0aJ7xY","response_id":"resp_CQ2k9o3SxwZy","item_id":"item_CQ2k9oBVv1M8","output_index":0,"content_index":0,"delta":"{}"}}"#,
        b64(raw)
    )
    .into_bytes()
    }

    fn cases() -> Vec<Case> {
        let twilio_open = vec![(true, TWILIO_START.as_bytes().to_vec())];
        vec![
        Case {
            name: "rt_up_append_20ms",
            door: Door::Realtime,
            opening: Vec::new(),
            near: true,
            frame: rt_append(960),
        },
        Case {
            name: "rt_up_append_100ms",
            door: Door::Realtime,
            opening: Vec::new(),
            near: true,
            frame: rt_append(4800),
        },
        Case {
            name: "rt_down_audio_delta_100ms",
            door: Door::Realtime,
            opening: Vec::new(),
            near: false,
            frame: rt_audio_delta(4800),
        },
        Case {
            name: "rt_down_transcript_delta",
            door: Door::Realtime,
            opening: Vec::new(),
            near: false,
            frame: br#"{"type":"response.output_audio_transcript.delta","event_id":"event_CQ2k9pQ1n0aJ7xZ","response_id":"resp_CQ2k9o3SxwZy","item_id":"item_CQ2k9oBVv1M8","output_index":0,"content_index":0,"delta":"Hello"}"#.to_vec(),
        },
        Case {
            name: "rt_down_response_done",
            door: Door::Realtime,
            opening: Vec::new(),
            near: false,
            frame: br#"{"event_id":"evt_server_0016","type":"response.done","response":{"id":"resp_001","object":"realtime.response","status":"completed","output":[{"id":"item_asst_002","object":"realtime.item","type":"message","role":"assistant","content":[{"type":"audio","transcript":"It's 18 degrees and partly cloudy in Paris."}]}],"usage":{"total_tokens":220,"input_tokens":140,"output_tokens":80,"input_token_details":{"text_tokens":40,"audio_tokens":100},"output_token_details":{"text_tokens":20,"audio_tokens":60}}}}"#.to_vec(),
        },
        Case {
            name: "tw_up_media_20ms",
            door: Door::Twilio,
            opening: twilio_open.clone(),
            near: true,
            frame: format!(
                r#"{{"event":"media","sequenceNumber":"3","media":{{"track":"inbound","chunk":"2","timestamp":"5","payload":"{}"}},"streamSid":"MZXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXX"}}"#,
                b64(160)
            )
            .into_bytes(),
        },
        Case {
            name: "tw_down_audio_delta_100ms",
            door: Door::Twilio,
            opening: twilio_open.clone(),
            near: false,
            frame: rt_audio_delta(800),
        },
        Case {
            name: "tw_down_transcript_delta",
            door: Door::Twilio,
            opening: twilio_open,
            near: false,
            frame: br#"{"type":"response.output_audio_transcript.delta","event_id":"event_CQ2k9pQ1n0aJ7xZ","response_id":"resp_CQ2k9o3SxwZy","item_id":"item_CQ2k9oBVv1M8","output_index":0,"content_index":0,"delta":"Hello"}"#.to_vec(),
        },
        Case {
            name: "gm_up_audio_20ms",
            door: Door::Gemini,
            opening: Vec::new(),
            near: true,
            frame: format!(
                r#"{{"realtimeInput":{{"audio":{{"mimeType":"audio/pcm;rate=16000","data":"{}"}}}}}}"#,
                b64(640)
            )
            .into_bytes(),
        },
        Case {
            name: "gm_down_audio_100ms",
            door: Door::Gemini,
            opening: Vec::new(),
            near: false,
            frame: format!(
                r#"{{"serverContent":{{"modelTurn":{{"role":"model","parts":[{{"inlineData":{{"mimeType":"audio/pcm;rate=24000","data":"{}"}}}}]}}}}}}"#,
                b64(4800)
            )
            .into_bytes(),
        },
        Case {
            name: "gm_down_usage",
            door: Door::Gemini,
            opening: Vec::new(),
            near: false,
            frame: br#"{"serverContent":{"turnComplete":true},"usageMetadata":{"promptTokenCount":140,"responseTokenCount":80,"totalTokenCount":220,"promptTokensDetails":[{"modality":"AUDIO","tokenCount":100},{"modality":"TEXT","tokenCount":40}],"responseTokensDetails":[{"modality":"AUDIO","tokenCount":60},{"modality":"TEXT","tokenCount":20}]}}"#.to_vec(),
        },
    ]
    }

    /// A session on `case.door`, opened and past every opening frame (and their answers).
    fn open(case: &Case, cfg: &StreamsCfg, reply: &mut Vec<u8>) -> Sessions {
        let mut sessions = Sessions::default();
        sessions
            .get_or_open(STREAM, case.door, cfg)
            .expect("the session opens");
        let mut sink = Sum(0);
        for (near, frame) in &case.opening {
            piece(&mut sessions, case.door, *near, frame, reply, &mut sink);
        }
        // Drain whatever the opening still owes (the locked session told the far end).
        let live = sessions.get(STREAM).expect("open");
        while live.next(true).frame.is_some() {}
        sessions
    }

    const BATCH: usize = 2_000;
    const BATCHES: usize = 15;

    pub(super) fn main() {
        let only = std::env::var("BUSBAR_BENCH_ONLY").ok();
        let looping: Option<usize> = std::env::var("BUSBAR_BENCH_LOOP")
            .ok()
            .and_then(|n| n.parse().ok());
        let dump = std::env::var_os("BUSBAR_BENCH_DUMP").is_some();
        let cfg = StreamsCfg::default();
        let mut reply = Vec::with_capacity(1 << 16);
        println!(
            "{:<28} {:>7} {:>10} {:>10} {:>10} {:>18}",
            "case (per piece)", "allocs", "bytes", "min ns", "p50 ns", "checksum"
        );
        for case in cases() {
            if only.as_deref().is_some_and(|o| !case.name.contains(o)) {
                continue;
            }
            let mut sessions = open(&case, &cfg, &mut reply);
            if let Some(n) = looping {
                let mut sum = Sum(0);
                for _ in 0..n {
                    piece(
                        &mut sessions,
                        case.door,
                        case.near,
                        &case.frame,
                        &mut reply,
                        &mut sum,
                    );
                }
                println!("{} looped {n}: {:016x}", case.name, sum.0);
                return;
            }
            // Checksum and allocations of one piece (deterministic), then warm.
            let mut sum = Sum(0xcbf2_9ce4_8422_2325);
            ALLOCS.store(0, Ordering::Relaxed);
            BYTES.store(0, Ordering::Relaxed);
            ON.store(true, Ordering::SeqCst);
            piece(
                &mut sessions,
                case.door,
                case.near,
                &case.frame,
                &mut reply,
                &mut sum,
            );
            ON.store(false, Ordering::SeqCst);
            let (allocs, bytes) = (
                ALLOCS.load(Ordering::Relaxed),
                BYTES.load(Ordering::Relaxed),
            );
            if dump {
                println!("{}: reply {}", case.name, String::from_utf8_lossy(&reply));
            }
            let mut times = Vec::with_capacity(BATCHES);
            let mut black = Sum(0);
            for _ in 0..BATCHES {
                let t = Instant::now();
                for _ in 0..BATCH {
                    piece(
                        &mut sessions,
                        case.door,
                        case.near,
                        black_box(&case.frame),
                        &mut reply,
                        &mut black,
                    );
                }
                times.push(t.elapsed().as_nanos() as f64 / BATCH as f64);
            }
            black_box(black.0);
            times.sort_by(f64::total_cmp);
            println!(
                "{:<28} {:>7} {:>10} {:>10.0} {:>10.0} {:>18x}",
                case.name,
                allocs,
                bytes,
                times[0],
                times[BATCHES / 2],
                sum.0
            );
        }
    }
}
