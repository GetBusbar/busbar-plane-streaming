// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! Offline validation for voice-capture scenario scripts, transcript schema, and credential scrubbing.

#[path = "../../testing/voice-capture/src/scenario.rs"]
mod scenario;

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

/// The capture kit's directory in this repo.
fn kit() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../testing/voice-capture")
}

const REQUIRED: [(&str, &[&str]); 2] = [
    ("gemini", &["tools", "cancel", "greet-first", "barge-in"]),
    ("openai", &["tools", "barge-in"]),
];

/// What a transcript line must never contain: the spellings a provider key travels in.
const CREDENTIAL_MARKS: [&str; 7] = [
    "key=",
    "x-goog-api-key",
    "access_token=",
    "authorization",
    "bearer ",
    "api_key",
    "api-key",
];

/// A provider key's own shape: how it starts, and the least key characters after that. An OpenAI API
/// key, an OpenAI client secret and a Google API key.
const KEY_SHAPES: [(&str, usize); 3] = [("sk-", 1), ("ek_", 1), ("AIza", 30)];

/// Whether a word of `line` has the shape of a provider key. A prefix inside a longer word (as in
/// `task-force`, or base64 audio) starts no key.
fn holds_key_shape(line: &str) -> bool {
    let is_key = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-');
    KEY_SHAPES.into_iter().any(|(prefix, least)| {
        line.match_indices(prefix).any(|(at, _)| {
            let next = line[at + prefix.len()..].chars().take(least);
            !line[..at].ends_with(is_key) && next.filter(|&c| is_key(c)).count() == least
        })
    })
}

fn is_ms(v: &Value) -> bool {
    v.as_u64().is_some()
}

/// Judge one transcript: `Err` names the first bad line (1-based) and why.
fn check_transcript(text: &str) -> Result<usize, String> {
    let mut last_ms = 0u64;
    let mut n = 0usize;
    for (i, line) in text.lines().enumerate() {
        let at = i + 1;
        if line.trim().is_empty() {
            continue;
        }
        let v: Value =
            serde_json::from_str(line).map_err(|e| format!("line {at}: not JSON: {e}"))?;
        let o = v
            .as_object()
            .ok_or_else(|| format!("line {at}: not an object"))?;
        let t = o
            .get("t_ms")
            .filter(|t| is_ms(t))
            .and_then(Value::as_u64)
            .ok_or_else(|| format!("line {at}: t_ms is not a whole number"))?;
        if t < last_ms {
            return Err(format!("line {at}: t_ms goes back ({t} < {last_ms})"));
        }
        last_ms = t;
        match o.get("dir").and_then(Value::as_str) {
            Some("meta") => {
                if !o.get("note").is_some_and(Value::is_string) {
                    return Err(format!("line {at}: a meta line needs a note string"));
                }
            }
            Some("client" | "server") => {
                if !o.get("event").is_some_and(Value::is_object) {
                    return Err(format!(
                        "line {at}: a client or server line needs an event object"
                    ));
                }
            }
            _ => return Err(format!("line {at}: dir is not meta, client or server")),
        }
        let lower = line.to_ascii_lowercase();
        if let Some(m) = CREDENTIAL_MARKS.iter().find(|m| lower.contains(*m)) {
            return Err(format!("line {at}: carries a credential mark ({m})"));
        }
        if holds_key_shape(line) {
            return Err(format!("line {at}: carries a provider key"));
        }
        n += 1;
    }
    if n == 0 {
        return Err("no lines".to_string());
    }
    Ok(n)
}

/// Judge one scenario script: `Err` says what is wrong.
fn check_scenario(stem: &str, dialect: &str, text: &str) -> Result<(), String> {
    let v: Value = serde_json::from_str(text).map_err(|e| format!("not JSON: {e}"))?;
    if v.get("scenario").and_then(Value::as_str) != Some(stem) {
        return Err(format!("scenario must be {stem:?}"));
    }
    if v.get("dialect").and_then(Value::as_str) != Some(dialect) {
        return Err(format!("dialect must be {dialect:?}"));
    }
    scenario::steps(&v, dialect)?;
    if dialect == "gemini" && v.get("setup").is_none_or(|s| !s.is_object()) {
        return Err("a gemini scenario needs a setup object".to_string());
    }
    Ok(())
}

