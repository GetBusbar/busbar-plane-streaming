// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! The meter's frame reads answer as the whole-frame reads they stand in for: the base64 length is

use super::peek::{base64_len, head_of, member, Head, Lite, MAX_LITE_NODES};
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
            busbar_contract::media::base64_decode(b64).map(|b| bytes::Bytes::from_owner(b).len()),
            "{b64:?}"
        );
    }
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
        Some("b".into()),
        "the head names the last `type` written, as a whole-frame read does"
    );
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
        let mut f = String::from(r#"{"type":"t","delta":"QUJD""#);
        for i in 0..n {
            f.push_str(&format!(",\"k{i}\":0"));
        }
        f.push('}');
        frames.push(f.into_bytes());
    }
    let mut deep = String::from(r#"{"delta":"QUJD","x":"#);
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
        let kept = head_of(&frame, Vec::<std::borrow::Cow<'_, str>>::new());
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
