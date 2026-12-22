// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! Verifies Gemini projection validates complete frames via `valid_provider_document`, `spans::valid_document`, and the SDK JSON facade.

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
    let codec = code(include_str!("../src/codec/ir/codec/mod.rs"));
    let spans = code(include_str!("../src/spans.rs"));
    assert!(
        projection.contains("valid_provider_document(frame,arena)"),
        "the projection must validate its complete frame through the shared provider document check"
    );
    assert!(
        codec.contains("crate::spans::valid_document(frame)")
            && codec.contains("crate::spans::valid_deep_document(frame,arena)")
            && codec.contains(
                "busbar_plugin_sdk::json::exceeds_max_depth(frame,busbar_plugin_sdk::json::MAX_JSON_DEPTH)"
            ),
        "the shared provider document check must route through spans::valid_document and the SDK depth guard"
    );
    assert!(
        spans.contains("busbar_plugin_sdk::json::MAX_JSON_DEPTH")
            && spans
                .contains("fnvalid_document(frame:&[u8])->bool{valid_document_with(frame,None)}"),
        "the shared document check must enforce the SDK facade depth limit in one pass"
    );
}
