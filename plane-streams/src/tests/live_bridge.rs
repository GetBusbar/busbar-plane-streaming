// SPDX-License-Identifier: Apache-2.0
//! Tests for bridging a Gemini Live caller to an OpenAI Realtime member.
use super::*;
use crate::session_unit::Plan;
use base64::Engine as _;
use serde_json::{json, Value};

fn bridge(lock: SessionConfig) -> LiveDuplex {
    LiveDuplex::new(lock, Default::default())
}
fn plain() -> LiveDuplex {
    bridge(SessionConfig {
        model: Some("gpt-realtime".into()),
        ..Default::default()
    })
}
/// One frame in the exact bytes given: member order matters to the Live reader.
fn raw(unit: &mut LiveDuplex, caller: bool, bytes: &[u8]) -> Plan {
    let mut p = Plan::default();
    if caller {
        p.end = unit.caller_piece_into(bytes, &mut p);
    } else {
        unit.far_end_piece_into(bytes, &mut p);
        p.end = unit.closed();
    }
    p
}
fn send(unit: &mut LiveDuplex, caller: bool, event: Value) -> Plan {
    raw(unit, caller, &serde_json::to_vec(&event).unwrap())
}
fn frames(p: &Plan, caller: bool) -> Vec<Value> {
    (if caller { &p.to_caller } else { &p.to_far_end })
        .iter()
        .map(|b| serde_json::from_slice(b).unwrap())
        .collect()
}
fn audits(p: &Plan) -> usize {
    busbar_plugin_sdk::records::Records::new(&p.audit).count()
}
fn says(p: &Plan, text: &str) -> bool {
    String::from_utf8_lossy(&p.audit).contains(text)
}
fn pcm16k(bytes: usize) -> String {
    base64::engine::general_purpose::STANDARD.encode(vec![0u8; bytes])
}
fn updated() -> Value {
    json!({"type":"session.updated","event_id":"e_up","session":{"type":"realtime"}})
}
/// The member takes `setup`: the caller has its `setupComplete`.
fn ready(u: &mut LiveDuplex, setup: Value) -> Plan {
    let p = send(u, true, json!({ "setup": setup }));
    assert_eq!(frames(&p, false)[0]["type"], "session.update");
    let p = send(u, false, updated());
    assert_eq!(frames(&p, true)[0], json!({"setupComplete":{}}));
    p
}
fn usage_done(id: &str, status: &str) -> Value {
    json!({"type":"response.done","event_id":"e_done","response":{"id":id,"object":"realtime.response",
        "status":status,"output":[],"usage":{"total_tokens":30,"input_tokens":20,"output_tokens":10,
        "input_token_details":{"text_tokens":5,"audio_tokens":15},
        "output_token_details":{"text_tokens":4,"audio_tokens":6}}}})
}
fn created(id: &str) -> Value {
    json!({"type":"response.created","event_id":"e_cr","response":{"id":id,"object":"realtime.response","status":"in_progress","output":[]}})
}

/// setup -> session.update merged under the lock: the caller's modality is carried, its
/// instructions and tools are cut as on either native door (the operator's instructions stand),
/// audio is 24 kHz PCM16 both ways, and the caller hears nothing yet.
#[test]
fn setup_becomes_one_session_update_merged_under_the_lock() {
    let mut u = bridge(SessionConfig {
        model: Some("gpt-realtime".into()),
        instructions: Some("locked".into()),
        written: vec!["instructions"],
        ..Default::default()
    });
    assert!(!u.lock_sent());
    let p = send(
        &mut u,
        true,
        json!({"setup":{"model":"models/gpt-realtime",
            "generationConfig":{"responseModalities":["AUDIO"]},
            "systemInstruction":{"parts":[{"text":"the caller's"}]},
            "tools":[{"functionDeclarations":[{"name":"get_weather","description":"weather",
                "parameters":{"type":"OBJECT","properties":{"city":{"type":"STRING"}}}}]}]}}),
    );
    assert!(p.to_caller.is_empty(), "setupComplete waits for the member");
    let far = frames(&p, false);
    assert_eq!(far.len(), 1);
    let session = &far[0]["session"];
    assert_eq!(far[0]["type"], "session.update");
    assert_eq!(session["instructions"], "locked");
    assert_eq!(session["output_modalities"], json!(["audio"]));
    assert_eq!(
        session["audio"]["input"]["format"],
        json!({"type":"audio/pcm","rate":24000})
    );
    assert_eq!(
        session["audio"]["output"]["format"],
        json!({"type":"audio/pcm","rate":24000})
    );
    assert!(session.get("tools").is_none(), "the caller authors no tool");
    assert!(session.get("model").is_none(), "the model rides the dial");
    assert!(u.lock_sent());
    assert_eq!(audits(&p), 0);
}

/// The member's own session.created is swallowed; its session.updated answering the setup is
/// the caller's setupComplete; caller audio sent before it is held, then flushed in order, 16 kHz
/// widened to 24 kHz and counted in the caller's own format.
#[test]
fn session_created_is_swallowed_and_setup_complete_flushes_held_audio() {
    let mut u = plain();
    let p = send(
        &mut u,
        false,
        json!({"type":"session.created","event_id":"e0","session":{"type":"realtime"}}),
    );
    assert!(p.to_caller.is_empty() && p.to_far_end.is_empty());
    send(
        &mut u,
        true,
        json!({"setup":{"model":"models/gpt-realtime"}}),
    );
    let second = send(
        &mut u,
        false,
        json!({"type":"session.created","event_id":"e1","session":{"type":"realtime"}}),
    );
    assert!(
        second.to_caller.is_empty(),
        "session.created is never the caller's"
    );
    // One second of 16 kHz PCM16 (32 bytes a millisecond).
    let audio = json!({"realtimeInput":{"audio":{"mimeType":"audio/pcm;rate=16000","data":pcm16k(32_000)}}});
    let held = send(&mut u, true, audio);
    assert!(held.to_far_end.is_empty(), "held until the member is ready");
    assert_eq!(u.units().totals[4], 0, "held audio is not yet admitted");
    let p = send(&mut u, false, updated());
    assert_eq!(frames(&p, true), [json!({"setupComplete":{}})]);
    let far = frames(&p, false);
    assert_eq!(far.len(), 1);
    assert_eq!(far[0]["type"], "input_audio_buffer.append");
    let widened = base64::engine::general_purpose::STANDARD
        .decode(far[0]["audio"].as_str().unwrap())
        .unwrap();
    assert_eq!(widened.len(), 48_000, "one second of 24 kHz PCM16");
    assert_eq!(u.units().totals[4], 1, "one second, in the caller's format");
    let again = send(&mut u, false, updated());
    assert!(again.to_caller.is_empty(), "one setupComplete per setup");
}

/// realtimeInput.audio at 16 kHz -> input_audio_buffer.append at 24 kHz, once ready.
#[test]
fn realtime_input_audio_is_appended_at_24k() {
    let mut u = plain();
    ready(&mut u, json!({"model":"models/gpt-realtime"}));
    let p = send(
        &mut u,
        true,
        json!({"realtimeInput":{"audio":{"mimeType":"audio/pcm;rate=16000","data":pcm16k(320)}}}),
    );
    let far = frames(&p, false);
    assert_eq!(far.len(), 1);
    let widened = base64::engine::general_purpose::STANDARD
        .decode(far[0]["audio"].as_str().unwrap())
        .unwrap();
    assert_eq!(widened.len(), 480, "10 ms at 24 kHz");
}

/// activityStart/End -> input_audio_buffer.commit + response.create when the caller signals
/// activity itself (automatic detection disabled: turn_detection null on the member).
#[test]
fn activity_end_commits_and_asks_for_a_response() {
    let mut u = plain();
    let p = send(
        &mut u,
        true,
        json!({"setup":{"model":"models/gpt-realtime",
            "realtimeInputConfig":{"automaticActivityDetection":{"disabled":true}}}}),
    );
    let far = frames(&p, false);
    assert_eq!(
        far[0]["session"]["audio"]["input"]["turn_detection"],
        Value::Null
    );
    assert!(far[0]["session"]["audio"]["input"]
        .as_object()
        .unwrap()
        .contains_key("turn_detection"));
    send(&mut u, false, updated());
    let p = send(&mut u, true, json!({"realtimeInput":{"activityStart":{}}}));
    assert!(p.to_far_end.is_empty(), "nothing to interrupt");
    let p = send(&mut u, true, json!({"realtimeInput":{"activityEnd":{}}}));
    assert_eq!(
        frames(&p, false),
        [
            json!({"type":"input_audio_buffer.commit"}),
            json!({"type":"response.create"})
        ]
    );
}

