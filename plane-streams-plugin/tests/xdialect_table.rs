// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! THE GUARD of the streaming plane's cross-dialect table (`vendor_spec/xdialect/`, card XD-4). OUR OWN TEST, never
//! called conformance: no third-party suite exists for the streaming dialects, and the pinned vendor documents judge
//! each frame of each side of each pair.
//!
//! The engine's runner (`dist/default/tests/e2e_support/xdialect.rs`) runs the table on the real binary at the
//! revision the engine pins; this file holds the table itself, here, on every plane build:
//!
//! - the table is one `busbar_plugin_test::spec::Table` (every document verified by digest, every shape compiled,
//!   the case read, every dropped entry's documentation line found in the plane's documentation);
//! - every door that opens a session on a provider x every provider dialect is a row, and no other row: a door or a
//!   dialect added without its rows fails here. The doors that ride another door's rows (the SDP door and the sideband
//!   door ride the OpenAI rows, until WebRTC is required) are named here and nowhere else;
//! - a row is served exactly when the door's provider protocol is the member's (`Door::provider`, the check the plane
//!   makes at `upstream`), and every other row is refused;
//! - each caller's spelling opens its own door; `deploy.yaml` holds a far end, a provider and a member for every
//!   upstream dialect.
//!
//! What a row expects is not what a run found: only the runner's `XDIALECT streaming` lines say PASS or FAIL.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use busbar_plane_streams::door::Door;
use busbar_plugin_test::spec::{self, Expect, Mode, Table};

/// The doors whose session is the caller's own dialect, with the caller dialect each speaks.
const SESSION_DOORS: [(Door, &str); 3] = [
    (Door::Realtime, "openai_realtime"),
    (Door::Gemini, "gemini_live"),
    (Door::Twilio, "twilio_media_streams"),
];

/// The doors that ride another door's rows: the SDP door places a call the OpenAI dialect describes, and the sideband
/// door attaches to that call. They get rows of their own when WebRTC is required (it is not in 1.6.0).
const RIDING: [Door; 2] = [Door::Sdp, Door::Sideband];

/// The upstream dialects, with the provider protocol a member speaking each is registered under.
const UPSTREAMS: [(&str, &str); 2] = [
    ("openai_realtime", "openai_realtime"),
    ("gemini_live", "gemini_live"),
];

/// What a door answers when no member speaks its provider protocol, as the table states it: the plane declines the
/// member (`the member does not speak this door's provider protocol`) and core answers the caller before any 101.
const REFUSAL: (u16, &str, &str) = (
    502,
    "server_error",
    "the member does not speak this door's provider protocol",
);

