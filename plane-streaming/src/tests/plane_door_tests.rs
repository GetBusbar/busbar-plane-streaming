// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! Tests for `plane-streaming/src/plane_door.rs`: the P-item pins the door holds (spec DONE
//! item 2, "All P-item behaviours match 1.5.5"), each written against the door as it serves.

#[path = "../../../testing/settings/integer_token.rs"]
mod settings_profile;

use super::*;

impl Brokered {
    fn owns(&mut self, call: &str, caller: &str, now_ms: u64) -> bool {
        self.expire(now_ms);
        self.owners.get(call).is_some_and(|row| row.owner == caller)
    }

    fn upstream_of(&mut self, call: &str, caller: &str, now_ms: u64) -> Option<String> {
        self.attach(call, caller, now_ms)
            .map(|(upstream, _)| upstream)
    }
}

/// The Statement's version is the crate's, as each sibling plane's literal is pinned to its own.
#[test]
fn the_statement_names_the_crates_version() {
    assert_eq!(VERSION, env!("CARGO_PKG_VERSION"));
}

#[test]
fn p_item_wrong_provider_attribution_a_session_rides_the_dialed_provider_not_the_first() {
    use crate::driven::{arrive, GEMINI_SOCKET_PATH, REALTIME_SOCKET_PATH};
    use crate::session_door::PER_SESSION_CLASS;

    let cfg = StreamsCfg::default();

    let served = [
        (
            Door::Gemini,
            RIDES_LIVE_SOCKET,
            GEMINI_SOCKET_PATH,
            GEMINI_LIVE,
        ),
        (
            Door::Sideband,
            RIDES_REALTIME_SOCKET,
            REALTIME_SOCKET_PATH,
            OPENAI_REALTIME,
        ),
        (
            Door::Twilio,
            RIDES_REALTIME_SOCKET,
            REALTIME_SOCKET_PATH,
            TWILIO_MEDIA_STREAMS,
        ),
        (
            Door::Realtime,
            RIDES_REALTIME_SOCKET,
            REALTIME_SOCKET_PATH,
            OPENAI_REALTIME,
        ),
    ];
    for (door, need, path, dialect) in served {
        assert_eq!(door.rides(), need, "{door:?} rides its own provider's need");
        let declared = &NEEDS[need as usize - 1];
        assert_eq!(declared.direction, DIRECTION_OUTBOUND, "{door:?}");
        assert_eq!(declared.egress_class, EGRESS_PROVIDER, "{door:?}");
        let attempt = door.route(None).expect("a session door dials");
        assert_eq!(
            attempt.target, path,
            "{door:?} dials its own provider's socket"
        );
        let arrival = arrive(door as u32).expect("a published door");
        assert_eq!(
            DIALECTS_BY_NAME[arrival.dialect as usize], dialect,
            "{door:?} arrives in its own dialect"
        );
    }
    assert_ne!(
        Door::Gemini.rides(),
        RIDES_REALTIME_SOCKET,
        "a Gemini Live session never rides the first-declared provider's socket"
    );

    assert_eq!(Door::Sdp.rides(), RIDES_REALTIME_CALL);
    assert_eq!(
        NEEDS[RIDES_REALTIME_CALL as usize - 1].direction,
        DIRECTION_OUTBOUND
    );

    let report = br#"{"usageMetadata":{"promptTokenCount":10,"responseTokenCount":20}}"#;
    let text_in = crate::session_unit::CLASSES
        .iter()
        .position(|c| *c == crate::meta::CLASS_TEXT_TOKENS_IN)
        .expect("declared") as u32;
    let text_out = crate::session_unit::CLASSES
        .iter()
        .position(|c| *c == crate::meta::CLASS_TEXT_TOKENS_OUT)
        .expect("declared") as u32;
    let mut gemini = Live::open(Door::Gemini, &cfg).expect("a session door");
    gemini.accept();
    gemini.from_far_end(report);
    assert_eq!(
        gemini.units(),
        [(text_in, 10), (text_out, 20), (PER_SESSION_CLASS, 1)],
        "the Gemini session is metered on the Gemini far end's report"
    );
    let mut openai = Live::open(Door::Sideband, &cfg).expect("a session door");
    openai.accept();
    openai.from_far_end(report);
    assert_eq!(
        openai.units(),
        [(PER_SESSION_CLASS, 1)],
        "an OpenAI Realtime session is never metered on another provider's report"
    );
}

