// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

use super::*;

fn attachment(call_id: &str) -> Attachment {
    Attachment {
        call_id: call_id.to_owned(),
        origin: MintTarget {
            provider: "{}".into(),
            upstream: "rt".into(),
            base_path: "/v1".into(),
            path: None,
        },
        member: Some("voice".into()),
        negotiated_input: None,
        locked: SessionConfig {
            model: Some("wire-model".into()),
            ..Default::default()
        },
    }
}

/// A sideband attaches only to its own subject's call, and only once the provider named it.
#[test]
fn a_call_attaches_only_for_its_own_subject_once_named() {
    let mut calls = Calls::default();
    assert!(calls.record("rtc_a", "alice", 0));
    assert!(calls.attach("rtc_a", "alice", 1).is_none(), "not named yet");
    assert!(calls.named("rtc_a", attachment("rtc_provider"), 0));
    assert!(!calls.named("rtc_a", attachment("another"), 1));
    let attached = calls.attach("rtc_a", "alice", 1).expect("owner");
    let expected = attachment("rtc_provider");
    assert_eq!(attached.call_id, expected.call_id);
    assert_eq!(attached.origin, expected.origin);
    assert_eq!(attached.member, expected.member);
    assert_eq!(attached.locked, expected.locked);
    assert!(
        calls.attach("rtc_a", "bob", 1).is_none(),
        "another subject's"
    );
    assert!(
        calls.attach("rtc_a", "", 1).is_none(),
        "no subject owns nothing"
    );
    let again = calls.attach("rtc_a", "alice", 2).expect("reattached");
    assert!(Arc::ptr_eq(&attached, &again));
}

/// The shared anonymous principal verifies no caller: its call is no sideband's to attach to, and
/// anonymous callers share no per-subject budget one of them could exhaust.
#[test]
fn an_anonymous_call_is_owned_by_no_subject() {
    let mut calls = Calls::default();
    assert!(calls.record("rtc_anon", ANONYMOUS_SUBJECT, 0));
    assert!(
        !calls.named("rtc_anon", attachment("rtc_provider"), 0),
        "an unowned call publishes no attachment"
    );
    assert!(
        calls.attach("rtc_anon", ANONYMOUS_SUBJECT, 1).is_none(),
        "another anonymous caller attaches to nothing"
    );
    assert!(calls.attach("rtc_anon", "", 1).is_none());
    for n in 0..MAX_CALLS_PER_SUBJECT {
        assert!(
            calls.record(&format!("rtc_{n}"), ANONYMOUS_SUBJECT, 0),
            "{n}"
        );
    }
    assert!(
        calls.record("rtc_over", ANONYMOUS_SUBJECT, 0),
        "anonymous callers share no per-subject cap"
    );
    assert!(calls.per_subject.is_empty());
}

/// A subject holds at most `MAX_CALLS_PER_SUBJECT` calls; an ended call frees its place.
#[test]
fn a_subject_is_held_to_its_cap_and_an_ended_call_frees_a_place() {
    let mut calls = Calls::default();
    for n in 0..MAX_CALLS_PER_SUBJECT {
        assert!(calls.record(&format!("rtc_{n}"), "alice", 0), "{n}");
    }
    assert!(!calls.admits(0, "alice"));
    assert!(!calls.record("rtc_over", "alice", 0));
    assert!(calls.admits(0, "bob"), "the cap is the subject's own");
    assert!(calls.end("rtc_0"));
    assert!(calls.record("rtc_over", "alice", 0));
    assert!(!calls.end("rtc_0"), "ending twice frees nothing twice");
}

#[test]
fn an_expired_call_frees_its_subjects_capacity_below_the_instance_limit() {
    let mut calls = Calls::default();
    assert!(calls.record("rtc_old", "alice", 0));
    for n in 1..MAX_CALLS_PER_SUBJECT {
        assert!(calls.record(&format!("rtc_{n}"), "alice", 1));
    }
    assert!(calls.named("rtc_1", attachment("rtc_provider"), 1));

    assert!(calls.record("rtc_new", "alice", REALTIME_CALL_MAX_MS));
    assert!(!calls.holds("rtc_old"));
    assert_eq!(
        calls
            .attach("rtc_1", "alice", REALTIME_CALL_MAX_MS)
            .expect("still live")
            .call_id,
        "rtc_provider"
    );
    assert_eq!(calls.len(), MAX_CALLS_PER_SUBJECT);
    assert!(!calls.record("rtc_over", "alice", REALTIME_CALL_MAX_MS));
}