/// clientContent turns -> conversation.item.create in order (user text as input_text, model text
/// as assistant output_text); turnComplete -> response.create.
#[test]
fn client_content_becomes_items_then_a_response() {
    let mut u = plain();
    ready(&mut u, json!({"model":"models/gpt-realtime"}));
    let p = raw(
        &mut u,
        true,
        br#"{"clientContent":{"turns":[{"role":"user","parts":[{"text":"hi"}]},{"role":"model","parts":[{"text":"hello"}]}],"turnComplete":true}}"#,
    );
    assert_eq!(
        frames(&p, false),
        [
            json!({"type":"conversation.item.create","item":{"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}}),
            json!({"type":"conversation.item.create","item":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"hello"}]}}),
            json!({"type":"response.create"}),
        ]
    );
}

/// The member's function call -> toolCall (metered once, at the member); toolResponse ->
/// function_call_output + response.create; a response for a call never made is a drop.
#[test]
fn tool_calls_and_tool_responses_cross_the_bridge() {
    let mut u = plain();
    ready(&mut u, json!({"model":"models/gpt-realtime"}));
    send(&mut u, false, created("resp_1"));
    let added = send(
        &mut u,
        false,
        json!({"type":"response.output_item.added","event_id":"e2","response_id":"resp_1","output_index":0,
            "item":{"id":"item_1","type":"function_call","call_id":"call_1","name":"get_weather","arguments":""}}),
    );
    assert!(added.to_caller.is_empty());
    let done = send(
        &mut u,
        false,
        json!({"type":"response.output_item.done","event_id":"e3","response_id":"resp_1","output_index":0,
            "item":{"id":"item_1","type":"function_call","call_id":"call_1","name":"get_weather","arguments":"{\"city\":\"Paris\"}"}}),
    );
    assert_eq!(
        frames(&done, true),
        [
            json!({"toolCall":{"functionCalls":[{"id":"call_1","name":"get_weather","args":{"city":"Paris"}}]}})
        ]
    );
    let end = send(&mut u, false, usage_done("resp_1", "completed"));
    let end = frames(&end, true);
    assert_eq!(end.len(), 1);
    assert!(
        end[0].get("serverContent").is_none(),
        "the turn continues with the caller's response"
    );
    assert_eq!(end[0]["usageMetadata"]["totalTokenCount"], 30);
    assert_eq!(
        u.units().totals[5],
        1,
        "one tool call, counted at the member"
    );

    let p = send(
        &mut u,
        true,
        json!({"toolResponse":{"functionResponses":[{"id":"call_1","name":"get_weather","response":{"temp_c":18}}]}}),
    );
    let far = frames(&p, false);
    assert_eq!(far.len(), 2);
    assert_eq!(far[0]["item"]["type"], "function_call_output");
    assert_eq!(far[0]["item"]["call_id"], "call_1");
    assert_eq!(
        serde_json::from_str::<Value>(far[0]["item"]["output"].as_str().unwrap()).unwrap(),
        json!({"temp_c":18})
    );
    assert_eq!(far[1], json!({"type":"response.create"}));

    let again = send(
        &mut u,
        true,
        json!({"toolResponse":{"functionResponses":[{"id":"call_1","response":{}}]}}),
    );
    assert!(again.to_far_end.is_empty(), "answered once");
    assert_eq!(audits(&again), 1);
    assert!(says(
        &again,
        "toolResponse.functionResponses.id on openai_realtime"
    ));
}

/// serverContent synthesized: model audio (24 kHz, passed through), model text, the transcripts
/// the caller asked for, and the turn's end with its usageMetadata; the turn's usage is billed.
#[test]
fn model_output_is_synthesized_as_server_content() {
    let mut u = plain();
    ready(
        &mut u,
        json!({"model":"models/gpt-realtime","outputAudioTranscription":{}}),
    );
    send(&mut u, false, created("resp_2"));
    let pos = |kind: &str, member: &str, value: &str| {
        let mut v = json!({"type":kind,"event_id":"e","response_id":"resp_2","item_id":"item_2",
            "output_index":0,"content_index":0});
        v[member] = json!(value);
        v
    };
    let audio = send(
        &mut u,
        false,
        pos("response.output_audio.delta", "delta", "AAAA"),
    );
    assert_eq!(
        frames(&audio, true),
        [
            json!({"serverContent":{"modelTurn":{"parts":[{"inlineData":{"mimeType":"audio/pcm;rate=24000","data":"AAAA"}}]}}})
        ]
    );
    let text = send(
        &mut u,
        false,
        pos("response.output_text.delta", "delta", "hi"),
    );
    assert_eq!(
        frames(&text, true),
        [json!({"serverContent":{"modelTurn":{"parts":[{"text":"hi"}]}}})]
    );
    let said = send(
        &mut u,
        false,
        pos("response.output_audio_transcript.delta", "delta", "hi"),
    );
    assert_eq!(
        frames(&said, true),
        [json!({"serverContent":{"outputTranscription":{"text":"hi"}}})]
    );
    let heard = send(
        &mut u,
        false,
        json!({"type":"conversation.item.input_audio_transcription.completed","event_id":"e8",
            "item_id":"item_0","content_index":0,"transcript":"hello"}),
    );
    assert_eq!(
        frames(&heard, true),
        [json!({"serverContent":{"inputTranscription":{"text":"hello"}}})]
    );
    let end = send(&mut u, false, usage_done("resp_2", "completed"));
    let end = frames(&end, true);
    assert_eq!(end.len(), 1);
    assert_eq!(end[0]["serverContent"]["turnComplete"], true);
    assert_eq!(end[0]["usageMetadata"]["promptTokenCount"], 20);
    assert_eq!(end[0]["usageMetadata"]["responseTokenCount"], 10);
    assert_eq!(end[0]["usageMetadata"]["totalTokenCount"], 30);
    let units = u.units().totals;
    assert_eq!(
        &units[..4],
        &[15, 6, 5, 4],
        "audio in, audio out, text in, text out"
    );
}

/// A caller that did not ask for output transcription is not sent one.
#[test]
fn output_transcription_is_sent_only_when_asked_for() {
    let mut u = plain();
    ready(&mut u, json!({"model":"models/gpt-realtime"}));
    send(&mut u, false, created("resp_3"));
    let said = send(
        &mut u,
        false,
        json!({"type":"response.output_audio_transcript.delta","event_id":"e","response_id":"resp_3",
            "item_id":"i","output_index":0,"content_index":0,"delta":"hi"}),
    );
    assert!(said.to_caller.is_empty());
}

/// The member's detection hears the caller over a response: the caller gets interrupted, and
/// what the cancelled response still says is not sent.
#[test]
fn barge_in_interrupts_and_suppresses_the_cancelled_response() {
    let mut u = plain();
    ready(&mut u, json!({"model":"models/gpt-realtime"}));
    send(&mut u, false, created("resp_4"));
    let p = send(
        &mut u,
        false,
        json!({"type":"input_audio_buffer.speech_started","event_id":"e","audio_start_ms":100,"item_id":"i"}),
    );
    assert_eq!(
        frames(&p, true),
        [json!({"serverContent":{"interrupted":true}})]
    );
    let late = send(
        &mut u,
        false,
        json!({"type":"response.output_audio.delta","event_id":"e","response_id":"resp_4","item_id":"i",
            "output_index":0,"content_index":0,"delta":"AAAA"}),
    );
    assert!(late.to_caller.is_empty());
    let end = frames(
        &send(&mut u, false, usage_done("resp_4", "cancelled")),
        true,
    );
    assert_eq!(end.len(), 1, "no second interruption: {end:?}");
    assert_eq!(end[0]["serverContent"]["turnComplete"], true);
}