#[test]
fn p_item_refusal_reason_collapse_only_the_kernels_class_picks_the_answer_and_none_reads_internal()
{
    const WORDS: &str = "the kernel's words";
    for status in [400u16, 401, 403, 404, 413, 429, 500, 502, 503, 504] {
        let mut answers: Vec<(RefusalClass, Vec<u8>)> = Vec::new();
        for code in RefusalCode::ALL {
            if reason_of(code.code()).is_none() {
                continue;
            }
            let class = code.class();
            let bytes = refusal_render(status, code.code(), WORDS);
            let body: serde_json::Value =
                serde_json::from_slice(&bytes).expect("the refusal is the dialect's JSON");
            let kind = body["error"]["type"]
                .as_str()
                .expect("the error names its type");
            assert_eq!(
                kind == "server_error",
                status >= 500 && class != RefusalClass::QuotaExhausted,
                "{code:?} (class {class:?}) at {status} renders {kind:?}"
            );
            let (message, error_code) = if class == RefusalClass::Unauthenticated {
                (
                    AUTH_FAILURE_MESSAGE,
                    serde_json::Value::from(AUTH_FAILURE_CODE),
                )
            } else if class == RefusalClass::QuotaExhausted {
                assert_eq!(kind, QUOTA_EXHAUSTED_TYPE);
                (WORDS, serde_json::Value::from(QUOTA_EXHAUSTED_TYPE))
            } else {
                (WORDS, serde_json::Value::Null)
            };
            assert_eq!(body["error"]["message"], message, "{code:?} at {status}");
            assert_eq!(body["error"]["code"], error_code, "{code:?} at {status}");
            match answers.iter().find(|(c, _)| *c == class) {
                Some((_, first)) => assert_eq!(
                    *first, bytes,
                    "{code:?} answers differently from the rest of {class:?} at {status}"
                ),
                None => answers.push((class, bytes)),
            }
        }
    }
}

/// (Moved from `plane-streaming-plugin/tests/both_ways.rs`, which reaches only the door.) A
/// refused open (a hook's veto, an admission's refusal) is answered in the dialects' error
/// shape: the kernel's status read as the error's type, its words as the message.
#[test]
fn a_refusal_is_rendered_in_the_dialects_error_shape() {
    for (status, kind) in [
        (401, "authentication_error"),
        (403, "permission_error"),
        (404, "not_found_error"),
        (429, "rate_limit_error"),
        (400, "invalid_request_error"),
        (503, "server_error"),
    ] {
        let body: serde_json::Value =
            serde_json::from_slice(&refusal_body(status, "no sessions today")).expect("JSON");
        assert_eq!(body["error"]["type"], kind, "{status}");
        assert_eq!(body["error"]["message"], "no sessions today");
    }
}

/// The vendor's own words for a bad or missing credential (moved from the cdylib crate's
/// `both_ways.rs`, whose `an_authentication_refusal_reads_in_the_dialects_vendor_terms` drives
/// the door against these same words).
#[test]
fn the_bad_key_answer_is_the_vendors_own_copy() {
    assert_eq!(AUTH_FAILURE_MESSAGE, "Incorrect API key provided.");
    assert_eq!(AUTH_FAILURE_CODE, "invalid_api_key");
}

/// A mint unit's state, as the door holds it from its first piece.
fn held_mint() -> Held {
    Held {
        unit: RequestUnit::open(
            Door::Mint,
            Arc::new(crate::codec::ir::config::SessionConfig::default()),
        )
        .expect("a one-request door"),
        owed: Owed::default(),
        short: None,
        tickets: Vec::new(),
        model: None,
    }
}

/// Cancelled request units are forgotten; a full table refuses without evicting live units.
#[test]
fn a_cancelled_request_unit_is_forgotten_and_a_full_table_refuses_rather_than_evicts() {
    let mut units = Units::default();
    let ticket = |unit: u64| Ticket {
        slot: u32::try_from(unit).expect("small") + 1,
        generation: 1,
    };
    for unit in 0..MAX_UNITS as u64 {
        assert!(units.hold(unit, held_mint()), "unit {unit}");
        units.crossed(unit, ticket(unit));
    }
    let late = u64::MAX;
    assert!(!units.hold(late, held_mint()), "a full table refuses");
    assert!(
        units.held.contains_key(&0),
        "the oldest unit in flight is kept"
    );
    assert!(units.cancel(ticket(0), 0), "the cancel names a held unit");
    assert!(
        !units.held.contains_key(&0),
        "the cancelled unit is forgotten"
    );
    assert!(!units.cancel(ticket(0), 0), "and its ticket with it");
    assert!(units.hold(late, held_mint()), "its room is free");
}

/// An open instance with no generation published, as `open` builds one.
fn plane() -> Plane {
    Plane {
        public_url: None,
        generations: Mutex::new(Vec::new()),
        snapshots: Generations::new(),
        units: Mutex::new(Units::default()),
        calls: Mutex::new(PendingCalls::default()),
        brokered: Mutex::new(Brokered::default()),
        services: None,
        sessions: Mutex::new(Sessions::default()),
        wake: None,
        driver: Mutex::new((Ticket::NONE, 0)),
        arrived: Mutex::new(HashMap::new()),
        ticket_rooms: TicketRooms::new(),
    }
}

/// The plane tail takes a unit's refusal as a refused piece first.
#[test]
fn the_tail_takes_a_units_refusal_as_a_piece_first() {
    assert_eq!(TAIL.flags & TAIL_REFUSED_PIECE, TAIL_REFUSED_PIECE);
}