#[test]
fn live_subject_cap_refusals_skip_sweeps_until_the_next_possible_expiry() {
    use crate::counts::{get, EXPIRY_READS};
    let mut calls = Calls::default();
    assert!(calls.record("rtc_first", "bob", 0));
    assert!(calls.record("rtc_second", "bob", 10));
    for n in 0..MAX_CALLS_PER_SUBJECT {
        assert!(calls.record(&format!("rtc_{n}"), "alice", 20));
    }

    // A refusal reads the oldest call's age and no other while that call is live.
    let refused = |calls: &mut Calls, now_ms: u64| {
        let before = get(&EXPIRY_READS);
        assert!(!calls.record("rtc_over", "alice", now_ms));
        get(&EXPIRY_READS) - before
    };
    assert!(calls.end("rtc_first"));
    assert_eq!(calls.recorded.first().map(|entry| entry.0), Some(10));
    assert_eq!(refused(&mut calls, REALTIME_CALL_MAX_MS), 1);
    assert_eq!(calls.recorded.first().map(|entry| entry.0), Some(10));

    assert!(calls.end("rtc_second"));
    for advance in 1..=10 {
        assert_eq!(refused(&mut calls, REALTIME_CALL_MAX_MS + advance), 1);
        assert_eq!(calls.recorded.first().map(|entry| entry.0), Some(20));
    }

    for n in 0..MAX_CALLS_PER_SUBJECT {
        assert!(calls.end(&format!("rtc_{n}")));
    }
    assert_eq!(calls.recorded.first().map(|entry| entry.0), None);
}

#[test]
fn an_accepted_call_retains_its_full_live_window_after_setup() {
    let mut calls = Calls::default();
    assert!(calls.record("rtc_a", "alice", 0));
    assert!(calls.activate("rtc_a", 500));
    assert!(calls.named("rtc_a", attachment("provider"), 500));
    assert!(calls
        .attach("rtc_a", "alice", REALTIME_CALL_MAX_MS)
        .is_some());
    assert!(calls
        .attach("rtc_a", "alice", REALTIME_CALL_MAX_MS + 500)
        .is_none());
    assert!(calls.record("rtc_pending", "alice", 0));
    assert!(!calls.activate("rtc_pending", REALTIME_CALL_MAX_MS));
}

/// A sideband opened before the provider accepted its caller's own call is told to try again; one
/// that names another subject's call, or none, is not told the call exists.
#[test]
fn a_call_is_connecting_for_its_own_subject_until_its_provider_accepts_it() {
    let mut calls = Calls::default();
    assert!(calls.record("rtc_a", "alice", 0));
    assert!(calls.record("rtc_open", ANONYMOUS_SUBJECT, 0));
    assert!(calls.connecting("rtc_a", "alice"));
    assert!(!calls.connecting("rtc_a", "bob"));
    assert!(!calls.connecting("rtc_none", "alice"));
    assert!(!calls.connecting("rtc_open", ANONYMOUS_SUBJECT));
    assert!(calls.named("rtc_a", attachment("rtc_provider"), 0));
    assert!(!calls.connecting("rtc_a", "alice"));
    assert!(calls.record("rtc_b", "alice", 0));
    assert!(calls
        .attach("rtc_b", "alice", REALTIME_CALL_MAX_MS)
        .is_none());
    assert!(!calls.connecting("rtc_b", "alice"), "the call expired");
}

/// A call older than the provider's published limit has certainly ended: it no longer attaches, and
/// at the instance bound its place is reclaimed rather than refusing a new offer.
#[test]
fn a_call_older_than_the_provider_limit_is_gone() {
    let mut calls = Calls::default();
    assert!(calls.record("rtc_a", "alice", 0));
    assert!(calls.named("rtc_a", attachment("rtc_provider"), 0));
    assert!(calls.holds("rtc_a"));
    assert!(
        calls
            .attach("rtc_a", "alice", REALTIME_CALL_MAX_MS)
            .is_none(),
        "expired on read"
    );
    assert!(!calls.holds("rtc_a"));
    assert!(calls.is_empty());

    for n in 0..MAX_BROKERED_CALLS {
        assert!(calls.record(&format!("rtc_{n}"), &format!("s{n}"), 0));
    }
    assert!(!calls.admits(1, "late"), "full, none yet expired");
    assert!(
        calls.admits(REALTIME_CALL_MAX_MS, "late"),
        "full of expired"
    );
    assert_eq!(calls.len(), 0);
}
