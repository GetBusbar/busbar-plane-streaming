// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

// Compile the stacked dialect with its real borrowed arena and event model until
// S0-PUMP supplies the production module declarations.
pub mod counts {
    use std::cell::Cell;
    thread_local! {
        pub static HEAD_READS: Cell<usize> = const { Cell::new(0) };
        pub static LITE_READS: Cell<usize> = const { Cell::new(0) };
        pub static BASE64_LENS: Cell<usize> = const { Cell::new(0) };
        pub static BLOB_LENS: Cell<usize> = const { Cell::new(0) };
    }
    pub fn bump(counter: &'static std::thread::LocalKey<Cell<usize>>) {
        counter.with(|value| value.set(value.get() + 1));
    }
}
#[path = "../src/codec/ir/media.rs"]
pub mod media;
#[path = "../src/codec/ir/codec/peek.rs"]
pub mod peek;
#[path = "../src/codec/ir/usage.rs"]
pub mod usage;
pub mod codec {
    pub mod ir {
        pub use crate::{media, usage};
        pub mod codec {
            pub use crate::peek;
        }
    }
}
#[path = "../src/ir/event.rs"]
pub mod event;
pub mod ir {
    pub use crate::event;
}
#[path = "../src/dialect/gemini_live/mod.rs"]
pub mod gemini_live;

use bumpalo::Bump;
use event::{Down, Up};
use serde_json::{json, Value};

fn roundtrip(value: &Value, up: bool) {
    let bytes = serde_json::to_vec(value).unwrap();
    let arena = Bump::new();
    let mut output = bytes::BytesMut::new();
    if up {
        let mut frame = gemini_live::read::up(&bytes, &arena).expect("modeled caller frame");
        frame.event.origin.bytes = &[];
        gemini_live::write::up(&frame, &mut output).unwrap();
    } else {
        let mut frame = gemini_live::read::down(&bytes, &arena).expect("modeled server frame");
        frame.event.origin.bytes = &[];
        gemini_live::write::down(&frame, &mut output).unwrap();
    }
    assert_eq!(serde_json::from_slice::<Value>(&output).unwrap(), *value);
}

#[test]
fn gemini_corpus_reconstructs_without_origin() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../testing/voice-conformance/fixtures/gemini");
    for file in std::fs::read_dir(dir).unwrap() {
        let path = file.unwrap().path();
        if path.extension().is_some_and(|ext| ext == "json") {
            let value: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            let up = ["setup", "clientContent", "realtimeInput", "toolResponse"]
                .iter()
                .any(|key| value.get(key).is_some());
            roundtrip(&value, up);
        }
    }
    let session: Value = serde_json::from_str(include_str!(
        "../../plane-streams-plugin/tests/vendor_spec/xdialect/cases/session.json"
    ))
    .unwrap();
    for frame in session["upstream"]["gemini_live"]["whole"]["session"]
        .as_array()
        .expect("Gemini provider transcript")
    {
        if let Some(send) = frame.get("send") {
            roundtrip(send, false);
        }
    }
}

#[test]
fn gemini_coexisting_fields_and_parts_are_ordered_borrowed_facts() {
    let bytes = br#"{"serverContent":{"modelTurn":{"role":"model","parts":[{"text":"hello"},{"inlineData":{"mimeType":"audio/pcm;rate=24000","data":"AAA="}},{"functionCall":{"id":"c","name":"weather","args":{"city":"Paris"}}}]},"inputTranscription":{"text":"heard"},"outputTranscription":{"text":"said"},"generationComplete":true,"turnComplete":true},"usageMetadata":{"promptTokenCount":5,"responseTokenCount":2},"voiceActivity":{"type":"ACTIVITY_END"},"future":{"escaped":"a\\b"}}"#;
    let arena = Bump::new();
    let frame = gemini_live::read::down(bytes, &arena).unwrap();
    let Down::Batch(events) = frame.event.kind else {
        panic!("batch")
    };
    assert!(matches!(&events[0], Down::ItemAdded(item) if item.parts.len() == 3));
    assert!(matches!(
        &events[1],
        Down::TranscriptDelta {
            text: "heard",
            input: true,
            ..
        }
    ));
    assert!(matches!(
        &events[2],
        Down::TranscriptDelta {
            text: "said",
            input: false,
            ..
        }
    ));
    assert!(matches!(events[3], Down::GenerationComplete));
    assert!(matches!(events[4], Down::TurnComplete));
    assert!(matches!(events[5], Down::Usage(u) if u.text_in == 5 && u.text_out == 2));
    assert!(matches!(events[6], Down::SpeechStopped { .. }));
    roundtrip(&serde_json::from_slice::<Value>(bytes).unwrap(), false);
}