/// goAway{timeLeft:"0s"} on every cut (budget, ceiling, a refused model), the drain window on a
/// drain; the member closing before it took the setup (7111), or after its own session limit
/// (7112), is Live's goAway too.
#[test]
fn every_end_is_rendered_as_go_away() {
    for (code, seconds, left) in [
        ("budget_exhausted", 0, "0s"),
        ("invalid_model", 0, "0s"),
        ("server_draining", 30, "30s"),
    ] {
        let mut u = plain();
        ready(&mut u, json!({"model":"models/gpt-realtime"}));
        let mut p = Plan::default();
        u.close_with_reason_into(code, seconds, &mut p);
        assert_eq!(
            frames(&p, true),
            [json!({"goAway":{"timeLeft":left}})],
            "{code}"
        );
        assert!(u.closed());
    }
    let mut u = plain();
    let mut p = Plan::default();
    u.close_at_ceiling_into(600, &mut p);
    assert_eq!(frames(&p, true), [json!({"goAway":{"timeLeft":"0s"}})]);

    let mut u = plain();
    send(
        &mut u,
        true,
        json!({"setup":{"model":"models/gpt-realtime"}}),
    );
    let mut p = Plan::default();
    u.far_closed(&mut p);
    assert_eq!(frames(&p, true), [json!({"goAway":{"timeLeft":"0s"}})]);
    assert!(u.closed());

    let mut u = plain();
    send(
        &mut u,
        true,
        json!({"setup":{"model":"models/gpt-realtime"}}),
    );
    let refused = send(
        &mut u,
        false,
        json!({"type":"error","event_id":"e","error":{"type":"invalid_request_error","message":"bad"}}),
    );
    assert_eq!(
        frames(&refused, true),
        [json!({"goAway":{"timeLeft":"0s"}})]
    );
    assert!(refused.end);

    let mut u = plain();
    ready(&mut u, json!({"model":"models/gpt-realtime"}));
    let limit = send(
        &mut u,
        false,
        json!({"type":"error","event_id":"e","error":{"type":"invalid_request_error","code":"session_expired","message":"limit"}}),
    );
    assert!(limit.to_caller.is_empty() && audits(&limit) == 0);
    let mut p = Plan::default();
    u.far_closed(&mut p);
    assert_eq!(frames(&p, true), [json!({"goAway":{"timeLeft":"0s"}})]);
}

/// Each loss raises 7110 and exactly one degraded row per session and path, with the text
/// `<path> on openai_realtime` (request) or `<path> from openai_realtime` (response).
#[test]
fn each_drop_is_audited_once_per_session() {
    let mut u = plain();
    let p = send(
        &mut u,
        true,
        json!({"setup":{"model":"models/gpt-realtime","sessionResumption":{},
            "generationConfig":{"speechConfig":{"voiceConfig":{"prebuiltVoiceConfig":{"voiceName":"Kore"}}}}}}),
    );
    assert_eq!(audits(&p), 2, "{:?}", String::from_utf8_lossy(&p.audit));
    assert!(says(&p, "setup.sessionResumption on openai_realtime"));
    assert!(says(
        &p,
        "setup.generationConfig.speechConfig on openai_realtime"
    ));
    assert!(frames(&p, false)[0]["session"]["audio"]["output"]
        .get("voice")
        .is_none());
    send(&mut u, false, updated());
    for i in 0..2 {
        let p = send(
            &mut u,
            true,
            json!({"realtimeInput":{"video":{"mimeType":"image/jpeg","data":"AAAA"}}}),
        );
        assert!(p.to_far_end.is_empty());
        assert_eq!(audits(&p), usize::from(i == 0));
        if i == 0 {
            assert!(says(&p, "realtimeInput.video on openai_realtime"));
        }
    }
    let p = send(
        &mut u,
        false,
        json!({"type":"error","event_id":"e","error":{"type":"invalid_request_error","message":"bad"}}),
    );
    assert!(p.to_caller.is_empty(), "Live has no in-band error");
    assert!(says(&p, "error from openai_realtime"));
}

/// Caller input before the member is ready is bounded: past `held_events` the session ends with
/// 7117, rendered as goAway.
#[test]
fn held_input_past_its_bound_ends_the_session() {
    let mut u = LiveDuplex::new(
        SessionConfig::default(),
        Limits {
            held_events: 1,
            ..Default::default()
        },
    );
    send(&mut u, true, json!({"setup":{"model":"models/m"}}));
    let audio =
        json!({"realtimeInput":{"audio":{"mimeType":"audio/pcm;rate=16000","data":pcm16k(32)}}});
    assert!(!send(&mut u, true, audio.clone()).end);
    let p = send(&mut u, true, audio);
    assert!(p.end);
    assert_eq!(frames(&p, true), [json!({"goAway":{"timeLeft":"0s"}})]);
}

/// A function call completed by `response.function_call_arguments.done` is told to the caller
/// then, named from the item that opened it; the item's own end does not tell it again.
#[test]
fn a_call_is_told_once_at_its_arguments_end() {
    let mut u = plain();
    ready(&mut u, json!({"model":"models/gpt-realtime"}));
    send(&mut u, false, created("resp_5"));
    send(
        &mut u,
        false,
        json!({"type":"response.output_item.added","event_id":"e2","response_id":"resp_5","output_index":0,
            "item":{"id":"item_5","type":"function_call","call_id":"call_5","name":"lookup","arguments":""}}),
    );
    let args = send(
        &mut u,
        false,
        json!({"type":"response.function_call_arguments.done","event_id":"e3","response_id":"resp_5",
            "item_id":"item_5","output_index":0,"call_id":"call_5","arguments":"{\"q\":1}"}),
    );
    assert_eq!(
        frames(&args, true),
        [json!({"toolCall":{"functionCalls":[{"id":"call_5","name":"lookup","args":{"q":1}}]}})]
    );
    let item = send(
        &mut u,
        false,
        json!({"type":"response.output_item.done","event_id":"e4","response_id":"resp_5","output_index":0,
            "item":{"id":"item_5","type":"function_call","call_id":"call_5","name":"lookup","arguments":"{\"q\":1}"}}),
    );
    assert!(item.to_caller.is_empty(), "told once");
    assert_eq!(u.units().totals[5], 1);
}

/// The member hearing the caller with no response in progress still tells the Live caller to stop
/// playing what it has: `interrupted`, with nothing suppressed afterwards.
#[test]
fn speech_after_the_response_still_interrupts_playback() {
    let mut u = plain();
    ready(&mut u, json!({"model":"models/gpt-realtime"}));
    let p = send(
        &mut u,
        false,
        json!({"type":"input_audio_buffer.speech_started","event_id":"e","audio_start_ms":5,"item_id":"i"}),
    );
    assert_eq!(
        frames(&p, true),
        [json!({"serverContent":{"interrupted":true}})]
    );
    send(&mut u, false, created("resp_6"));
    let audio = send(
        &mut u,
        false,
        json!({"type":"response.output_audio.delta","event_id":"e","response_id":"resp_6","item_id":"i",
            "output_index":0,"content_index":0,"delta":"AAAA"}),
    );
    assert_eq!(frames(&audio, true).len(), 1, "the next response is heard");
}

/// A response that ended in a function call leaves Live's model turn open for the caller's
/// toolResponse (its end states the usage alone). The member hearing the caller before any
/// continuation started interrupts that open turn, and Live ends an interrupted turn:
/// `interrupted`, then `turnComplete`, once. With no turn open, speech is `interrupted` alone.
#[test]
fn speech_after_a_tool_call_turn_interrupts_and_ends_the_open_turn() {
    let mut u = plain();
    ready(&mut u, json!({"model":"models/gpt-realtime"}));
    send(&mut u, false, created("resp_7"));
    send(
        &mut u,
        false,
        json!({"type":"response.output_item.added","event_id":"e2","response_id":"resp_7","output_index":0,
            "item":{"id":"item_7","type":"function_call","call_id":"call_7","name":"lookup","arguments":""}}),
    );
    send(
        &mut u,
        false,
        json!({"type":"response.function_call_arguments.done","event_id":"e3","response_id":"resp_7",
            "item_id":"item_7","output_index":0,"call_id":"call_7","arguments":"{\"q\":1}"}),
    );
    let end = frames(
        &send(&mut u, false, usage_done("resp_7", "completed")),
        true,
    );
    assert!(end[0].get("serverContent").is_none(), "the turn stays open");
    send(
        &mut u,
        true,
        json!({"toolResponse":{"functionResponses":[{"id":"call_7","name":"lookup","response":{"r":2}}]}}),
    );
    let speech = || json!({"type":"input_audio_buffer.speech_started","event_id":"e","audio_start_ms":9,"item_id":"i"});
    let p = send(&mut u, false, speech());
    assert_eq!(
        frames(&p, true),
        [
            json!({"serverContent":{"interrupted":true}}),
            json!({"serverContent":{"turnComplete":true}})
        ]
    );
    let again = send(&mut u, false, speech());
    assert_eq!(
        frames(&again, true),
        [json!({"serverContent":{"interrupted":true}})],
        "the turn ended once"
    );
}