fn plugin_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn xdialect() -> PathBuf {
    plugin_dir()
        .join("tests")
        .join("vendor_spec")
        .join("xdialect")
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

#[test]
fn the_table_loads_every_document_verified_and_the_case_read() {
    let table =
        Table::load(&xdialect()).unwrap_or_else(|why| panic!("the table is refused:\n{why}"));
    assert_eq!(
        table.shapes.documents(),
        3,
        "shapes.tsv reads the three pinned documents: the Realtime schema closure, the Live API reference, the Media \
         Streams messages"
    );
    // The pinned Gemini reference has no request-wrapper shape. The table's
    // individual vendor documents still need to cover every shape they declare.
    for (dialect, kind) in [
        ("openai_realtime", spec::MessageKind::Request),
        ("openai_realtime", spec::MessageKind::Event),
        ("gemini_live", spec::MessageKind::Event),
        ("twilio_media_streams", spec::MessageKind::Request),
        ("twilio_media_streams", spec::MessageKind::Event),
    ] {
        assert!(
            table.shapes.has(dialect, "session", kind),
            "missing {dialect} {kind:?}"
        );
    }
    let cases: BTreeSet<&str> = table.cases.keys().map(String::as_str).collect();
    assert_eq!(
        cases,
        BTreeSet::from(["session"]),
        "one case, replayed on every pair"
    );
    let case = &table.cases["session"];
    for (_, caller) in SESSION_DOORS {
        assert!(
            case.caller.contains_key(caller),
            "the case spells no caller {caller}"
        );
    }
    for (upstream, _) in UPSTREAMS {
        assert!(
            case.upstream.contains_key(upstream),
            "the case spells no upstream {upstream}"
        );
    }
}

#[test]
fn every_door_is_a_session_door_or_rides_one_and_no_door_is_left_out() {
    let named: BTreeSet<u32> = SESSION_DOORS
        .iter()
        .map(|(door, _)| door.route())
        .chain(RIDING.iter().map(|door| door.route()))
        .chain(std::iter::once(Door::Mint.route()))
        .collect();
    let all: BTreeSet<u32> = Door::ALL.iter().map(|door| door.route()).collect();
    assert_eq!(
        named, all,
        "a door the plane declares has neither rows nor a stated reason to have none"
    );
    for door in RIDING {
        assert_eq!(
            door.provider(),
            Door::Realtime.provider(),
            "{:?} rides the OpenAI rows: its provider protocol is the realtime door's",
            door
        );
    }
}

#[test]
fn every_door_by_every_provider_dialect_is_a_row_and_no_other() {
    let cells = spec::cells(&read(&xdialect().join("cells.tsv"))).expect("cells.tsv reads");
    let mut want: BTreeSet<(String, String)> = BTreeSet::new();
    for (_, caller) in SESSION_DOORS {
        for (upstream, _) in UPSTREAMS {
            want.insert((caller.to_owned(), upstream.to_owned()));
        }
    }
    let have: BTreeSet<(String, String)> = cells
        .iter()
        .map(|c| (c.caller.clone(), c.upstream.clone()))
        .collect();
    let missing: Vec<_> = want.difference(&have).collect();
    let extra: Vec<_> = have.difference(&want).collect();
    assert!(missing.is_empty(), "no row for {missing:?}");
    assert!(
        extra.is_empty(),
        "rows of no known door or dialect: {extra:?}"
    );
    assert_eq!(cells.len(), want.len(), "one row per combination");
    for cell in &cells {
        assert_eq!(cell.op, "session", "{}: its operation", cell.label());
        assert_eq!(
            cell.mode,
            Mode::Whole,
            "{}: a WebSocket session is a whole row (the runner refuses `stream` for a socket)",
            cell.label()
        );
        assert_eq!(cell.case, "session", "{}: its case", cell.label());
    }
}

#[test]
fn a_row_is_served_exactly_when_the_door_and_the_member_speak_one_provider_protocol() {
    let cells = spec::cells(&read(&xdialect().join("cells.tsv"))).expect("cells.tsv reads");
    for (door, caller) in SESSION_DOORS {
        for (upstream, protocol) in UPSTREAMS {
            let cell = cells
                .iter()
                .find(|c| c.caller == caller && c.upstream == upstream)
                .unwrap_or_else(|| panic!("no row for {caller}->{upstream}"));
            let served = door.provider() == Some(protocol);
            match (&cell.expect, served) {
                (Expect::Served, true) => {}
                (Expect::Refused(refusal), false) => {
                    assert_eq!(
                        (refusal.status, refusal.kind.as_str(), refusal.words.as_str()),
                        REFUSAL,
                        "{}: what the caller reads when every member is declined",
                        cell.label()
                    );
                    assert_eq!(
                        refusal.audit, None,
                        "{}: the plane documents no audit action for a declined member",
                        cell.label()
                    );
                }
                (expect, _) => panic!(
                    "{}: the table says {expect:?}, the door's provider protocol is {:?} and the member's is {protocol}",
                    cell.label(),
                    door.provider()
                ),
            }
        }
    }
    // The three served pairs, written out: the two relayed pairs and the one translated pair.
    let served: BTreeSet<(&str, &str)> = cells
        .iter()
        .filter(|c| c.expect == Expect::Served)
        .map(|c| (c.caller.as_str(), c.upstream.as_str()))
        .collect();
    assert_eq!(
        served,
        BTreeSet::from([
            ("openai_realtime", "openai_realtime"),
            ("gemini_live", "gemini_live"),
            ("twilio_media_streams", "openai_realtime"),
        ])
    );
}

#[test]
fn each_caller_spelling_opens_its_own_door() {
    let text = read(&xdialect().join("cases").join("session.json"));
    let case: serde_json::Value = serde_json::from_str(&text).expect("session.json is JSON");
    for (door, caller) in SESSION_DOORS {
        let spelling = &case["caller"][caller];
        assert_eq!(
            spelling["transport"].as_str(),
            Some("ws"),
            "{caller}: every socket door is a WebSocket upgrade"
        );
        let path = spelling["whole"]["path"]
            .as_str()
            .unwrap_or_else(|| panic!("{caller}: no path"));
        let path = path.split_once('?').map_or(path, |(path, _)| path);
        let pattern = door.pattern();
        let matches = match pattern.strip_suffix("{call_id}") {
            Some(prefix) => path
                .strip_prefix(prefix)
                .is_some_and(|id| !id.is_empty() && !id.contains('/')),
            None => path == pattern,
        };
        assert!(
            matches,
            "{caller}: its path {path} is not on the door {}",
            door.pattern()
        );
    }
}

#[test]
fn every_upstream_dialect_is_one_far_end_one_provider_and_one_member() {
    let deploy = read(&xdialect().join("deploy.yaml"));
    for (upstream, protocol) in UPSTREAMS {
        assert!(
            deploy.contains(&format!("  {upstream}: {{transport: ws}}")),
            "deploy.yaml has no far end for {upstream}"
        );
        assert!(
            deploy.contains(&format!(
                "  {upstream}: {{protocol: {protocol}, far_end: {upstream}}}"
            )),
            "deploy.yaml has no provider {upstream} on protocol {protocol}"
        );
        assert!(
            deploy.contains(&format!(
                "      {upstream}:\n        provider: {upstream}\n"
            )),
            "deploy.yaml has no member {upstream}"
        );
    }
}

#[test]
fn the_translated_pair_accounts_for_each_consumed_or_audited_fact() {
    let table = Table::load(&xdialect()).expect("the table loads");
    let case = &table.cases["session"];
    let controls = [
        ("mark", "mark"),
        ("mark_repeat", "mark"),
        ("dtmf", "dtmf"),
        ("dtmf_repeat", "dtmf"),
    ];
    let carrier = "twilio_media_streams";
    let provider = "openai_realtime";
    let raw: serde_json::Value =
        serde_json::from_str(&read(&xdialect().join("cases/session.json"))).unwrap();
    let frames: Vec<_> = raw["caller"][carrier]["whole"]["session"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|step| step.get("send"))
        .collect();
    let caller_envelope = serde_json::json!({ "frames": frames });
    assert_eq!(case.dropped.len(), controls.len());
    for (id, event) in controls {
        let dropped = case
            .dropped_for(id, carrier, provider)
            .expect("audited carrier control");
        assert_eq!(dropped.audit, "streams.request_unrepresentable");
        let fact = case.facts.iter().find(|fact| fact.id == id).unwrap();
        assert_eq!(
            caller_envelope.pointer(&fact.at[carrier]).unwrap()["event"],
            event
        );
    }

    for (id, value) in [
        ("carrier_media_sequence", "6"),
        ("carrier_media_track", "inbound"),
        ("carrier_media_chunk", "1"),
        ("carrier_media_timestamp", "0"),
    ] {
        let fact = case.facts.iter().find(|fact| fact.id == id).unwrap();
        assert_eq!(
            caller_envelope
                .pointer(&fact.at[carrier])
                .and_then(serde_json::Value::as_str),
            Some(value),
            "{id}"
        );
    }

    // Pinned core requires every entry in dropped to name an emitted audit action.
    // These documented omissions have no action. Keep their facts in the case so
    // the matrix reports their missing destination until core can check consumed.
    let consumed = raw["consumed"].as_array().unwrap();
    let mut ids = BTreeSet::new();
    for entry in consumed {
        let id = entry["fact"].as_str().unwrap();
        assert!(ids.insert(id));
        assert_eq!(entry["caller"], carrier);
        assert_eq!(entry["upstream"], provider);
        assert!(case.facts.iter().any(|f| f.id == id));
        assert!(case.dropped_for(id, carrier, provider).is_none());
        assert!(entry.get("audit").is_none());
        let doc = entry["doc"].as_str().unwrap();
        let text = read(&plugin_dir().parent().unwrap().join(doc));
        spec::named_line(doc, &text, entry["says"].as_str().unwrap()).unwrap();
    }
    assert_eq!(
        ids,
        BTreeSet::from([
            "carrier_connected",
            "carrier_media_sequence",
            "carrier_media_track",
            "carrier_media_chunk",
            "carrier_media_timestamp",
            "carrier_start",
            "carrier_stream_id",
            "tool_call"
        ])
    );
}

#[test]
fn every_served_pair_seals_the_same_class_counts() {
    let table = Table::load(&xdialect()).expect("the table loads");
    let case = &table.cases["session"];
    // Core settles the reserved per_session fee separately from usage.classes.
    for (upstream, _) in UPSTREAMS {
        let units = case.units_for(upstream);
        assert_eq!(units.len(), 6);
        for (class, expected) in [
            ("audio_seconds_in", 1),
            ("audio_tokens_in", 100),
            ("audio_tokens_out", 80),
            ("session", 1),
            ("text_tokens_in", 40),
            ("tool_calls", 1),
        ] {
            assert_eq!(units.get(class), Some(&expected), "{upstream} {class}");
        }
    }
}