#[test]
fn gemini_writer_uses_ir_facts_and_refuses_foreign_audio() {
    let arena = Bump::new();
    let mut frame = gemini_live::read::up(br#"{"realtimeInput":{"text":"before","audio":{"mimeType":"audio/pcm;rate=16000","data":"AAA="},"future":7}}"#, &arena).unwrap();
    frame.event.origin.bytes = &[];
    frame.event.kind = Up::Batch(arena.alloc_slice_fill_iter([
        Up::Text("after"),
        Up::Audio(event::Chunk {
            format: event::AudioFormat {
                encoding: "pcm_s16le",
                rate: 16000,
                channels: 1,
            },
            payload: event::Payload::Base64("BBB="),
        }),
    ]));
    let mut output = bytes::BytesMut::new();
    gemini_live::write::up(&frame, &mut output).unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&output).unwrap(),
        json!({"realtimeInput":{"text":"after","audio":{"mimeType":"audio/pcm;rate=16000","data":"BBB="},"future":7}})
    );
    frame.event.kind = Up::Batch(arena.alloc_slice_fill_iter([
        Up::Text("after"),
        Up::Audio(event::Chunk {
            format: event::AudioFormat {
                encoding: "g711_ulaw",
                rate: 8000,
                channels: 1,
            },
            payload: event::Payload::Base64("BBB="),
        }),
    ]));
    let original = output.to_vec();
    assert!(gemini_live::write::up(&frame, &mut output).is_err());
    assert_eq!(output.as_ref(), original.as_slice());
}

