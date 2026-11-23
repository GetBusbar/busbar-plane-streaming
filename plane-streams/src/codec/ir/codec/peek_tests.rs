// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! The meter's frame reads answer as the whole-frame reads they stand in for: the base64 length is

use super::peek::{base64_len, head_of, member, Head, Lite, Spelled, MAX_LITE_NODES};
use serde_json::Value;

/// The string member `key` of `v`, as a whole-frame read answers it; empty where there is none.
fn str_at<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or_default()
}

#[test]
fn the_counted_length_is_the_decoded_length_and_refuses_what_the_decode_refuses() {
    for b64 in [
        "",
        "Q",
        "QQ",
        "QQ=",
        "QQ==",
        "QUI",
        "QUI=",
        "QUJD",
        "QUJDRA",
        "QUJDRA==",
        "QUJDREU",
        " QU JD\n",
        "QQ==QQ==",
        "QQ= =",
        "QQ=x",
        "====",
        "A===",
        "Q!==",
        "QUJD\u{e9}",
        "QU+/",
        "QU-_",
        "\tQ\rQ\n",
    ] {
        assert_eq!(
            base64_len(b64),
            crate::media::base64_decode(b64).map(|b| bytes::Bytes::from_owner(b).len()),
            "{b64:?}"
        );
    }
}

/// The walk the length counters ran before they read a byte's class from a table: the reference
/// the table walk is held to, byte for byte.
fn digits_len_reference(b64: &str, extra: &[u8]) -> Option<usize> {
    let mut digits = 0_usize;
    let mut padded = false;
    for &b in b64.as_bytes() {
        if b.is_ascii_whitespace() {
            continue;
        }
        if b == b'=' {
            padded = true;
            continue;
        }
        if padded || !(b.is_ascii_alphanumeric() || extra.contains(&b)) {
            return None;
        }
        digits += 1;
    }
    (digits % 4 != 1).then_some(digits / 4 * 3 + (digits % 4).saturating_sub(1))
}

/// Both length counters answer what the reference walk answers: every one-byte and two-byte text
/// (each byte of ASCII, so every class meets every class in either order), and every ASCII byte
/// put at each place of texts that hold digits, whitespace and padding.
#[test]
fn the_length_counters_answer_what_the_reference_walk_answers() {
    use super::peek::base64_len_any_alphabet;
    let check = |text: &str| {
        assert_eq!(
            base64_len(text),
            digits_len_reference(text, b"+/"),
            "{text:?}"
        );
        assert_eq!(
            base64_len_any_alphabet(text),
            digits_len_reference(text, b"+/-_"),
            "{text:?}"
        );
    };
    check("");
    for a in 0..=0x7f_u8 {
        check(&char::from(a).to_string());
        for b in 0..=0x7f_u8 {
            check(&[char::from(a), char::from(b)].iter().collect::<String>());
        }
    }
    for carrier in ["QUJD", "QUJDRA==", "QQ= =", " QU JD\n", "QU-_+/", "QUJDREU"] {
        for at in 0..=carrier.len() {
            for b in 0..=0x7f_u8 {
                let mut text = carrier.to_owned();
                text.insert(at, char::from(b));
                check(&text);
            }
        }
    }
    check("QUJD\u{e9}");
    check("\u{e9}QQ==");
}

