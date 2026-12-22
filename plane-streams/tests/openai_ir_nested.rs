// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! Reconstruction of nested events from the production borrowed reader.

#[path = "../src/counts.rs"]
pub mod counts;
#[path = "../src/codec/ir/codec/peek.rs"]
pub mod peek;
#[path = "../src/codec/ir/usage.rs"]
pub mod usage;
/// The existing codec paths used by the shared IR and Lite reader.
pub mod codec {
    /// Existing borrowed codec model.
    pub mod ir {
        pub use crate::usage;
        /// Existing Lite arena reader.
        pub mod codec {
            pub use crate::peek;
        }
    }
}
#[path = "../src/ir/event.rs"]
pub mod event;
/// The shared event model at its production path.
pub mod ir {
    pub use crate::event;
}
#[path = "../src/dialect/openai_realtime/mod.rs"]
pub mod openai;
mod peek_shared;

use bumpalo::Bump;
use bytes::BytesMut;
use event::{AudioFormat, Down, PathPart};
use serde_json::{json, Value};

fn format() -> AudioFormat<'static> {
    AudioFormat {
        encoding: "pcm_s16le",
        rate: 24_000,
        channels: 1,
    }
}

#[test]
fn openai_nested_events_reconstruct_from_facts_and_match_vendor_schemas() {
    let document: Value = serde_json::from_str(include_str!(
        "../../plane-streams-plugin/tests/vendor_spec/openai-realtime-schemas.json"
    ))
    .expect("vendor schemas");
    let cases: Value =
        serde_json::from_str(include_str!("fixtures/openai_ir_nested.json")).expect("fixtures");
    for case in cases.as_array().expect("cases") {
        let input = &case["event"];
        let name = case["schema"].as_str().expect("schema name");
        let mut schema = document["components"]["schemas"]
            .get(name)
            .unwrap_or_else(|| panic!("missing vendor schema {name}"))
            .clone();
        let event_type = input["type"].as_str().expect("event type");
        let reference = format!("#/components/schemas/{name}");
        let members = document["components"]["schemas"]["RealtimeServerEvent"]["anyOf"]
            .as_array()
            .expect("GA server event union");
        assert!(
            members
                .iter()
                .any(|m| m["$ref"].as_str() == Some(reference.as_str())),
            "{name}"
        );
        assert_eq!(
            schema["properties"]["type"]["enum"],
            json!([event_type]),
            "{name}"
        );
        schema["components"] = document["components"].clone();
        jsonschema::validator_for(&schema)
            .expect("schema compiles")
            .validate(input)
            .unwrap_or_else(|e| panic!("{input}: {e}"));
        assert_nested_round_trip(input);
    }
}

// The pinned vendor example sends null before usage is available.
#[test]
fn openai_response_created_preserves_null_usage_from_the_vendor_example() {
    let input = json!({
        "type": "response.created",
        "event_id": "evt_start",
        "response": {
            "object": "realtime.response",
            "id": "resp_1",
            "status": "in_progress",
            "output": [],
            "usage": null,
            "metadata": null,
            "output_modalities": ["audio"],
            "audio": {"output": {"format": {"type": "audio/pcm", "rate": 24000}, "voice": "marin"}}
        }
    });
    assert_nested_round_trip(&input);
}

fn assert_nested_round_trip(input: &Value) {
    let frame = serde_json::to_vec(input).expect("JSON");
    let arena = Bump::new();
    let mut event = openai::read::down(&frame, &arena, format())
        .unwrap_or_else(|| panic!("modeled event: {input}"));
    match (&event.kind, input["type"].as_str().expect("type")) {
        (
            Down::Error {
                class,
                code,
                message,
                client_event_id,
            },
            "error",
        ) => {
            assert_eq!(*class, input["error"]["type"].as_str());
            assert_eq!(*code, input["error"]["code"].as_str());
            assert_eq!(
                *message,
                input["error"]["message"].as_str().expect("message")
            );
            assert_eq!(*client_event_id, input["error"]["event_id"].as_str());
        }
        (Down::RespStart { id }, "response.created") => {
            assert_eq!(*id, input["response"]["id"].as_str());
        }
        _ => panic!("inventory variant mismatch"),
    }
    event.origin.bytes = &[];
    let mut out = BytesMut::new();
    openai::write::down(&event, &mut out).expect("reconstruction");
    assert_eq!(serde_json::from_slice::<Value>(&out).expect("JSON"), *input);
}