#[test]
fn a_bridged_live_session_cut_with_a_turn_open_and_no_report_is_marked_truncated_once() {
    let truncated = Some(crate::session_unit::UsageUnread {
        reason: crate::codec::ir::codec::UNREAD_TRUNCATED,
        dialect: crate::provider::OPENAI_REALTIME,
    });
    let audio = || json!({"realtimeInput":{"audio":{"mimeType":"audio/pcm;rate=16000","data":pcm16k(320)}}});
    let setup = || json!({"model":"models/gpt-realtime"});

    let mut u = plain();
    ready(&mut u, setup());
    send(&mut u, true, audio());
    let mut p = Plan::default();
    u.far_closed(&mut p);
    assert_eq!(
        u.units().unread,
        truncated,
        "counted caller audio with no report: the far end's count never came"
    );
    let mut p = Plan::default();
    u.close_with_reason_into("budget_exhausted", 0, &mut p);
    u.end_session();
    assert_eq!(u.units().unread, truncated, "one mark");

    let mut u = plain();
    ready(&mut u, setup());
    send(&mut u, false, created("resp_1"));
    send(
        &mut u,
        false,
        json!({"type":"response.output_item.added","event_id":"e2","response_id":"resp_1","output_index":0,
            "item":{"id":"item_1","type":"function_call","call_id":"call_1","name":"get_weather","arguments":""}}),
    );
    u.end_session();
    assert_eq!(
        u.units().unread,
        truncated,
        "the open turn's report never came"
    );
    // CLASSES[5] is the tool calls.
    assert_eq!(u.units().totals[5], 1, "the rows read stand");

    let mut u = plain();
    ready(&mut u, setup());
    send(&mut u, true, audio());
    send(&mut u, false, created("resp_2"));
    send(&mut u, false, usage_done("resp_2", "completed"));
    u.end_session();
    assert_eq!(u.units().unread, None, "the turn's report came");

    let mut u = plain();
    ready(&mut u, setup());
    u.end_session();
    assert_eq!(u.units().unread, None, "no turn was open");

    let mut u = plain();
    ready(&mut u, setup());
    send(&mut u, true, audio());
    send(
        &mut u,
        false,
        json!({"type":"response.done","event_id":"e_done","response":{"id":"resp_3",
            "object":"realtime.response","status":"completed","output":[],"usage":"n/a"}}),
    );
    send(&mut u, true, audio());
    u.end_session();
    assert_eq!(
        u.units().unread,
        Some(crate::session_unit::UsageUnread {
            reason: crate::codec::ir::codec::UNREAD_DECODE,
            dialect: crate::provider::OPENAI_REALTIME,
        }),
        "a session already marked unreadable is never marked twice"
    );
}

/// A member that opens more function calls than `calls` without ever finishing one ends the
/// session with the bridge bound (7117), rendered as goAway, instead of growing without limit.
#[test]
fn opened_calls_past_their_bound_end_the_session() {
    let mut u = LiveDuplex::new(
        SessionConfig {
            model: Some("gpt-realtime".into()),
            ..Default::default()
        },
        Limits {
            calls: 2,
            ..Default::default()
        },
    );
    ready(&mut u, json!({"model":"models/gpt-realtime"}));
    send(&mut u, false, created("resp_1"));
    let open = |u: &mut LiveDuplex, n: u32| {
        send(
            u,
            false,
            json!({"type":"response.output_item.added","event_id":"e2","response_id":"resp_1","output_index":n,
                "item":{"id":format!("item_{n}"),"type":"function_call","call_id":format!("call_{n}"),"name":"f","arguments":""}}),
        )
    };
    assert!(!open(&mut u, 0).end);
    assert!(!open(&mut u, 1).end);
    let p = open(&mut u, 2);
    assert!(p.end);
    assert_eq!(frames(&p, true), [json!({"goAway":{"timeLeft":"0s"}})]);
}

/// Valid ProtoJSON URL-safe base64 audio (`-` and `_`) normalizes to standard base64 on 16 kHz
/// conversion, 24 kHz passthrough, and history turns with decoded-byte accounting intact; invalid
/// audio payloads route through the bridge's loss handling.
#[test]
fn url_safe_gemini_audio_forwards_normalized_and_invalid_audio_records_loss() {
    let mut u = plain();
    ready(&mut u, json!({"model":"models/gpt-realtime"}));

    // [0xfb, 0xff] encodes as `+/8=` in standard base64 and `-_8=` in URL-safe base64.
    // 1 second of 16 kHz PCM16 = 32,000 bytes -> widens to 48,000 bytes at 24 kHz and admits 1s.
    let pcm_16k: Vec<u8> = [0xfb_u8, 0xff_u8].repeat(16_000);
    let url_16k = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&pcm_16k);
    assert!(url_16k.contains('-') && url_16k.contains('_'));
    let p = send(
        &mut u,
        true,
        json!({"realtimeInput":{"audio":{"mimeType":"audio/pcm;rate=16000","data":url_16k}}}),
    );
    let far = frames(&p, false);
    assert_eq!(far.len(), 1, "16 kHz URL-safe audio must be forwarded");
    assert_eq!(far[0]["type"], "input_audio_buffer.append");
    let out_b64 = far[0]["audio"].as_str().expect("standard base64 audio");
    assert!(!out_b64.contains(['-', '_']));
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(out_b64)
        .expect("valid standard base64");
    assert_eq!(decoded.len(), 48_000, "1 second at 24 kHz PCM16");
    assert_eq!(u.units().totals[4], 1, "16 kHz decoded audio accounted");

    // 1 second of 24 kHz URL-safe passthrough normalizes to standard base64 and admits +1s.
    let pcm_24k: Vec<u8> = [0xfb_u8, 0xff_u8].repeat(24_000);
    let url_24k = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&pcm_24k);
    let std_24k = base64::engine::general_purpose::STANDARD.encode(&pcm_24k);
    assert!(url_24k.contains('-') && url_24k.contains('_'));
    let p = send(
        &mut u,
        true,
        json!({"realtimeInput":{"audio":{"mimeType":"audio/pcm;rate=24000","data":url_24k}}}),
    );
    let far = frames(&p, false);
    assert_eq!(far.len(), 1, "24 kHz URL-safe audio must be forwarded");
    assert_eq!(far[0]["type"], "input_audio_buffer.append");
    assert_eq!(far[0]["audio"], std_24k);
    assert_eq!(u.units().totals[4], 2, "24 kHz decoded audio accounted");

    // History audio (16 kHz) also accepts URL-safe base64.
    let hist_16k =
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode([0xfb_u8, 0xff_u8].repeat(160));
    let p = send(
        &mut u,
        true,
        json!({"clientContent":{"turns":[{"role":"user","parts":[{"inlineData":{"mimeType":"audio/pcm;rate=16000","data":hist_16k}}]}]}}),
    );
    let far = frames(&p, false);
    assert_eq!(far.len(), 1, "history 16 kHz URL-safe audio must forward");
    assert_eq!(far[0]["type"], "conversation.item.create");
    let hist_b64 = far[0]["item"]["content"][0]["audio"]
        .as_str()
        .expect("standard base64 history audio");
    assert!(!hist_b64.contains(['-', '_']));
    assert!(base64::engine::general_purpose::STANDARD
        .decode(hist_b64)
        .is_ok());

    // Invalid base64 routes through existing loss handling instead of disappearing silently.
    let p = send(
        &mut u,
        true,
        json!({"realtimeInput":{"audio":{"mimeType":"audio/pcm;rate=16000","data":"***not-base64***"}}}),
    );
    assert!(frames(&p, false).is_empty());
    assert!(
        audits(&p) >= 1 && says(&p, "realtimeInput.audio.data"),
        "invalid audio must record bridge loss"
    );
}

/// Translated Gemini `usageMetadata` includes `unitemized` in `totalTokenCount` and emits nonzero
/// `IMAGE` and `VIDEO` prompt detail rows.
#[test]
fn translated_gemini_usage_preserves_unitemized_total_and_image_video_modalities() {
    let mut u = plain();
    ready(&mut u, json!({"model":"models/gpt-realtime"}));
    send(&mut u, false, created("resp_usage"));
    let p = send(
        &mut u,
        false,
        json!({
            "type": "response.done",
            "event_id": "e_usage",
            "response": {
                "id": "resp_usage",
                "object": "realtime.response",
                "status": "completed",
                "output": [],
                "usage": {
                    "total_tokens": 15,
                    "input_tokens": 10,
                    "output_tokens": 2,
                    "input_token_details": {
                        "text_tokens": 4,
                        "audio_tokens": 3,
                        "image_tokens": 3
                    },
                    "output_token_details": {
                        "text_tokens": 2,
                        "audio_tokens": 0
                    }
                }
            }
        }),
    );
    let out = frames(&p, true);
    let meta = &out[0]["usageMetadata"];
    assert_eq!(meta["promptTokenCount"], 10);
    assert_eq!(meta["responseTokenCount"], 2);
    assert_eq!(meta["totalTokenCount"], 15);
    assert_eq!(
        meta["promptTokensDetails"],
        json!([
            {"modality": "TEXT", "tokenCount": 4},
            {"modality": "AUDIO", "tokenCount": 3},
            {"modality": "IMAGE", "tokenCount": 3}
        ])
    );

    // Direct serializer check including nonzero VIDEO modality and unitemized tokens.
    let mut buf = Vec::new();
    let mut plan = Plan::default();
    let full = IrDuplexUsage {
        text_in: 1,
        audio_in: 2,
        image_in: 3,
        video_in: 4,
        text_out: 5,
        audio_out: 6,
        unitemized: 7,
        ..IrDuplexUsage::default()
    };
    serve::turn_end(true, Some(&full), &mut buf, &mut plan);
    let emitted = frames(&plan, true);
    let meta = &emitted[0]["usageMetadata"];
    assert_eq!(meta["promptTokenCount"], 10);
    assert_eq!(meta["responseTokenCount"], 11);
    assert_eq!(meta["totalTokenCount"], 28);
    assert_eq!(
        meta["promptTokensDetails"],
        json!([
            {"modality": "TEXT", "tokenCount": 1},
            {"modality": "AUDIO", "tokenCount": 2},
            {"modality": "IMAGE", "tokenCount": 3},
            {"modality": "VIDEO", "tokenCount": 4}
        ])
    );
}