#[test]
fn the_borrowed_read_accepts_what_a_whole_frame_read_accepts_and_keeps_the_last_member() {
    let frames: [&[u8]; 9] = [
        br#"{"type":"a","audio":"QU\/D","x":[1,{"y":null}],"z":1.5e3}"#,
        br#"{"type":"a","x":"\ud800"}"#,
        br#"{"a":1} x"#,
        br#"[1,2]"#,
        b"{\"a\":\"\xff\"}",
        br#"{"type":1,"type":"b"}"#,
        br#"{"type":"c"}"#,
        br#"not json"#,
        br#""#,
    ];
    for frame in frames {
        let shown = String::from_utf8_lossy(frame);
        assert_eq!(
            Lite::read(frame).is_some(),
            serde_json::from_slice::<Value>(frame).is_ok(),
            "{shown}"
        );
        if let (Some(lite), Ok(v)) = (Lite::read(frame), serde_json::from_slice::<Value>(frame)) {
            assert_eq!(lite.str_at("type"), str_at(&v, "type"), "{shown}");
            assert_eq!(lite.str_at("audio"), str_at(&v, "audio"), "{shown}");
        }
    }
    assert_eq!(
        Head::read(br#"{"type":"a","delta":"QUJD","type":"b"}"#).and_then(|h| h.ty),
        Some("b"),
        "the head names the last `type` written, as a whole-frame read does"
    );
    // A `type` written with an escape is read unescaped, laid out in the read's own arena, and
    // an earlier escaped `type` is not the one named.
    let arena = bumpalo::Bump::new();
    let escaped = br#"{"type":"x\u002ey","type":"response\u002edone"}"#;
    assert_eq!(
        Head::read_naming_in(escaped, &[], &arena).and_then(|h| h.ty),
        Some("response.done")
    );
    assert!(
        arena.allocated_bytes() > 0,
        "the escaped type is the arena's"
    );
    let plain = bumpalo::Bump::new();
    assert_eq!(
        Head::read_naming_in(br#"{"type":"response.done"}"#, &[], &plain).and_then(|h| h.ty),
        Some("response.done")
    );
    assert_eq!(plain.allocated_bytes(), 0, "a plain head allocates nothing");
}

/// Frames the lean reads are judged on: valid and invalid JSON, duplicates, escaped names and
/// values, nesting, non-objects, trailing bytes, and frames over the reader's budget of values.
fn lean_read_frames() -> Vec<Vec<u8>> {
    let mut frames: Vec<Vec<u8>> = [
        &br#"{"type":"a","audio":"QU\/D","x":[1,{"y":null}],"z":1.5e3}"#[..],
        br#"{"type":"response.output_audio.delta","delta":"QUJD","item_id":"i","output_index":0}"#,
        br#"{"delta":"QUJD","delta":"RUZH"}"#,
        br#"{"delta":"QUJD","delta":7}"#,
        br#"{"delta":"QUJD"}"#,
        br#"{"delta":"QU\nJD"}"#,
        br#"{"delta":{"nested":["a",{"b":null}]},"type":"x"}"#,
        br#"{"type":"a","x":"\ud800"}"#,
        br#"{"a":1} x"#,
        br#"{"a":1}   "#,
        br#"[1,2]"#,
        br#""just a string""#,
        br#"null"#,
        br#"12"#,
        b"{\"a\":\"\xff\"}",
        br#"{"type":1,"type":"b"}"#,
        br#"{"type":"c"}"#,
        br#"{"type":null}"#,
        br#"{}"#,
        br#"not json"#,
        br#""#,
        br#"{"type":"a","delta":"QUJD""#,
    ]
    .iter()
    .map(|f| f.to_vec())
    .collect();
    // At the budget of values (5 + 2n of them), one over it, and past the head read's bound on names.
    for n in [
        MAX_LITE_NODES / 2 - 3,
        MAX_LITE_NODES / 2 - 2,
        MAX_LITE_NODES,
    ] {
        let mut f = r#"{"type":"t","delta":"QUJD""#.to_owned();
        for i in 0..n {
            f.push_str(&format!(",\"k{i}\":0"));
        }
        f.push('}');
        frames.push(f.into_bytes());
    }
    let mut deep = r#"{"delta":"QUJD","x":"#.to_owned();
    deep.push_str(&"[".repeat(MAX_LITE_NODES));
    deep.push_str(&"]".repeat(MAX_LITE_NODES));
    deep.push('}');
    frames.push(deep.into_bytes());
    frames
}

#[test]
fn the_lean_head_reads_answer_the_type_the_head_read_answers() {
    for frame in lean_read_frames() {
        let shown = String::from_utf8_lossy(&frame[..frame.len().min(80)]).into_owned();
        let arena = bumpalo::Bump::new();
        let kept = head_of(&frame, Vec::<std::borrow::Cow<'_, str>>::new(), &arena);
        for names in [
            &[][..],
            &["delta"][..],
            &["type", "absent"][..],
            &["absent"][..],
        ] {
            let lean = Head::read_naming(&frame, names);
            assert_eq!(lean.is_some(), kept.is_some(), "{shown} / {names:?}");
            if let (Some(lean), Some((keys, ty))) = (lean, &kept) {
                assert_eq!(&lean.ty, ty, "{shown} / {names:?}");
                assert_eq!(
                    lean.named,
                    keys.iter().any(|k| names.contains(&k.as_ref())),
                    "{shown} / {names:?}"
                );
            }
        }
    }
}

#[test]
fn the_member_read_answers_what_a_whole_frame_read_answers_for_that_member() {
    for frame in lean_read_frames() {
        let shown = String::from_utf8_lossy(&frame[..frame.len().min(80)]).into_owned();
        let whole = Lite::read(&frame);
        for key in ["delta", "type", "x", "absent"] {
            let lean = member(&frame, key);
            assert_eq!(lean.is_some(), whole.is_some(), "{shown} / {key}");
            if let (Some(lean), Some(whole)) = (&lean, &whole) {
                assert_eq!(
                    format!("{lean:?}"),
                    format!("{:?}", whole.get(key)),
                    "{shown} / {key}"
                );
            }
        }
    }
}

#[test]
fn bounded_spelling_preserves_compact_json_prefixes() {
    for json in [
        serde_json::json!(["é😀", "more", {"stop": true}]),
        serde_json::json!({"z": null, "b": "é\n\t😀\u{1f}\\\"", "a": [1, 2]}),
    ] {
        let full = serde_json::to_string(&json).expect("compact JSON");
        let arena = bumpalo::Bump::new();
        let value = Lite::read_in(full.as_bytes(), &arena).expect("read compact JSON");
        for limit in 0..=full.chars().count() + 1 {
            let prefix: String = full.chars().take(limit).collect();
            assert_eq!(Spelled(&value, limit).to_string(), prefix, "limit {limit}");
        }
    }
}

#[test]
fn only_the_parser_can_supply_exact_number_digits() {
    use super::peek::Num;

    let source = serde_json::to_vec(&std::collections::BTreeMap::from([(
        super::peek::NUMBER_TOKEN,
        "17",
    )]))
    .unwrap();
    let object = Lite::read(&source).unwrap();
    assert!(matches!(object, Lite::Obj(_)));
    assert!(object.as_number().is_none());
    assert!(crate::codec::ir::usage::read_count_u64(&object).is_none());
    assert_eq!(object.str_at(super::peek::NUMBER_TOKEN), "17");

    let number = Lite::read(b"17.00").unwrap();
    assert!(matches!(number, Lite::Num(Num::Decimal("17.00"))));
    assert_eq!(crate::codec::ir::usage::read_count_u64(&number), Some(17));
}
