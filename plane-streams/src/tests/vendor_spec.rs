// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! The frames the plane WRITES, against the vendors' documents (card CM-13; our own tests, no
//! third-party suite exists for the realtime dialects). The documents are the ones
//! `plane-streams-plugin/tests/vendor_spec.rs` pins by SHA-256 and holds the golden fixtures to,
//! read by the same checker: what the plane renders is held to what the vendors publish, never the
//! other way round.
//!
//! - OpenAI Realtime: the locked `session.update`, the uplink `input_audio_buffer.append`, the
//!   barge-in `conversation.item.truncate` and the session-ceiling `error` event, each an instance
//!   of its documented event schema.
//! - Gemini Live: the locked `setup`, naming only what the Live API reference names.
//! - Twilio Media Streams: the `media`, `mark` and `clear` frames sent to Twilio carry exactly the
//!   documented members, and `connected`, `start` and the rest the plane reads are the documented
//!   frames' shape.

#[path = "../../../plane-streams-plugin/tests/vendor_spec/check.rs"]
mod check;

use serde_json::{json, Value};

use crate::codec::ir::codec::gemini::GeminiLiveCodec;
use crate::codec::ir::codec::OpenAiRealtimeCodec;
use crate::codec::ir::config::{Eagerness, IrVad, MaxOutputTokens, SessionConfig};
use crate::codec::ir::AudioFormat;
use crate::codec::topology::twilio::{CallerStep, TwilioBridge};
use crate::splice::LockedKeys;
use check::{GeminiDoc, OpenAi, TwilioDoc};

/// The sessions a plane can be told to lock, as an operator states them.
fn locked_sessions() -> Vec<SessionConfig> {
    let tool = json!({
        "type": "function",
        "name": "get_weather",
        "description": "Get the current weather for a city.",
        "parameters": {
            "type": "object",
            "properties": { "city": { "type": "string" } },
            "required": ["city"]
        }
    });
    vec![
        SessionConfig {
            instructions: Some("You are a concise voice assistant.".into()),
            ..SessionConfig::default()
        },
        SessionConfig {
            model: Some("gpt-realtime".into()),
            modalities: vec!["audio".into()],
            instructions: Some("You are a concise voice assistant.".into()),
            voice: Some("marin".into()),
            input_audio_format: Some(AudioFormat::G711Ulaw),
            output_audio_format: Some(AudioFormat::G711Ulaw),
            turn_detection: Some(Some(IrVad::ServerVad {
                threshold: crate::codec::ir::config::default_threshold(),
                prefix_padding_ms: 300,
                silence_duration_ms: 500,
                create_response: true,
                interrupt_response: true,
                idle_timeout_ms: None,
            })),
            tools: vec![tool.clone()],
            tool_choice: Some(json!("auto")),
            max_output_tokens: Some(MaxOutputTokens::Limit(1024)),
            ..SessionConfig::default()
        },
        SessionConfig {
            modalities: vec!["text".into()],
            voice: Some("alloy".into()),
            input_audio_format: Some(AudioFormat::Pcm16),
            output_audio_format: Some(AudioFormat::Pcm16),
            turn_detection: Some(Some(IrVad::SemanticVad {
                eagerness: Eagerness::Auto,
                create_response: false,
                interrupt_response: false,
                idle_timeout_ms: None,
            })),
            tools: vec![tool],
            max_output_tokens: Some(MaxOutputTokens::Inf),
            ..SessionConfig::default()
        },
        SessionConfig {
            input_audio_format: Some(AudioFormat::Pcm16),
            turn_detection: Some(None),
            ..SessionConfig::default()
        },
    ]
}

fn parsed(frame: &[u8]) -> Value {
    serde_json::from_slice(frame).expect("the plane writes JSON")
}

/// A Twilio bridge whose call has started on stream `MZ1`.
fn started_bridge() -> TwilioBridge {
    let mut bridge = TwilioBridge::default();
    let start = json!({"event": "start", "sequenceNumber": "1", "start": {
        "accountSid": "AC1", "streamSid": "MZ1", "callSid": "CA1", "tracks": ["inbound"],
        "mediaFormat": {"encoding": "audio/x-mulaw", "sampleRate": 8000, "channels": 1}},
        "streamSid": "MZ1"});
    assert!(matches!(
        bridge.caller_event(start.to_string().as_bytes()),
        CallerStep::Nothing
    ));
    assert!(bridge.started());
    bridge
}