/// The member's function call `call`, told by its item's end in `response`.
fn call_done(response: &str, call: &str) -> Value {
    json!({"type":"response.output_item.done","event_id":"e3","response_id":response,"output_index":0,
        "item":{"id":format!("item_{call}"),"type":"function_call","call_id":call,"name":"f","arguments":"{}"}})
}
/// The caller's answer to `call`.
fn answer(call: &str) -> Value {
    json!({"toolResponse":{"functionResponses":[{"id":call,"name":"f","response":{"r":1}}]}})
}

/// A clientContent whose `turnComplete` is named before its turns asks for the response after
/// the history it carries.
#[test]
fn a_turn_complete_named_before_its_turns_responds_after_them() {
    let mut u = plain();
    ready(&mut u, json!({"model":"models/gpt-realtime"}));
    let p = raw(
        &mut u,
        true,
        br#"{"clientContent":{"turnComplete":true,"turns":[{"role":"user","parts":[{"text":"hi"}]}]}}"#,
    );
    let far = frames(&p, false);
    assert_eq!(far.len(), 2, "{far:?}");
    assert_eq!(far[0]["type"], "conversation.item.create");
    assert_eq!(far[1], json!({"type":"response.create"}));
}

/// The caller's activity settings are read in snake_case as in camelCase: detection disabled
/// leaves the caller signalling activity, and the detector's knobs reach the member.
#[test]
fn snake_case_activity_settings_are_read() {
    let mut u = plain();
    let p = send(
        &mut u,
        true,
        json!({"setup":{"model":"models/gpt-realtime",
            "realtimeInputConfig":{"automatic_activity_detection":{"disabled":true}}}}),
    );
    let far = frames(&p, false);
    assert_eq!(
        far[0]["session"]["audio"]["input"]["turn_detection"],
        Value::Null
    );
    assert!(far[0]["session"]["audio"]["input"]
        .as_object()
        .unwrap()
        .contains_key("turn_detection"));
    send(&mut u, false, updated());
    let p = send(&mut u, true, json!({"realtimeInput":{"activityEnd":{}}}));
    assert_eq!(
        frames(&p, false),
        [
            json!({"type":"input_audio_buffer.commit"}),
            json!({"type":"response.create"})
        ]
    );

    let mut u = plain();
    let p = send(
        &mut u,
        true,
        json!({"setup":{"model":"models/gpt-realtime",
            "realtimeInputConfig":{"activity_handling":"NO_INTERRUPTION",
                "automatic_activity_detection":{"silence_duration_ms":700}}}}),
    );
    let far = frames(&p, false);
    let vad = &far[0]["session"]["audio"]["input"]["turn_detection"];
    assert_eq!(vad["interrupt_response"], false);
    assert_eq!(vad["silence_duration_ms"], 700);
}

/// A caller that asks for output transcription in snake_case is sent it.
#[test]
fn snake_case_output_transcription_is_sent() {
    let mut u = plain();
    ready(
        &mut u,
        json!({"model":"models/gpt-realtime","output_audio_transcription":{}}),
    );
    send(&mut u, false, created("resp_3"));
    let said = send(
        &mut u,
        false,
        json!({"type":"response.output_audio_transcript.delta","event_id":"e","response_id":"resp_3",
            "item_id":"i","output_index":0,"content_index":0,"delta":"hi"}),
    );
    assert_eq!(
        frames(&said, true),
        [json!({"serverContent":{"outputTranscription":{"text":"hi"}}})]
    );
}

/// A tool response answered while the member's response is in progress is continued once that
/// response ends, never over it.
#[test]
fn a_tool_response_during_a_response_is_continued_after_it_ends() {
    let mut u = plain();
    ready(&mut u, json!({"model":"models/gpt-realtime"}));
    send(&mut u, false, created("resp_1"));
    send(&mut u, false, call_done("resp_1", "call_1"));
    let p = send(&mut u, true, answer("call_1"));
    let far = frames(&p, false);
    assert_eq!(far.len(), 1, "{far:?}");
    assert_eq!(far[0]["item"]["type"], "function_call_output");
    let p = send(&mut u, false, usage_done("resp_1", "completed"));
    assert_eq!(frames(&p, false), [json!({"type":"response.create"})]);
}

/// An interrupted tool turn ends: the caller is told its turn is complete, the continuation its
/// answered calls were owed is not asked for, and its unanswered calls are no longer answerable,
/// whether the interruption cancels a response in progress or follows the turn's end.
#[test]
fn an_interrupted_tool_turn_ends_and_its_calls_are_no_longer_answerable() {
    let mut u = plain();
    ready(&mut u, json!({"model":"models/gpt-realtime"}));
    send(&mut u, false, created("resp_1"));
    send(&mut u, false, call_done("resp_1", "call_1"));
    send(&mut u, false, call_done("resp_1", "call_2"));
    let p = send(&mut u, true, answer("call_1"));
    assert_eq!(frames(&p, false).len(), 1, "continued after the response");
    let p = send(&mut u, true, json!({"realtimeInput":{"activityStart":{}}}));
    assert_eq!(frames(&p, false), [json!({"type":"response.cancel"})]);
    assert_eq!(
        frames(&p, true),
        [
            json!({"serverContent":{"interrupted":true}}),
            json!({"toolCallCancellation":{"ids":["call_2"]}})
        ]
    );
    let p = send(&mut u, false, usage_done("resp_1", "cancelled"));
    assert!(
        p.to_far_end.is_empty(),
        "no continuation of an interrupted turn"
    );
    let end = frames(&p, true);
    assert_eq!(end.len(), 1, "{end:?}");
    assert_eq!(end[0]["serverContent"]["turnComplete"], true);
    let p = send(&mut u, true, answer("call_2"));
    assert!(
        p.to_far_end.is_empty(),
        "the interrupted turn's call is closed"
    );

    let mut u = plain();
    ready(&mut u, json!({"model":"models/gpt-realtime"}));
    send(&mut u, false, created("resp_2"));
    send(&mut u, false, call_done("resp_2", "call_3"));
    send(&mut u, false, usage_done("resp_2", "completed"));
    let p = send(
        &mut u,
        false,
        json!({"type":"input_audio_buffer.speech_started","event_id":"e","audio_start_ms":9,"item_id":"i"}),
    );
    assert_eq!(
        frames(&p, true),
        [
            json!({"serverContent":{"interrupted":true}}),
            json!({"toolCallCancellation":{"ids":["call_3"]}}),
            json!({"serverContent":{"turnComplete":true}})
        ]
    );
    let p = send(&mut u, true, answer("call_3"));
    assert!(
        p.to_far_end.is_empty(),
        "the interrupted turn's call is closed"
    );
}

