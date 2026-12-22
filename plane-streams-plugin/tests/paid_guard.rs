// SPDX-License-Identifier: Apache-2.0
//! Tests for the voice-capture paid-capture guard (CI refusal, digest dedup, and per-run budgets).

#[path = "../../testing/voice-capture/src/paid_guard.rs"]
mod paid_guard;

use std::fs;
use std::path::{Path, PathBuf};

use paid_guard::{refuse_if_captured, refuse_in_ci, request_digest, Budget};
use serde_json::json;

fn env_of(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
    move |k| {
        pairs
            .iter()
            .find(|(n, _)| *n == k)
            .map(|(_, v)| (*v).to_owned())
    }
}

#[test]
fn a_paid_capture_never_runs_in_ci() {
    assert!(refuse_in_ci(env_of(&[("CI", "true")])).is_err());
    assert!(refuse_in_ci(env_of(&[("GITLAB_CI", "true")])).is_err());
    assert!(refuse_in_ci(env_of(&[("CI_JOB_ID", "1")])).is_err());
    assert!(refuse_in_ci(env_of(&[("HOME", "/Users/x")])).is_ok());
}

#[test]
fn the_request_digest_is_a_length_prefixed_sha256() {
    let a = request_digest(&[b"ab", b"c"]);
    assert_eq!(a.len(), 64);
    assert!(a.bytes().all(|b| b.is_ascii_hexdigit()));
    assert_ne!(a, request_digest(&[b"a", b"bc"]));
    assert_eq!(a, request_digest(&[b"ab", b"c"]));
}

#[test]
fn a_captured_digest_is_refused_unless_forced() {
    let dir: PathBuf = std::env::temp_dir().join(format!("paid-guard-{}", std::process::id()));
    fs::create_dir_all(&dir).expect("scratch dir");
    let record = dir.join("gemini-tools-2.5.json");
    let digest = request_digest(&[b"scenario"]);
    assert!(
        refuse_if_captured(&record, &digest, false).is_ok(),
        "no record yet"
    );
    let budget = Budget::from_env(env_of(&[])).expect("defaults");
    fs::write(&record, budget.record(&digest, "test").to_string()).expect("write record");
    assert!(
        refuse_if_captured(&record, &digest, false).is_err(),
        "same digest"
    );
    assert!(refuse_if_captured(&record, &digest, true).is_ok(), "forced");
    let other = request_digest(&[b"another scenario"]);
    assert!(
        refuse_if_captured(&record, &other, false).is_ok(),
        "a new request"
    );
    fs::remove_dir_all(&dir).expect("clean scratch");
}

/// Only a missing record means "not captured": a record that exists but cannot be read (here a
/// directory in its place, unreadable even as root) refuses the paid run instead of passing it.
#[test]
fn an_unreadable_record_refuses_the_run() {
    let dir: PathBuf =
        std::env::temp_dir().join(format!("paid-guard-unreadable-{}", std::process::id()));
    let record = dir.join("gemini-tools-2.5.json");
    fs::create_dir_all(&record).expect("a directory where the record goes");
    let digest = request_digest(&[b"scenario"]);
    let refused = refuse_if_captured(&record, &digest, false);
    fs::remove_dir_all(&dir).expect("clean scratch");
    assert!(
        refused.is_err(),
        "an unreadable record is not 'not captured'"
    );
    assert!(
        refuse_if_captured(&dir.join("absent.json"), &digest, false).is_ok(),
        "a missing record is"
    );
}

#[test]
fn the_budget_ends_the_run_at_the_first_frame_past_a_cap() {
    let mut responses = Budget::from_env(env_of(&[("CAPTURE_MAX_REQUESTS", "2")])).expect("caps");
    let turn = json!({"serverContent": {"turnComplete": true}});
    assert!(responses.observe(&turn).is_ok());
    assert!(responses.observe(&turn).is_ok());
    assert!(responses.observe(&turn).is_err(), "third response");

    let mut tokens = Budget::from_env(env_of(&[("CAPTURE_MAX_TOKENS", "1000")])).expect("caps");
    let usage = json!({"usageMetadata": {"totalTokenCount": 600}});
    assert!(tokens.observe(&usage).is_ok());
    assert!(tokens.observe(&usage).is_err(), "1200 tokens");

    let mut usd = Budget::from_env(env_of(&[("CAPTURE_MAX_USD", "0.01")])).expect("caps");
    let done = json!({"usageMetadata": {"totalTokenCount": 500}});
    assert!(usd.observe(&done).is_ok(), "500 tokens at 12/M is 0.006");
    assert!(usd.observe(&done).is_err(), "1000 tokens at 12/M is 0.012");
}

/// An OpenAI report that itemizes nothing may be all audio output, the dearest class: 20000 such
/// tokens are over the default one-dollar cap.
#[test]
fn an_unitemized_openai_report_is_estimated_at_the_dearest_rate() {
    let mut budget = Budget::from_env(env_of(&[])).expect("defaults");
    let done = json!({"type": "response.done", "response": {"usage": {"total_tokens": 20000}}});
    assert!(
        budget.observe(&done).is_err(),
        "20000 unitemized tokens are estimated at {}",
        budget.usd()
    );
}

#[test]
fn a_bad_cap_is_refused() {
    assert!(Budget::from_env(env_of(&[("CAPTURE_MAX_USD", "0")])).is_err());
    assert!(Budget::from_env(env_of(&[("CAPTURE_MAX_TOKENS", "many")])).is_err());
}

#[test]
fn the_driver_goes_through_the_guard() {
    let main = Path::new(env!("CARGO_MANIFEST_DIR")).join("../testing/voice-capture/src/main.rs");
    let text = fs::read_to_string(main).expect("the driver");
    for want in [
        "mod paid_guard;",
        "paid_guard::refuse_in_ci(",
        "paid_guard::request_digest(",
        "paid_guard::refuse_if_captured(",
        "paid_guard::Budget::from_env(",
        "self.budget.observe(&ev)",
        "budget.record(",
    ] {
        assert!(text.contains(want), "the capture driver lacks {want}");
    }
}
