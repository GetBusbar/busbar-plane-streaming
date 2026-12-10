// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

use bumpalo::Bump;
use busbar_plane_streams::ir::{event, gemini_live};
use event::{Down, Up};
use serde_json::{json, Value};

fn roundtrip(value: &Value, up: bool) {
    roundtrip_bytes(&serde_json::to_vec(value).unwrap(), up);
}

fn roundtrip_bytes(bytes: &[u8], up: bool) {
    let arena = Bump::new();
    let mut output = bytes::BytesMut::new();
    if up {
        let mut frame = gemini_live::read::up(bytes, &arena).expect("modeled caller frame");
        frame.event.origin.bytes = &[];
        gemini_live::write::up(&frame, &mut output).unwrap();
    } else {
        let mut frame = gemini_live::read::down(bytes, &arena).expect("modeled server frame");
        frame.event.origin.bytes = &[];
        gemini_live::write::down(&frame, &mut output).unwrap();
    }
    assert_eq!(
        serde_json::from_slice::<Value>(&output).unwrap(),
        serde_json::from_slice::<Value>(bytes).unwrap()
    );
}

#[test]
fn gemini_corpus_reconstructs_without_origin() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../testing/voice-conformance/fixtures/gemini");
    for file in std::fs::read_dir(dir).unwrap() {
        let path = file.unwrap().path();
        if path.extension().is_some_and(|ext| ext == "json") {
            let bytes = std::fs::read(&path).unwrap();
            let value: Value = serde_json::from_slice(&bytes).unwrap();
            let up = ["setup", "clientContent", "realtimeInput", "toolResponse"]
                .iter()
                .any(|key| value.get(key).is_some());
            roundtrip_bytes(&bytes, up);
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
            text: Some("heard"),
            input: true,
            ..
        }
    ));
    assert!(matches!(
        &events[2],
        Down::TranscriptDelta {
            text: Some("said"),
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
        json!({"response_token_count":2147483648u64}),
        json!({"promptTokensDetails":[{"modality":"AUDIO", "tokenCount":2147483648u64}]}),
        json!({"prompt_tokens_details":[{"modality":"AUDIO", "token_count":2147483648u64}]}),
    ] {
        let frame = serde_json::to_vec(&json!({"usageMetadata":metadata})).unwrap();
        // A count that does not fit the wire type is unreadable: down() reads it as the direct
        // door's meter reads the same bytes (Metered::Unread): one UsageUnread mark, nothing
        // stated, never a clamp (designer 1A 22:34 / 2A-move 22:34, p1).
        assert!(matches!(
            gemini_live::read::down(&frame, &arena).map(|read| read.event.kind),
            Some(Down::Batch([Down::UsageUnread]))
        ));
    }
    let frame = br#"{"usageMetadata":{"responseTokenCount":2147483647.0}}"#;
    let read = gemini_live::read::down(frame, &arena).unwrap();
    assert!(
        matches!(read.event.kind, Down::Batch([Down::Usage(u)]) if u.text_out == i32::MAX as u64)
    );
}

#[test]
fn gemini_proto_names_project_the_last_spelling_and_keep_wire_order() {
    let arena = Bump::new();
    let source = br#"{"serverContent":{"interrupted":true},"usage_metadata":{"promptTokenCount":1,"prompt_token_count":7,"tool_use_prompt_token_count":3,"thoughts_token_count":2,"response_token_count":4,"prompt_tokens_details":[{"modality":"AUDIO","token_count":3}],"tool_use_prompt_tokens_details":[{"modality":"VIDEO","token_count":3}],"response_tokens_details":[{"modality":"AUDIO","token_count":2}],"cached_content_token_count":1},"server_content":{"model_turn":{"parts":[{"inline_data":{"mime_type":"image/jpeg","data":"AA=="}}]},"turn_complete":true}}"#;
    let frame = gemini_live::read::down(source, &arena).unwrap();
    let Down::Batch([Down::Usage(u), Down::ItemAdded(item), Down::TurnComplete]) = frame.event.kind
    else {
        panic!("expected usage followed by the selected server content")
    };
    assert_eq!(
        (
            u.text_in,
            u.audio_in,
            u.video_in,
            u.text_out,
            u.audio_out,
            u.cached
        ),
        // A33A-S: the tool-use VIDEO row is the tool-use class's, never input video.
        (4, 3, 0, 4, 2, 1)
    );
    assert_eq!(u.tool_use_prompt, 3);
    assert!(matches!(item.parts, [event::Part::Media(blob)] if blob.mime_type == "image/jpeg"));
    roundtrip_bytes(source, false);

    let source = br#"{"client_content":{"turns":[{"parts":[{"function_call":{"id":"a","args":{"go_away":9}}}]}],"turn_complete":true},"realtime_input":{"media_chunks":[{"mime_type":"audio/pcm;rate=16000","data":"AAA="}],"audio_stream_end":true}}"#;
    let frame = gemini_live::read::up(source, &arena).unwrap();
    let Up::Batch([Up::Item(item), Up::Respond(_), Up::Audio(_), Up::AudioStreamEnd]) =
        frame.event.kind
    else {
        panic!("expected typed client events")
    };
    assert!(
        matches!(item.parts,[event::Part::ToolCall(call)] if call.structured_arguments == Some(event::RawJson(br#"{"go_away":9}"#)))
    );
    roundtrip_bytes(source, true);
}

#[test]
fn gemini_instruction_paragraphs_keep_vendor_members_and_embedded_breaks() {
    let source = br#"{"setup":{"system_instruction":{"parts":[{"text":"a\n\nb","note":1},{"unrelated":2},{"text":"c","other":3}],"role":"system"}}}"#;
    let arena = Bump::new();
    let mut frame = gemini_live::read::up(source, &arena).unwrap();
    let Up::Batch([Up::Configure(patch)]) = &frame.event.kind else {
        panic!("expected settings")
    };
    assert_eq!(patch.instructions, event::Field::Value("a\n\nb\n\nc"));
    frame.event.origin.bytes = &[];
    let mut output = bytes::BytesMut::new();
    gemini_live::write::up(&frame, &mut output).unwrap();
    assert_eq!(&output[..], source);
    let replacement = br#"{"setup":{"systemInstruction":{"parts":[{"text":"first\n\nlast"}]}}}"#;
    frame.event.kind = gemini_live::read::up(replacement, &arena)
        .unwrap()
        .event
        .kind;
    output.clear();
    gemini_live::write::up(&frame, &mut output).unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&output).unwrap(),
        json!({"setup":{"system_instruction":{"parts":[{"text":"first","note":1},{"unrelated":2},{"text":"last","other":3}],"role":"system"}}})
    );
    output.clear();
    output.extend_from_slice(b"prefix");
    for source in [
        br#"{"setup":{"systemInstruction":{"parts":[{"text":"only"}]}}}"#.as_slice(),
        br#"{"setup":{"systemInstruction":{"parts":[{"text":"a\n\nb\n\nchanged"}]}}}"#,
    ] {
        frame.event.kind = gemini_live::read::up(source, &arena).unwrap().event.kind;
        assert!(gemini_live::write::up(&frame, &mut output).is_err());
        assert_eq!(&output[..], b"prefix");
    }
}

#[test]
fn gemini_usage_edits_update_native_scalars_preserving_aliases_and_extensions() {
    let arena = Bump::new();
    let source = br#"{"server_content":{"turn_complete":true},"usage_metadata":{"promptTokenCount":1,"prompt_token_count":7,"response_token_count":3,"total_token_count":10,"cached_content_token_count":1,"future":{"x":3}}}"#;
    let mut frame = gemini_live::read::down(source, &arena).unwrap();
    let Down::Batch([Down::TurnComplete, Down::Usage(original)]) = frame.event.kind else {
        panic!("expected final turn and usage")
    };
    let mut usage = *original;
    usage.text_in = 8;
    usage.cached = 2;
    frame.event.kind =
        Down::Batch(arena.alloc_slice_fill_iter([Down::TurnComplete, Down::Usage(usage)]));
    frame.event.origin.bytes = &[];
    let mut output = bytes::BytesMut::new();
    gemini_live::write::down(&frame, &mut output).unwrap();
    assert_eq!(&output[..],br#"{"server_content":{"turn_complete":true},"usage_metadata":{"promptTokenCount":1,"prompt_token_count":8,"response_token_count":3,"total_token_count":11,"cached_content_token_count":2,"future":{"x":3}}}"#);
    let next = gemini_live::read::down(&output, &arena).unwrap();
    assert!(
        matches!(next.event.kind,Down::Batch([Down::TurnComplete, Down::Usage(u)]) if *u == usage)
    );
}

/// A33A-S: a total stated beside no prompt count is never read as input. The residual is its own
/// unitemized class, so no input class carries it and an input edit has no native scalar to land in.
#[test]
fn gemini_total_alone_is_never_input() {
    let arena = Bump::new();
    let mut frame = gemini_live::read::down(
        br#"{"usageMetadata":{"totalTokenCount":7,"responseTokenCount":2}}"#,
        &arena,
    )
    .unwrap();
    let Down::Batch([Down::Usage(u)]) = frame.event.kind else {
        panic!("expected usage")
    };
    assert_eq!((u.text_in, u.text_out), (0, 2));
    assert_eq!(u.unitemized, 5, "the residual is its own class");
    let mut edited = *u;
    edited.text_in = 8;
    frame.event.kind = Down::Batch(arena.alloc_slice_fill_iter([Down::Usage(edited)]));
    let mut output = bytes::BytesMut::from(&b"prefix"[..]);
    assert!(gemini_live::write::down(&frame, &mut output).is_err());
    assert_eq!(&output[..], b"prefix");
}

/// A33A-S: the part of a stated total above the prompt is never output. A residual-carrying report
/// has no native scalar an input or output edit can land in, so the edit is refused whole.
#[test]
fn gemini_residual_is_never_output_and_refuses_edits_around_retained_cached_media() {
    let source = br#"{"usageMetadata":{"promptTokenCount":100,"total_token_count":125,"cacheTokensDetails":[{"modality":"AUDIO","tokenCount":80,"native":true}]}}"#;
    let arena = Bump::new();
    let mut frame = gemini_live::read::down(source, &arena).unwrap();
    let Down::Batch([Down::Usage(original)]) = frame.event.kind else {
        panic!("expected usage")
    };
    assert_eq!(
        (
            original.text_in,
            original.audio_in,
            original.text_out,
            original.cached
        ),
        (20, 80, 0, 80)
    );
    assert_eq!(original.unitemized, 25, "the residual is its own class");
    let mut edited = *original;
    edited.text_in = 10;
    edited.text_out = 14;
    frame.event.kind = Down::Batch(arena.alloc_slice_fill_iter([Down::Usage(edited)]));
    frame.event.origin.bytes = &[];
    let mut output = bytes::BytesMut::from(&b"prefix"[..]);
    assert!(gemini_live::write::down(&frame, &mut output).is_err());
    assert_eq!(&output[..], b"prefix");
}

#[test]
fn gemini_refuses_underdetermined_or_missing_usage_without_partial_output() {
    let arena = Bump::new();
    let archived =
        include_bytes!("../../testing/voice-conformance/fixtures/gemini/usageMetadata.json");
    let mut frame = gemini_live::read::down(archived, &arena).unwrap();
    let Down::Batch([Down::Usage(u)]) = frame.event.kind else {
        panic!("expected archived usage")
    };
    assert_eq!((u.text_in, u.audio_in, u.audio_out), (40, 100, 80));
    let mut edited = *u;
    edited.audio_in += 1;
    let mut output = bytes::BytesMut::from(&b"prefix"[..]);
    for events in [
        &*arena.alloc_slice_fill_iter([Down::Usage(edited)]),
        &*arena.alloc_slice_fill_iter([Down::Native("changed")]),
        &[],
    ] {
        frame.event.kind = Down::Batch(events);
        assert!(gemini_live::write::down(&frame, &mut output).is_err());
        assert_eq!(&output[..], b"prefix");
    }
    for source in [
        br#"{"usageMetadata":null,"usage_metadata":{}}"#.as_slice(),
        br#"{"usageMetadata":{"promptTokenCount":null,"prompt_token_count":7}}"#,
    ] {
        // An underdetermined report (a null and a value for one field) is unreadable: down() reads
        // it as the direct door's meter reads the same bytes (Metered::Unread): one UsageUnread
        // mark, nothing stated, no partial usage (designer 1A 22:34 / 2A-move 22:34, p1).
        assert!(matches!(
            gemini_live::read::down(source, &arena).map(|read| read.event.kind),
            Some(Down::Batch([Down::UsageUnread]))
        ));
    }
    let mut empty =
        gemini_live::read::down(br#"{"usage_metadata":{"vendor":true}}"#, &arena).unwrap();
    empty.event.kind = Down::Batch(arena.alloc_slice_fill_iter([Down::Usage(edited)]));
    assert!(gemini_live::write::down(&empty, &mut output).is_err());
    assert_eq!(&output[..], b"prefix");
}

#[test]
fn gemini_usage_layout_keeps_nested_extensions_at_their_wire_paths() {
    use event::PathPart::{Index, Member};
    let arena = Bump::new();
    let source = br#"{"usage_metadata":{"prompt_tokens_details":[{"modality":"AUDIO","token_count":3,"extra":{"original":true}}],"future":1}}"#;
    let frame = gemini_live::read::down(source, &arena).unwrap();
    assert!(frame
        .event
        .unmodeled
        .iter()
        .any(|member| member.name == "extra"
            && member.path
                == [
                    Member("usage_metadata"),
                    Member("prompt_tokens_details"),
                    Index(0)
                ]
            && member.value.0 == br#"{"original":true}"#));
    assert!(frame
        .event
        .unmodeled
        .iter()
        .any(|member| member.name == "future" && member.path == [Member("usage_metadata")]));
    roundtrip_bytes(source, false);
}

#[test]
fn gemini_blob_string_aliases_validate_every_occurrence() {
    let arena = Bump::new();
    for fields in [
        r#""mime_type":null,"mimeType":"audio/pcm;rate=16000""#,
        r#""mimeType":"image/jpeg","mime_type":null"#,
        r#""mimeType":1,"mime_type":"image/jpeg""#,
        r#""mime_type":"image/jpeg","data":null,"data":"AA==""#,
    ] {
        let source = format!(r#"{{"realtime_input":{{"media_chunks":[{{{fields}}}]}}}}"#);
        assert!(gemini_live::read::up(source.as_bytes(), &arena).is_none());
    }
    let source = br#"{"realtime_input":{"media_chunks":[{"mimeType":"image/jpeg","mime_type":"audio/pcm;rate=16000","data":null}]}}"#;
    let frame = gemini_live::read::up(source, &arena).unwrap();
    assert!(
        matches!(frame.event.kind, Up::Batch([Up::Audio(chunk)]) if chunk.format.rate == 16000)
    );
    roundtrip_bytes(source, true);
}

#[test]
fn gemini_cache_edits_stay_within_the_native_prompt() {
    let arena = Bump::new();
    let source = br#"{"usage_metadata":{"prompt_token_count":5,"tool_use_prompt_token_count":10,"cached_content_token_count":2}}"#;
    let mut frame = gemini_live::read::down(source, &arena).unwrap();
    let Down::Batch([Down::Usage(original)]) = frame.event.kind else {
        panic!("expected usage")
    };
    // A33A-S: the tool-use prompt tokens are their own class, never input.
    assert_eq!(original.text_in, 5);
    let mut edited = *original;
    edited.cached = 6;
    frame.event.kind = Down::Batch(arena.alloc_slice_fill_iter([Down::Usage(edited)]));
    let mut output = bytes::BytesMut::from(&b"prefix"[..]);
    assert!(gemini_live::write::down(&frame, &mut output).is_err());
    assert_eq!(&output[..], b"prefix");

    edited.cached = 5;
    frame.event.kind = Down::Batch(arena.alloc_slice_fill_iter([Down::Usage(edited)]));
    output.clear();
    gemini_live::write::down(&frame, &mut output).unwrap();
    assert_eq!(&output[..], br#"{"usage_metadata":{"prompt_token_count":5,"tool_use_prompt_token_count":10,"cached_content_token_count":5}}"#);

    // A prompt-only edit can also make the retained cache impossible.
    let source = br#"{"usageMetadata":{"promptTokenCount":5,"cachedContentTokenCount":4}}"#;
    let mut frame = gemini_live::read::down(source, &arena).unwrap();
    let Down::Batch([Down::Usage(original)]) = frame.event.kind else {
        panic!("expected usage")
    };
    let mut edited = *original;
    edited.text_in = 3;
    frame.event.kind = Down::Batch(arena.alloc_slice_fill_iter([Down::Usage(edited)]));
    output.clear();
    assert!(gemini_live::write::down(&frame, &mut output).is_err());
    assert!(output.is_empty());
    edited.cached = 3;
    frame.event.kind = Down::Batch(arena.alloc_slice_fill_iter([Down::Usage(edited)]));
    gemini_live::write::down(&frame, &mut output).unwrap();
    assert_eq!(
        &output[..],
        br#"{"usageMetadata":{"promptTokenCount":3,"cachedContentTokenCount":3}}"#
    );
}

#[test]
fn gemini_cache_bounds_in_partial_native_reports() {
    // Each pair exercises a representable scalar replacement and a refusal that
    // would overstate cache capacity or strand retained cached modality tokens.
    for (metadata, field, allowed, denied) in [
        (
            json!({"promptTokenCount":5,"cache_tokens_details":[{"token_count":3,"extra":true},{"tokenCount":1}]}),
            "promptTokenCount",
            4,
            3,
        ),
        (
            json!({"prompt_tokens_details":[{"token_count":5}],"toolUsePromptTokenCount":5,"cachedContentTokenCount":2}),
            "cachedContentTokenCount",
            5,
            7,
        ),
        // A33A-S J1: the cached-only report with a total (no prompt count) is unread, asserted in
        // `gemini_cached_slice_with_no_prompt_count_is_unread`.
        (
            json!({"totalTokenCount":20,"responseTokenCount":6,"toolUsePromptTokenCount":8,"promptTokensDetails":[{"tokenCount":3}],"cachedContentTokenCount":2}),
            "cachedContentTokenCount",
            3,
            4,
        ),
    ] {
        let source = json!({"usageMetadata": metadata});
        let bytes = serde_json::to_vec(&source).unwrap();
        let arena = Bump::new();
        let mut frame = gemini_live::read::down(&bytes, &arena).unwrap();
        let Down::Batch([Down::Usage(original)]) = frame.event.kind else {
            panic!("expected usage")
        };
        let mut usage = *original;
        frame.event.origin.bytes = &[];
        for n in [denied, allowed] {
            if field == "promptTokenCount" {
                usage.text_in = n;
            } else {
                usage.cached = n;
            }
            frame.event.kind = Down::Batch(arena.alloc_slice_fill_iter([Down::Usage(usage)]));
            let mut output = bytes::BytesMut::from(&b"prefix"[..]);
            let result = gemini_live::write::down(&frame, &mut output);
            if n == denied {
                assert!(result.is_err(), "{source}");
                assert_eq!(&output[..], b"prefix");
            } else {
                result.unwrap();
                let mut expected = source.clone();
                expected["usageMetadata"][field] = json!(n);
                assert_eq!(
                    serde_json::from_slice::<Value>(&output[6..]).unwrap(),
                    expected
                );
            }
        }
    }
}

/// A33A-S J1/J2: a cached slice with no prompt count is no input of 0 (an absent count is never
/// read as a fact), and modality rows above their scalar are never billed above Google's own count:
/// the IR reader reads each as the meter does, one `UsageUnread` and nothing stated.
#[test]
fn gemini_cached_slice_with_no_prompt_count_is_unread() {
    let arena = Bump::new();
    for source in [
        br#"{"usageMetadata":{"toolUsePromptTokenCount":5,"cachedContentTokenCount":2}}"#.as_slice(),
        br#"{"usageMetadata":{"totalTokenCount":20,"responseTokenCount":6,"tool_use_prompt_tokens_details":[{"token_count":8}],"cachedContentTokenCount":2}}"#,
        br#"{"usageMetadata":{"cacheTokensDetails":[{"modality":"AUDIO","tokenCount":7}]}}"#,
        br#"{"usageMetadata":{"promptTokenCount":10,"promptTokensDetails":[{"modality":"AUDIO","tokenCount":12}]}}"#,
        br#"{"usageMetadata":{"responseTokenCount":5,"responseTokensDetails":[{"modality":"AUDIO","tokenCount":7}]}}"#,
        // c1-c3, as the meter reads them.
        br#"{"usageMetadata":{"responseTokenCount":5,"thoughtsTokenCount":4,"responseTokensDetails":[{"modality":"AUDIO","tokenCount":7}]}}"#,
        br#"{"usageMetadata":{"promptTokenCount":10,"cachedContentTokenCount":12}}"#,
        br#"{"usageMetadata":{"promptTokenCount":10,"promptTokensDetails":[{"modality":"AUDIO","tokenCount":4}],"cacheTokensDetails":[{"modality":"AUDIO","tokenCount":6}]}}"#,
        br#"{"usageMetadata":{"promptTokenCount":10,"cachedContentTokenCount":3,"cacheTokensDetails":[{"modality":"AUDIO","tokenCount":5}]}}"#,
        br#"{"usageMetadata":{"promptTokenCount":10,"responseTokenCount":5,"totalTokenCount":12}}"#,
        // c4: the full row sum, text rows included, above its scalar.
        br#"{"usageMetadata":{"promptTokenCount":10,"promptTokensDetails":[{"modality":"TEXT","tokenCount":8},{"modality":"AUDIO","tokenCount":4}]}}"#,
        br#"{"usageMetadata":{"responseTokenCount":5,"responseTokensDetails":[{"modality":"TEXT","tokenCount":6}]}}"#,
    ] {
        assert!(
            matches!(
                gemini_live::read::down(source, &arena).map(|read| read.event.kind),
                Some(Down::Batch([Down::UsageUnread]))
            ),
            "{}",
            String::from_utf8_lossy(source)
        );
    }
}

#[test]
fn gemini_unreadable_retained_cache_only_restricts_mutations() {
    let source = br#"{"usageMetadata":{"promptTokenCount":5,"cacheTokensDetails":[{"modality":"TEXT","tokenCount":"future"}]}}"#;
    roundtrip_bytes(source, false);
    let arena = Bump::new();
    let mut frame = gemini_live::read::down(source, &arena).unwrap();
    let Down::Batch([Down::Usage(original)]) = frame.event.kind else {
        panic!("expected usage")
    };
    let mut edited = *original;
    edited.text_in = 4;
    frame.event.kind = Down::Batch(arena.alloc_slice_fill_iter([Down::Usage(edited)]));
    let mut output = bytes::BytesMut::from(&b"prefix"[..]);
    assert!(gemini_live::write::down(&frame, &mut output).is_err());
    assert_eq!(&output[..], b"prefix");
}

#[test]
fn unsupported_batch_edits_leave_existing_output_untouched() {
    let arena = Bump::new();
    let mut frame =
        gemini_live::read::down(br#"{"serverContent":{"turnComplete":true}}"#, &arena).unwrap();
    let mut output = bytes::BytesMut::from(&b"existing"[..]);
    for replacement in [
        &*arena.alloc_slice_fill_iter([Down::Interrupted]) as &[Down<'_>],
        &*arena.alloc_slice_fill_iter([Down::TurnComplete, Down::GenerationComplete]),
    ] {
        frame.event.kind = Down::Batch(replacement);
        assert!(gemini_live::write::down(&frame, &mut output).is_err());
        assert_eq!(&output[..], b"existing");
    }
}

#[test]
fn direct_video_blob_without_payload_preserves_its_realtime_text() {
    let arena = Bump::new();
    let bytes = br#"{"realtimeInput":{"video":{"mimeType":"video/test"},"text":"hello"}}"#;
    let frame = gemini_live::read::up(bytes, &arena).unwrap();
    assert!(
        matches!(frame.event.kind, Up::Batch([Up::Video(blob), Up::Text("hello")]) if blob.payload.is_none())
    );
    let mut output = bytes::BytesMut::new();
    gemini_live::write::up(&frame, &mut output).unwrap();
    assert_eq!(&output[..], bytes);
}

#[test]
fn ignored_legacy_media_remains_on_the_wire_only() {
    let source = json!({"realtimeInput":{"mediaChunks":[
        {"mimeType":"audio/pcm;rate=16000","data":"AA=="},
        {"mimeType":"audio/pcm;rate=24000","data":"AQ=="}
    ]}});
    let bytes = serde_json::to_vec(&source).unwrap();
    let arena = Bump::new();
    let frame = gemini_live::read::up(&bytes, &arena).unwrap();
    assert!(
        matches!(frame.event.kind, Up::Batch([Up::Audio(chunk)]) if chunk.format.rate == 16000)
    );
    roundtrip_bytes(&bytes, true);
}

#[test]
fn gemini_part_parsing_preserves_last_occurrence_aliases_and_order_with_many_fields() {
    let arena = Bump::new();
    let mut part = String::from(
        r#"{"text":"old","inline_data":{"mimeType":"audio/pcm;rate=24000","data":"AAAA"},"thought":true"#,
    );
    for i in 0..100 {
        part.push_str(&format!(r#","extra_{i}":{i}"#));
    }
    part.push_str(
        r#","inlineData":{"mimeType":"audio/pcm;rate=24000","data":"AQID"},"text":"final"}"#,
    );
    let source =
        format!(r#"{{"serverContent":{{"modelTurn":{{"role":"model","parts":[{part}]}}}}}}"#);
    let frame = gemini_live::read::down(source.as_bytes(), &arena).expect("parsed");
    let Down::Batch([Down::ItemAdded(item)]) = frame.event.kind else {
        panic!("expected ItemAdded");
    };
    let text_parts: Vec<&str> = item
        .parts
        .iter()
        .filter_map(|p| match p {
            event::Part::Text { text, .. } => Some(*text),
            _ => None,
        })
        .collect();
    assert_eq!(text_parts, ["final"]);
    let audio_parts: Vec<&str> = item
        .parts
        .iter()
        .filter_map(|p| match p {
            event::Part::Audio {
                chunk:
                    event::Chunk {
                        payload: event::Payload::Base64(b64),
                        ..
                    },
                ..
            } => Some(*b64),
            _ => None,
        })
        .collect();
    assert_eq!(audio_parts, ["AQID"]);
}