#[test]
fn the_documents_the_plane_is_held_to_are_the_pinned_ones() {
    check::assert_pinned();
}

#[test]
fn the_locked_openai_session_update_is_a_documented_client_event() {
    let openai = OpenAi::new();
    let mut failures = Vec::new();
    for (n, locked) in locked_sessions().iter().enumerate() {
        let frame = parsed(
            &OpenAiRealtimeCodec
                .locked_frame(locked)
                .expect("a realtime session is told its locked session"),
        );
        assert!(frame.pointer("/session/model").is_none());
        let vad = frame.pointer("/session/audio/input/turn_detection");
        match &locked.turn_detection {
            None => assert!(vad.is_none()),
            Some(None) => assert_eq!(vad, Some(&Value::Null)),
            Some(Some(
                IrVad::ServerVad {
                    create_response,
                    interrupt_response,
                    ..
                }
                | IrVad::SemanticVad {
                    create_response,
                    interrupt_response,
                    ..
                },
            )) => {
                let vad = vad.expect("configured turn detector");
                assert_eq!(vad["create_response"].as_bool(), Some(*create_response));
                assert_eq!(
                    vad["interrupt_response"].as_bool(),
                    Some(*interrupt_response)
                );
            }
        }
        let side = openai
            .side_of("session.update")
            .expect("the document gives session.update one side");
        if let Err(why) = openai.check(side, &frame) {
            failures.push(format!("locked session {n}: {why}\n{frame}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn the_openai_session_lock_sets_the_configured_history_threshold() {
    let settings = crate::config::StreamsCfg {
        context_window_tokens: 16_384,
        max_output_tokens: 1_024,
        ..Default::default()
    };
    let locked = crate::plane::with_ceilings(settings.session.clone(), &settings);
    let frame = parsed(
        &OpenAiRealtimeCodec
            .locked_frame(&locked)
            .expect("locked session"),
    );
    assert_eq!(
        frame["session"]["truncation"],
        json!({
            "type": "retention_ratio",
            "retention_ratio": 1.0,
            "token_limits": {"post_instructions": 15_360},
        })
    );
    OpenAi::new()
        .check(check::Side::Client, &frame)
        .expect("GA session update");
}

#[test]
fn openai_server_vad_boundaries_survive_the_session_lock() {
    let openai = OpenAi::new();
    for (threshold, timeout) in [(0.0, 5_000), (1.0, 30_000)] {
        let locked: SessionConfig = serde_json::from_value(json!({
            "turn_detection": {"type": "server_vad", "threshold": threshold, "idle_timeout_ms": timeout}
        })).expect("server VAD settings");
        locked.validate_openai().expect("admissible server VAD");
        let frame = parsed(
            &OpenAiRealtimeCodec
                .locked_frame(&locked)
                .expect("locked session"),
        );
        let vad = &frame["session"]["audio"]["input"]["turn_detection"];
        assert_eq!(vad["threshold"], threshold);
        assert_eq!(vad["idle_timeout_ms"], timeout);
        openai
            .check(check::Side::Client, &frame)
            .expect("GA session update");
    }
}

#[test]
fn the_session_ceiling_error_is_a_documented_server_event() {
    let openai = OpenAi::new();
    let frame = parsed(
        &OpenAiRealtimeCodec
            .ceiling_frame("session_ceiling_reached", 600)
            .expect("a realtime session is told its ceiling"),
    );
    let side = openai
        .side_of("error")
        .expect("the document gives error one side");
    if let Err(why) = openai.check(side, &frame) {
        panic!("{why}\n{frame}");
    }
}

#[test]
fn the_uplink_append_is_a_documented_client_event() {
    let openai = OpenAi::new();
    let mut bridge = started_bridge();
    let media = json!({"event": "media", "streamSid": "MZ1", "media": {"payload": "AQID"}});
    let CallerStep::Append { frame, .. } = bridge.caller_event(media.to_string().as_bytes()) else {
        panic!("the started call's media is appended");
    };
    let frame = parsed(&frame.0);
    let side = openai
        .side_of("input_audio_buffer.append")
        .expect("the document gives input_audio_buffer.append one side");
    if let Err(why) = openai.check(side, &frame) {
        panic!("{why}\n{frame}");
    }
}

#[test]
fn the_locked_gemini_setup_names_only_what_the_reference_names() {
    let doc = GeminiDoc::pinned();
    let mut failures = Vec::new();
    for (n, mut locked) in locked_sessions().into_iter().enumerate() {
        locked.model = Some("models/gemini-2.0-flash-exp".into());
        let frame = parsed(
            &GeminiLiveCodec
                .locked_frame(&locked)
                .expect("a Gemini session is told its locked setup"),
        );
        let side = doc.side_of(&frame);
        if let Err(why) = doc.check(side, &frame) {
            failures.push(format!("locked session {n}: {why}\n{frame}"));
        }
        assert!(
            frame.get("setup").is_some(),
            "the locked frame is the `setup` message"
        );
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn the_frames_sent_to_twilio_carry_exactly_the_documented_members() {
    let doc = TwilioDoc::pinned();
    let mut bridge = started_bridge();
    let mut sent = vec![(
        "media from the model",
        bridge
            .carry_to_caller(br#"{"type":"response.output_audio.delta","delta":"AQID"}"#)
            .expect("model audio is sent to the carrier"),
    )];
    sent.push((
        "clear at barge-in",
        bridge
            .carry_to_caller(br#"{"type":"input_audio_buffer.speech_started"}"#)
            .expect("a barge-in clears the carrier's buffer"),
    ));
    for (what, frame) in sent {
        let frame = parsed(&frame);
        if let Err(why) = doc.check(false, &frame, true) {
            panic!("{what}: {why}\n{frame}");
        }
    }
}

/// The barge-in frames: the `mark` that follows each relayed chunk of model audio carries exactly
/// Twilio's documented members, and the truncate the far end is told is a documented client event.
#[test]
fn the_barge_in_mark_and_truncate_are_documented_frames() {
    use crate::session_unit::SessionUnit;
    let doc = TwilioDoc::pinned();
    let openai = OpenAi::new();
    let locked = SessionConfig {
        input_audio_format: Some(AudioFormat::G711Ulaw),
        output_audio_format: Some(AudioFormat::G711Ulaw),
        ..SessionConfig::default()
    };
    let mut session = SessionUnit::open(OpenAiRealtimeCodec, locked, true);
    let start = json!({"event": "start", "sequenceNumber": "1", "start": {
        "accountSid": "AC1", "streamSid": "MZ1", "callSid": "CA1", "tracks": ["inbound"],
        "mediaFormat": {"encoding": "audio/x-mulaw", "sampleRate": 8000, "channels": 1}},
        "streamSid": "MZ1"});
    let _ = session.from_caller(start.to_string().as_bytes());
    let delta = json!({"type": "response.output_audio.delta", "event_id": "ev1",
        "response_id": "resp1", "item_id": "item1", "output_index": 0, "content_index": 0,
        "delta": "AQID"});
    let down = session.from_far_end(delta.to_string().as_bytes()).to_caller;
    assert_eq!(down.len(), 2, "the media, then its mark");
    let mark = parsed(&down[1]);
    assert_eq!(mark["event"], "mark", "{mark}");
    if let Err(why) = doc.check(false, &mark, true) {
        panic!("mark after media: {why}\n{mark}");
    }
    let barge = json!({"type": "input_audio_buffer.speech_started", "event_id": "ev2",
        "audio_start_ms": 0, "item_id": "in1"});
    let up = session
        .from_far_end(barge.to_string().as_bytes())
        .to_far_end;
    assert_eq!(up.len(), 1, "the far end is told what the caller heard");
    let truncate = parsed(&up[0]);
    let side = openai
        .side_of("conversation.item.truncate")
        .expect("the document gives conversation.item.truncate one side");
    if let Err(why) = openai.check(side, &truncate) {
        panic!("{why}\n{truncate}");
    }
}

/// STREAMS-P3-S3-COVERAGE: every caller x member pair replayed through the unit the plane builds for
/// it, every frame it synthesizes held to these documents by the same checker.
#[path = "coverage.rs"]
mod coverage;