/// The bound on open calls counts calls told and awaiting their result with those opened and not
/// yet told; the calls one response tells are bounded too, however fast the caller answers them.
#[test]
fn open_and_told_calls_are_bounded() {
    let mut u = LiveDuplex::new(
        SessionConfig {
            model: Some("gpt-realtime".into()),
            ..Default::default()
        },
        Limits {
            calls: 2,
            ..Default::default()
        },
    );
    ready(&mut u, json!({"model":"models/gpt-realtime"}));
    send(&mut u, false, created("resp_1"));
    let open = |u: &mut LiveDuplex, n: u32| {
        send(
            u,
            false,
            json!({"type":"response.output_item.added","event_id":"e2","response_id":"resp_1","output_index":n,
                "item":{"id":format!("item_call_{n}"),"type":"function_call","call_id":format!("call_{n}"),"name":"f","arguments":""}}),
        )
    };
    assert!(!open(&mut u, 0).end);
    assert!(!send(&mut u, false, call_done("resp_1", "call_0")).end);
    assert!(!open(&mut u, 1).end);
    let p = open(&mut u, 2);
    assert!(p.end, "a told call awaiting its result is open");
    assert_eq!(frames(&p, true), [json!({"goAway":{"timeLeft":"0s"}})]);

    let mut u = LiveDuplex::new(
        SessionConfig {
            model: Some("gpt-realtime".into()),
            ..Default::default()
        },
        Limits {
            item_ids: 2,
            ..Default::default()
        },
    );
    ready(&mut u, json!({"model":"models/gpt-realtime"}));
    send(&mut u, false, created("resp_1"));
    for call in ["call_a", "call_b"] {
        assert!(!send(&mut u, false, call_done("resp_1", call)).end);
        assert!(!send(&mut u, true, answer(call)).end);
    }
    let p = send(&mut u, false, call_done("resp_1", "call_c"));
    assert!(p.end, "the calls one response tells are bounded");
    assert_eq!(frames(&p, true), [json!({"goAway":{"timeLeft":"0s"}})]);
}

/// A continuation already asked for and not yet started is not asked for again: a second answer
/// waits for it to end. A continuation the member refused is asked for with the next answer.
#[test]
fn a_continuation_in_flight_is_not_asked_for_twice() {
    let mut u = plain();
    ready(&mut u, json!({"model":"models/gpt-realtime"}));
    send(&mut u, false, created("resp_1"));
    send(&mut u, false, call_done("resp_1", "call_a"));
    send(&mut u, false, call_done("resp_1", "call_b"));
    send(&mut u, false, usage_done("resp_1", "completed"));
    let p = send(&mut u, true, answer("call_a"));
    let far = frames(&p, false);
    assert_eq!(far.len(), 2, "{far:?}");
    assert_eq!(far[1], json!({"type":"response.create"}));
    let p = send(&mut u, true, answer("call_b"));
    let far = frames(&p, false);
    assert_eq!(far.len(), 1, "one continuation in flight: {far:?}");
    assert_eq!(far[0]["item"]["type"], "function_call_output");
    send(&mut u, false, created("resp_2"));
    let p = send(&mut u, false, usage_done("resp_2", "completed"));
    assert_eq!(frames(&p, false), [json!({"type":"response.create"})]);

    let mut u = plain();
    ready(&mut u, json!({"model":"models/gpt-realtime"}));
    send(&mut u, false, created("resp_1"));
    send(&mut u, false, call_done("resp_1", "call_a"));
    send(&mut u, false, call_done("resp_1", "call_b"));
    send(&mut u, false, usage_done("resp_1", "completed"));
    send(&mut u, true, answer("call_a"));
    let p = send(
        &mut u,
        false,
        json!({"type":"error","event_id":"e_err","error":{"type":"invalid_request_error",
            "code":"conversation_already_has_active_response","message":"busy"}}),
    );
    assert!(p.to_far_end.is_empty() && p.to_caller.is_empty());
    let p = send(&mut u, true, answer("call_b"));
    let far = frames(&p, false);
    assert_eq!(far.len(), 2, "{far:?}");
    assert_eq!(far[1], json!({"type":"response.create"}));
    send(&mut u, false, created("resp_2"));
    let p = send(&mut u, false, usage_done("resp_2", "completed"));
    assert!(
        p.to_far_end.is_empty(),
        "the refused continuation was asked for once"
    );
}

/// A Live caller that signals its own activity, ready.
fn manual() -> LiveDuplex {
    let mut u = plain();
    send(
        &mut u,
        true,
        json!({"setup":{"model":"models/gpt-realtime",
            "realtimeInputConfig":{"automaticActivityDetection":{"disabled":true}}}}),
    );
    send(&mut u, false, updated());
    u
}
fn speech() -> Value {
    json!({"type":"input_audio_buffer.speech_started","event_id":"e","audio_start_ms":9,"item_id":"i"})
}
fn audio_delta(response: &str) -> Value {
    json!({"type":"response.output_audio.delta","event_id":"e","response_id":response,"item_id":"i",
        "output_index":0,"content_index":0,"delta":"AAAA"})
}
fn added_call(response: &str, call: &str) -> Value {
    json!({"type":"response.output_item.added","event_id":"e2","response_id":response,"output_index":0,
        "item":{"id":format!("item_{call}"),"type":"function_call","call_id":call,"name":"f","arguments":""}})
}

/// The caller's own `activityStart` interrupts a model turn a function call left open, as the
/// member's detection of it does. The caller learns which call was cancelled before turnComplete.
#[test]
fn the_callers_activity_start_interrupts_a_tool_turn_left_open() {
    let mut u = manual();
    send(&mut u, false, created("resp_1"));
    send(&mut u, false, call_done("resp_1", "call_1"));
    let end = send(&mut u, false, usage_done("resp_1", "completed"));
    assert!(frames(&end, true)[0].get("serverContent").is_none());
    let p = send(&mut u, true, json!({"realtimeInput":{"activityStart":{}}}));
    assert!(p.to_far_end.is_empty(), "no response is in progress");
    assert_eq!(
        frames(&p, true),
        [
            json!({"serverContent":{"interrupted":true}}),
            json!({"toolCallCancellation":{"ids":["call_1"]}}),
            json!({"serverContent":{"turnComplete":true}})
        ]
    );
    let p = send(&mut u, true, answer("call_1"));
    assert!(
        p.to_far_end.is_empty(),
        "the interrupted turn's call is closed"
    );
}

/// A response asked for before the caller spoke, and started after, belongs to the interrupted
/// turn: it is cancelled as it starts, nothing it says is heard, and its end tells the caller
/// nothing. The next response is heard.
#[test]
fn a_response_asked_for_before_the_caller_spoke_is_never_heard() {
    let mut u = plain();
    ready(&mut u, json!({"model":"models/gpt-realtime"}));
    let p = send(&mut u, true, json!({"realtimeInput":{"text":"hi"}}));
    assert_eq!(
        frames(&p, false).last(),
        Some(&json!({"type":"response.create"}))
    );
    let p = send(&mut u, false, speech());
    assert_eq!(
        frames(&p, true),
        [json!({"serverContent":{"interrupted":true}})]
    );
    let p = send(&mut u, false, created("resp_1"));
    assert_eq!(frames(&p, false), [json!({"type":"response.cancel"})]);
    let p = send(&mut u, false, audio_delta("resp_1"));
    assert!(p.to_caller.is_empty(), "the stale response is not heard");
    let p = send(&mut u, false, usage_done("resp_1", "cancelled"));
    assert!(p.to_caller.is_empty(), "its turn ended at the interruption");
    send(&mut u, false, created("resp_2"));
    let p = send(&mut u, false, audio_delta("resp_2"));
    assert_eq!(frames(&p, true).len(), 1, "the next response is heard");
}

/// An error that is no refusal of the response asked for (an item's, the audio's) leaves the
/// continuation in flight: a second answer still waits for it.
#[test]
fn an_error_of_another_kind_leaves_the_continuation_in_flight() {
    let mut u = plain();
    ready(&mut u, json!({"model":"models/gpt-realtime"}));
    send(&mut u, false, created("resp_1"));
    send(&mut u, false, call_done("resp_1", "call_a"));
    send(&mut u, false, call_done("resp_1", "call_b"));
    send(&mut u, false, usage_done("resp_1", "completed"));
    let p = send(&mut u, true, answer("call_a"));
    assert_eq!(frames(&p, false).len(), 2);
    let p = send(
        &mut u,
        false,
        json!({"type":"error","event_id":"e_err","error":{"type":"invalid_request_error",
            "code":"invalid_value","message":"bad item"}}),
    );
    assert!(p.to_far_end.is_empty());
    let p = send(&mut u, true, answer("call_b"));
    let far = frames(&p, false);
    assert_eq!(far.len(), 1, "one continuation in flight: {far:?}");
    assert_eq!(far[0]["item"]["type"], "function_call_output");
}

