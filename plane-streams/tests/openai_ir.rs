// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! Exercise the native reader with test-local counters for whole-frame reads.

// The shared source is included whole; this target uses part of it.
#[allow(dead_code)]
#[path = "../src/counts.rs"]
pub mod counts;
// The shared source is included whole; this target uses part of it.
#[allow(dead_code)]
#[path = "../src/codec/ir/codec/peek.rs"]
pub mod peek;
// The shared source is included whole; this target uses part of it.
#[allow(dead_code)]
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
// The shared source is included whole; this target uses part of it.
#[allow(dead_code)]
#[path = "../src/ir/event.rs"]
pub mod event;
/// The shared event model at its production path.
pub mod ir {
    pub use crate::event;
}
#[path = "../src/dialect/openai_realtime/mod.rs"]
pub mod openai;

use bumpalo::Bump;
use bytes::BytesMut;
use event::{AudioFormat, Down, Payload, Up};
use serde_json::{json, Value};

fn format() -> AudioFormat<'static> {
    AudioFormat {
        encoding: "pcm_s16le",
        rate: 24_000,
        channels: 1,
    }
}
fn fixtures() -> Value {
    serde_json::from_str(include_str!("fixtures/openai_ir_flat.json")).expect("fixture JSON")
}
fn variant_up(value: &Up<'_>) -> &'static str {
    match value {
        Up::Audio(_) => "Audio",
        Up::Clear => "Clear",
        Up::Commit => "Commit",
        Up::Cancel(_) => "Cancel",
        Up::Retrieve(_) => "Retrieve",
        Up::Delete(_) => "Delete",
        Up::Truncate { .. } => "Truncate",
        _ => "unexpected",
    }
}
fn variant_down(value: &Down<'_>) -> &'static str {
    match value {
        Down::AudioDelta { .. } => "AudioDelta",
        Down::AudioDone(_) => "AudioDone",
        Down::TextDelta { .. } => "TextDelta",
        Down::TextDone { .. } => "TextDone",
        Down::TranscriptDelta { .. } => "TranscriptDelta",
        Down::TranscriptDone { .. } => "TranscriptDone",
        Down::ToolCall { .. } => "ToolCall",
        Down::Committed { .. } => "Committed",
        Down::SpeechStarted { .. } => "SpeechStarted",
        Down::SpeechStopped { .. } => "SpeechStopped",
        _ => "unexpected",
    }
}

#[test]
fn openai_flat_fixtures_match_the_pinned_vendor_schemas() {
    let document: Value = serde_json::from_str(include_str!(
        "../../plane-streams-plugin/tests/vendor_spec/openai-realtime-schemas.json"
    ))
    .expect("vendor schemas");
    for case in fixtures().as_array().expect("cases") {
        let event = &case["event"];
        let (name, schema) = document["components"]["schemas"]
            .as_object()
            .expect("schemas")
            .iter()
            .find(|(name, schema)| {
                name.starts_with("Realtime")
                    && !name.starts_with("RealtimeBeta")
                    && name.contains(if case["side"] == "Up" {
                        "ClientEvent"
                    } else {
                        "ServerEvent"
                    })
                    && schema["properties"]["type"]["enum"][0] == event["type"]
            })
            .expect("fixture event has a GA schema");
        let mut root = schema.clone();
        root["components"] = document["components"].clone();
        jsonschema::validator_for(&root)
            .expect("schema compiles")
            .validate(event)
            .unwrap_or_else(|e| panic!("{name}: {e}"));
    }
}

#[test]
fn openai_flat_events_reconstruct_from_typed_facts_without_origin_bytes() {
    for case in fixtures().as_array().expect("cases") {
        let frame = serde_json::to_vec(&case["event"]).expect("fixture bytes");
        let arena = Bump::new();
        let mut out = BytesMut::new();
        if case["side"] == "Up" {
            let mut event =
                openai::read::up(&frame, &arena, format()).expect("modeled caller event");
            assert_eq!(
                variant_up(&event.kind),
                case["variant"].as_str().expect("variant")
            );
            event.origin.bytes = &[];
            openai::write::up(&event, &mut out).expect("reconstruct caller event");
        } else {
            let mut event =
                openai::read::down(&frame, &arena, format()).expect("modeled provider event");
            assert_eq!(
                variant_down(&event.kind),
                case["variant"].as_str().expect("variant")
            );
            if let Down::Committed { previous_id, .. } = &event.kind {
                assert_eq!(*previous_id, case["event"]["previous_item_id"].as_str());
            }
            if let Down::TranscriptDelta { input, .. } | Down::TranscriptDone { input, .. } =
                &event.kind
            {
                let ty = case["event"]["type"].as_str().expect("wire event type");
                assert_eq!(
                    *input,
                    ty.starts_with("conversation.item.input_audio_transcription."),
                    "{ty}"
                );
            }
            event.origin.bytes = &[];
            openai::write::down(&event, &mut out).expect("reconstruct provider event");
        }
        assert_eq!(
            serde_json::from_slice::<Value>(&out).expect("written JSON"),
            case["event"]
        );
    }
}

#[test]
fn openai_writer_uses_changed_hook_facts_and_borrowed_unknown_spans() {
    let frame = br#"  {"type":"response.output_text.delta","event_id":"e","response_id":"r","item_id":"i","output_index":0,"content_index":1,"delta":"a\nb","future":{"huge":18446744073709551616,"escaped":"\u0061"}} "#;
    let arena = Bump::new();
    let mut event = openai::read::down(frame, &arena, format()).expect("read text delta");
    let Down::TextDelta { text, position } = &mut event.kind else {
        panic!("text fact");
    };
    assert_eq!(
        *position,
        event::Position {
            response_id: Some("r"),
            item_id: Some("i"),
            output_index: Some(0),
            content_index: Some(1),
        }
    );
    assert_eq!(*text, "a\nb");
    *text = "changed";
    let raw = event
        .unmodeled
        .iter()
        .find(|m| m.name == "future")
        .expect("unknown member");
    assert_eq!(
        raw.value.0,
        br#"{"huge":18446744073709551616,"escaped":"\u0061"}"#
    );
    assert!(raw.value.0.as_ptr() >= frame.as_ptr());
    assert!(raw.value.0.as_ptr_range().end <= frame.as_ptr_range().end);
    event.origin.bytes = &[];
    let mut out = BytesMut::new();
    openai::write::down(&event, &mut out).expect("write changed text");
    let mut expected: Value = serde_json::from_slice(frame).expect("JSON");
    expected["delta"] = json!("changed");
    assert_eq!(
        serde_json::from_slice::<Value>(&out).expect("JSON"),
        expected
    );
}

#[test]
fn openai_audio_and_tool_hooks_expose_negotiated_format_and_arguments() {
    let arena = Bump::new();
    let before = counts::get(&counts::LITE_READS);
    let event = openai::read::up(
        br#"{"type":"input_audio_buffer.append","audio":"AQID"}"#,
        &arena,
        format(),
    )
    .expect("audio");
    let Up::Audio(chunk) = event.kind else {
        panic!("audio fact");
    };
    assert_eq!(counts::get(&counts::LITE_READS) - before, 1);
    assert_eq!(chunk.format, format());
    assert_eq!(chunk.payload, Payload::Base64("AQID"));
    let event = openai::read::down(br#"{"type":"response.function_call_arguments.done","call_id":"c","name":"weather","arguments":"{\"city\":\"Paris\"}"}"#, &arena, format()).expect("tool args");
    let Down::ToolCall { call, .. } = event.kind else {
        panic!("tool fact");
    };
    assert_eq!(call.name, Some("weather"));
    assert_eq!(call.arguments, Some("{\"city\":\"Paris\"}"));
    assert!(call.done);
}

#[test]
fn a_present_cancel_target_must_be_a_string() {
    let arena = Bump::new();
    for target in [Value::Null, json!(1), json!({})] {
        let frame =
            serde_json::to_vec(&json!({"type":"response.cancel","response_id":target})).unwrap();
        assert!(openai::read::up(&frame, &arena, format()).is_none());
    }
    let default = openai::read::up(br#"{"type":"response.cancel"}"#, &arena, format()).unwrap();
    assert!(matches!(default.kind, Up::Cancel(None)));
    let targeted = openai::read::up(
        br#"{"type":"response.cancel","response_id":"r1"}"#,
        &arena,
        format(),
    )
    .unwrap();
    assert!(matches!(targeted.kind, Up::Cancel(Some("r1"))));
}

#[test]
fn openai_unknown_types_and_duplicate_members_are_refused() {
    let arena = Bump::new();
    assert!(openai::read::up(br#"{"type":"future.event"}"#, &arena, format()).is_none());
    assert!(openai::read::up(
        br#"{"type":"input_audio_buffer.commit","type":"input_audio_buffer.clear"}"#,
        &arena,
        format()
    )
    .is_none());
    assert!(openai::read::down(
        br#"{"type":"response.output_text.delta","delta":"a","delta":"b"}"#,
        &arena,
        format()
    )
    .is_none());
}

#[test]
fn openai_audio_writers_refuse_foreign_formats_without_partial_output() {
    let arena = Bump::new();
    let mut event = openai::read::up(
        br#"{"type":"input_audio_buffer.append","audio":"AQID"}"#,
        &arena,
        AudioFormat {
            encoding: "g711_ulaw",
            rate: 8_000,
            channels: 1,
        },
    )
    .expect("negotiated G711");
    event.origin.bytes = &[];
    let mut out = BytesMut::new();
    openai::write::up(&event, &mut out).expect("G711 is an OpenAI format");
    assert_eq!(
        serde_json::from_slice::<Value>(&out).expect("JSON"),
        json!({"type":"input_audio_buffer.append", "audio":"AQID"})
    );
    let Up::Audio(chunk) = &mut event.kind else {
        panic!("audio fact");
    };
    chunk.format.rate = 16_000;
    out.clear();
    out.extend_from_slice(b"prefix");
    assert_eq!(openai::write::up(&event, &mut out), None);
    assert_eq!(out.as_ref(), b"prefix");
}

#[test]
fn openai_native_exceptions_are_exactly_the_checked_in_list() {
    for line in include_str!("../src/ir/events.tsv").lines() {
        let fields: Vec<_> = line.split('\t').collect();
        if fields.first() == Some(&"openai_realtime") && fields[3] == "Native" {
            let frame = serde_json::to_vec(&json!({"type":fields[2]})).expect("JSON");
            let arena = Bump::new();
            if fields[1] == "Up" {
                let event =
                    openai::read::up(&frame, &arena, format()).expect("listed native caller event");
                let Up::Native(kind) = event.kind else {
                    panic!("explicit native event");
                };
                assert_eq!(kind, fields[2]);
            } else {
                let event = openai::read::down(&frame, &arena, format())
                    .expect("listed native provider event");
                let Down::Native(kind) = event.kind else {
                    panic!("explicit native event");
                };
                assert_eq!(kind, fields[2]);
            }
        }
    }
}

#[test]
fn output_gate_reads_complete_text_and_transcript_items() {
    for kind in ["response.output_item.added", "response.output_item.done"] {
        let frame = serde_json::to_vec(&json!({
            "type":kind,"response_id":"r1","output_index":0,
            "item":{"id":"i1","type":"message","role":"assistant","content":[
                {"type":"output_text","text":"complete answer"},
                {"type":"output_audio","transcript":"complete transcript"}
            ]}
        }))
        .expect("JSON");
        let arena = Bump::new();
        let event = openai::read::down(&frame, &arena, format()).expect("output item facts");
        let item = match (kind, event.kind) {
            ("response.output_item.added", Down::ItemAdded(item)) => item,
            ("response.output_item.done", Down::ItemDone(item)) => item,
            other => panic!("item boundary: {other:?}"),
        };
        assert_eq!(item.id, Some("i1"));
        assert_eq!(item.role, Some("assistant"));
        assert_eq!(item.parts.len(), 2);
        let event::Part::Text { text, kind } = item.parts[0] else {
            panic!("text fact")
        };
        assert_eq!((text, kind), ("complete answer", "output_text"));
        let start = frame.as_ptr() as usize;
        assert!((start..start + frame.len()).contains(&(text.as_ptr() as usize)));
        let event::Part::Text { text, kind } = item.parts[1] else {
            panic!("transcript fact")
        };
        assert_eq!((text, kind), ("complete transcript", "output_audio"));
    }
}

#[test]
fn output_gate_reads_whole_tool_name_and_arguments_at_item_completion() {
    let frame = br#"{"type":"response.output_item.done","item":{"id":"i2","type":"function_call","call_id":"c2","name":"transfer","arguments":"{\"amount\":123}"}}"#;
    let arena = Bump::new();
    let event = openai::read::down(frame, &arena, format()).expect("whole tool item");
    let Down::ItemDone(item) = event.kind else {
        panic!("completed item")
    };
    assert_eq!(item.parts.len(), 1);
    let event::Part::ToolCall(call) = &item.parts[0] else {
        panic!("tool fact")
    };
    assert_eq!(call.call_id, Some("c2"));
    assert_eq!(call.name, Some("transfer"));
    assert_eq!(call.arguments, Some("{\"amount\":123}"));
    assert!(call.done);
    assert_eq!(call.structured_arguments, None);
}

#[test]
fn output_gate_never_reads_partial_or_ambiguous_items_as_complete() {
    for frame in [
        br#"{"type":"response.output_item.done","item":{"type":"function_call","call_id":"c","name":"f"}}"#.as_slice(),
        br#"{"type":"response.output_item.done","item":{"type":"function_call","call_id":"c","name":"f","name":"g","arguments":"{}"}}"#,
        br#"{"type":"response.output_item.done","item":{"type":"message","content":[{"type":"output_audio"}]}}"#,
        br#"{"type":"response.output_item.done","item":{"type":"message","content":[{"type":"output_text","text":"safe","text":"hidden"}]}}"#,
        br#"{"type":"response.output_item.done","item":{"type":"message","content":[{"type":"future_content","text":"hidden"}]}}"#,
    ] {
        let arena = Bump::new();
        assert_eq!(openai::read::down(frame, &arena, format()).map(|_| ()), None);
    }
}

#[test]
fn output_gate_item_facts_reconstruct_with_nested_extensions() {
    for item in [
        json!({"id":"t","type":"function_call","call_id":"c","name":"f","arguments":"{}","status":"completed","extension":{"x":1}}),
        json!({"id":"m","type":"message","role":"assistant","status":"completed","content":[
            {"type":"output_text","text":"answer","annotations":[{"x":1}]},
            {"type":"audio","transcript":"spoken","extension":true},
            {"type":"refusal","refusal":"refused"}
        ]}),
    ] {
        let value = json!({"type":"response.output_item.done","response_id":"r","output_index":1,"item":item});
        let frame = serde_json::to_vec(&value).expect("JSON");
        let arena = Bump::new();
        let mut event = openai::read::down(&frame, &arena, format()).expect("item facts");
        event.origin.bytes = &[];
        let mut out = BytesMut::new();
        openai::write::down(&event, &mut out).expect("reconstruct from facts");
        assert_eq!(serde_json::from_slice::<Value>(&out).expect("JSON"), value);
    }
}

#[test]
fn exact_decimal_positions_survive_reconstruction() {
    let frame = br#"{"type":"response.output_text.delta","response_id":"r","item_id":"i","output_index":1.0,"content_index":90071992547409930e-1,"delta":"a"}"#;
    let arena = Bump::new();
    let mut event = openai::read::down(frame, &arena, format()).unwrap();
    event.origin.bytes = &[];
    let mut out = BytesMut::new();
    openai::write::down(&event, &mut out).unwrap();
    let value = serde_json::from_slice::<Value>(&out).unwrap();
    assert_eq!(value["output_index"], 1);
    assert_eq!(value["content_index"], 9_007_199_254_740_993u64);
}

#[test]
fn replacing_a_null_predecessor_emits_only_the_typed_field() {
    let frame =
        br#"{"type":"input_audio_buffer.committed","item_id":"item","previous_item_id":null}"#;
    let arena = Bump::new();
    let mut event = openai::read::down(frame, &arena, format()).unwrap();
    event.origin.bytes = &[];
    let Down::Committed { previous_id, .. } = &mut event.kind else {
        panic!("committed")
    };
    *previous_id = Some("old");
    let mut out = BytesMut::new();
    openai::write::down(&event, &mut out).unwrap();
    let reconstructed = openai::read::down(&out, &arena, format()).expect("unique root names");
    assert!(matches!(
        reconstructed.kind,
        Down::Committed {
            previous_id: Some("old"),
            ..
        }
    ));
}
