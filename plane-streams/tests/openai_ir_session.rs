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
        let frame = serde_json::to_vec(input).expect("JSON");
        let arena = Bump::new();
        let mut out = BytesMut::new();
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
        assert_eq!(serde_json::from_slice::<Value>(&out).expect("JSON"), *input);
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