/// Refusing a unit releases its table entry.
#[test]
fn a_refused_unit_is_forgotten_and_its_room_is_free() {
    let p = plane();
    {
        let mut units = lock(&p.units);
        for unit in 1..=MAX_UNITS as u64 {
            assert!(units.hold(unit, held_mint()), "unit {unit}");
        }
        assert!(
            !units.hold(MAX_UNITS as u64 + 1, held_mint()),
            "the table is full"
        );
    }
    assert!(lock(&p.calls).pend(1, "rtc_1".to_string()));
    p.end_unit(1);
    assert!(
        !lock(&p.units).held.contains_key(&1),
        "the refused unit is forgotten"
    );
    assert_eq!(lock(&p.calls).take(1), None, "its pending call with it");
    assert!(
        lock(&p.units).hold(MAX_UNITS as u64 + 1, held_mint()),
        "its room is free"
    );
    assert!(
        lock(&p.units).held.contains_key(&2),
        "no other unit is touched"
    );
}

/// Cancelling a unit by its key releases its table entry.
#[test]
fn a_unit_the_kernel_cancels_by_its_key_is_forgotten() {
    let mut units = Units::default();
    assert!(units.hold(7, held_mint()));
    assert!(units.hold(8, held_mint()));
    assert!(
        units.cancel(Ticket::NONE, 7),
        "the cancel names a held unit by its key"
    );
    assert!(
        !units.held.contains_key(&7),
        "the cancelled unit is forgotten"
    );
    assert!(units.held.contains_key(&8), "no other unit is touched");
    assert!(
        !units.cancel(Ticket::NONE, 0),
        "a cancel naming no unit forgets none"
    );
    assert!(units.held.contains_key(&8));
}

/// A full table of live units refuses another unit.
#[test]
fn a_full_table_of_live_units_still_refuses() {
    let mut units = Units::default();
    for unit in 0..MAX_UNITS as u64 {
        assert!(units.hold(unit, held_mint()), "unit {unit}");
    }
    assert!(!units.hold(u64::MAX, held_mint()), "a full table refuses");
    assert_eq!(units.held.len(), MAX_UNITS, "no live unit is dropped");
    assert!(!units.held.contains_key(&u64::MAX));
}

/// A full pending-call table refuses the next arrival and retains every existing call.
#[test]
fn a_full_pending_call_table_refuses_the_next_arrival_and_keeps_every_call() {
    let mut calls = PendingCalls::default();
    for unit in 0..MAX_PENDING_CALLS as u64 {
        assert!(calls.pend(unit, format!("rtc_{unit}")), "unit {unit}");
    }
    assert!(
        !calls.pend(u64::MAX, "rtc_late".to_string()),
        "the next arrival is refused"
    );
    assert_eq!(calls.pending.len(), MAX_PENDING_CALLS);
    assert_eq!(
        calls.take(0).as_deref(),
        Some("rtc_0"),
        "the oldest pending call survives"
    );
    assert!(calls.pend(u64::MAX, "rtc_late".to_string()));
    assert!(
        calls.pend(1, "rtc_again".to_string()),
        "an arrival re-asked (a short answer's re-call) keeps its own place"
    );
}

/// Refused and cancelled pending calls release their entries.
#[test]
fn refused_and_cancelled_pending_calls_are_freed() {
    let p = plane();
    assert!(lock(&p.calls).pend(1, "rtc_1".to_string()));
    assert!(lock(&p.calls).pend(2, "rtc_2".to_string()));
    p.end_unit(1);
    assert!(
        !lock(&p.calls).forget(1),
        "the refused unit's call is freed"
    );
    assert!(lock(&p.calls).forget(2), "a cancelled unit's call is freed");
    assert!(lock(&p.calls).pending.is_empty());
}

/// Another caller's offers cannot drop a live call.
#[test]
fn another_callers_offers_never_drop_a_live_call() {
    let mut brokered = Brokered::default();
    assert!(brokered.admits(0));
    brokered.record("rtc_a".to_string(), "tenant-a".to_string(), 0);
    for i in 0..MAX_CALLS_PER_CALLER {
        assert!(brokered.admits_for(0, Some("tenant-b")));
        assert!(brokered.record(format!("rtc_b{i}"), "tenant-b".to_string(), 0));
    }
    assert!(!brokered.admits_for(0, Some("tenant-b")));
    assert!(brokered.owns("rtc_a", "tenant-a", 0));
    assert!(brokered.owns("rtc_b0", "tenant-b", 0));
    assert_eq!(brokered.per_caller["tenant-b"].len(), MAX_CALLS_PER_CALLER);
    assert!(brokered.admits(0), "the instance still admits");
}

