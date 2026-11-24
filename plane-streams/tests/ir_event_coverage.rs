// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! Event inventory must track the pinned protocols, including explicitly native events.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

fn vendor(name: &str) -> String {
    std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../plane-streams-plugin/tests/vendor_spec")
            .join(name),
    )
    .expect("the pinned vendor document exists")
}

fn inventory() -> BTreeMap<(String, String, String), String> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/ir/events.tsv");
    let source = std::fs::read_to_string(path).expect("the IR event inventory exists");
    let model =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/ir/event.rs"))
            .expect("the shared IR event model exists");
    let mut entries = BTreeMap::new();

    for line in source.lines().filter(|line| !line.starts_with('#')) {
        let fields: Vec<_> = line.split('\t').collect();
        assert_eq!(
            fields.len(),
            4,
            "dialect, direction, wire kind, IR variant: {line}"
        );
        assert!(matches!(fields[1], "Up" | "Down"));
        assert!(
            !fields[3].is_empty(),
            "every event has a named or Native variant"
        );
        let declaration = format!("pub enum {}<'f>", fields[1]);
        let body = model
            .split_once(&declaration)
            .expect("direction enum exists")
            .1;
        let body = body.split("\n}\n").next().expect("enum body");
        for variant in fields[3].split('|') {
            assert!(
                body.lines().any(|line| {
                    line.strip_prefix("    ")
                        .and_then(|line| line.strip_prefix(variant))
                        .is_some_and(|tail| {
                            tail.starts_with('(') || tail.starts_with(" {") || tail.starts_with(',')
                        })
                }),
                "inventory names a missing {}::{variant}: {line}",
                fields[1]
            );
        }
        assert!(
            entries
                .insert(
                    (fields[0].into(), fields[1].into(), fields[2].into()),
                    fields[3].into()
                )
                .is_none(),
            "duplicate event: {line}"
        );
    }
    entries
}

#[test]
fn openai_inventory_names_the_fixture_and_response_boundary_variants() {
    let entries = inventory();
    let check = |direction: &str, wire: &str, variant: &str| {
        let key = (
            "openai_realtime".to_owned(),
            direction.to_owned(),
            wire.to_owned(),
        );
        assert_eq!(
            entries.get(&key).map(String::as_str),
            Some(variant),
            "{direction} {wire}"
        );
    };
    let flat: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/openai_ir_flat.json"))
            .expect("flat event fixtures");
    for case in flat.as_array().expect("fixture cases") {
        check(
            case["side"].as_str().expect("direction"),
            case["event"]["type"].as_str().expect("wire event"),
            case["variant"].as_str().expect("decoded variant"),
        );
    }
    for (wire, variant) in [
        ("error", "Error"),
        ("response.created", "RespStart"),
        ("response.output_item.added", "ItemAdded"),
        ("response.output_item.done", "ItemDone"),
        // The inventory describes response completion even while the typed reader is staged.
        ("response.done", "RespDone"),
    ] {
        check("Down", wire, variant);
    }
}

#[test]
fn openai_event_inventory_covers_every_vendored_client_and_server_event() {
    let document: serde_json::Value =
        serde_json::from_str(&vendor("openai-realtime-schemas.json")).expect("schema JSON");
    let schemas = document["components"]["schemas"]
        .as_object()
        .expect("component schemas");
    let mut expected = BTreeSet::new();
    for (name, schema) in schemas {
        let side = if name.contains("ClientEvent") {
            Some("Up")
        } else if name.contains("ServerEvent") {
            Some("Down")
        } else {
            None
        };
        if let Some(side) = side {
            if let Some(kinds) = schema["properties"]["type"]["enum"].as_array() {
                for kind in kinds {
                    expected.insert((
                        "openai_realtime".into(),
                        side.into(),
                        kind.as_str().expect("event type string").into(),
                    ));
                }
            }
        }
    }
    assert!(
        !expected.is_empty(),
        "vendor event discovery must find event types"
    );
    let actual = inventory()
        .into_keys()
        .filter(|(dialect, _, _)| dialect == "openai_realtime")
        .collect::<BTreeSet<_>>();
    assert_eq!(actual, expected, "each schema event needs an explicit modeled or Native entry; stale entries must be removed");
}

fn fields(document: &str, model: &str) -> BTreeSet<String> {
    let heading = format!("### {model} ");
    let section = document
        .split_once(&heading)
        .expect("vendored model heading")
        .1;
    let section = section.split("\n### ").next().expect("model body");
    // Each table row starts after a `---` separator with its Field cell, then
    // its Type and Description cells. Types such as `bool` are also bare
    // backticked cells, so only the first cell of a row names a field.
    let mut names = BTreeSet::new();
    let mut row_start = false;
    for line in section.lines().map(str::trim) {
        if line == "---" {
            row_start = true;
            continue;
        }
        if !row_start || line.is_empty() {
            continue;
        }
        row_start = false;
        if let Some((name, _)) = line
            .strip_prefix("* `")
            .and_then(|cell| cell.split_once('`'))
        {
            names.insert(name.trim_end_matches("[]").to_string());
        }
    }
    assert!(
        !names.is_empty(),
        "model field discovery must find fields: {model}"
    );
    names
}

#[test]
fn gemini_event_inventory_covers_the_vendored_live_message_fields() {
    let document = vendor("gemini-live-websockets-api.md");
    let mut expected = BTreeSet::new();
    // The reference describes these four client message models, rather than a
    // separate ClientMessage table. Nested input/server fields can coexist in a frame.
    for (model, kind) in [
        ("BidiGenerateContentSetup", "setup"),
        ("BidiGenerateContentClientContent", "clientContent"),
        ("BidiGenerateContentRealtimeInput", "realtimeInput"),
        ("BidiGenerateContentToolResponse", "toolResponse"),
    ] {
        assert!(document.contains(&format!("### {model} ")));
        expected.insert(("gemini_live".into(), "Up".into(), kind.into()));
    }
    for (model, direction, prefix) in [
        ("BidiGenerateContentRealtimeInput", "Up", "realtimeInput."),
        ("BidiGenerateContentServerMessage", "Down", ""),
        ("BidiGenerateContentServerContent", "Down", "serverContent."),
    ] {
        for field in fields(&document, model) {
            expected.insert((
                "gemini_live".into(),
                direction.into(),
                format!("{prefix}{field}"),
            ));
        }
    }
    let actual = inventory()
        .into_keys()
        .filter(|(dialect, _, _)| dialect == "gemini_live")
        .collect::<BTreeSet<_>>();
    assert_eq!(
        actual, expected,
        "every Live message/field needs an explicit modeled or Native entry"
    );
}
