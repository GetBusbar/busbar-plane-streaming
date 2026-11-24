// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! DEP-3: the Gemini projection validates a whole provider frame through the JSON facade.

#[test]
fn the_gemini_validity_check_reads_through_the_json_facade() {
    let projection = include_str!("../src/codec/ir/codec/gemini/projection.rs");
    let code: String = projection
        .lines()
        .map(|line| line.split_once("//").map_or(line, |(code, _)| code))
        .flat_map(|line| line.chars().filter(|ch| !ch.is_whitespace()))
        .collect();
    assert!(
        code.contains("busbar_contract::json::parse_foreign::<serde::de::IgnoredAny>(frame)"),
        "the projection must validate its complete frame through the common facade"
    );
}
