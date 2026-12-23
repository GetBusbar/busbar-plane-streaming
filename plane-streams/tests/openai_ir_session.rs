// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! Exercise the private stacked modules without exporting them from the library.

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
use event::{AudioFormat, Down, Field, RawJson, Up};
use serde_json::{json, Value};

fn pcm() -> AudioFormat<'static> {
    AudioFormat {
        encoding: "pcm_s16le",
        rate: 24_000,
        channels: 1,
    }
}

#[test]
fn ga_sessions_reconstruct_without_origin_bytes() {
    let document: Value = serde_json::from_str(include_str!(
        "../../plane-streams-plugin/tests/vendor_spec/openai-realtime-schemas.json"
    ))
    .expect("vendor schemas");
    let cases: Value =
        serde_json::from_str(include_str!("fixtures/openai_ir_session.json")).expect("fixtures");
    for case in cases.as_array().expect("cases") {
        let input = &case["event"];
        let mut schema = document["components"]["schemas"]
            [case["schema"].as_str().expect("schema name")]
        .clone();
        schema["components"] = document["components"].clone();
        jsonschema::validator_for(&schema)
            .expect("schema compiles")
            .validate(input)
            .expect("schema-valid fixture");
        assert_reconstruction(input);
    }
}

fn assert_reconstruction(input: &Value) {
    let frame = serde_json::to_vec(input).expect("JSON");
    let arena = Bump::new();
    let mut out = BytesMut::new();
    let before = counts::get(&counts::LITE_READS);
    if input["type"] == "session.update" {
        let mut event = openai::read::up(&frame, &arena, pcm()).expect("caller patch");
        assert!(matches!(event.kind, Up::Configure(_)));
        event.origin.bytes = &[];
        openai::write::up(&event, &mut out).expect("write Configure");
    } else {
        let mut event = openai::read::down(&frame, &arena, pcm()).expect("session echo");
        assert!(matches!(event.kind, Down::Ready(_)));
        event.origin.bytes = &[];
        openai::write::down(&event, &mut out).expect("write Ready");
    }
    assert_eq!(counts::get(&counts::LITE_READS) - before, 1);
    assert_eq!(serde_json::from_slice::<Value>(&out).expect("JSON"), *input);
}

#[test]
fn voice_conformance_sessions_reconstruct_from_the_patch() {
    for frame in [
        include_str!("../../testing/voice-conformance/fixtures/openai/session.update.json"),
        include_str!(
            "../../testing/voice-conformance/fixtures/openai/session.update.ga_nested.json"
        ),
        include_str!(
            "../../testing/voice-conformance/fixtures/openai/session.update.semantic_vad.json"
        ),
        include_str!("../../testing/voice-conformance/fixtures/openai/session.created.json"),
    ] {
        assert_reconstruction(&serde_json::from_str(frame).expect("conformance fixture"));
    }
}

