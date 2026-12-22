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

#[test]
fn zero_dom_mint_provider_and_ticket_preserve_l17_04_and_decimal_parity() {
    use crate::codec::ir::config::{IrVad, MaxOutputTokens, RawJson, SessionConfig};
    use crate::reply::{
        self, mint_ttl, minted_body, ticket_record, MintAsk, MintTarget, ProviderMint, TicketRecord,
    };

    let locked = SessionConfig {
        model: Some("gpt-realtime".into()),
        modalities: vec!["audio".into()],
        instructions: Some("be helpful".into()),
        voice: Some("marin".into()),
        turn_detection: Some(Some(IrVad::ServerVad {
            threshold: "0.50000000000000000001".parse().expect("decimal"),
            prefix_padding_ms: 300,
            silence_duration_ms: 500,
            create_response: true,
            interrupt_response: true,
            idle_timeout_ms: Some(10_000),
        })),
        tools: vec![RawJson::from_value(
            &serde_json::json!({"type":"function","name":"lookup","parameters":{"type":"object"}}),
        )],
        tool_choice: Some(RawJson::from_value(&serde_json::json!("auto"))),
        max_output_tokens: Some(MaxOutputTokens::Inf),
        context_window_tokens: Some(32_768),
        ..SessionConfig::default()
    };

    // Duplicate top-level keys in MintAsk are refused fail-closed.
    assert!(
        MintAsk::read(br#"{"expires_after":{"seconds":60},"expires_after":{"seconds":60}}"#)
            .is_err()
    );
    assert!(MintAsk::read(br#"{"session":{},"session":{}}"#).is_err());
    assert!(MintAsk::read(br#"{"expires_after":null}"#).is_err());

    // Equivalent decimal threshold passes, conflicting threshold fails.
    assert_eq!(
        mint_ttl(
            br#"{"expires_after":{"anchor":"created_at","seconds":120},"session":{"audio":{"input":{"turn_detection":{"threshold":50000000000000000001e-20}}}}}"#,
            &locked
        ),
        Ok(120)
    );
    assert!(mint_ttl(
        br#"{"session":{"audio":{"input":{"turn_detection":{"threshold":0.5}}}}}"#,
        &locked
    )
    .is_err());

    // take_model removes model before session validation.
    let mut ask =
        MintAsk::read(br#"{"session":{"model":"other-entry","type":"realtime"}}"#).expect("ask");
    assert_eq!(ask.take_model().expect("model"), Some("other-entry".into()));
    let req = ask.request().expect("request");
    assert!(req.validate_session(&locked).is_ok());

    // ProviderMint rejects duplicate top-level keys and shadowed secret leaks, and canonicalizes missing type.
    assert!(ProviderMint::read(
        br#"{"value":"ek_s","value":"ek_s","expires_at":200,"session":{"id":"s1","object":"realtime.session"}}"#,
        100
    )
    .is_err());
    assert!(ProviderMint::read(
        br#"{"value":"ek_secret","expires_at":200,"session":{"id":"s1","object":"realtime.session","meta":"leak ek_secret","meta":"clean"}}"#,
        100
    )
    .is_err());
    let minted = ProviderMint::read(
        br#"{"value":"ek_provider","expires_at":200,"session":{"object":"realtime.session","id":"s1"}}"#,
        100,
    )
    .expect("valid provider mint");
    assert_eq!(
        minted.session,
        br#"{"id":"s1","object":"realtime.session","type":"realtime"}"#
    );
    assert_eq!(
        minted_body("cred", 200, &minted.session),
        br#"{"expires_at":200,"session":{"id":"s1","object":"realtime.session","type":"realtime"},"value":"ek_cred"}"#
    );

    // Direct TicketRecord round-trip preserves exact arbitrary-precision threshold, Inf, tools, and tool_choice.
    let target = MintTarget {
        provider: "rt".into(),
        upstream: "up".into(),
        base_path: "/v1".into(),
        path: None,
    };
    let encoded = ticket_record("voice-eu", &locked, "voice-eu", &minted, &target).expect("record");
    let decoded = TicketRecord::read(&encoded).expect("decode ticket without Value DOM");
    assert_eq!(decoded.locked, locked);
    assert_eq!(decoded.grant.provider_secret, "ek_provider");
    assert_eq!(decoded.grant.expires_at, 200);
    assert_eq!(decoded.grant.target, target);
    assert_eq!(
        reply::status_error_render(400, "bad\n\"arg\""),
        br#"{"error":{"code":400,"message":"bad\n\"arg\"","status":"INVALID_ARGUMENT"}}"#
    );

    // Explicit null token ceilings in settings are rejected rather than silently defaulted.
    assert!(crate::settings::read(br#"{"context_window_tokens":null}"#).is_err());
    assert!(crate::settings::read(br#"{"max_output_tokens":null}"#).is_err());

    // RawJson canonicalizes unsorted and duplicate object keys (last-wins).
    let raw: RawJson = serde_json::from_str(r#"{"z":1,"a":2,"z":3}"#).expect("raw");
    assert_eq!(raw.as_str(), r#"{"a":2,"z":3}"#);
}