fn transcripts_under(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            transcripts_under(&p, out);
        } else if p.file_name().is_some_and(|n| n == "transcript.jsonl") {
            out.push(p);
        }
    }
}

#[test]
fn every_required_scenario_exists_and_is_well_formed() {
    for (dialect, stems) in REQUIRED {
        for stem in stems {
            let p = kit()
                .join("scenarios")
                .join(dialect)
                .join(format!("{stem}.json"));
            let text = fs::read_to_string(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()));
            if let Err(why) = check_scenario(stem, dialect, &text) {
                panic!("{}: {why}", p.display());
            }
        }
    }
}

#[test]
fn barge_in_captures_require_the_observations_they_measure() {
    let read = |dialect: &str| -> Value {
        let path = kit().join("scenarios").join(dialect).join("barge-in.json");
        serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
    };
    let openai = read("openai");
    let steps = scenario::steps(&openai, "openai").unwrap();
    let statuses: Vec<_> = steps
        .iter()
        .filter_map(|step| match step {
            scenario::Step::WaitFor { spec, .. } => spec.strip_prefix("response.done"),
            _ => None,
        })
        .collect();
    assert_eq!(statuses, [":cancelled", ":completed"]);

    let gemini = read("gemini");
    let steps = scenario::steps(&gemini, "gemini").unwrap();
    assert!(
        steps.iter().any(|step| matches!(
            step,
            scenario::Step::Observe { required, window }
                if *window > 0
                    && required.contains(&"serverContent.interrupted")
                    && required.contains(&"serverContent.turnComplete")
        )),
        "barge-in must observe serverContent.interrupted and serverContent.turnComplete together"
    );
    let Some(scenario::Step::Observe { required, window }) = steps.last() else {
        panic!("the final Gemini turn needs a usage observation window")
    };
    assert!(*window > 0);
    assert!(required.contains(&"serverContent.turnComplete"));
    assert!(required.contains(&"usageMetadata"));

    let greet_path = kit().join("scenarios/gemini/greet-first.json");
    let greet: Value = serde_json::from_slice(&fs::read(greet_path).unwrap()).unwrap();
    let greet_steps = scenario::steps(&greet, "gemini").unwrap();
    assert!(
        greet_steps.iter().any(|step| matches!(
            step,
            scenario::Step::Observe { required, window }
                if *window > 0
                    && required.contains(&"serverContent.modelTurn")
                    && required.contains(&"serverContent.turnComplete")
        )),
        "greet-first must observe serverContent.modelTurn and serverContent.turnComplete together"
    );
}

#[test]
fn every_transcript_in_a_slot_parses_under_the_schema() {
    let mut found = Vec::new();
    transcripts_under(&kit().join("transcripts"), &mut found);
    for p in &found {
        let text = fs::read_to_string(p).unwrap_or_else(|e| panic!("{}: {e}", p.display()));
        if let Err(why) = check_transcript(&text) {
            panic!("{}: {why}", p.display());
        }
    }
}

#[test]
fn a_synthetic_transcript_is_checked_in_for_each_dialect() {
    for dialect in ["gemini", "openai"] {
        let p = kit()
            .join("transcripts/synthetic")
            .join(dialect)
            .join("transcript.jsonl");
        let text = fs::read_to_string(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()));
        check_transcript(&text).unwrap_or_else(|why| panic!("{}: {why}", p.display()));
    }
}

#[test]
fn the_agents_sdk_slot_is_named() {
    let readme =
        fs::read_to_string(kit().join("README.md")).expect("testing/voice-capture/README.md");
    assert!(
        readme.contains("transcripts/agents-sdk/"),
        "the README must name the Agents-SDK transcript slot"
    );
}

