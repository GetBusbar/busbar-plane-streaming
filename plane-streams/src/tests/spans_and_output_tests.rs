// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! Invariant tests for single-pass JSON validation, `text_of` fast-path decoding,
//! inline-16 + spill `unique()` decoded-key equality, and bounded `Document::call` arena reuse.

use std::borrow::Cow;

use bumpalo::Bump;

use crate::codec::ir::codec::peek::{Lite, MAX_RETAINED_ARENA_BYTES};
use crate::dialect::output::{unique, Document};
use crate::ir::event::ToolCall;
use crate::spans::{text_of, valid_deep_document, valid_document};

#[test]
fn valid_document_and_valid_deep_document_preserve_rfc8259_surrogates_controls_and_depth() {
    let arena = Bump::new();
    let long_ascii = format!(r#"{{"audio":"{}","n":1e400}}"#, "ABCD1234+/".repeat(16));
    for valid in [
        b"{}".as_slice(),
        b"[]",
        b"null",
        b"true",
        b"false",
        b"0",
        b"-0",
        b"-123.45e+6",
        b"1e400",
        br#"{"a":[true,false,null,0,-1.5e-2,"caf\u00e9","\ud83d\ude00","\uD83D\uDE00"]}"#,
        "{\"utf8\":\"caf\u{00e9} \u{65e5}\u{672c}\u{8a9e} \u{1f600}\"}".as_bytes(),
        long_ascii.as_bytes(),
    ] {
        assert!(
            valid_document(valid),
            "valid_document should accept {:?}",
            String::from_utf8_lossy(valid)
        );
        assert!(
            valid_deep_document(valid, &arena),
            "valid_deep_document should accept {:?}",
            String::from_utf8_lossy(valid)
        );
    }

    let raw_ctrl_nul = b"\"a\x00b\"";
    let raw_ctrl_lf = b"\"a\nb\"";
    let raw_ctrl_us = b"\"a\x1fb\"";
    let bad_utf8_ff = b"\"\xff\"";
    let bad_utf8_surrogate = b"\"\xed\xa0\x80\"";
    let bad_utf8_overlong = b"\"\xc0\xaf\"";
    for invalid in [
        b"".as_slice(),
        b"   ",
        b"01",
        b"-01",
        b"+1",
        b".5",
        b"1.",
        b"1e",
        b"1e+",
        b"-",
        b"truefalse",
        b"00",
        b"{\"a\":1,}",
        b"[1,]",
        b"{\"a\":1} trailing",
        b"{1:2}",
        b"{\"a\" 1}",
        b"[1}",
        br#""\ud800""#,
        br#""\udc00""#,
        br#""\ud800\u0041""#,
        br#""\udc00\ud800""#,
        br#""\u123g""#,
        br#""\x""#,
        raw_ctrl_nul.as_slice(),
        raw_ctrl_lf.as_slice(),
        raw_ctrl_us.as_slice(),
        bad_utf8_ff.as_slice(),
        bad_utf8_surrogate.as_slice(),
        bad_utf8_overlong.as_slice(),
    ] {
        assert!(
            !valid_document(invalid),
            "valid_document should reject {invalid:?}"
        );
        assert!(
            !valid_deep_document(invalid, &arena),
            "valid_deep_document should reject {invalid:?}"
        );
    }

    let max = busbar_plugin_sdk::json::MAX_JSON_DEPTH;
    let at_limit = format!("{}0{}", "[".repeat(max), "]".repeat(max));
    let over_limit = format!("{}0{}", "[".repeat(max + 1), "]".repeat(max + 1));
    assert!(valid_document(at_limit.as_bytes()));
    assert!(!valid_document(over_limit.as_bytes()));
    assert!(valid_deep_document(over_limit.as_bytes(), &arena));
}

#[test]
fn text_of_fast_path_preserves_utf8_controls_escapes_and_surrogates() {
    let long_plain = format!(r#""{}""#, "abcdefgh12345678".repeat(4));
    assert!(matches!(text_of(b"\"\""), Some(Cow::Borrowed(""))));
    assert!(matches!(text_of(b"\"type\""), Some(Cow::Borrowed("type"))));
    assert!(matches!(
        text_of(long_plain.as_bytes()),
        Some(Cow::Borrowed(s)) if s.len() == 64
    ));
    assert!(matches!(
        text_of(" \"caf\u{00e9}\u{1f600}\" ".as_bytes()),
        Some(Cow::Borrowed("caf\u{00e9}\u{1f600}"))
    ));
    assert_eq!(text_of(br#""t\u0079pe""#).as_deref(), Some("type"));
    assert_eq!(text_of(br#""\ud83d\ude00""#).as_deref(), Some("\u{1f600}"));
    assert_eq!(text_of(br#""a\"b\\c\nd""#).as_deref(), Some("a\"b\\c\nd"));

    for invalid in [
        b"".as_slice(),
        b"\"",
        b"123",
        b"true",
        b"\"a\x00b\"",
        b"\"a\nb\"",
        b"\"a\x1fb\"",
        b"\"a\"\"b\"",
        b"\"a\\\"",
        b"\"\xff\"",
        b"\"\xed\xa0\x80\"",
        br#""\ud800""#,
        br#""\udc00""#,
        br#""\ud800\u0041""#,
        br#""\x""#,
        br#""a\nb" trailing"#,
    ] {
        assert_eq!(text_of(invalid), None, "text_of should reject {invalid:?}");
    }
}

#[test]
fn unique_preserves_decoded_key_equality_across_inline_and_spill_sizes() {
    let arena = Bump::new();
    for count in [0usize, 1, 2, 16, 17, 32] {
        let body: Vec<String> = (0..count).map(|i| format!(r#""k{i}":{i}"#)).collect();
        let distinct = format!("{{{}}}", body.join(","));
        let node = Lite::read_in(distinct.as_bytes(), &arena).expect("valid json");
        assert!(unique(&node), "count={count} distinct keys must pass");

        if count > 0 {
            let last = count - 1;
            let dup_literal = format!("{{{},{:?}:999}}", body.join(","), format!("k{last}"));
            let node = Lite::read_in(dup_literal.as_bytes(), &arena).expect("valid json");
            assert!(!unique(&node), "count={count} literal duplicate must fail");

            let dup_escaped = format!(r#"{{{},"k\u0030":999}}"#, body.join(","));
            let node = Lite::read_in(dup_escaped.as_bytes(), &arena).expect("valid json");
            assert!(!unique(&node), "count={count} escaped duplicate must fail");
        }
    }

    let surrogate_dup = br#"{"\ud83d\ude00":1,"\uD83D\uDE00":2}"#;
    let node = Lite::read_in(surrogate_dup, &arena).expect("valid json");
    assert!(!unique(&node), "surrogate-escaped duplicate key must fail");

    let nested_dup = br#"{"ok":[1,{"a":1,"\u0061":2}]}"#;
    let node = Lite::read_in(nested_dup, &arena).expect("valid json");
    assert!(!unique(&node), "nested escaped duplicate key must fail");
}

#[test]
fn document_call_rejects_escaped_duplicate_argument_keys_and_reuses_bounded_arena() {
    let mut doc = Document::default();
    let valid = ToolCall {
        call_id: Some("c1"),
        name: Some("lookup"),
        arguments: Some(r#"{"query":"hel\u006co","limit":5}"#),
        structured_arguments: None,
        done: true,
    };
    assert!(doc.call(&valid).is_some());
    let facts = std::str::from_utf8(doc.bytes()).expect("utf8");
    assert!(facts.contains("function_call"));
    assert!(facts.contains("hello"));
    assert!(doc.arena.allocated_bytes() > 0);

    let limit = Some(2 * MAX_RETAINED_ARENA_BYTES);
    doc.arena.set_allocation_limit(limit);
    assert!(doc.call(&valid).is_some());
    assert_eq!(doc.arena.allocation_limit(), limit);
    assert!(doc.arena.allocated_bytes_including_metadata() <= MAX_RETAINED_ARENA_BYTES);
    doc.arena.set_allocation_limit(None);

    let dup = ToolCall {
        call_id: Some("c2"),
        name: Some("lookup"),
        arguments: Some(r#"{"a":1,"\u0061":2}"#),
        structured_arguments: None,
        done: true,
    };
    assert!(doc.call(&dup).is_none());

    let large_args = format!(r#"{{"items":[{}0]}}"#, "0,".repeat(5000));
    let large = ToolCall {
        call_id: Some("c3"),
        name: Some("lookup"),
        arguments: Some(&large_args),
        structured_arguments: None,
        done: true,
    };
    assert!(doc.call(&large).is_some());
    assert!(doc.arena.allocated_bytes_including_metadata() <= MAX_RETAINED_ARENA_BYTES);
}