#[test]
fn openai_nested_unknown_values_borrow_original_spans_and_typed_edits_are_written() {
    let frame = br#"{"type":"error","event_id":"server","future":{"v":1},"error":{"type":"server_error","message":"old","code":null,"event_id":null,"future":{"huge":18446744073709551616,"escaped":"\u0061"}}}"#;
    let arena = Bump::new();
    let mut event = openai::read::down(frame, &arena, format()).expect("error");
    let unknown = event
        .unmodeled
        .iter()
        .find(|m| m.name == "future" && !m.path.is_empty())
        .expect("nested unknown");
    assert_eq!(unknown.path, [PathPart::Member("error")]);
    assert_eq!(
        unknown.value.0,
        br#"{"huge":18446744073709551616,"escaped":"\u0061"}"#
    );
    assert!(frame.as_ptr_range().contains(&unknown.value.0.as_ptr()));
    assert!(unknown.value.0.as_ptr_range().end <= frame.as_ptr_range().end);
    let Down::Error { message, .. } = &mut event.kind else {
        panic!("error facts")
    };
    *message = "new";
    event.origin.bytes = &[];
    let mut out = BytesMut::new();
    openai::write::down(&event, &mut out).expect("write changed fact");
    let mut expected: Value = serde_json::from_slice(frame).expect("JSON");
    expected["error"]["message"] = json!("new");
    assert_eq!(
        serde_json::from_slice::<Value>(&out).expect("JSON"),
        expected
    );

    let frame =
        br#"{"type":"response.created","response":{"id":"old","metadata":{"future":true}}}"#;
    let mut event = openai::read::down(frame, &arena, format()).expect("response start");
    let Down::RespStart { id } = &mut event.kind else {
        panic!("response facts")
    };
    *id = Some("new");
    event.origin.bytes = &[];
    out.clear();
    openai::write::down(&event, &mut out).expect("write changed id");
    assert_eq!(
        serde_json::from_slice::<Value>(&out).expect("JSON"),
        json!({"type":"response.created","response":{"id":"new","metadata":{"future":true}}})
    );
}

#[test]
fn openai_nested_events_refuse_ambiguous_and_malformed_objects() {
    let arena = Bump::new();
    for frame in [
        br#"{"type":"error","error":{"type":"server_error","message":"a","message":"b"}}"#
            .as_slice(),
        br#"{"type":"error","error":{"type":"server_error","message":"a","future":1,"future":2}}"#,
        br#"{"type":"error","error":{"message":"a"}}"#,
        br#"{"type":"response.created","response":null}"#,
        br#"{"type":"response.created","response":{"id":"a","id":"b"}}"#,
    ] {
        assert!(
            openai::read::down(frame, &arena, format()).is_none(),
            "{frame:?}"
        );
    }
}

#[test]
fn openai_nested_typed_edits_replace_null_without_duplicate_members() {
    let arena = Bump::new();
    let frame = br#"{"type":"error","error":{"type":"server_error","message":"m","code":null,"event_id":null}}"#;
    let mut event = openai::read::down(frame, &arena, format()).expect("error");
    let Down::Error {
        code,
        client_event_id,
        ..
    } = &mut event.kind
    else {
        panic!("error facts")
    };
    *code = Some("new_code");
    *client_event_id = Some("new_client");
    event.origin.bytes = &[];
    let mut out = BytesMut::new();
    openai::write::down(&event, &mut out).expect("write changed optional facts");
    let rebuilt = openai::read::down(&out, &arena, format())
        .expect("reader refuses duplicates, so emitted members must be unique");
    let Down::Error {
        code,
        client_event_id,
        ..
    } = rebuilt.kind
    else {
        panic!("error facts")
    };
    assert_eq!(code, Some("new_code"));
    assert_eq!(client_event_id, Some("new_client"));
}