#[test]
fn unmodeled_array_elements_retain_their_positions() {
    use event::PathPart::{Index, Member};
    let arena = Bump::new();
    let frame = gemini_live::read::down(
        br#"{"serverContent":{"modelTurn":{"parts":[{"text":"heard"},{"future":2},{"future":3}]}}}"#,
        &arena,
    ).unwrap();
    for (index, raw) in [
        (1, br#"{"future":2}"#.as_slice()),
        (2, br#"{"future":3}"#.as_slice()),
    ] {
        let path = [
            Member("serverContent"),
            Member("modelTurn"),
            Member("parts"),
            Index(index),
        ];
        assert!(frame
            .event
            .unmodeled
            .iter()
            .any(|member| member.path == path && member.name.is_empty() && member.value.0 == raw));
    }
}

#[test]
fn repeated_nested_fields_project_the_last_value() {
    let arena = Bump::new();
    let frame = gemini_live::read::down(br#"{"goAway":{"timeLeft":"8s","timeLeft":"2s"}}"#, &arena)
        .unwrap();
    let Down::Batch(events) = frame.event.kind else {
        panic!("batch")
    };
    assert!(matches!(events, [Down::GoAway { time_left: "2s" }]));
}

#[test]
fn gemini_reference_messages_reconstruct() {
    for value in [
        json!({"realtimeInput":{"activityStart":{},"activityEnd":{},"audioStreamEnd":true,"video":{"mimeType":"image/jpeg","data":"AA=="},"mediaResolution":"MEDIA_RESOLUTION_LOW","text":"hi"}}),
        json!({"clientContent":{"turns":[{"role":"user","parts":[{"text":"hello"},{"functionResponse":{"id":"c","name":"f","response":{"ok":true}}}]}],"turnComplete":false}}),
        json!({"toolResponse":{"functionResponses":[{"id":"c","name":"f","response":{"ok":true},"future":null},{"id":"d","name":"g","response":{}}]}}),
        json!({"setup":{"model":"models/gemini-live","systemInstruction":{"parts":[{"text":"first"},{"text":"second"}]},"generationConfig":{"responseModalities":["AUDIO"],"maxOutputTokens":200}}}),
    ] {
        roundtrip(&value, true);
    }
    for value in [
        json!({"serverContent":{"interimInputTranscription":{"text":"h","finished":false},"interrupted":true,"groundingMetadata":{},"urlContextMetadata":{},"waitingForInput":true,"interactionStatus":"INTERACTION_STATUS_UNSPECIFIED"}}),
        json!({"toolCall":{"functionCalls":[{"id":"a","name":"f","args":{}},{"id":"b","name":"g","args":{"x":[1,null]}}]},"usageMetadata":{"promptTokenCount":1,"responseTokenCount":2}}),
        json!({"toolCallCancellation":{"ids":["a","b"]}}),
        json!({"voiceActivity":{"type":"ACTIVITY_START","audioOffset":"0.250s"}}),
        json!({"goAway":{"timeLeft":"5s"}}),
        json!({"setupComplete":{}}),
    ] {
        roundtrip(&value, false);
    }
}

#[test]
fn gemini_pcm_rate_uses_mime_parameters_and_tracks_converted_audio() {
    let arena = Bump::new();
    let mime = r#"Audio/PCM; profile="voice;rate=48000;with\"quote"; RATE = "24000";rate=24000"#;
    let source = json!({"realtimeInput":{"audio":{"mimeType":mime,"data":"AA=="}}});
    roundtrip(&source, true);
    let bytes = serde_json::to_vec(&source).unwrap();
    let mut frame = gemini_live::read::up(&bytes, &arena).unwrap();
    let Up::Batch([Up::Audio(original)]) = &frame.event.kind else {
        panic!("expected one PCM chunk");
    };
    assert_eq!(original.format.rate, 24000);
    let mut converted = *original;
    converted.format.rate = 16000;
    converted.payload = event::Payload::Base64("AQ==");
    frame.event.kind = Up::Batch(arena.alloc_slice_fill_iter([Up::Audio(converted)]));
    frame.event.origin.bytes = &[];
    let mut output = bytes::BytesMut::new();
    gemini_live::write::up(&frame, &mut output).unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&output).unwrap(),
        json!({"realtimeInput":{"audio":{"mimeType":r#"Audio/PCM; profile="voice;rate=48000;with\"quote";rate=16000"#,"data":"AQ=="}}})
    );

    for mime in [
        r#"audio/pcm;profile="unterminated;rate=24000"#,
        "audio/pcm;rate=16000;RATE=24000",
        "audio/opus",
        "audio/pcm;rate=0",
    ] {
        let blob = json!({"mimeType":mime,"data":"AA=="});
        for frame in [
            json!({"realtimeInput":{"mediaChunks":[&blob]}}),
            json!({"clientContent":{"turns":[{"parts":[{"inlineData":&blob}]}]}}),
        ] {
            let bytes = serde_json::to_vec(&frame).unwrap();
            assert!(gemini_live::read::up(&bytes, &arena).is_none(), "{mime}");
        }
    }
}

#[test]
fn gemini_non_audio_blobs_write_the_modeled_type_and_payload() {
    let arena = Bump::new();
    let blob = json!({"mimeType":"image/jpeg","data":"AA==","future":7});
    let changed = event::Blob {
        mime_type: "image/png",
        payload: Some(event::Payload::Base64("AQ==")),
        uri: None,
    };
    let expected = json!({"mimeType":"image/png","data":"AQ==","future":7});
    for (source, expected) in [
        (
            json!({"realtimeInput":{"mediaChunks":[&blob]}}),
            json!({"realtimeInput":{"mediaChunks":[&expected]}}),
        ),
        (
            json!({"realtimeInput":{"video":&blob}}),
            json!({"realtimeInput":{"video":&expected}}),
        ),
        (
            json!({"clientContent":{"turns":[{"parts":[{"inlineData":&blob}]}]}}),
            json!({"clientContent":{"turns":[{"parts":[{"inlineData":&expected}]}]}}),
        ),
    ] {
        let bytes = serde_json::to_vec(&source).unwrap();
        let mut frame = gemini_live::read::up(&bytes, &arena).unwrap();
        let next = match &frame.event.kind {
            Up::Batch([Up::Video(_)]) => Up::Video(changed),
            Up::Batch([Up::Item(item)]) => Up::Item(event::Item {
                parts: arena.alloc_slice_fill_iter([event::Part::Media(changed)]),
                id: item.id,
                role: item.role,
                previous_id: item.previous_id,
            }),
            _ => panic!("expected inline media"),
        };
        frame.event.kind = Up::Batch(arena.alloc_slice_fill_iter([next]));
        frame.event.origin.bytes = &[];
        let mut output = bytes::BytesMut::new();
        gemini_live::write::up(&frame, &mut output).unwrap();
        assert_eq!(serde_json::from_slice::<Value>(&output).unwrap(), expected);
    }

    let mut frame = gemini_live::read::up(
        br#"{"realtimeInput":{"mediaChunks":[{"mimeType":"image/jpeg"}]}}"#,
        &arena,
    )
    .unwrap();
    frame.event.kind = Up::Batch(arena.alloc_slice_fill_iter([Up::Video(changed)]));
    let mut output = bytes::BytesMut::from(&b"prefix"[..]);
    assert!(gemini_live::write::up(&frame, &mut output).is_err());
    assert_eq!(&output[..], b"prefix");
}

#[test]
fn empty_gemini_blobs_preserve_their_shape_and_sibling_facts() {
    for mime in ["audio/pcm;rate=24000", "image/jpeg"] {
        for null_data in [false, true] {
            let mut blob = json!({"mimeType":mime, "future":"keep"});
            if null_data {
                blob["data"] = Value::Null;
            }
            let frame = json!({"realtimeInput":{"mediaChunks":[&blob], "text":"sibling"}});
            roundtrip(&frame, true);
            let bytes = serde_json::to_vec(&frame).unwrap();
            let arena = Bump::new();
            let typed = gemini_live::read::up(&bytes, &arena).unwrap();
            let Up::Batch(events) = typed.event.kind else {
                panic!("expected batch")
            };
            assert!(events
                .iter()
                .any(|event| matches!(event, Up::Text("sibling"))));
            if mime.starts_with("audio/") {
                assert!(events.iter().any(|event| matches!(event, Up::Audio(chunk) if chunk.payload == event::Payload::Base64(""))));
            } else {
                assert!(events
                    .iter()
                    .any(|event| matches!(event, Up::Video(blob) if blob.payload.is_none())));
            }
            roundtrip(
                &json!({"serverContent":{"modelTurn":{"parts":[{"inlineData":&blob},{"text":"sibling"}]}}}),
                false,
            );
        }
    }
}

#[test]
fn staged_gemini_usage_accepts_only_counts_that_fit_the_wire_type() {
    let arena = Bump::new();
    for metadata in [
        json!({"responseTokenCount":2147483648u64}),
        json!({"promptTokensDetails":[{"modality":"AUDIO", "tokenCount":2147483648u64}]}),
    ] {
        let frame = serde_json::to_vec(&json!({"usageMetadata":metadata})).unwrap();
        assert!(gemini_live::read::down(&frame, &arena).is_none());
    }
    let frame = br#"{"usageMetadata":{"responseTokenCount":2147483647.0}}"#;
    let read = gemini_live::read::down(frame, &arena).unwrap();
    assert!(
        matches!(read.event.kind, Down::Batch([Down::Usage(u)]) if u.text_out == i32::MAX as u64)
    );
}
