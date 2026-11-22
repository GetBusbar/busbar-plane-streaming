// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! DEP-3: the Gemini frame's whole-value validity check (`IgnoredAny`) reads through the JSON facade. The needle
//! is built in two pieces so this file does not itself name the library.

use std::path::Path;

#[test]
fn the_gemini_validity_check_reads_through_the_json_facade() {
    let needle = ["serde", "_json::from_slice::<serde::de::IgnoredAny>"].concat();
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/codec/ir/codec/gemini/mod.rs");
    let text = std::fs::read_to_string(path).expect("the source file is read");
    assert!(
        !text.contains(&needle),
        "still read through the old library"
    );
}