#[test]
fn empty_property_names_survive_optional_fact_reconstruction() {
    assert_nested_round_trip(
        &json!({"type":"error","error":{"type":"error","message":"old","":1}}),
    );
    assert_nested_round_trip(&json!({"type":"response.created","response":{"":2,"id":null}}));
}

#[test]
fn content_extensions_survive_item_edits_and_require_their_slot() {
    let input = json!({"type":"response.output_item.done","item":{"type":"message","id":"old","extra":3,
        "content":[{"type":"output_text","text":"hello","extra":{"a":1},"":0}]}});
    let bytes = serde_json::to_vec(&input).unwrap();
    let arena = Bump::new();
    let mut event = openai::read::down(&bytes, &arena, format()).unwrap();
    event.origin.bytes = &[];
    let Down::ItemDone(item) = &mut event.kind else {
        panic!("item facts")
    };
    item.id = Some("new");
    let mut expected = input;
    expected["item"]["id"] = json!("new");
    let mut out = BytesMut::new();
    openai::write::down(&event, &mut out).unwrap();
    assert_eq!(serde_json::from_slice::<Value>(&out).unwrap(), expected);

    let Down::ItemDone(item) = &mut event.kind else {
        panic!("item facts")
    };
    item.parts = &[];
    let before = out.clone();
    assert!(openai::write::down(&event, &mut out).is_none());
    assert_eq!(out, before);
}

/// A caller item's modeled members are facts, not extensions as well: kept as raw spans too, they
/// would be written twice.
#[test]
fn a_caller_items_modeled_members_are_not_also_extensions() {
    for input in [
        json!({"type":"conversation.item.create","item":{"type":"message","role":"user","content":[
            {"type":"input_text","text":"hello"},
            {"type":"input_audio","audio":"AAAA","transcript":"hi"},
            {"type":"input_image","image_url":"data:image/png;base64,AAAA"}
        ]}}),
        json!({"type":"conversation.item.create","item":{
            "type":"function_call_output","call_id":"c1","output":"{}"}}),
    ] {
        let frame = serde_json::to_vec(&input).expect("JSON");
        let arena = Bump::new();
        let event = openai::read::up(&frame, &arena, format())
            .unwrap_or_else(|| panic!("modeled event: {input}"));
        let raw: Vec<&str> = event.unmodeled.iter().map(|m| m.name).collect();
        assert!(raw.is_empty(), "{input}: {raw:?}");
    }
}

#[test]
fn item_edits_refuse_colliding_extension_names_atomically() {
    let bytes = br#"{"type":"response.output_item.done","item":{"type":"message","name":"native","content":[{"type":"output_text","text":"first","transcript":"native"}]}}"#;
    let arena = Bump::new();
    let mut event = openai::read::down(bytes, &arena, format()).unwrap();
    event.origin.bytes = &[];
    let parts = [event::Part::Text {
        text: "updated",
        kind: "output_audio",
    }];
    let call = [event::Part::ToolCall(event::ToolCall {
        call_id: Some("call"),
        name: Some("tool"),
        arguments: Some("{}"),
        structured_arguments: None,
        done: true,
    })];
    let mut out = BytesMut::from(b"prefix".as_slice());
    for replacement in [&parts[..], &call[..]] {
        let Down::ItemDone(item) = &mut event.kind else {
            panic!("item")
        };
        item.parts = replacement;
        assert!(openai::write::down(&event, &mut out).is_none());
        assert_eq!(&out[..], b"prefix");
    }
}

#[test]
fn extension_groups_follow_their_part_after_reordering() {
    let value = json!({"type":"response.output_item.done","item":{"type":"message",
      "content":[{"type":"output_text","text":"a","extra":1},{"type":"output_text","text":"b","extra":2}]}});
    let bytes = serde_json::to_vec(&value).unwrap();
    let arena = Bump::new();
    let mut event = openai::read::down(&bytes, &arena, format()).unwrap();
    event.origin.bytes = &[];
    let reversed = arena.alloc_slice_copy(event.unmodeled);
    reversed.reverse();
    event.unmodeled = reversed;
    let mut output = BytesMut::new();
    openai::write::down(&event, &mut output).unwrap();
    assert_eq!(serde_json::from_slice::<Value>(&output).unwrap(), value);
}