/// The member refusing the caller's own `response.create` leaves it owed: it is asked for once,
/// when the response in progress ends, and owes no continuation beside it, even with a tool turn
/// left open.
#[test]
fn a_refused_caller_response_is_asked_for_once_when_the_one_in_progress_ends() {
    let mut u = plain();
    ready(&mut u, json!({"model":"models/gpt-realtime"}));
    send(&mut u, false, created("resp_1"));
    send(&mut u, false, call_done("resp_1", "call_a"));
    send(&mut u, false, usage_done("resp_1", "completed"));
    let p = send(&mut u, true, json!({"realtimeInput":{"text":"hi"}}));
    assert_eq!(
        frames(&p, false).last(),
        Some(&json!({"type":"response.create"}))
    );
    send(
        &mut u,
        false,
        json!({"type":"error","event_id":"e_err","error":{"type":"invalid_request_error",
            "code":"conversation_already_has_active_response","message":"busy"}}),
    );
    send(&mut u, false, created("resp_2"));
    let p = send(&mut u, false, usage_done("resp_2", "completed"));
    assert_eq!(frames(&p, false), [json!({"type":"response.create"})]);
    send(&mut u, false, created("resp_3"));
    let p = send(&mut u, false, usage_done("resp_3", "completed"));
    assert!(p.to_far_end.is_empty(), "nothing more is owed");
}

/// A response that ends without its `response.created` having been read is no longer in flight, so
/// the next answer is continued at once.
#[test]
fn a_response_ended_unseen_is_no_longer_in_flight() {
    let mut u = plain();
    ready(&mut u, json!({"model":"models/gpt-realtime"}));
    send(&mut u, false, created("resp_1"));
    send(&mut u, false, call_done("resp_1", "call_a"));
    send(&mut u, false, call_done("resp_1", "call_b"));
    send(&mut u, false, usage_done("resp_1", "completed"));
    let p = send(&mut u, true, answer("call_a"));
    assert_eq!(frames(&p, false).len(), 2);
    send(&mut u, false, usage_done("resp_2", "completed"));
    let p = send(&mut u, true, answer("call_b"));
    let far = frames(&p, false);
    assert_eq!(far.len(), 2, "{far:?}");
    assert_eq!(far[1], json!({"type":"response.create"}));
}

/// A failed response ends its model turn, a function call it asked for included: the caller is
/// told the turn is complete and the call is no longer answerable.
#[test]
fn a_failed_response_ends_its_tool_turn() {
    let mut u = plain();
    ready(&mut u, json!({"model":"models/gpt-realtime"}));
    send(&mut u, false, created("resp_1"));
    send(&mut u, false, call_done("resp_1", "call_1"));
    let end = frames(&send(&mut u, false, usage_done("resp_1", "failed")), true);
    assert_eq!(end.len(), 1, "{end:?}");
    assert_eq!(end[0]["serverContent"]["turnComplete"], true);
    let p = send(&mut u, true, answer("call_1"));
    assert!(p.to_far_end.is_empty(), "the failed turn's call is closed");
}

/// A cancelled response too wide for the bounded reader is still read as cancelled: the caller
/// that heard it is told of the interruption, then of the turn's end.
#[test]
fn an_oversized_cancelled_response_still_interrupts() {
    let mut u = plain();
    ready(&mut u, json!({"model":"models/gpt-realtime"}));
    send(&mut u, false, created("resp_1"));
    assert_eq!(
        frames(&send(&mut u, false, audio_delta("resp_1")), true).len(),
        1
    );
    let mut done = usage_done("resp_1", "cancelled");
    done["response"]["output"] = json!(vec![0; crate::codec::ir::codec::peek::MAX_LITE_NODES]);
    let said = frames(&send(&mut u, false, done), true);
    assert_eq!(
        said.first(),
        Some(&json!({"serverContent":{"interrupted":true}})),
        "{said:?}"
    );
    assert_eq!(said.last().unwrap()["serverContent"]["turnComplete"], true);
}

/// Replays before and after delivery count once and take one slot only while pending.
#[test]
fn a_replayed_open_of_a_told_call_is_ignored() {
    let mut u = LiveDuplex::new(
        SessionConfig {
            model: Some("gpt-realtime".into()),
            ..Default::default()
        },
        Limits {
            calls: 1,
            ..Default::default()
        },
    );
    ready(&mut u, json!({"model":"models/gpt-realtime"}));
    send(&mut u, false, created("resp_1"));
    send(&mut u, false, added_call("resp_1", "call_1"));
    send(&mut u, false, added_call("resp_1", "call_1"));
    assert_eq!(u.units().totals[5], 1);
    send(&mut u, false, call_done("resp_1", "call_1"));
    send(&mut u, true, answer("call_1"));
    assert!(!send(&mut u, false, added_call("resp_1", "call_1")).end);
    // CLASSES[5] is the tool calls.
    assert_eq!(u.units().totals[5], 1, "the replay is not metered again");
    let p = send(&mut u, false, added_call("resp_1", "call_2"));
    assert!(!p.end, "the replay holds no open-call slot");
}

/// An activity setting the caller gives in both ProtoJSON spellings takes the last one given, as
/// the Gemini reader does, at either level, without discarding the other settings.
#[test]
fn an_activity_setting_in_both_spellings_takes_the_last() {
    let mut u = plain();
    let p = raw(
        &mut u,
        true,
        br#"{"setup":{"model":"models/gpt-realtime","realtimeInputConfig":{"automaticActivityDetection":{"silenceDurationMs":300},"automatic_activity_detection":{"disabled":true}}}}"#,
    );
    assert_eq!(
        frames(&p, false)[0]["session"]["audio"]["input"]["turn_detection"],
        Value::Null
    );

    let mut u = plain();
    let p = raw(
        &mut u,
        true,
        br#"{"setup":{"model":"models/gpt-realtime","realtimeInputConfig":{"activityHandling":"NO_INTERRUPTION","automaticActivityDetection":{"silenceDurationMs":300,"silence_duration_ms":700}}}}"#,
    );
    let far = frames(&p, false);
    let vad = &far[0]["session"]["audio"]["input"]["turn_detection"];
    assert_eq!(vad["silence_duration_ms"], 700);
    assert_eq!(vad["interrupt_response"], false);
}

#[test]
fn projected_tool_opens_share_identity_with_typed_events() {
    let mut u = plain();
    ready(&mut u, json!({"model":"models/gpt-realtime"}));
    let mut wide = added_call("r", "c");
    wide["item"]["extension"] = json!(vec![0; crate::codec::ir::codec::peek::MAX_LITE_NODES]);
    let p = send(&mut u, false, wide);
    assert!(says(&p, "response.output_item.added"));
    assert!(p.to_caller.is_empty());
    assert_eq!(u.units().totals[5], 1);
    send(&mut u, false, added_call("r", "c"));
    let p = send(&mut u, false, call_done("r", "c"));
    assert_eq!(
        frames(&p, true)[0]["toolCall"]["functionCalls"][0]["id"],
        "c"
    );
    send(&mut u, false, usage_done("r", "completed"));
    assert_eq!(u.units().totals[5], 1);
}

#[test]
fn provider_cancellation_identifies_all_outstanding_calls_once() {
    let mut u = plain();
    ready(&mut u, json!({"model":"models/gpt-realtime"}));
    send(&mut u, false, created("r"));
    for id in ["a", "b"] {
        send(&mut u, false, call_done("r", id));
    }
    let p = send(&mut u, false, usage_done("r", "cancelled"));
    let events = frames(&p, true);
    assert_eq!(events.len(), 3);
    assert_eq!(events[0]["serverContent"]["interrupted"], true);
    assert_eq!(events[1], json!({"toolCallCancellation":{"ids":["a","b"]}}));
    assert_eq!(events[2]["serverContent"]["turnComplete"], true);
}

#[test]
fn no_interruption_preserves_output_and_answerable_calls() {
    for manual in [false, true] {
        let mut u = plain();
        ready(
            &mut u,
            json!({"model":"models/gpt-realtime","realtimeInputConfig":{
                "activityHandling":"NO_INTERRUPTION","automaticActivityDetection":{"disabled":manual}
            }}),
        );
        send(&mut u, false, created("r"));
        send(&mut u, false, call_done("r", "c"));
        let activity = || {
            if manual {
                json!({"realtimeInput":{"activityStart":{}}})
            } else {
                speech()
            }
        };
        assert_eq!(send(&mut u, manual, activity()), Plan::default());
        assert_eq!(
            frames(&send(&mut u, false, audio_delta("r")), true).len(),
            1
        );
        send(&mut u, false, usage_done("r", "completed"));
        assert_eq!(send(&mut u, manual, activity()), Plan::default());
        assert_eq!(frames(&send(&mut u, true, answer("c")), false).len(), 2);
    }
}

#[test]
fn held_history_audio_shares_the_realtime_duration_limit() {
    let mut u = plain();
    u.limits.held_audio_ms = 2;
    send(
        &mut u,
        true,
        json!({"setup":{"model":"models/gpt-realtime"}}),
    );
    let part = json!({"inlineData":{"mimeType":"audio/pcm;rate=16000","data":pcm16k(32)}});
    let history = json!({"clientContent":{"turns":[{"role":"user","parts":[&part,&part]}]}});
    assert!(!send(&mut u, true, history).end);
    let p = send(
        &mut u,
        true,
        json!({"realtimeInput":{"audio":part["inlineData"]}}),
    );
    assert!(p.end);
    assert_eq!(u.units().totals[4], 0);
    assert!(p.to_far_end.is_empty());
}