/// A caller at its cap cannot evict any still-live call.
#[test]
fn a_caller_at_its_cap_refuses_without_evicting_live_rows() {
    let mut brokered = Brokered::default();
    brokered.record("rtc_b_first".to_string(), "tenant-b".to_string(), 0);
    for i in 0..MAX_CALLS_PER_CALLER {
        brokered.record(format!("rtc_a{i}"), "tenant-a".to_string(), 0);
    }
    brokered.record("rtc_b_second".to_string(), "tenant-b".to_string(), 0);
    assert!(brokered.admits(0), "the caller at its cap is not refused");
    assert!(!brokered.admits_for(0, Some("tenant-a")));
    assert!(!brokered.owns("rtc_a_next", "tenant-a", 0));
    assert!(brokered.owns("rtc_a0", "tenant-a", 0));
    for i in 1..MAX_CALLS_PER_CALLER {
        assert!(
            brokered.owns(&format!("rtc_a{i}"), "tenant-a", 0),
            "its row {i} stays"
        );
    }
    assert_eq!(brokered.per_caller["tenant-a"].len(), MAX_CALLS_PER_CALLER);
    assert!(
        brokered.owns("rtc_b_first", "tenant-b", 0) && brokered.owns("rtc_b_second", "tenant-b", 0),
        "every other caller's row stays, its oldest included"
    );
    assert_eq!(brokered.owners.len(), MAX_CALLS_PER_CALLER + 2);
}

/// SP-P8: an SDP offer's caller cap is judged once, by the pre-check that refuses before
/// anything is taken; recording the call the offer then places does not judge it again.
#[test]
fn an_offer_judges_its_callers_cap_once() {
    use crate::counts::{get, CALLER_CAP_CHECKS};
    let mut brokered = Brokered::default();
    for i in 0..MAX_CALLS_PER_CALLER {
        let checks = get(&CALLER_CAP_CHECKS);
        assert!(brokered.admits_for(0, Some("tenant-a")));
        assert!(brokered.record(format!("rtc_a{i}"), "tenant-a".to_string(), 0));
        assert_eq!(get(&CALLER_CAP_CHECKS) - checks, 1, "offer {i}");
    }
    assert!(
        !brokered.admits_for(0, Some("tenant-a")),
        "the caller at its cap is refused before anything is taken"
    );
    assert!(
        brokered.admits_for(0, Some("tenant-b")),
        "another caller is not"
    );
    assert!(
        brokered.admits_for(0, None),
        "nor a call with no caller reference"
    );
}

/// An instance holding [`MAX_BROKERED_CALLS`] rows recorded at the tick clock's reading 0,
/// across as many callers as hold them at their cap.
fn full_instance() -> Brokered {
    let mut brokered = Brokered::default();
    for i in 0..MAX_BROKERED_CALLS {
        brokered.record(
            format!("rtc_{i}"),
            format!("caller-{}", i / MAX_CALLS_PER_CALLER),
            0,
        );
    }
    brokered
}

/// The instance refusal clears once its retained rows expire.
#[test]
fn the_instance_429_clears_once_rows_expire() {
    let mut brokered = full_instance();
    assert!(!brokered.admits(0), "a full instance refuses");
    assert_eq!(STATUS_CALLS_FULL, 429);
    let body: serde_json::Value =
        serde_json::from_slice(&refusal_body(STATUS_CALLS_FULL as u16, CALLS_FULL_TEXT))
            .expect("json");
    assert_eq!(body["error"]["type"], "rate_limit_error");
    assert_eq!(body["error"]["message"], CALLS_FULL_TEXT);

    assert!(!brokered.admits(1), "inside the lifetime the rows are live");
    assert!(
        !brokered.admits(REALTIME_CALL_MAX_MS),
        "the lifetime starts at the first tick after recording"
    );
    assert!(
        brokered.admits(1 + REALTIME_CALL_MAX_MS),
        "past the lifetime the 429 clears"
    );
    assert!(brokered.owners.is_empty() && brokered.per_caller.is_empty());
}

/// An expired row frees room for another caller.
#[test]
fn an_expired_row_frees_room_for_another_caller() {
    let mut brokered = full_instance();
    assert!(!brokered.admits(1));
    assert!(brokered.end("rtc_0"), "one call ends");
    brokered.record("rtc_late".to_string(), "caller-late".to_string(), 1);
    assert!(!brokered.admits(1 + REALTIME_CALL_MAX_MS - 1));
    assert!(brokered.admits(1 + REALTIME_CALL_MAX_MS));
    brokered.record(
        "rtc_other".to_string(),
        "tenant-other".to_string(),
        1 + REALTIME_CALL_MAX_MS,
    );
    assert!(brokered.owns("rtc_other", "tenant-other", 1 + REALTIME_CALL_MAX_MS));
    assert!(
        brokered.owns("rtc_late", "caller-late", 1 + REALTIME_CALL_MAX_MS),
        "a row recorded after the clock moved is not expired with the rest"
    );
    assert_eq!(brokered.owners.len(), 2);
}