#[test]
fn ready_writes_edits_to_absent_null_and_value_settings() {
    let frame = br#"{"type":"session.updated","event_id":"e","session":{"type":"realtime","object":"realtime.session","id":"s","audio":{"input":{"turn_detection":null}},"tools":[],"instructions":"old"}}"#;
    let arena = Bump::new();
    let mut event = openai::read::down(frame, &arena, pcm()).expect("Ready");
    let Down::Ready(patch) = &mut event.kind else {
        panic!("Ready")
    };
    assert_eq!(patch.model, Field::Absent);
    assert_eq!(patch.turn_detection, Field::Null);
    assert_eq!(patch.instructions, Field::Value("old"));
    assert!(matches!(patch.tools, Field::Value([])));
    patch.turn_detection = Field::Value(RawJson(br#"{"type":"server_vad"}"#));
    patch.output_audio = Field::Value(pcm());
    patch.instructions = Field::Absent;
    patch.voice = Field::Value("alloy");
    patch.tools = Field::Null;
    event.origin.bytes = &[];
    let mut out = BytesMut::new();
    openai::write::down(&event, &mut out).expect("write changes");
    assert_eq!(
        serde_json::from_slice::<Value>(&out).expect("JSON")["session"],
        json!({
            "type":"realtime","object":"realtime.session","id":"s","audio":{
                "input":{"turn_detection":{"type":"server_vad"}},
                "output":{"voice":"alloy","format":{"type":"audio/pcm","rate":24000}}
            },"tools":null
        })
    );
}

#[test]
fn configure_exposes_lock_facts_and_borrows_tool_schemas_and_extensions() {
    use event::{
        PathPart::{Index, Member},
        Tool, ToolDeclaration,
    };

    let frame = br#"{
        "type":"session.update","event_id":"e","session":{
            "type":"realtime","model":"gpt-realtime","instructions":"call lookup",
            "output_modalities":["audio"],"audio":{
                "input":{"format":{"type":"audio/pcm","rate":24000,"ext":{"unit":"sample"}},
                         "turn_detection":{"type":"semantic_vad"}},
                "output":{"voice":{"id":"voice_one"},"format":{"type":"audio/pcma"}}
            },
            "tools":[{"type":"function","name":"lookup","description":"Lookup",
                "parameters":{ "type":"object", "title":"\u0041" },
                "extension":{"large":18446744073709551616,"text":"\u0061"}},
                {"type":"mcp","server_label":"docs","server_url":"https://example.org/mcp"}],
            "tool_choice":{"type":"function","name":"lookup"},"max_output_tokens":"inf"
        }}"#;
    let arena = Bump::new();
    let mut event = openai::read::up(frame, &arena, pcm()).expect("Configure");
    let Up::Configure(patch) = &mut event.kind else {
        panic!("Configure")
    };
    assert_eq!(patch.model, Field::Value("gpt-realtime"));
    assert_eq!(patch.instructions, Field::Value("call lookup"));
    assert_eq!(patch.modalities, Field::Value(["audio"].as_slice()));
    assert_eq!(patch.input_audio, Field::Value(pcm()));
    assert_eq!(
        patch.output_audio,
        Field::Value(AudioFormat {
            encoding: "g711_alaw",
            rate: 8_000,
            channels: 1
        })
    );
    assert_eq!(patch.voice, Field::Value("voice_one"));
    assert_eq!(
        patch.turn_detection,
        Field::Value(RawJson(br#"{"type":"semantic_vad"}"#))
    );
    assert_eq!(
        patch.tool_choice,
        Field::Value(RawJson(br#"{"type":"function","name":"lookup"}"#))
    );
    assert_eq!(patch.max_output_tokens, Field::Value(RawJson(br#""inf""#)));
    let Field::Value([ToolDeclaration::Function(tool), ToolDeclaration::Native(server)]) =
        patch.tools
    else {
        panic!("function and MCP declarations")
    };
    assert_eq!(tool.name, "lookup");
    assert_eq!(tool.description, Some("Lookup"));
    let schema = tool.parameters.expect("schema").0;
    assert_eq!(schema, br#"{ "type":"object", "title":"\u0041" }"#);
    for bytes in [schema, tool.name.as_bytes(), server.0] {
        assert!(frame.as_ptr_range().contains(&bytes.as_ptr()));
        assert!(bytes.as_ptr_range().end <= frame.as_ptr_range().end);
    }
    for member in event.unmodeled {
        assert!(frame.as_ptr_range().contains(&member.value.0.as_ptr()));
        assert!(member.value.0.as_ptr_range().end <= frame.as_ptr_range().end);
    }
    let extension = event
        .unmodeled
        .iter()
        .find(|m| m.name == "extension")
        .expect("tool extension");
    assert_eq!(
        extension.path,
        [Member("session"), Member("tools"), Index(0)]
    );
    assert_eq!(
        extension.value.0,
        br#"{"large":18446744073709551616,"text":"\u0061"}"#
    );

    let replacement = Tool {
        name: "search",
        description: Some("Search"),
        parameters: Some(RawJson(br#"{"type":"number"}"#)),
        source_path: tool.source_path,
    };
    patch.tools = Field::Value(arena.alloc([
        ToolDeclaration::Native(*server),
        ToolDeclaration::Function(replacement),
    ]));
    patch.input_audio = patch.output_audio;
    patch.output_audio = Field::Value(pcm());
    patch.voice = Field::Value("voice_two");
    patch.instructions = Field::Null;
    patch.tool_choice = Field::Value(RawJson(br#""required""#));
    patch.max_output_tokens = Field::Value(RawJson(b"42"));
    event.origin.bytes = &[];
    let mut out = BytesMut::new();
    openai::write::up(&event, &mut out).expect("write edited lock");
    assert!(out
        .windows(extension.value.0.len())
        .any(|s| s == extension.value.0));
    let rebuilt = openai::read::up(&out, &arena, pcm()).expect("unique reconstructed members");
    let Up::Configure(edited) = rebuilt.kind else {
        panic!("Configure")
    };
    assert_eq!(edited.instructions, Field::Null);
    let value: Value = serde_json::from_slice(&out).expect("JSON");
    let session = &value["session"];
    assert_eq!(
        session["audio"]["input"]["format"],
        json!({"type":"audio/pcma","ext":{"unit":"sample"}})
    );
    assert_eq!(
        session["audio"]["output"],
        json!({"format":{"type":"audio/pcm","rate":24000},"voice":{"id":"voice_two"}})
    );
    assert_eq!(session["tool_choice"], "required");
    assert_eq!(session["max_output_tokens"], 42);
    assert_eq!(session["tools"][0]["type"], "mcp");
    assert_eq!(session["tools"][1]["name"], "search");
    assert_eq!(session["tools"][1]["description"], "Search");
    assert_eq!(session["tools"][1]["parameters"], json!({"type":"number"}));
    assert!(session["tools"][1].get("extension").is_some());
}

#[test]
fn null_and_absent_are_distinct_for_every_patch_setting() {
    for (session, null) in [
        (json!({"type":"realtime"}), false),
        (
            json!({"type":"realtime","model":null,"instructions":null,"output_modalities":null,
            "audio":{"input":{"format":null,"turn_detection":null},"output":{"format":null,"voice":null}},
            "tools":null,"tool_choice":null,"max_output_tokens":null}),
            true,
        ),
    ] {
        let frame =
            serde_json::to_vec(&json!({"type":"session.update","session":session})).expect("JSON");
        let arena = Bump::new();
        let mut event = openai::read::up(&frame, &arena, pcm()).expect("Configure");
        let Up::Configure(patch) = &event.kind else {
            panic!("Configure")
        };
        fn check<T>(field: &Field<T>, null: bool) {
            assert!(matches!(
                (field, null),
                (Field::Absent, false) | (Field::Null, true)
            ));
        }
        check(&patch.model, null);
        check(&patch.instructions, null);
        check(&patch.modalities, null);
        check(&patch.voice, null);
        check(&patch.input_audio, null);
        check(&patch.output_audio, null);
        check(&patch.turn_detection, null);
        check(&patch.tools, null);
        check(&patch.tool_choice, null);
        check(&patch.max_output_tokens, null);
        event.origin.bytes = &[];
        let mut out = BytesMut::new();
        openai::write::up(&event, &mut out).expect("write patch");
        assert_eq!(
            serde_json::from_slice::<Value>(&out).expect("JSON")["session"],
            session
        );
    }
}

#[test]
fn malformed_and_ambiguous_session_members_are_refused() {
    for session in [
        "null",
        r#"{"instructions":[]}"#,
        r#"{"model":"a","model":"b"}"#,
        r#"{"audio":{"input":{},"input":{}}}"#,
        r#"{"audio":{"output":{"format":"pcm16"}}}"#,
        r#"{"audio":{"output":{"format":{"type":"audio/pcm","type":"audio/pcmu"}}}}"#,
        r#"{"audio":{"output":{"voice":{"id":"a","id":"b"}}}}"#,
        r#"{"tools":[{"type":"function","name":"a","name":"b"}]}"#,
        r#"{"tools":[{"type":"mcp","server_label":"a","server_label":"b"}]}"#,
        r#"{"tools":{}}"#,
        r#"{"output_modalities":["audio",42]}"#,
    ] {
        let frame = format!(r#"{{"type":"session.update","session":{session}}}"#);
        assert!(
            openai::read::up(frame.as_bytes(), &Bump::new(), pcm()).is_none(),
            "{session}"
        );
    }
}

/// A format outside the model is an extension like any other: the rest of the session is read.
#[test]
fn an_unsupported_session_format_is_kept_as_an_extension() {
    let arena = Bump::new();
    let event = openai::read::up(
        br#"{"type":"session.update","session":{"instructions":"hi","audio":{"output":{"format":{"type":"audio/pcm","rate":16000}}}}}"#,
        &arena,
        pcm(),
    )
    .expect("Configure");
    let Up::Configure(patch) = &event.kind else {
        panic!("Configure")
    };
    assert_eq!(patch.instructions, Field::Value("hi"));
    assert_eq!(patch.output_audio, Field::Absent);
    let kept: Vec<_> = event
        .unmodeled
        .iter()
        .map(|m| (m.name, m.value.0))
        .collect();
    assert_eq!(
        kept,
        [("format", &br#"{"type":"audio/pcm","rate":16000}"#[..])]
    );
}

#[test]
fn unrepresentable_session_format_leaves_the_output_buffer_intact() {
    let arena = Bump::new();
    let mut event = openai::read::up(
        br#"{"type":"session.update","session":{"type":"realtime"}}"#,
        &arena,
        pcm(),
    )
    .expect("Configure");
    let Up::Configure(patch) = &mut event.kind else {
        panic!("Configure")
    };
    patch.output_audio = Field::Value(AudioFormat {
        rate: 16_000,
        ..pcm()
    });
    event.origin.bytes = &[];
    let mut out = BytesMut::from(&b"prefix"[..]);
    assert!(openai::write::up(&event, &mut out).is_none());
    assert_eq!(out.as_ref(), b"prefix");
}

#[test]
fn native_tool_member_uniqueness_handles_many_keys_and_rejects_duplicates() {
    let arena = Bump::new();
    let mut tool = String::from(r#"{"type":"mcp""#);
    for i in 0..200 {
        tool.push_str(&format!(r#","k{i}":{i}"#));
    }
    let valid = format!(
        r#"{{"type":"session.update","session":{{"type":"realtime","tools":[{tool}}}]}}}}"#
    );
    let event = openai::read::up(valid.as_bytes(), &arena, pcm()).expect("unique native tool");
    let Up::Configure(patch) = event.kind else {
        panic!("Configure");
    };
    assert!(matches!(
        patch.tools,
        Field::Value([event::ToolDeclaration::Native(_)])
    ));

    let dup = format!(
        r#"{{"type":"session.update","session":{{"type":"realtime","tools":[{tool},"k42":999}}]}}}}"#
    );
    assert!(openai::read::up(dup.as_bytes(), &arena, pcm()).is_none());
}