#[test]
fn the_checker_rejects_each_kind_of_bad_line() {
    let bad = [
        ("not json", "nope"),
        ("not an object", "[1]"),
        ("no t_ms", r#"{"dir":"meta","note":"x"}"#),
        ("fractional t_ms", r#"{"dir":"meta","t_ms":1.5,"note":"x"}"#),
        ("unknown dir", r#"{"dir":"both","t_ms":0,"event":{}}"#),
        ("meta without note", r#"{"dir":"meta","t_ms":0}"#),
        ("client without event", r#"{"dir":"client","t_ms":0}"#),
        ("event not an object", r#"{"dir":"server","t_ms":0,"event":"x"}"#),
        (
            "time goes back",
            "{\"dir\":\"meta\",\"t_ms\":5,\"note\":\"a\"}\n{\"dir\":\"meta\",\"t_ms\":4,\"note\":\"b\"}",
        ),
        ("a key in a note", r#"{"dir":"meta","t_ms":0,"note":"connect ?key=abc"}"#),
        (
            "an ephemeral credential parameter in a connection note",
            r#"{"dir":"meta","t_ms":0,"note":"connect ?access_token="}"#,
        ),
        ("empty", ""),
    ];
    for (what, text) in bad {
        assert!(check_transcript(text).is_err(), "{what} must be rejected");
    }
    let good = r#"{"dir":"meta","t_ms":0,"note":"connect"}
{"dir":"client","t_ms":3,"event":{"setup":{}}}"#;
    assert_eq!(check_transcript(good), Ok(2));
}

#[test]
fn the_checker_rejects_each_kind_of_bad_scenario() {
    let good = r#"{"scenario":"s","dialect":"openai","steps":[{"send":{"type":"x"}},{"wait_for":"response.done","timeout_ms":9}]}"#;
    assert_eq!(check_scenario("s", "openai", good), Ok(()));
    let bad = [
        r#"{"scenario":"t","dialect":"openai","steps":[{"wait_ms":1}]}"#,
        r#"{"scenario":"s","dialect":"gemini","steps":[{"wait_ms":1}]}"#,
        r#"{"scenario":"s","dialect":"openai","steps":[]}"#,
        r#"{"scenario":"s","dialect":"openai","steps":[{"send":{},"wait_ms":1}]}"#,
        r#"{"scenario":"s","dialect":"openai","steps":[{"wait_for":"x"}]}"#,
        r#"{"scenario":"s","dialect":"openai","steps":[{"nap":1}]}"#,
        r#"{"scenario":"s","dialect":"openai","steps":[{"wait_ms":"10"}]}"#,
        r#"{"scenario":"s","dialect":"openai","steps":[{"send":{},"timeout_ms":5}]}"#,
        r#"{"scenario":"s","dialect":"openai","steps":[{"observe":[],"window_ms":10}]}"#,
        r#"{"scenario":"s","dialect":"openai","steps":[{"silence_ms":96}]}"#,
    ];
    for text in bad {
        assert!(check_scenario("s", "openai", text).is_err(), "{text}");
    }
    let no_setup = r#"{"scenario":"s","dialect":"gemini","steps":[{"wait_ms":1}]}"#;
    assert!(check_scenario("s", "gemini", no_setup).is_err());
}

#[test]
fn the_paid_capture_runs_once_under_a_cap_and_never_in_ci() {
    let guard = fs::read_to_string(kit().join("paid-guard.mjs"))
        .expect("testing/voice-capture/paid-guard.mjs");
    for want in [
        "export function refuseInCi",
        "'CI', 'GITLAB_CI'",
        "export function requestDigest",
        "export function refuseIfCaptured",
        "CAPTURE_FORCE",
        "export class Budget",
        "CAPTURE_MAX_REQUESTS",
        "CAPTURE_MAX_TOKENS",
        "CAPTURE_MAX_USD",
        "export function writeSidecar",
    ] {
        assert!(guard.contains(want), "paid-guard.mjs lacks {want}");
    }
    let driver =
        fs::read_to_string(kit().join("agents-sdk/capture.mjs")).expect("agents-sdk/capture.mjs");
    for want in [
        "from './paid-guard.mjs'",
        "refuseInCi();",
        "refuseIfCaptured(OUT, SIDECAR, digest)",
        "BUDGET = new Budget()",
        "BUDGET.observe(event)",
        "socket?.terminate()",
        "writeSidecar(SIDECAR, digest, BUDGET",
    ] {
        assert!(
            driver.contains(want),
            "the live driver does not go through the paid guard: {want}"
        );
    }
    // A module URL's pathname stays percent-encoded: a work dir with a space would not be found.
    assert!(
        !driver.contains("URL(import.meta.url).pathname"),
        "the live driver must take its directory with fileURLToPath"
    );
    let launcher =
        fs::read_to_string(kit().join("capture-agents-sdk.sh")).expect("capture-agents-sdk.sh");
    assert!(
        launcher.contains("\"$here/paid-guard.mjs\""),
        "capture-agents-sdk.sh does not ship paid-guard.mjs"
    );
    if kit()
        .join("transcripts/agents-sdk/transcript.jsonl")
        .exists()
    {
        let text = fs::read_to_string(kit().join("captures/agents-sdk.json"))
            .expect("a live transcript needs its captures/agents-sdk.json record");
        let rec: Value = serde_json::from_str(&text).expect("captures/agents-sdk.json parses");
        let digest = rec["request_digest"].as_str().unwrap_or("");
        assert!(
            digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit()),
            "request_digest is not a sha256: {digest}"
        );
        let usd = rec["usd_estimate"].as_f64().expect("usd_estimate");
        let cap = rec["caps"]["usd"].as_f64().expect("caps.usd");
        assert!(
            usd <= cap,
            "the capture estimate {usd} is over its cap {cap}"
        );
    }
}

/// A provider key is refused by its own shape too, wherever in the line it travels: a subprotocol
/// note, a minted client secret, or a bare API key value.
#[test]
fn the_checker_rejects_a_key_by_its_shape() {
    let bare = format!(
        r#"{{"dir":"server","t_ms":0,"event":{{"value":"AIza{}"}}}}"#,
        "a".repeat(35)
    );
    for (what, text) in [
        (
            "a key in a subprotocol note",
            r#"{"dir":"meta","t_ms":0,"note":"protocols openai-insecure-api-key.sk-abc123"}"#,
        ),
        (
            "a minted client secret",
            r#"{"dir":"server","t_ms":0,"event":{"client_secret":{"value":"ek_abc123"}}}"#,
        ),
        ("a bare Google key", bare.as_str()),
    ] {
        assert!(check_transcript(text).is_err(), "{what} must be rejected");
    }
}

/// Ordinary words that merely contain a key prefix are no credential.
#[test]
fn the_checker_keeps_words_that_only_contain_a_key_prefix() {
    let words = r#"{"dir":"meta","t_ms":0,"note":"task-force week_two"}"#;
    assert_eq!(check_transcript(words), Ok(1));
}

fn agents_sdk_driver() -> String {
    fs::read_to_string(kit().join("agents-sdk/capture.mjs")).expect("agents-sdk/capture.mjs")
}

/// An artifact download is redirected to object storage, which must never be sent the GitLab token.
#[test]
fn the_agents_sdk_capture_follows_redirects_itself() {
    assert!(
        agents_sdk_driver().contains("redirect: 'manual'"),
        "a followed redirect carries PRIVATE-TOKEN to another host"
    );
}

/// A dependency image comes from its project's default branch, never from any green branch job.
#[test]
fn the_agents_sdk_capture_takes_dependency_images_from_the_default_branch() {
    let driver = agents_sdk_driver();
    for want in ["default_branch", "j.ref ==="] {
        assert!(driver.contains(want), "depImage lacks {want}");
    }
}

/// The kept log is written outside the scratch directory, which the launcher removes.
#[test]
fn the_agents_sdk_capture_keeps_its_log_outside_the_scratch_directory() {
    assert!(
        !agents_sdk_driver().contains("path.join(WORK, 'busbar.log')"),
        "CAPTURE_KEEP_LOG writes a log that is deleted with the scratch directory"
    );
}

/// A `CAPTURE_RATES` override is a finite number: any other makes the USD estimate NaN, which no
/// cap compares greater than.
#[test]
fn the_paid_guard_checks_each_overridden_rate() {
    let guard = fs::read_to_string(kit().join("paid-guard.mjs"))
        .expect("testing/voice-capture/paid-guard.mjs");
    assert!(
        guard.contains("Number.isFinite(rate)"),
        "paid-guard.mjs takes CAPTURE_RATES unchecked"
    );
}
