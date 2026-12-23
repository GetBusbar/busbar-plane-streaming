// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! Tests for `crates/busbar-plane-streams/src/splice.rs`: only the governed object is
//! rebuilt, the caller's members keep their bytes, keys are read as the far end reads them.

use super::*;

#[test]
fn discarded_session_fields_do_not_reserve_input_sized_scratch() {
    let dropped = "x".repeat(8192);
    let frame = serde_json::to_vec(&serde_json::json!({
        "type":"session.update", "session":{"instructions":dropped}
    }))
    .unwrap();
    let rule = OpenAiRealtimeCodec.configure_rule(&SessionConfig::default());
    let mut output = Vec::new();
    assert_eq!(splice_into(&frame, &rule, &mut output), Some(true));
    let rewritten: serde_json::Value = serde_json::from_slice(&output).unwrap();
    assert!(rewritten["session"].get("instructions").is_none());
    assert!(output.capacity() < frame.len());
}

#[test]
fn the_last_nested_member_selects_the_object_to_merge() {
    let rule = GeminiLiveCodec.configure_rule(&crate::config::StreamsCfg::default().session);
    for (settings, expected) in [
        (
            r#""realtimeInputConfig":{"future":1},"realtime_input_config":null"#,
            None,
        ),
        (
            r#""realtimeInputConfig":null,"realtime_input_config":{"future":2}"#,
            Some(2),
        ),
    ] {
        let frame = format!(r#"{{"setup":{{{settings}}}}}"#);
        let output = splice(frame.as_bytes(), &rule).unwrap();
        let value: Value = serde_json::from_slice(&output).unwrap();
        let config = &value["setup"]["realtimeInputConfig"];
        assert_eq!(config.get("future").and_then(Value::as_u64), expected);
        assert_eq!(config["activityHandling"], "START_OF_ACTIVITY_INTERRUPTS");
    }
}

#[test]
fn gemini_caller_setup_cannot_disable_locked_vad_or_barge_in() {
    let locked = crate::config::StreamsCfg::default().session;
    let rule = GeminiLiveCodec.configure_rule(&locked);
    for caller in [
        br#"{"setup":{"realtimeInputConfig":{"automaticActivityDetection":{"disabled":true},"activityHandling":"NO_INTERRUPTION"}}}"#.as_slice(),
        br#"{"setup":{"realtime_input_config":{"automatic_activity_detection":{"disabled":true},"activity_handling":"NO_INTERRUPTION"}}}"#.as_slice(),
    ] {
        let out = splice(caller, &rule).expect("spliced");
        let value: Value = serde_json::from_slice(&out).expect("json");
        let realtime = &value["setup"]["realtimeInputConfig"];
        assert_eq!(realtime["automaticActivityDetection"]["disabled"], false);
        assert_eq!(realtime["activityHandling"], "START_OF_ACTIVITY_INTERRUPTS");
        assert_eq!(realtime["automaticActivityDetection"]["silenceDurationMs"], 500);
        assert!(value["setup"].get("realtime_input_config").is_none());
        assert!(realtime.get("activity_handling").is_none());
    }
}

#[test]
fn gemini_caller_setup_removes_input_transcription_in_both_spellings() {
    let mut locked = crate::config::StreamsCfg::default().session;
    locked.output_transcription = true;
    let rule = GeminiLiveCodec.configure_rule(&locked);
    for spelling in ["inputAudioTranscription", "input_audio_transcription"] {
        let frame = serde_json::to_vec(&serde_json::json!({
            "setup": {(spelling): {}, "futureField": true}
        }))
        .unwrap();
        let wire = splice(&frame, &rule).expect("spliced setup");
        let value: Value = serde_json::from_slice(&wire).unwrap();
        let setup = &value["setup"];
        assert!(setup.get("inputAudioTranscription").is_none());
        assert!(setup.get("input_audio_transcription").is_none());
        assert_eq!(setup["outputAudioTranscription"], serde_json::json!({}));
        assert_eq!(setup["futureField"], true);
    }
}

#[test]
fn gemini_vad_disabled_and_barge_in_disabled_remain_locked() {
    let mut locked = crate::config::StreamsCfg::default().session;
    if let Some(Some(crate::codec::ir::config::IrVad::ServerVad {
        interrupt_response, ..
    })) = &mut locked.turn_detection
    {
        *interrupt_response = false;
    }
    let caller = br#"{"setup":{"realtimeInputConfig":{"automaticActivityDetection":{"disabled":true},"activityHandling":"START_OF_ACTIVITY_INTERRUPTS"}}}"#;
    let out = splice(caller, &GeminiLiveCodec.configure_rule(&locked)).unwrap();
    let value: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(
        value["setup"]["realtimeInputConfig"]["activityHandling"],
        "NO_INTERRUPTION"
    );
    assert_eq!(
        value["setup"]["realtimeInputConfig"]["automaticActivityDetection"]["disabled"],
        false
    );

    locked.turn_detection = Some(None);
    let caller =
        br#"{"setup":{"realtimeInputConfig":{"automaticActivityDetection":{"disabled":false}}}}"#;
    let out = splice(caller, &GeminiLiveCodec.configure_rule(&locked)).unwrap();
    let value: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(
        value["setup"]["realtimeInputConfig"]["automaticActivityDetection"]["disabled"],
        true
    );
}

fn rule(set: serde_json::Value) -> Rule {
    RuleSpec {
        at: "session",
        cut: vec!["instructions", "tools"],
        cut_under: Vec::new(),
        set: match set {
            Value::Object(m) => m,
            _ => Map::new(),
        },
        proto_names: false,
        caps: Vec::new(),
    }
    .compile()
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

#[test]
fn the_bytes_around_the_governed_object_are_copied_as_they_arrived() {
    let frame = br#"{ "type" : "session.update",  "session":{"voice":"verse" ,"instructions":"x"}, "event_id":"e"}"#;
    let out = splice(frame, &rule(serde_json::json!({"instructions":"locked"}))).expect("spliced");
    assert_eq!(
        text(&out),
        r#"{ "type" : "session.update",  "session":{"voice":"verse","instructions":"locked"}, "event_id":"e"}"#
    );
}

#[test]
fn a_frame_without_the_governed_object_is_unchanged() {
    use crate::counts::{get, SPLICE_COPIES};
    let frame = br#"{"type":"response.create"}"#;
    let copies = get(&SPLICE_COPIES);
    let out = splice(frame, &rule(serde_json::json!({}))).expect("spliced");
    assert_eq!(out, frame.to_vec());
    assert_eq!(
        get(&SPLICE_COPIES) - copies,
        0,
        "SP-P12: nothing to splice, no copy"
    );
}

#[test]
fn an_escaped_or_repeated_key_is_cut_as_the_far_end_reads_it() {
    let frame = br#"{"s\u0065ssion":{"instructions":"a","instru\u0063tions":"b","t\u006fols":[1],"x":{"y":[2,{"z":"}"}]}}}"#;
    let out = splice(frame, &rule(serde_json::json!({}))).expect("spliced");
    assert_eq!(text(&out), r#"{"s\u0065ssion":{"x":{"y":[2,{"z":"}"}]}}}"#);
}

#[test]
fn a_locked_tagged_union_replaces_the_callers_variant() {
    let frame =
        br#"{"session":{"turn_detection":{"type":"server_vad","threshold":0.9,"extra":true}}}"#;
    let out = splice(
        frame,
        &rule(serde_json::json!({"turn_detection":{"threshold":0.5}})),
    )
    .expect("spliced");
    let v: Value = serde_json::from_slice(&out).expect("json");
    assert!(v["session"]["turn_detection"].get("type").is_none());
    assert!(v["session"]["turn_detection"].get("extra").is_none());
    assert_eq!(v["session"]["turn_detection"]["threshold"], 0.5);
}

#[test]
fn a_frame_that_is_not_one_object_is_not_spliced() {
    for bad in [&b"[1]"[..], b"{\"session\":{}} trailing", b"{\"session\":"] {
        assert!(
            splice(bad, &rule(serde_json::json!({}))).is_none(),
            "{}",
            text(bad)
        );
    }
}

/// OpenAI Realtime's `response.create` rule, under a session whose output ceiling is `cap`.
fn response_rule(cap: u32) -> Rule {
    let locked = SessionConfig {
        max_output_tokens: Some(MaxOutputTokens::Limit(cap)),
        ..SessionConfig::default()
    };
    OpenAiRealtimeCodec
        .response_rule(&locked)
        .expect("OpenAI Realtime governs the response object")
}

/// The `max_output_tokens` the spliced `response.create` asks the far end for.
fn asked(frame: &[u8], cap: u32) -> Value {
    let out = splice(frame, &response_rule(cap)).expect("spliced");
    let v: Value = serde_json::from_slice(&out).expect("json");
    v["response"]["max_output_tokens"].clone()
}

/// A caller's response cap above the configured ceiling is lowered to it.
#[test]
fn a_callers_response_cap_above_the_ceiling_is_lowered_to_it() {
    let frame = br#"{"type":"response.create","response":{"max_output_tokens":5000,"modalities":["text"]}}"#;
    assert_eq!(asked(frame, 1000), 1000);
    let inf = br#"{"type":"response.create","response":{"max_output_tokens":"inf"}}"#;
    assert_eq!(
        asked(inf, 1000),
        1000,
        "\"inf\" asks for no ceiling of its own"
    );
    let twice =
        br#"{"type":"response.create","response":{"max_output_tokens":10,"max_output_tokens":9000}}"#;
    let out = splice(twice, &response_rule(1000)).expect("spliced");
    assert_eq!(
        text(&out),
        r#"{"type":"response.create","response":{"max_output_tokens":10}}"#,
        "every spelling is read and the member is written once"
    );
}

/// A caller's lower `max_output_tokens` stands: the effective value is the lower of the two,
/// and the caller's other members keep their bytes.
#[test]
fn a_callers_response_cap_below_the_ceiling_stands() {
    let frame =
        br#"{"type":"response.create","response":{"modalities":["text"],"max_output_tokens":200}}"#;
    let out = splice(frame, &response_rule(1000)).expect("spliced");
    assert_eq!(
        text(&out),
        r#"{"type":"response.create","response":{"modalities":["text"],"max_output_tokens":200}}"#
    );
}

#[test]
fn openai_caller_output_caps_are_raised_to_the_provider_minimum() {
    let zero_response = br#"{"type":"response.create","response":{"max_output_tokens":0}}"#;
    assert_eq!(asked(zero_response, 1000), 1);

    let rule = OpenAiRealtimeCodec.configure_rule(&capped_session(1000));
    let frame =
        br#"{"type":"session.update","session":{"max_output_tokens":0,"max_response_output_tokens":0}}"#;
    let out = splice(frame, &rule).expect("spliced");
    let value: Value = serde_json::from_slice(&out).expect("json");
    assert_eq!(value["session"]["max_output_tokens"], 1);
    assert_eq!(value["session"]["max_response_output_tokens"], 1);
}

/// A response without an explicit cap uses the configured ceiling.
#[test]
fn a_response_naming_no_cap_asks_for_the_ceiling() {
    let frame = br#"{"type":"response.create","response":{"modalities":["text"]}}"#;
    assert_eq!(asked(frame, 1000), 1000);
}

/// A caller's pre-GA session output cap stays under the configured ceiling.
#[test]
fn a_callers_pre_ga_session_output_cap_is_held_under_the_ceiling() {
    let locked = SessionConfig {
        max_output_tokens: Some(MaxOutputTokens::Limit(1000)),
        ..SessionConfig::default()
    };
    let rule = OpenAiRealtimeCodec.configure_rule(&locked);
    let session = |frame: &[u8]| -> Value {
        let out = splice(frame, &rule).expect("spliced");
        let v: Value = serde_json::from_slice(&out).expect("json");
        v["session"].clone()
    };
    let above =
        session(br#"{"type":"session.update","session":{"max_response_output_tokens":5000}}"#);
    assert_eq!(above["max_response_output_tokens"], 1000, "{above}");
    assert_eq!(above["max_output_tokens"], 1000, "{above}");
    let inf =
        session(br#"{"type":"session.update","session":{"max_response_output_tokens":"inf"}}"#);
    assert_eq!(inf["max_response_output_tokens"], 1000, "{inf}");
    let below =
        session(br#"{"type":"session.update","session":{"max_response_output_tokens":200}}"#);
    assert_eq!(below["max_response_output_tokens"], 200, "{below}");
    let absent = session(br#"{"type":"session.update","session":{"voice":"verse"}}"#);
    assert!(
        absent.get("max_response_output_tokens").is_none(),
        "{absent}"
    );
    assert_eq!(absent["max_output_tokens"], 1000, "{absent}");
}

/// The session locked under an output ceiling of `cap`.
fn capped_session(cap: u32) -> SessionConfig {
    SessionConfig {
        max_output_tokens: Some(MaxOutputTokens::Limit(cap)),
        ..SessionConfig::default()
    }
}

/// A GA session uses the lower of the caller's output cap and the configured ceiling.
#[test]
fn a_callers_ga_session_output_cap_is_the_lower_of_its_own_and_the_ceiling() {
    let rule = OpenAiRealtimeCodec.configure_rule(&capped_session(1000));
    let session = |frame: &[u8]| -> Value {
        let out = splice(frame, &rule).expect("spliced");
        let v: Value = serde_json::from_slice(&out).expect("json");
        v["session"].clone()
    };
    let lower = session(br#"{"type":"session.update","session":{"max_output_tokens":200}}"#);
    assert_eq!(lower["max_output_tokens"], 200, "{lower}");
    let higher = session(br#"{"type":"session.update","session":{"max_output_tokens":5000}}"#);
    assert_eq!(higher["max_output_tokens"], 1000, "{higher}");
    let inf = session(br#"{"type":"session.update","session":{"max_output_tokens":"inf"}}"#);
    assert_eq!(inf["max_output_tokens"], 1000, "{inf}");
    let absent = session(br#"{"type":"session.update","session":{"voice":"verse"}}"#);
    assert_eq!(absent["max_output_tokens"], 1000, "{absent}");
}

/// A Gemini setup uses the lower of the caller's output cap and the configured ceiling.
#[test]
fn a_gemini_callers_output_cap_is_the_lower_of_its_own_and_the_ceiling() {
    let rule =
        crate::codec::ir::codec::gemini::GeminiLiveCodec.configure_rule(&capped_session(1000));
    let config = |frame: &[u8]| -> Value {
        let out = splice(frame, &rule).expect("spliced");
        let v: Value = serde_json::from_slice(&out).expect("json");
        v["setup"]["generationConfig"].clone()
    };
    let lower =
        config(br#"{"setup":{"generationConfig":{"maxOutputTokens":200,"temperature":0.3}}}"#);
    assert_eq!(lower["maxOutputTokens"], 200, "{lower}");
    assert_eq!(lower["temperature"], 0.3, "{lower}");
    let zero = config(br#"{"setup":{"generationConfig":{"maxOutputTokens":0}}}"#);
    assert_eq!(zero["maxOutputTokens"], 1, "{zero}");
    let snake = config(br#"{"setup":{"generation_config":{"max_output_tokens":200}}}"#);
    assert_eq!(snake["maxOutputTokens"], 200, "{snake}");
    assert!(
        snake.get("max_output_tokens").is_none(),
        "one spelling: {snake}"
    );
    let higher = config(br#"{"setup":{"generationConfig":{"maxOutputTokens":5000}}}"#);
    assert_eq!(higher["maxOutputTokens"], 1000, "{higher}");
    let absent = config(br#"{"setup":{"generationConfig":{"temperature":0.3}}}"#);
    assert_eq!(absent["maxOutputTokens"], 1000, "{absent}");
    let none = config(br#"{"setup":{"model":"models/gemini-live"}}"#);
    assert_eq!(none["maxOutputTokens"], 1000, "{none}");

    for frame in [
        &br#"{"setup":{"generationConfig":null}}"#[..],
        br#"{"setup":{"generation_config":null}}"#,
    ] {
        let out = splice(frame, &rule).expect("spliced");
        let v: Value = serde_json::from_slice(&out).expect("json");
        assert_eq!(
            v["setup"]["generationConfig"]["maxOutputTokens"],
            1000,
            "{}",
            text(&out)
        );
        assert!(
            v["setup"].get("generation_config").is_none(),
            "one spelling: {}",
            text(&out)
        );
    }
}

/// A frame repeating a governed member is refused without amplification.
#[test]
fn a_frame_repeating_the_governed_member_is_refused_never_amplified() {
    let locked = rule(serde_json::json!({"instructions": "x".repeat(4096)}));
    let mut frame = r#"{"type":"session.update""#.to_owned();
    for _ in 0..1000 {
        frame.push_str(r#","session":{}"#);
    }
    frame.push('}');
    assert!(
        splice(frame.as_bytes(), &locked).is_none(),
        "a thousand copies"
    );
    for frame in [
        &br#"{"session":{},"session":{}}"#[..],
        br#"{"session":1,"session":{"voice":"verse"}}"#,
        br#"{"session":1,"session":{},"session":{}}"#,
    ] {
        assert!(splice(frame, &locked).is_none(), "{}", text(frame));
    }
    let once = splice(br#"{"session":{}}"#, &locked).expect("one copy is spliced");
    assert!(text(&once).contains("xxxx"));
}

/// The Realtime ceiling error event states its error type.
#[test]
fn the_ceiling_error_event_states_its_error_type() {
    let frame = OpenAiRealtimeCodec
        .ceiling_frame("session_expired", 1800)
        .expect("OpenAI Realtime has an in-band error");
    let v: Value = serde_json::from_slice(&frame).expect("json");
    assert_eq!(v["type"], "error");
    assert_eq!(v["error"]["type"], "invalid_request_error", "{v}");
    assert_eq!(v["error"]["code"], "session_expired");
}

#[test]
fn audit_response_cannot_override_locked_voice_modality_or_tool_choice() {
    let locked = SessionConfig {
        voice: Some("alloy".into()),
        modalities: vec!["text".into()],
        tool_choice: Some(crate::codec::ir::config::RawJson::from_value(
            &serde_json::json!("none"),
        )),
        output_audio_format: Some(AudioFormat::G711Ulaw),
        max_output_tokens: Some(MaxOutputTokens::Limit(99)),
        ..SessionConfig::default()
    };
    let rule = OpenAiRealtimeCodec.response_rule(&locked).unwrap();
    let frame = br#"{"type":"response.create","response":{"voice":"verse","modalities":["audio"],"output_modalities":["audio"],"tool_choice":"required","audio":{"output":{"voice":"verse","format":{"type":"audio/pcm","rate":24000}}},"max_output_tokens":999}}"#;
    let out = splice(frame, &rule).unwrap();
    let value: Value = serde_json::from_slice(&out).unwrap();
    let response = &value["response"];
    assert!(response.get("voice").is_none());
    assert!(response.get("modalities").is_none());
    assert_eq!(response["audio"]["output"]["voice"], "alloy");
    assert_eq!(response["audio"]["output"]["format"]["type"], "audio/pcmu");
    assert_eq!(response["output_modalities"], serde_json::json!(["text"]));
    assert_eq!(response["tool_choice"], "none");
    assert_eq!(response["max_output_tokens"], 99);
}

#[test]
fn openai_session_and_response_replace_custom_voices_whole() {
    let locked: SessionConfig =
        serde_json::from_str(r#"{"voice":{"id":"voice_operator"}}"#).unwrap();
    let configure = OpenAiRealtimeCodec.configure_rule(&locked);
    let response = OpenAiRealtimeCodec.response_rule(&locked).unwrap();
    for (key, rule) in [("session", configure), ("response", response)] {
        let src = serde_json::to_vec(&serde_json::json!({
            (key): {
                "voice": "caller",
                "audio": {"output": {"voice": {"id": "voice_caller", "extra": true}}}
            }
        }))
        .unwrap();
        let out = splice(&src, &rule).unwrap();
        let value: Value = serde_json::from_slice(&out).unwrap();
        assert!(value[key].get("voice").is_none());
        assert_eq!(
            value[key]["audio"]["output"]["voice"],
            serde_json::json!({"id": "voice_operator"}),
        );
    }
}

#[test]
fn audit_transcription_is_removed_even_without_an_explicit_audio_lock() {
    let rule = OpenAiRealtimeCodec.configure_rule(&SessionConfig::default());
    let frame = br#"{"session":{"input_audio_transcription":{"model":"transcribe"},"audio":{"input":{"transcription":{"model":"transcribe"},"noise_reduction":{"type":"near_field"}}}}}"#;
    let out = splice(frame, &rule).unwrap();
    let value: Value = serde_json::from_slice(&out).unwrap();
    assert!(value["session"].get("input_audio_transcription").is_none());
    assert!(value["session"]["audio"]["input"]
        .get("transcription")
        .is_none());
    assert_eq!(
        value["session"]["audio"]["input"]["noise_reduction"]["type"],
        "near_field"
    );
}

#[test]
fn audit_tagged_vad_union_does_not_keep_the_callers_other_variant_fields() {
    let locked = SessionConfig {
        turn_detection: Some(Some(crate::codec::ir::config::IrVad::SemanticVad {
            eagerness: crate::codec::ir::config::Eagerness::Auto,
            create_response: true,
            interrupt_response: true,
            idle_timeout_ms: None,
        })),
        ..SessionConfig::default()
    };
    let rule = OpenAiRealtimeCodec.configure_rule(&locked);
    let out = splice(br#"{"session":{"turn_detection":{"type":"server_vad"},"audio":{"input":{"turn_detection":{"type":"server_vad","threshold":0.9}}}}}"#, &rule).unwrap();
    let value: Value = serde_json::from_slice(&out).unwrap();
    assert!(value["session"].get("turn_detection").is_none());
    let vad = &value["session"]["audio"]["input"]["turn_detection"];
    assert_eq!(vad["type"], "semantic_vad");
    assert!(vad.get("threshold").is_none());
}

#[test]
fn a_locked_a_law_output_format_is_told_as_audio_pcma() {
    let locked = SessionConfig {
        output_audio_format: Some(AudioFormat::G711Alaw),
        ..SessionConfig::default()
    };
    let rule = OpenAiRealtimeCodec.response_rule(&locked).unwrap();
    let frame = br#"{"type":"response.create","response":{}}"#;
    let out = splice(frame, &rule).unwrap();
    let value: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(
        value["response"]["audio"]["output"]["format"]["type"],
        "audio/pcma"
    );
}

#[test]
fn core_session_end_frames_state_the_reason_and_drain_window() {
    for code in [
        "budget_exhausted",
        "server_draining",
        "credential_revoked",
        "session_deadline",
        "policy_blocked",
    ] {
        let openai = OpenAiRealtimeCodec.ceiling_frame(code, 17).expect("error");
        let value: Value = serde_json::from_slice(&openai).expect("json");
        assert_eq!(value["type"], "error");
        assert_eq!(value["error"]["code"], code);
        assert!(!value["error"]["message"]
            .as_str()
            .expect("message")
            .contains("configured ceiling"));
        let gemini = GeminiLiveCodec.ceiling_frame(code, 17).expect("goAway");
        let value: Value = serde_json::from_slice(&gemini).expect("json");
        assert_eq!(
            value["goAway"]["timeLeft"],
            if code == "server_draining" {
                "17s"
            } else {
                "0s"
            }
        );
    }
}

#[test]
fn core_budget_ending_uses_the_admission_quota_error_type() {
    let frame = OpenAiRealtimeCodec
        .ceiling_frame("budget_exhausted", 0)
        .expect("budget error");
    let value: Value = serde_json::from_slice(&frame).expect("json");
    assert_eq!(value["type"], "error");
    assert_eq!(value["error"]["code"], "budget_exhausted");
    assert_eq!(value["error"]["type"], crate::reply::QUOTA_EXHAUSTED_TYPE);
}

#[test]
fn gemini_drain_notice_preserves_millisecond_precision() {
    let mut buffer = bytes::BytesMut::new();
    for (millis, expected) in [(750, "0.750s"), (17_009, "17.009s"), (18_000, "18s")] {
        let frame = GeminiLiveCodec
            .ceiling_frame_into(
                "server_draining",
                std::time::Duration::from_millis(millis),
                &mut buffer,
            )
            .expect("goAway");
        let value: serde_json::Value = serde_json::from_slice(&frame).unwrap();
        assert_eq!(value["goAway"]["timeLeft"], expected);
    }
}

#[test]
fn whole_decimal_response_caps_keep_the_callers_lower_ceiling() {
    for (raw, expected) in [
        ("64.0", 64),
        ("64e0", 64),
        ("640e-1", 64),
        ("64.00000000000000000001", 512),
        ("0e8", 1),
        ("1e999999999999999999999", 512),
    ] {
        let frame =
            format!(r#"{{"type":"response.create","response":{{"max_output_tokens":{raw}}}}}"#);
        assert_eq!(asked(frame.as_bytes(), 512), expected, "{raw}");
    }
}

/// The legacy spelling of a response's output cap is held to the operator's ceiling as the GA one
/// is, and is never written where the caller left it out.
#[test]
fn the_legacy_response_cap_is_held_to_the_ceiling() {
    let rule = response_rule(1000);
    for (cap, expected) in [
        (serde_json::json!("inf"), 1000),
        (serde_json::json!(5000), 1000),
        (serde_json::json!(200), 200),
    ] {
        let frame = serde_json::to_vec(&serde_json::json!({
            "type": "response.create", "response": {"max_response_output_tokens": cap}
        }))
        .unwrap();
        let out = splice(&frame, &rule).expect("spliced");
        let v: Value = serde_json::from_slice(&out).expect("json");
        assert_eq!(
            v["response"]["max_response_output_tokens"], expected,
            "{cap}: {v}"
        );
    }
    let out = splice(br#"{"type":"response.create","response":{}}"#, &rule).expect("spliced");
    let v: Value = serde_json::from_slice(&out).expect("json");
    assert!(
        v["response"].get("max_response_output_tokens").is_none(),
        "{v}"
    );
}

#[test]
fn configured_tool_choice_replaces_the_whole_caller_object() {
    let choice = serde_json::json!({"type":"function", "name":"operator"});
    let locked = SessionConfig {
        tool_choice: Some(crate::codec::ir::config::RawJson::from_value(&choice)),
        ..SessionConfig::default()
    };
    for (key, rule) in [
        ("session", OpenAiRealtimeCodec.configure_rule(&locked)),
        (
            "response",
            OpenAiRealtimeCodec.response_rule(&locked).unwrap(),
        ),
    ] {
        let bytes = serde_json::to_vec(&serde_json::json!({(key): {
            "tool_choice": {"type":"mcp", "server_label":"old", "name":"caller"}
        }}))
        .unwrap();
        let output = splice(&bytes, &rule).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&output).unwrap()[key]["tool_choice"],
            choice
        );
    }
}

#[test]
fn parsed_frame_checks_preserve_the_raw_readers_object_and_array_semantics() {
    let codec = OpenAiRealtimeCodec;
    for frame in [
        "[]",
        r#"{"item":null,"response":{"input":{"role":"system"}}}"#,
        r#"{"response":{"input":[null,{"role":"system"}],"input":[]}}"#,
        r#"{"item":{"role":"user"},"item":{"role":"user"}}"#,
        r#"{"session":{"input_audio_format":"pcm16"},"session":null}"#,
        r#"{"session":{"audio":{"input":{"format":null},"input":{"format":{"type":"audio/pcm","rate":2.4e4}}}}}"#,
    ] {
        let arena = bumpalo::Bump::new();
        let bytes = frame.as_bytes();
        let read = Lite::read_in(bytes, &arena).expect("valid JSON");
        assert_eq!(
            codec.authors_instructions_in(bytes, &read),
            codec.authors_instructions(bytes),
            "{frame}"
        );
        assert_eq!(
            codec.uplink_format_in(bytes, &read),
            codec.uplink_format(bytes),
            "{frame}"
        );
    }
}

#[test]
fn exact_integral_sample_rate_spellings_select_the_same_native_format() {
    for rate in ["24000", "24000.00", "2.4e4"] {
        let frame = format!(
            r#"{{"session":{{"audio":{{"input":{{"format":{{"type":"audio/pcm","rate":{rate}}}}}}}}}}}"#
        );
        assert_eq!(
            OpenAiRealtimeCodec.uplink_format(frame.as_bytes()),
            Ok(Some(AudioFormat::Pcm16))
        );
    }
}

#[test]
fn gemini_splice_preserves_unknown_names_that_resemble_a_governed_field() {
    let locked = crate::codec::ir::config::SessionConfig::default();
    let rule = crate::codec::ir::codec::gemini::GeminiLiveCodec.configure_rule(&locked);
    let frame =
        br#"{"setup":{"input_audio_transcription":{},"input__audio_transcription":{"future":1}}}"#;
    let bytes = splice(frame, &rule).unwrap();
    let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert!(value["setup"].get("input_audio_transcription").is_none());
    assert_eq!(value["setup"]["input__audio_transcription"]["future"], 1);
}

/// A locked format replaces the caller's whole: a G.711 format keeps no PCM rate beside it, a shape
/// the provider's schema does not define.
#[test]
fn a_locked_audio_format_replaces_the_callers_whole() {
    let locked = SessionConfig {
        input_audio_format: Some(AudioFormat::G711Alaw),
        output_audio_format: Some(AudioFormat::G711Ulaw),
        ..SessionConfig::default()
    };
    let pcm = serde_json::json!({"type":"audio/pcm","rate":24000});
    let frame = serde_json::to_vec(&serde_json::json!({"type":"session.update","session":{
        "audio":{"input":{"format":pcm},"output":{"format":pcm}}}}))
    .unwrap();
    let out = splice(&frame, &OpenAiRealtimeCodec.configure_rule(&locked)).unwrap();
    let value: Value = serde_json::from_slice(&out).unwrap();
    let audio = &value["session"]["audio"];
    assert_eq!(
        audio["input"]["format"],
        serde_json::json!({"type":"audio/pcma"})
    );
    assert_eq!(
        audio["output"]["format"],
        serde_json::json!({"type":"audio/pcmu"})
    );
}