/// An ended call releases its retained row.
#[test]
fn an_ended_call_frees_its_row() {
    let p = plane();
    for i in 0..2 {
        lock(&p.brokered).record(format!("rtc_{i}"), "tenant-a".to_string(), 0);
        lock(&p.brokered).named(&format!("rtc_{i}"), format!("rtc_up{i}"));
    }
    let call = Some("rtc_up0");
    p.far_end_ended(Door::Sideband, 0, call, true);
    assert!(
        lock(&p.brokered).owns("rtc_0", "tenant-a", 0),
        "not its last piece"
    );
    p.far_end_ended(Door::Sideband, PIECE_LAST | PIECE_CUT, call, true);
    assert!(
        lock(&p.brokered).owns("rtc_0", "tenant-a", 0),
        "a cut is no end"
    );
    p.far_end_ended(Door::Sideband, PIECE_LAST, call, true);
    assert!(
        !lock(&p.brokered).owns("rtc_0", "tenant-a", 0),
        "the ended call's row is freed"
    );
    assert!(
        lock(&p.brokered).owns("rtc_1", "tenant-a", 0),
        "no other call is touched"
    );
    assert_eq!(lock(&p.brokered).per_caller["tenant-a"].len(), 1);
}

/// Refusing a sideband upgrade leaves the live call intact.
#[test]
fn a_refused_sideband_upgrade_frees_no_live_call() {
    let p = plane();
    lock(&p.brokered).record("rtc_0".to_string(), "tenant-a".to_string(), 0);
    lock(&p.brokered).named("rtc_0", "rtc_up0".to_string());
    p.far_end_ended(Door::Sideband, PIECE_LAST, Some("rtc_up0"), false);
    assert!(
        lock(&p.brokered).owns("rtc_0", "tenant-a", 0),
        "the refused upgrade frees nothing"
    );
}

#[test]
fn busbars_call_resolves_for_its_own_caller_once_named() {
    let mut brokered = Brokered::default();
    brokered.record("rtc_ours".to_string(), "tenant-a".to_string(), 0);
    assert!(brokered.holds("rtc_ours"));
    assert_eq!(
        brokered.upstream_of("rtc_ours", "tenant-a", 0),
        None,
        "the provider has not named its call yet"
    );
    brokered.named("rtc_ours", "rtc_provider".to_string());
    assert_eq!(
        brokered.upstream_of("rtc_ours", "tenant-a", 0).as_deref(),
        Some("rtc_provider")
    );
    assert_eq!(
        brokered.upstream_of("rtc_ours", "tenant-b", 0),
        None,
        "another caller's sideband never reaches the call"
    );
    assert!(!brokered.holds("rtc_unknown"));
    assert_eq!(brokered.upstream_of("rtc_unknown", "tenant-a", 0), None);
    brokered.end_upstream("rtc_provider");
    assert!(!brokered.holds("rtc_ours"), "the provider's end frees it");
}

#[test]
fn an_ended_sdp_session_frees_its_call() {
    let p = plane();
    let cfg = StreamsCfg::default();
    lock(&p.brokered).record("rtc_placed".to_string(), "tenant-a".to_string(), 0);
    {
        let mut sessions = lock(&p.sessions);
        let live = sessions
            .get_or_open(9, Door::Sdp, &cfg)
            .expect("the SDP door opens a session");
        live.place("rtc_placed".to_string());
        sessions.close(9);
        p.end_calls(&mut sessions);
    }
    assert!(!lock(&p.brokered).holds("rtc_placed"));
}

/// A far end accepts a session's upgrade with a switch or a success, or, from a transport that
/// states a class and no number, the success class; any other status (a refusal), or a piece
/// with no status, is no acceptance (audit S1: only an acceptance incurs the session's fee).
#[test]
fn an_upgrade_is_accepted_by_a_switch_or_a_success_and_by_nothing_else() {
    use busbar_contract::abi::transport::{STATUS_CALLER_FAULT, STATUS_SUCCESS};
    let success = u32::from(STATUS_SUCCESS);
    for code in [101, 200, 204, 299] {
        assert!(upgrade_accepted(PIECE_HAS_STATUS, code, success), "{code}");
    }
    assert!(
        upgrade_accepted(PIECE_HAS_STATUS, 0, success),
        "a class and no number"
    );
    for code in [100, 300, 401, 404, 429, 500, 503] {
        assert!(!upgrade_accepted(PIECE_HAS_STATUS, code, 0), "{code}");
    }
    assert!(!upgrade_accepted(
        PIECE_HAS_STATUS,
        0,
        u32::from(STATUS_CALLER_FAULT)
    ));
    assert!(!upgrade_accepted(0, 101, success), "no status stated");
}

