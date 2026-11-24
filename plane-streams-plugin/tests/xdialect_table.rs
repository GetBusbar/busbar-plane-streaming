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
//!   makes at `upstream`) or the pair is one the plane translates (`TRANSLATED`), and every other row is refused;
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

/// The (caller, upstream) pairs the plane translates rather than relays: the two socket doors' cross pairs through
/// the event bridge (`dialect::translated`), and the telephony carrier for either provider.
const TRANSLATED: [(&str, &str); 4] = [
    ("openai_realtime", "gemini_live"),
    ("gemini_live", "openai_realtime"),
    ("twilio_media_streams", "openai_realtime"),
    ("twilio_media_streams", "gemini_live"),
];

/// What a refused cell of `door` would read: its key is granted only the cell's upstream. Every door now serves both
/// upstream dialects, so no cell is refused; a refused row is checked against this dialect's own denial.
fn refusal_for(door: Door) -> (u16, &'static str, &'static str) {
    let denied = "Your API key does not have permission to access this resource.";
    match door {
        Door::Gemini => (403, "PERMISSION_DENIED", denied),
        _ => (403, "permission_error", denied),
    }
}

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
        BTreeSet::from(["session", "carrier_live", "bridge_realtime", "bridge_live"]),
        "the carrier/Live case has its own byte-exact audio expectations, and each bridged pair its own case (its caller \
         reads the frames the bridge writes)"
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
        let case = match (cell.caller.as_str(), cell.upstream.as_str()) {
            ("twilio_media_streams", "gemini_live") => "carrier_live",
            ("openai_realtime", "gemini_live") => "bridge_realtime",
            ("gemini_live", "openai_realtime") => "bridge_live",
            _ => "session",
        };
        assert_eq!(cell.case, case, "{}: its case", cell.label());
    }
}

#[test]
fn the_served_rows_cover_the_native_and_carrier_protocols() {
    let cells = spec::cells(&read(&xdialect().join("cells.tsv"))).expect("cells.tsv reads");
    for (door, caller) in SESSION_DOORS {
        for (upstream, protocol) in UPSTREAMS {
            let cell = cells
                .iter()
                .find(|c| c.caller == caller && c.upstream == upstream)
                .unwrap_or_else(|| panic!("no row for {caller}->{upstream}"));
            let served =
                door.provider() == Some(protocol) || TRANSLATED.contains(&(caller, upstream));
            match (&cell.expect, served) {
                (Expect::Served, true) => {}
                (Expect::Refused(refusal), false) => {
                    assert_eq!(
                        (refusal.status, refusal.kind.as_str(), refusal.words.as_str()),
                        refusal_for(door),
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
    // The six served pairs, written out: the two relayed pairs and the four translated pairs.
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
            ("openai_realtime", "gemini_live"),
            ("twilio_media_streams", "gemini_live"),
            ("gemini_live", "openai_realtime"),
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
fn the_dropped_facts_of_the_translated_pair_name_a_documentation_line_and_an_audit_action() {
    let table = Table::load(&xdialect()).expect("the table loads");
    let case = &table.cases["session"];
    let tool = case
        .dropped_for("function_call", "twilio_media_streams", "openai_realtime")
        .expect("a tool call on a telephony session is filtered, and the case says so");
    assert_eq!(tool.doc, "docs/voice.md");
    assert_eq!(tool.audit, "streams.response_unrepresentable");
    // A relayed pair drops nothing its case sends.
    assert!(
        case.dropped
            .iter()
            .all(|d| d.caller == "twilio_media_streams"),
        "a relayed pair drops nothing this case sends"
    );
    // Each bridged pair drops exactly the tool result: its case answers the call id its own scripted member issues,
    // which the bridge never asked the caller about (it relays the other dialect's id), so the answer is a loss with
    // one request row (XD-DEGRADED-CHECK holds the rows to these entries).
    for (id, caller, upstream) in [
        ("bridge_realtime", "openai_realtime", "gemini_live"),
        ("bridge_live", "gemini_live", "openai_realtime"),
    ] {
        let bridged: BTreeSet<(&str, &str, &str, &str)> = table.cases[id]
            .dropped
            .iter()
            .map(|d| {
                (
                    d.fact.as_str(),
                    d.caller.as_str(),
                    d.upstream.as_str(),
                    d.audit.as_str(),
                )
            })
            .collect();
        assert_eq!(
            bridged,
            BTreeSet::from([(
                "tool_result",
                caller,
                upstream,
                "streams.request_unrepresentable"
            )]),
            "{id}: a bridged pair drops only the unanswerable tool result"
        );
    }
    // Every case settles one bill: the provider's usage, the caller's audio, the tool call and the session fee
    // (`per_session`, the fee unit core counts for a session the far end answered).
    for (id, case) in &table.cases {
        assert_eq!(
            case.units
                .keys()
                .map(String::as_str)
                .collect::<BTreeSet<_>>(),
            BTreeSet::from([
                "audio_seconds_in",
                "audio_tokens_in",
                "audio_tokens_out",
                "per_session",
                "text_tokens_in",
                "tool_calls",
            ]),
            "{id}: the one bill every served pair must settle"
        );
    }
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
            ("per_session", 1),
            ("text_tokens_in", 40),
            ("tool_calls", 1),
        ] {
            assert_eq!(units.get(class), Some(&expected), "{upstream} {class}");
        }
    }
}
