// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! Verifies Gemini projection validates complete frames via `spans::valid_document` and the SDK JSON facade.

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
        spans.contains("busbar_plugin_sdk::json::MAX_JSON_DEPTH")
            && spans
                .contains("fnvalid_document(frame:&[u8])->bool{valid_document_with(frame,None)}"),
        "the shared document check must enforce the SDK facade depth limit in one pass"
    );
}