/// A success answering busbar's call that names no provider call is said in one log line (audit
/// S45): the call is billed, but no sideband can attach to it and nothing frees its row.
#[test]
fn a_success_naming_no_provider_call_is_said_in_one_log_line() {
    struct Log(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for Log {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let output = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let writer = std::sync::Arc::clone(&output);
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .with_writer(move || Log(std::sync::Arc::clone(&writer)))
        .finish();
    let named = tracing::subscriber::with_default(subscriber, || {
        (
            provider_call(None),
            provider_call(Some("/v1/realtime/calls/x")),
            provider_call(Some("/v1/realtime/calls/rtc_ok")),
        )
    });
    assert_eq!(named, (None, None, Some("rtc_ok".to_string())));
    let lines = String::from_utf8(output.lock().unwrap().clone()).expect("UTF-8 diagnostics");
    assert_eq!(
        lines
            .lines()
            .filter(|line| line.contains("naming no call"))
            .count(),
        2,
        "{lines}"
    );
}

#[test]
fn audit_arrival_config_survives_refresh_and_capacity_refuses() {
    let p = plane();
    let first = Arc::new(read_settings(br#"{"session":{"model":"first"}}"#).unwrap());
    assert!(p.arrive_under(7, Arc::clone(&first)));
    p.publish(
        2,
        read_settings(br#"{"session":{"model":"second"}}"#).unwrap(),
    );
    assert_eq!(
        p.cfg_for(7).unwrap().session.model.as_deref(),
        Some("first")
    );
    assert_eq!(
        p.cfg_for(8).unwrap().session.model.as_deref(),
        Some("second")
    );
    for unit in 10..10 + MAX_SESSIONS as u64 {
        let accepted = p.arrive_under(unit, Arc::clone(&first));
        assert_eq!(accepted, unit < 9 + MAX_SESSIONS as u64);
    }
    assert!(p.arrive_under(7, Arc::new(StreamsCfg::default())));
    assert_eq!(
        p.cfg_for(7).unwrap().session.model.as_deref(),
        Some("first")
    );
    p.end_unit(7);
    assert!(!lock(&p.arrived).contains_key(&7));
}

#[test]
fn audit_brokered_record_enforces_capacity_at_insert() {
    let mut calls = full_instance();
    assert!(!calls.record("rtc_overflow".into(), "other".into(), 0));
    assert_eq!(calls.owners.len(), MAX_BROKERED_CALLS);
    assert!(calls.holds("rtc_0"));
}

#[test]
fn audit_brokered_attachment_keeps_original_config_and_lock() {
    let mut calls = Brokered::default();
    let cfg = Arc::new(
        read_settings(br#"{"session":{"model":"old","voice":"alloy"},"max_output_tokens":99}"#)
            .unwrap(),
    );
    assert!(calls.record("ours".into(), "caller".into(), 0));
    calls.lock_session(
        "ours",
        Arc::new(browser_lock(cfg.session.clone(), &cfg)),
        Arc::clone(&cfg),
    );
    calls.named("ours", "provider_id".into());
    let (_, locked) = calls.attach("ours", "caller", 0).unwrap();
    assert_eq!(locked.unwrap().voice.as_deref(), Some("alloy"));
    assert_eq!(
        calls.owners["ours"].cfg.as_ref().unwrap().max_output_tokens,
        99
    );
    assert!(calls.attach("ours", "other", 0).is_none());
}

#[test]
fn audit_dealt_provider_protocol_refuses_mismatched_doors() {
    let cfg = read_dealt(br#"{"streams":{"session":{"model":"live"}},"models":{"live":{"provider":"custom"}},"providers":{"custom":{"protocol":"gemini"}}}"#).unwrap();
    assert!(cfg.supports(Door::Gemini));
    assert!(!cfg.supports(Door::Realtime));
    assert!(!cfg.supports(Door::Twilio));
}

#[test]
fn gemini_tool_choice_is_refused_when_the_provider_is_known() {
    for choice in [
        serde_json::json!("none"),
        serde_json::json!("required"),
        serde_json::json!("auto"),
        serde_json::json!({"type":"function","name":"lookup"}),
    ] {
        let mut dealt = serde_json::json!({
            "streams":{"session":{"model":"live", "tool_choice":choice}},
            "models":{"live":{"provider":"custom"}},
            "providers":{"custom":{"protocol":"gemini"}}
        });
        let error = read_dealt(&serde_json::to_vec(&dealt).unwrap()).unwrap_err();
        assert!(error.contains("streams.session.tool_choice"), "{error}");
        assert!(error.contains("Gemini Live"), "{error}");
        dealt["providers"]["custom"]["protocol"] = serde_json::json!("openai");
        assert!(read_dealt(&serde_json::to_vec(&dealt).unwrap()).is_ok());
    }
}

/// Published settings must match the lifecycle's own grammar, including nested refusals.
#[test]
fn settings_schema_matches_lifecycle_grammar() {
    assert_eq!(STATEMENT.settings_schema.ptr, SETTINGS_SCHEMA.as_ptr());
    assert_eq!(STATEMENT.settings_schema.len, SETTINGS_SCHEMA.len());
    assert_eq!(
        STATEMENT.settings_schema.fmt,
        busbar_contract::abi::mechanism::call::BLOB_JSON
    );
    let schema: serde_json::Value = serde_json::from_slice(SETTINGS_SCHEMA).unwrap();
    let validator = settings_profile::validator(&schema).unwrap();
    for (source, accepted) in [
        (r#"{}"#, true),
        (r#"{"streams":null}"#, true),
        (
            r#"{"session":{"turn_detection":null,"modalities":["text"],"max_output_tokens":"inf"}}"#,
            true,
        ),
        (
            r#"{"session":{"turn_detection":{"type":"semantic_vad"}}}"#,
            true,
        ),
        (
            r#"{"media":{"listen":"127.0.0.1:4000"},"session_max_secs":10}"#,
            true,
        ),
        (r#"{"session_max_secs":0}"#, false),
        (r#"{"session":{"modalities":["audio","text"]}}"#, false),
        (r#"{"session":{"input_audio_format":"g711_alaw"}}"#, false),
        (
            r#"{"session":{"turn_detection":{"type":"server_vad","bogus":true}}}"#,
            false,
        ),
        (r#"{"session":{"max_output_tokens":0}}"#, false),
        (r#"{"media":{}}"#, false),
        (r#"{"max_output_tokens":0}"#, false),
        (r#"{"typo":1}"#, false),
    ] {
        let value: serde_json::Value = serde_json::from_str(source).unwrap();
        let bytes = serde_json::to_vec(&value).unwrap();
        assert_eq!(read_dealt(&bytes).is_ok(), accepted, "lifecycle: {source}");
        assert_eq!(validator.is_valid(&value), accepted, "schema: {source}");
    }
}

#[test]
fn settings_schema_matches_locked_session_keys_and_defaults() {
    let schema: serde_json::Value = serde_json::from_slice(SETTINGS_SCHEMA).unwrap();
    let section = &schema["$defs"]["section"]["properties"];
    let session = &section["session"];
    let mut actual: Vec<_> = session["properties"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    let mut expected = crate::config::SESSION_KEYS.to_vec();
    actual.sort();
    expected.sort();
    assert_eq!(actual, expected);
    let defaults = read_settings(b"").unwrap();
    assert_eq!(
        section["context_window_tokens"]["default"],
        defaults.context_window_tokens
    );
    assert_eq!(
        section["max_output_tokens"]["default"],
        defaults.max_output_tokens
    );
    assert_eq!(
        session["default"],
        serde_json::to_value(&defaults.session).unwrap()
    );
}

#[test]
fn settings_schema_integer_tokens_match_native_parser() {
    let schema: serde_json::Value = serde_json::from_slice(SETTINGS_SCHEMA).unwrap();
    let profile = settings_profile::validator(&schema).unwrap();
    let standard = jsonschema::validator_for(&schema).unwrap();
    assert_eq!(schema["x-busbar-settings-profile"], "integer-token-v1");
    for (pointer, template, integer, kind) in [
        (
            r#"/$defs/section/properties/session/properties/turn_detection/anyOf/1/properties/prefix_padding_ms"#,
            r#"{"session":{"turn_detection":{"type":"server_vad","prefix_padding_ms":TOKEN}}}"#,
            "1",
            "signed",
        ),
        (
            r#"/$defs/section/properties/session/properties/turn_detection/anyOf/1/properties/silence_duration_ms"#,
            r#"{"session":{"turn_detection":{"type":"server_vad","silence_duration_ms":TOKEN}}}"#,
            "1",
            "signed",
        ),
        (
            r#"/$defs/section/properties/session/properties/max_output_tokens/anyOf/0"#,
            r#"{"session":{"max_output_tokens":TOKEN}}"#,
            "1",
            "unsigned",
        ),
        (
            r#"/$defs/section/properties/session_max_secs/anyOf/0"#,
            r#"{"session_max_secs":TOKEN}"#,
            "1",
            "unsigned",
        ),
        (
            r#"/$defs/section/properties/context_window_tokens"#,
            r#"{"context_window_tokens":TOKEN}"#,
            "8192",
            "unsigned",
        ),
        (
            r#"/$defs/section/properties/max_output_tokens"#,
            r#"{"max_output_tokens":TOKEN}"#,
            "1",
            "unsigned",
        ),
    ] {
        assert_eq!(
            schema.pointer(pointer).unwrap()["x-busbar-integer-token"],
            kind
        );
        for (token, accepted) in [
            (integer.to_string(), true),
            (format!("{integer}.0"), false),
            (format!("{integer}e0"), false),
            (format!("{integer}E+0"), false),
        ] {
            let text = template.replace("TOKEN", &token);
            let value: serde_json::Value = serde_json::from_str(&text).unwrap();
            assert!(
                standard.is_valid(&value),
                "standard mathematical integer: {text}"
            );
            assert_eq!(profile.is_valid(&value), accepted, "profile: {text}");
            assert_eq!(
                read_dealt(text.as_bytes()).is_ok(),
                accepted,
                "native: {text}"
            );
        }
        // Do not infer signed negative-zero behavior from a regular expression:
        // the profile must agree with the actual lifecycle parser.
        for token in [
            "null",
            "0",
            "-0",
            "-0.0",
            "0e0",
            "-1",
            "18446744073709551616",
        ] {
            let text = template.replace("TOKEN", token);
            let value: serde_json::Value = serde_json::from_str(&text).unwrap();
            assert_eq!(
                profile.is_valid(&value),
                read_dealt(text.as_bytes()).is_ok(),
                "native sign/range: {text}"
            );
        }
    }
}

/// A ticket room goes back wiped over what the host wrote, and only that: the record is admission
/// material, and the wipe costs the record's length, not the room's.
#[test]
fn a_ticket_room_is_wiped_over_the_record_and_reused() {
    let rooms = TicketRooms::new();
    let first = {
        let mut room = rooms.take();
        assert_eq!(
            room.len(),
            busbar_contract::abi::host::service::MAX_TICKET_RECORD as usize
        );
        room.fill(0xA5);
        room.written(512);
        room.as_ptr()
    };
    let room = rooms.take();
    assert_eq!(room.as_ptr(), first, "the same room comes back");
    assert!(room[..512].iter().all(|b| *b == 0), "the record is wiped");
    assert!(
        room[512..].iter().all(|b| *b == 0xA5),
        "past the record is untouched"
    );
}

/// A take that never answered (a panic, a failed take) wipes the whole room.
#[test]
fn an_unanswered_ticket_room_is_wiped_whole() {
    let rooms = TicketRooms::new();
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut room = rooms.take();
        room.fill(0xA5);
        panic!("the take panics before it answers");
    }));
    assert!(panicked.is_err());
    let room = rooms.take();
    assert!(room.iter().all(|b| *b == 0), "every byte is wiped");
}

/// The settings a catalogue-folded session model is dealt under: `streams.session.model` names
/// an entry of the host's `models` catalogue, which core folds into the plane's routes and
/// judges by the pool kind at Approve.
const CATALOGUED: &[u8] =
    br#"{"streams":{"session":{"model":"m-cap"}},"models":{"m-cap":{"provider":"openai"}}}"#;

/// A mint unit held under `settings` (dealt) as unit `unit`.
fn mint_under(p: &Plane, unit: u64, settings: &[u8]) -> Held {
    assert!(p.arrive_under(unit, Arc::new(read_dealt(settings).unwrap())));
    p.held(0, unit).expect("a mint unit")
}

/// SP-AP5 / SP-V1: a catalogue model's mint reads the entry core lent the piece and asks the
/// host no grant (core's Approve judged `pool:<entry>` for it microseconds earlier).
#[test]
fn a_catalogue_mint_reads_cores_entry_and_asks_no_grant() {
    use crate::counts::{get, MINT_ENTRY_READS, MINT_GRANT_ASKS};
    let p = plane();
    let held = mint_under(&p, 7, CATALOGUED);
    let (reads, asks) = (get(&MINT_ENTRY_READS), get(&MINT_GRANT_ASKS));
    assert_eq!(p.mint_grant(&held, Some("m-cap")), MintGrant::Granted);
    assert_eq!(
        get(&MINT_ENTRY_READS) - reads,
        0,
        "the entry is core's, not re-read off the config"
    );
    assert_eq!(
        get(&MINT_GRANT_ASKS) - asks,
        0,
        "core judged the catalogue entry's pool grant"
    );
}

/// SP-AP5: a session model that is no catalogue entry (core judged it by the session kind, not
/// the pool kind: owner item O2), and a mint core lent no entry, keep the plane's one ask.
#[test]
fn a_mint_core_did_not_judge_by_pool_keeps_its_one_ask() {
    use crate::counts::{get, MINT_GRANT_ASKS};
    let p = plane();
    let local = mint_under(&p, 7, br#"{"streams":{"session":{"model":"m-cap"}}}"#);
    let catalogued = mint_under(&p, 8, CATALOGUED);
    for (unit, held, member) in [
        (7, &local, Some("m-cap")),
        (7, &local, None),
        (8, &catalogued, None),
    ] {
        let asks = get(&MINT_GRANT_ASKS);
        assert_eq!(p.mint_grant(held, member), MintGrant::Granted);
        assert_eq!(get(&MINT_GRANT_ASKS) - asks, 1, "unit {unit}, {member:?}");
    }
}

/// SP-AP5: only a catalogue model core resolved is read as granted: `read_dealt` marks the
/// session model a catalogue entry exactly when the dealt `models` section names it.
#[test]
fn a_session_model_is_catalogued_only_when_the_catalogue_names_it() {
    assert!(read_dealt(CATALOGUED).unwrap().catalogued);
    for settings in [
        &br#"{"streams":{"session":{"model":"m-cap"}}}"#[..],
        br#"{"streams":{"session":{"model":"m-cap"}},"models":{"other":{"provider":"openai"}}}"#,
        br#"{"streams":{"session":{}},"models":{"m-cap":{"provider":"openai"}}}"#,
        br#"{"session":{"model":"m-cap"}}"#,
    ] {
        assert!(
            !read_dealt(settings).unwrap().catalogued,
            "{}",
            String::from_utf8_lossy(settings)
        );
    }
}
