// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! DEP-3: the Gemini projection validates a whole provider frame through the JSON facade, by way of
//! the shared `spans::valid_document` check (7ed9162), which itself parses through the facade.

fn code(source: &str) -> String {
    source
        .lines()
        .map(|line| line.split_once("//").map_or(line, |(code, _)| code))
        .flat_map(|line| line.chars().filter(|ch| !ch.is_whitespace()))
        .collect()
}

#[test]
fn the_gemini_validity_check_reads_through_the_json_facade() {
    let projection = code(include_str!("../src/codec/ir/codec/gemini/projection.rs"));
    let spans = code(include_str!("../src/spans.rs"));
    assert!(
        projection.contains("crate::spans::valid_document(frame)"),
        "the projection must validate its complete frame through the shared document check"
    );
    assert!(
        spans.contains(
            "fnvalid_document(frame:&[u8])->bool{busbar_plugin_sdk::json::parse_foreign::<serde::de::IgnoredAny>(frame).is_ok()"
        ),
        "the shared document check must read through the common facade"
    );
}