#[test]
fn an_incomplete_24khz_sample_is_neither_forwarded_nor_metered() {
    let mut u = plain();
    ready(&mut u, json!({"model":"models/gpt-realtime"}));
    let p = send(
        &mut u,
        true,
        json!({"realtimeInput":{"audio":{
            "mimeType":"audio/pcm;rate=24000","data":pcm16k(48_001)
        }}}),
    );
    assert!(p.to_far_end.is_empty());
    assert!(says(&p, "realtimeInput.audio.data"));
    assert_eq!(u.units().totals[4], 0);
}

/// The caller's text during a response is answered once that response ends: a `response.create`
/// sent while it is in progress is refused by the member and the text is never answered.
#[test]
fn text_sent_during_a_response_is_answered_once_it_ends() {
    let mut u = plain();
    ready(&mut u, json!({"model":"models/gpt-realtime"}));
    send(&mut u, false, created("r1"));
    send(&mut u, true, json!({"realtimeInput":{"text":"hi"}}));
    let p = send(&mut u, false, usage_done("r1", "completed"));
    assert_eq!(frames(&p, false), [json!({"type":"response.create"})]);
}

/// An interruption silences the model, not the caller: what the caller said is still transcribed.
#[test]
fn the_callers_transcript_is_told_while_the_interrupted_response_is_silenced() {
    let mut u = plain();
    ready(&mut u, json!({"model":"models/gpt-realtime"}));
    send(&mut u, false, created("r"));
    send(&mut u, false, speech());
    let p = send(
        &mut u,
        false,
        json!({"type":"conversation.item.input_audio_transcription.completed","event_id":"e8",
            "item_id":"item_0","content_index":0,"transcript":"hello"}),
    );
    assert_eq!(
        frames(&p, true),
        [json!({"serverContent":{"inputTranscription":{"text":"hello"}}})]
    );
}

/// The response a manual turn's end asked for is still in flight past the end of the one it
/// interrupted, so speaking again makes it stale: it is cancelled as it starts.
#[test]
fn speaking_again_cancels_the_response_the_last_activity_asked_for() {
    let mut u = manual();
    send(&mut u, false, created("r1"));
    let start = || json!({"realtimeInput":{"activityStart":{}}});
    send(&mut u, true, start());
    send(&mut u, true, json!({"realtimeInput":{"activityEnd":{}}}));
    send(&mut u, false, usage_done("r1", "cancelled"));
    send(&mut u, true, start());
    let p = send(&mut u, false, created("r2"));
    assert_eq!(frames(&p, false), [json!({"type":"response.cancel"})]);
}

#[test]
fn interrupted_text_only_response_before_done_marks_truncated() {
    let truncated = Some(crate::session_unit::UsageUnread {
        reason: crate::codec::ir::codec::UNREAD_TRUNCATED,
        dialect: crate::provider::OPENAI_REALTIME,
    });
    let mut u = plain();
    ready(&mut u, json!({"model": "models/gpt-realtime"}));
    send(
        &mut u,
        true,
        json!({
            "clientContent": {
                "turns": [{"role": "user", "parts": [{"text": "hello"}]}],
                "turnComplete": true
            }
        }),
    );
    send(&mut u, false, created("resp_text"));
    let p = send(
        &mut u,
        false,
        json!({
            "type": "response.output_text.delta",
            "event_id": "e_txt",
            "response_id": "resp_text",
            "item_id": "item_1",
            "output_index": 0,
            "content_index": 0,
            "delta": "partial answer"
        }),
    );
    assert!(
        !p.to_caller.is_empty(),
        "text delta must have been delivered to caller"
    );
    u.end_session();
    assert_eq!(
        u.units().unread,
        truncated,
        "closing while a text-only response is active before response.done must mark truncated"
    );
}

/// The member's own detection may start a response just before it reads the bridge's request, which
/// it then refuses: the request the starting response was taken for is owed again.
#[test]
fn a_request_refused_after_another_response_started_is_asked_for_again() {
    let mut u = plain();
    ready(&mut u, json!({"model":"models/gpt-realtime"}));
    let p = send(&mut u, true, json!({"realtimeInput":{"text":"hi"}}));
    assert_eq!(frames(&p, false)[1], json!({"type":"response.create"}));
    send(&mut u, false, created("resp_vad"));
    send(
        &mut u,
        false,
        json!({"type":"error","event_id":"e_x","error":{"type":"invalid_request_error",
            "code":"conversation_already_has_active_response","message":"active"}}),
    );
    let p = send(&mut u, false, usage_done("resp_vad", "completed"));
    assert_eq!(frames(&p, false), [json!({"type":"response.create"})]);
}

/// One part the member cannot take is dropped alone: the rest of its message, and the turn's
/// completion, still reach the member.
#[test]
fn an_unsupported_part_does_not_drop_its_message() {
    let mut u = plain();
    ready(&mut u, json!({"model":"models/gpt-realtime"}));
    let p = send(
        &mut u,
        true,
        json!({"clientContent":{"turns":[{"role":"user","parts":[
            {"inlineData":{"mimeType":"audio/ogg","data":"AAAA"}},
            {"functionResponse":{"name":"f","response":{}}},
            {"text":"hi"}]}],"turnComplete":true}}),
    );
    let far = frames(&p, false);
    assert_eq!(far.len(), 2, "{far:?}");
    assert_eq!(far[0]["item"]["content"][0]["text"], "hi");
    assert_eq!(far[1], json!({"type":"response.create"}));
    assert!(says(&p, "clientContent.turns.parts"));
}

/// A function response with no id answers nothing, and costs its valid sibling nothing.
#[test]
fn a_function_response_with_no_id_is_dropped_beside_its_siblings() {
    let mut u = plain();
    ready(&mut u, json!({"model":"models/gpt-realtime"}));
    send(&mut u, false, created("resp_1"));
    send(&mut u, false, call_done("resp_1", "call_1"));
    send(&mut u, false, usage_done("resp_1", "completed"));
    let p = send(
        &mut u,
        true,
        json!({"toolResponse":{"functionResponses":[
            {"name":"f","response":{}},{"id":"call_1","name":"f","response":{"r":1}}]}}),
    );
    let far = frames(&p, false);
    assert_eq!(far.len(), 2, "{far:?}");
    assert_eq!(far[0]["item"]["call_id"], "call_1");
    assert_eq!(far[1], json!({"type":"response.create"}));
    assert!(says(&p, "toolResponse.functionResponses.id"));
}

/// A message no part of which can be read is recorded, for Live has no in-band error to answer with.
#[test]
fn an_unreadable_caller_message_is_recorded() {
    let mut u = plain();
    ready(&mut u, json!({"model":"models/gpt-realtime"}));
    let p = send(
        &mut u,
        true,
        json!({"realtimeInput":{"audio":{"mimeType":"audio/ogg","data":"AAAA"}}}),
    );
    assert!(p.to_far_end.is_empty() && p.to_caller.is_empty());
    assert_eq!(audits(&p), 1);
}

/// The bridge has no timer for the member's answer to the setup, so one it cannot read ends the
/// session rather than leaving the caller to wait.
#[test]
fn an_unreadable_answer_to_the_setup_ends_the_session() {
    for answer in [&b"not json"[..], br#"{"type":"error"}"#] {
        let mut u = plain();
        send(
            &mut u,
            true,
            json!({"setup":{"model":"models/gpt-realtime"}}),
        );
        let p = raw(&mut u, false, answer);
        assert!(p.end, "{}", String::from_utf8_lossy(answer));
        assert_eq!(frames(&p, true), [json!({"goAway":{"timeLeft":"0s"}})]);
    }
}

/// `item_ids` only bounds what is remembered: a low value never ends the session.
#[test]
fn a_low_item_id_bound_ends_no_tool_turn() {
    let mut u = LiveDuplex::new(
        SessionConfig {
            model: Some("gpt-realtime".into()),
            ..Default::default()
        },
        Limits {
            item_ids: 1,
            ..Default::default()
        },
    );
    ready(&mut u, json!({"model":"models/gpt-realtime"}));
    send(&mut u, false, created("resp_1"));
    for call in ["call_a", "call_b", "call_c"] {
        assert!(
            !send(&mut u, false, call_done("resp_1", call)).end,
            "{call}"
        );
    }
}
