// SPDX-License-Identifier: Apache-2.0
use super::*;
use crate::session_unit::Plan;
use serde_json::{json, Value};

fn bridge() -> Duplex {
    Duplex::new(
        SessionConfig {
            model: Some("test".into()),
            ..Default::default()
        },
        Default::default(),
    )
}
fn send(unit: &mut Duplex, caller: bool, event: Value) -> Plan {
    let bytes = serde_json::to_vec(&event).unwrap();
    let mut p = Plan::default();
    if caller {
        p.end = unit.caller_piece_into(&bytes, &mut p);
    } else {
        unit.far_end_piece_into(&bytes, &mut p);
        p.end = unit.closed();
    }
    p
}
fn frames(p: &Plan, caller: bool) -> Vec<Value> {
    (if caller { &p.to_caller } else { &p.to_far_end })
        .iter()
        .map(|b| serde_json::from_slice(b).unwrap())
        .collect()
}
fn ready(u: &mut Duplex) {
    let mut p = Plan::default();
    u.configure(&mut p);
    assert_eq!(frames(&p, false)[0]["setup"]["model"], "models/test");
    let p = send(u, false, json!({"setupComplete":{}}));
    assert_eq!(frames(&p, true)[0]["type"], "session.updated");
}

#[test]
fn configure_once_and_flush_audio_only_at_ready() {
    let mut u = bridge();
    let mut p = Plan::default();
    u.opened(&mut p);
    assert_eq!(frames(&p, true)[0]["type"], "session.created");
    let p = send(
        &mut u,
        true,
        json!({"type":"input_audio_buffer.append","audio":"AAAAAAAA"}),
    );
    assert_eq!(frames(&p, false).len(), 1);
    assert_eq!(u.units().totals[4], 0);
    let p = send(&mut u, false, json!({"setupComplete":{}}));
    assert_eq!(
        frames(&p, false)[0]["realtimeInput"]["audio"]["mimeType"],
        "audio/pcm;rate=16000"
    );
    assert!(send(&mut u, false, json!({"setupComplete":{}}))
        .to_caller
        .is_empty());
}

#[test]
fn errors_correlate_each_request_but_only_audit_each_loss_once() {
    for event in [
        json!({"type":"response.create","response":{"conversation":"none"}}),
        json!({"type":"response.create","response":{"input":[]}}),
        json!({"type":"conversation.item.retrieve","item_id":"i"}),
        json!({"type":"conversation.item.delete","item_id":"i"}),
        json!({"type":"conversation.item.create","previous_item_id":"missing","item":{"type":"message","role":"user","content":[{"type":"input_text","text":"hello"}]}}),
        json!({"type":"response.cancel"}),
    ] {
        let mut u = bridge();
        ready(&mut u);
        for (i, id) in ["a", "b"].into_iter().enumerate() {
            let mut ev = event.clone();
            ev["event_id"] = json!(id);
            let p = send(&mut u, true, ev);
            assert!(p.to_far_end.is_empty());
            let out = frames(&p, true);
            assert_eq!(out[0]["error"]["event_id"], id);
            assert_eq!(out[0]["error"]["type"], "invalid_request_error");
            assert_eq!(
                busbar_plugin_sdk::records::Records::new(&p.audit).count(),
                usize::from(i == 0)
            );
        }
    }
}

/// An OpenAI Realtime item never asks for a response by itself: a user item is Live context with
/// its turn left open, and the caller's `response.create` completes it once, so the member is
/// asked for one generation, not two.
#[test]
fn a_user_item_asks_for_no_response_until_the_callers_response_create() {
    let mut u = bridge();
    ready(&mut u);
    let p = send(
        &mut u,
        true,
        json!({"type":"conversation.item.create","item":{"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}}),
    );
    let far = frames(&p, false);
    assert_eq!(far.len(), 1);
    assert_eq!(far[0]["clientContent"]["turnComplete"], false);
    let p = send(&mut u, true, json!({"type":"response.create"}));
    assert_eq!(
        frames(&p, false),
        [json!({"clientContent":{"turnComplete":true}})],
        "the caller's response.create completes the turn, once"
    );
}

#[test]
fn greet_first_local_cancel_and_late_provider_output() {
    let mut u = bridge();
    send(&mut u, true, json!({"type":"response.create"}));
    let p = send(&mut u, false, json!({"setupComplete":{}}));
    assert_eq!(
        frames(&p, false),
        [json!({"clientContent":{"turnComplete":true}})]
    );
    let model = json!({"serverContent":{"modelTurn":{"parts":[{"text":"hi"}],"role":"model"}}});
    let p = send(&mut u, false, model.clone());
    assert!(frames(&p, true)
        .iter()
        .any(|e| e["type"] == "response.created"));
    let p = send(&mut u, true, json!({"type":"response.cancel"}));
    assert!(p.to_far_end.is_empty());
    assert_eq!(
        frames(&p, true).last().unwrap()["response"]["status"],
        "cancelled"
    );
    assert!(send(&mut u, false, model.clone()).to_caller.is_empty());
    assert!(send(
        &mut u,
        false,
        json!({"serverContent":{"turnComplete":true}})
    )
    .to_caller
    .is_empty());
    assert!(!send(&mut u, false, model).to_caller.is_empty());
}

#[test]
fn setup_refusal_limit_and_overflow_end_in_caller_dialect_once() {
    for (event, code) in [
        (
            json!({"error":{"message":"bad setup"}}),
            "bridge_unavailable",
        ),
        (json!({"goAway":{"timeLeft":"0s"}}), "session_expired"),
    ] {
        let mut u = bridge();
        u.configure(&mut Plan::default());
        let mut p = send(&mut u, false, event);
        if !p.end {
            u.far_closed(&mut p);
        }
        assert_eq!(frames(&p, true).last().unwrap()["error"]["code"], code);
        assert!(send(&mut u, false, json!({"setupComplete":{}}))
            .to_caller
            .is_empty());
    }
    let mut u = bridge();
    for _ in 0..64 {
        assert!(!send(&mut u, true, json!({"type":"response.create"})).end);
    }
    let p = send(&mut u, true, json!({"type":"response.create"}));
    assert!(p.end);
    assert_eq!(
        frames(&p, true)[0]["error"]["code"],
        "bridge_queue_overflow"
    );
}

fn rows(p: &Plan) -> usize {
    busbar_plugin_sdk::records::Records::new(&p.audit).count()
}
fn kinds(p: &Plan) -> Vec<String> {
    frames(p, true)
        .iter()
        .filter_map(|e| e["type"].as_str().map(String::from))
        .collect()
}

#[test]
fn each_unrepresentable_caller_event_is_dropped_once_without_an_error() {
    for event in [
        json!({"type":"input_audio_buffer.clear"}),
        json!({"type":"conversation.item.truncate","item_id":"i","content_index":0,"audio_end_ms":10}),
        json!({"type":"output_audio_buffer.clear"}),
        json!({"type":"session.close"}),
        json!({"type":"conversation.item.create","item":{"type":"function_call_output","call_id":"never_asked","output":"{}"}}),
        json!({"type":"session.update","session":{"type":"realtime","instructions":"later"}}),
    ] {
        let mut u = bridge();
        ready(&mut u);
        for i in 0..2 {
            let p = send(&mut u, true, event.clone());
            assert!(
                p.to_far_end.is_empty(),
                "{event}: nothing reaches the member"
            );
            assert!(!kinds(&p).iter().any(|k| k == "error"), "{event}: no error");
            assert_eq!(
                rows(&p),
                usize::from(i == 0),
                "{event}: one row per session"
            );
            assert!(!p.end, "{event}: the session continues");
        }
    }
}

#[test]
fn caller_events_map_to_live_messages() {
    let mut u = bridge();
    ready(&mut u);
    let p = send(
        &mut u,
        true,
        json!({"type":"conversation.item.create","item":{"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}}),
    );
    assert_eq!(
        frames(&p, false),
        [
            json!({"clientContent":{"turns":[{"role":"user","parts":[{"text":"hi"}]}],"turnComplete":false}})
        ]
    );
    assert_eq!(
        kinds(&p),
        ["conversation.item.added", "conversation.item.done"]
    );
    assert_eq!(rows(&p), 0);

    let p = send(&mut u, true, json!({"type":"input_audio_buffer.commit"}));
    assert_eq!(
        frames(&p, false),
        [json!({"realtimeInput":{"audioStreamEnd":true}})]
    );

    let p = send(
        &mut u,
        false,
        json!({"toolCall":{"functionCalls":[{"id":"c1","name":"weather","args":{"city":"Paris"}}]}}),
    );
    let out = frames(&p, true);
    let done = out
        .iter()
        .find(|e| e["type"] == "response.function_call_arguments.done")
        .expect("the call is synthesized");
    assert_eq!(done["call_id"], "c1");
    assert_eq!(done["name"], "weather");
    assert_eq!(
        kinds(&p).iter().filter(|k| *k == "response.done").count(),
        1,
        "a toolCall ends the synthesized response"
    );

    let output = json!({"type":"conversation.item.create","item":{"type":"function_call_output","call_id":"c1","output":"{\"temp_c\":18}"}});
    let p = send(&mut u, true, output.clone());
    assert_eq!(
        frames(&p, false),
        [
            json!({"toolResponse":{"functionResponses":[{"id":"c1","name":"weather","response":{"temp_c":18}}]}})
        ]
    );
    let p = send(&mut u, true, output);
    assert!(p.to_far_end.is_empty(), "a call is answered once");
    assert_eq!(rows(&p), 1);
}

#[test]
fn far_events_synthesize_openai_events_and_drop_what_has_no_peer() {
    let mut u = bridge();
    ready(&mut u);
    let p = send(
        &mut u,
        false,
        json!({"serverContent":{"modelTurn":{"role":"model","parts":[{"inlineData":{"mimeType":"audio/pcm;rate=24000","data":"AAAAAAAA"}}]}}}),
    );
    assert_eq!(
        kinds(&p),
        [
            "response.created",
            "conversation.item.added",
            "response.output_item.added",
            "response.content_part.added",
            "response.output_audio.delta",
        ]
    );
    // The GA content-part events name the part `audio`; the item's content says `output_audio`.
    let added = frames(&p, true)
        .into_iter()
        .find(|e| e["type"] == "response.content_part.added")
        .expect("a part was added");
    assert_eq!(added["part"], json!({"type": "audio", "transcript": ""}));
    let p = send(
        &mut u,
        false,
        json!({"serverContent":{"outputTranscription":{"text":"hello"}}}),
    );
    assert_eq!(kinds(&p), ["response.output_audio_transcript.delta"]);
    let p = send(&mut u, false, json!({"serverContent":{"interrupted":true}}));
    let k = kinds(&p);
    assert_eq!(k.iter().filter(|k| *k == "response.done").count(), 1);
    assert_eq!(
        k.last().map(String::as_str),
        Some("input_audio_buffer.speech_started")
    );
    let cancelled = frames(&p, true)
        .into_iter()
        .find(|e| e["type"] == "response.done")
        .unwrap();
    assert_eq!(cancelled["response"]["status"], "cancelled");
    assert_eq!(
        cancelled["response"]["status_details"]["reason"],
        "turn_detected"
    );
    let done = frames(&p, true)
        .into_iter()
        .find(|e| e["type"] == "response.content_part.done")
        .expect("the part was closed");
    assert_eq!(
        done["part"],
        json!({"type": "audio", "transcript": "hello"})
    );
    assert_eq!(
        cancelled["response"]["output"][0]["content"][0]["type"],
        "output_audio"
    );
    // Every synthesized event carries an event_id, and each output item opened is closed.
    let all = frames(&p, true);
    assert!(all.iter().all(|e| e["event_id"]
        .as_str()
        .is_some_and(|id| id.starts_with("evt_bb"))));

    for (event, label) in [
        (
            json!({"serverContent":{"outputTranscription":{"text":"stray"}}}),
            "a transcript with no response",
        ),
        (
            json!({"serverContent":{"groundingMetadata":{"webSearchQueries":["q"]}}}),
            "grounding metadata",
        ),
        (
            json!({"sessionResumptionUpdate":{"newHandle":"h","resumable":true}}),
            "a resumption handle",
        ),
    ] {
        let p = send(&mut u, false, event.clone());
        assert_eq!(rows(&p), 1, "{label}: one response row");
        assert!(
            kinds(&p).is_empty(),
            "{label}: nothing invented for the caller"
        );
        assert_eq!(
            rows(&send(&mut u, false, event)),
            0,
            "{label}: once per session"
        );
    }
}

// The Agents SDK's barge-in: it truncates the interrupted assistant item, then retrieves it. The
// bridge answers the retrieve from the item it rendered (the audio it relayed is not kept, one
// response-direction row), with no error and nothing sent to the member.
#[test]
fn an_interrupted_item_the_bridge_rendered_is_retrieved_without_an_error() {
    let mut u = bridge();
    ready(&mut u);
    send(
        &mut u,
        false,
        json!({"serverContent":{"modelTurn":{"role":"model","parts":[{"inlineData":{"mimeType":"audio/pcm;rate=24000","data":"AAAAAAAA"}}]}}}),
    );
    send(
        &mut u,
        false,
        json!({"serverContent":{"outputTranscription":{"text":"hello"}}}),
    );
    let p = send(&mut u, false, json!({"serverContent":{"interrupted":true}}));
    let rendered = frames(&p, true)
        .into_iter()
        .find(|e| e["type"] == "response.output_item.done")
        .expect("the interrupted item was closed")["item"]
        .clone();
    assert_eq!(rendered["status"], "incomplete");
    let id = rendered["id"]
        .as_str()
        .expect("the item has an id")
        .to_owned();
    send(
        &mut u,
        true,
        json!({"type":"conversation.item.truncate","item_id":id,"content_index":0,"audio_end_ms":10}),
    );
    for i in 0..2 {
        let p = send(
            &mut u,
            true,
            json!({"type":"conversation.item.retrieve","item_id":id,"event_id":"r"}),
        );
        assert!(p.to_far_end.is_empty(), "nothing reaches the member");
        assert_eq!(kinds(&p), ["conversation.item.retrieved"]);
        assert_eq!(frames(&p, true)[0]["item"], rendered);
        assert_eq!(rows(&p), usize::from(i == 0), "one row per session");
        assert!(!p.end, "the session continues");
    }
}

// Invariant: exactly one response.done per response.created, whatever ends the response.
#[test]
fn every_response_created_is_closed_by_exactly_one_response_done() {
    let model = json!({"serverContent":{"modelTurn":{"role":"model","parts":[{"text":"hi"}]}}});
    for end in [
        json!({"serverContent":{"turnComplete":true}}),
        json!({"serverContent":{"interrupted":true}}),
        json!({"toolCall":{"functionCalls":[{"id":"c","name":"f","args":{}}]}}),
    ] {
        let mut u = bridge();
        ready(&mut u);
        let mut all = Vec::new();
        for event in [model.clone(), end.clone(), model.clone(), end.clone()] {
            all.extend(kinds(&send(&mut u, false, event)));
        }
        let created = all.iter().filter(|k| *k == "response.created").count();
        let done = all.iter().filter(|k| *k == "response.done").count();
        assert_eq!(created, 2, "{end}");
        assert_eq!(done, created, "{end}");
        let opened = all
            .iter()
            .filter(|k| *k == "response.output_item.added")
            .count();
        let closed = all
            .iter()
            .filter(|k| *k == "response.output_item.done")
            .count();
        assert_eq!(opened, closed, "{end}");
    }
}

// The configure trigger: a bare response.create configures once and is held; a caller
// session.update before configure merges caller-configurable settings into setup while cutting
// operator-only instructions and tools even when the lock omitted them.
#[test]
fn the_first_update_configures_with_the_callers_settings() {
    let mut u = bridge();
    let p = send(
        &mut u,
        true,
        json!({
            "type": "session.update",
            "session": {
                "type": "realtime",
                "output_modalities": ["text"],
                "audio": {"output": {"voice": "Kore"}},
                "instructions": "be brief",
                "tools": [{"type": "function", "name": "caller_tool", "parameters": {"type": "object"}}]
            }
        }),
    );
    let far = frames(&p, false);
    assert_eq!(far.len(), 1);
    assert_eq!(
        far[0]["setup"]["generationConfig"]["responseModalities"],
        json!(["TEXT"])
    );
    assert!(
        far[0]["setup"]["generationConfig"]
            .get("speechConfig")
            .is_none(),
        "a Realtime voice name is no Live prebuilt voice: it is never told the member"
    );
    assert!(
        far[0]["setup"].get("systemInstruction").is_none(),
        "caller instructions are cut even when the operator lock omitted instructions"
    );
    assert!(
        far[0]["setup"].get("tools").is_none(),
        "caller tools are cut even when the operator lock omitted tools"
    );
    assert_eq!(rows(&p), 1, "the caller's voice is the one loss");
    assert!(!u.needs_configure());
    let mut again = Plan::default();
    u.configure(&mut again);
    assert!(again.to_far_end.is_empty(), "setup is sent once");
}

// Bounds: open tool calls beyond the operator's bound end the session with 7117.
#[test]
fn open_tool_calls_beyond_the_bound_overflow() {
    let mut u = Duplex::new(
        SessionConfig {
            model: Some("test".into()),
            ..Default::default()
        },
        Limits {
            calls: 1,
            ..Default::default()
        },
    );
    ready(&mut u);
    let p = send(
        &mut u,
        false,
        json!({"toolCall":{"functionCalls":[{"id":"a","name":"f","args":{}},{"id":"b","name":"f","args":{}}]}}),
    );
    assert!(p.end);
    assert!(frames(&p, true)
        .iter()
        .any(|e| e["error"]["code"] == "bridge_queue_overflow"));
}

// End rendering in the caller's dialect: a cut (budget, 7113 at the plane) or the ceiling closes the
// active response once, then tells the caller why, and nothing follows.
#[test]
fn a_cut_or_the_ceiling_is_rendered_to_the_openai_caller_once() {
    for (code, kind) in [
        ("budget_exhausted", "insufficient_quota"),
        ("session_expired", "invalid_request_error"),
    ] {
        let mut u = bridge();
        ready(&mut u);
        send(
            &mut u,
            false,
            json!({"serverContent":{"modelTurn":{"role":"model","parts":[{"text":"hi"}]}}}),
        );
        let mut p = Plan::default();
        if code == "session_expired" {
            u.close_at_ceiling_into(60, &mut p);
        } else {
            u.close_with_reason_into(code, 0, &mut p);
        }
        let out = frames(&p, true);
        let done = out
            .iter()
            .position(|e| e["type"] == "response.done")
            .unwrap();
        let error = out.iter().position(|e| e["type"] == "error").unwrap();
        assert!(
            done < error,
            "{code}: the response closes before the reason"
        );
        assert_eq!(out[done]["response"]["status"], "cancelled");
        assert_eq!(out[error]["error"]["code"], code);
        assert_eq!(out[error]["error"]["type"], kind);
        assert!(u.closed());
        let mut again = Plan::default();
        u.close_with_reason_into(code, 0, &mut again);
        assert!(again.to_caller.is_empty(), "{code}: rendered once");
        assert!(send(
            &mut u,
            false,
            json!({"serverContent":{"turnComplete":true}})
        )
        .to_caller
        .is_empty());
    }
}

#[test]
fn an_unreadable_member_report_states_nothing_ends_its_turn_and_marks_the_unit_once() {
    let mut u = bridge();
    ready(&mut u);
    let p = send(
        &mut u,
        false,
        json!({"usageMetadata":false,"serverContent":{"turnComplete":true}}),
    );
    assert!(!p.end);
    let mark = Some(crate::session_unit::UsageUnread {
        reason: crate::codec::ir::codec::UNREAD_DECODE,
        dialect: crate::provider::GEMINI_LIVE,
    });
    assert_eq!(u.units().totals, [0; 10], "nothing is stated");
    assert_eq!(u.units().unread, mark);
    send(&mut u, false, json!({"usageMetadata":"n/a"}));
    assert_eq!(u.units().totals, [0; 10], "still nothing is stated");
    assert_eq!(u.units().unread, mark, "one mark");
    send(
        &mut u,
        false,
        json!({"usageMetadata":{"responseTokenCount":7},"serverContent":{"turnComplete":true}}),
    );
    assert_eq!(
        u.units().totals[3],
        7,
        "a readable report is billed exactly"
    );
    assert_eq!(u.units().unread, mark, "the mark stays as it was");
}

#[test]
fn a_refused_member_frame_marks_the_unit_only_when_it_carried_a_usage_report() {
    let mut u = bridge();
    ready(&mut u);
    send(&mut u, false, json!({"goAway":{}}));
    assert_eq!(
        u.units().unread,
        None,
        "a refused frame with no usage report loses none"
    );
    let mut p = Plan::default();
    u.far_end_piece_into(b"not a json object", &mut p);
    assert_eq!(u.units().unread, None, "nor do bytes that are no object");
    assert_eq!(u.units().totals, [0; 10], "nothing is stated");
    send(
        &mut u,
        false,
        json!({"goAway":{},"usageMetadata":{"responseTokenCount":7}}),
    );
    assert_eq!(
        u.units().unread,
        None,
        "a refused frame whose usage report the meter reads marks nothing"
    );
    assert_eq!(
        u.units().totals[3],
        7,
        "and bills its report as the direct door does"
    );
    send(&mut u, false, json!({"goAway":{},"usageMetadata":"n/a"}));
    assert_eq!(
        u.units().unread,
        Some(crate::session_unit::UsageUnread {
            reason: crate::codec::ir::codec::UNREAD_DECODE,
            dialect: crate::provider::GEMINI_LIVE,
        }),
        "a refused frame whose usage report is lost marks the unit"
    );
    assert_eq!(u.units().totals[3], 7, "and states nothing for it");
}

#[test]
fn a_later_lower_member_report_never_lowers_the_stated_units() {
    let mut u = bridge();
    ready(&mut u);
    send(
        &mut u,
        false,
        json!({"usageMetadata":{"responseTokenCount":7}}),
    );
    assert_eq!(u.units().totals[3], 7, "the open turn's report");
    send(
        &mut u,
        false,
        json!({"usageMetadata":{"responseTokenCount":3}}),
    );
    assert_eq!(u.units().totals[3], 7, "a lower report never lowers it");
    send(
        &mut u,
        false,
        json!({"usageMetadata":{"responseTokenCount":2},"serverContent":{"turnComplete":true}}),
    );
    assert_eq!(u.units().totals[3], 7, "nor does a lower closing report");
}

#[test]
fn a_bridged_session_cut_with_a_turn_open_and_no_report_is_marked_truncated_once() {
    let truncated = Some(crate::session_unit::UsageUnread {
        reason: crate::codec::ir::codec::UNREAD_TRUNCATED,
        dialect: crate::provider::GEMINI_LIVE,
    });
    let tool = json!({"toolCall":{"functionCalls":[{"id":"f","name":"f","args":{}}]}});

    let mut u = bridge();
    ready(&mut u);
    send(&mut u, false, tool.clone());
    u.end_session();
    assert_eq!(
        u.units().unread,
        truncated,
        "the open turn's report never came"
    );
    // CLASSES[5] is the tool calls.
    assert_eq!(u.units().totals[5], 1, "the rows read stand");
    u.end_session();
    let mut p = Plan::default();
    u.close_with_reason_into("budget_exhausted", 0, &mut p);
    assert_eq!(u.units().unread, truncated, "one mark");

    let mut u = bridge();
    ready(&mut u);
    send(
        &mut u,
        true,
        json!({"type":"input_audio_buffer.append","audio":"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"}),
    );
    let mut p = Plan::default();
    u.far_closed(&mut p);
    assert_eq!(
        u.units().unread,
        truncated,
        "counted caller audio with no report: the far end's count never came"
    );

    let mut u = bridge();
    ready(&mut u);
    send(
        &mut u,
        false,
        json!({"serverContent":{"turnComplete":true}}),
    );
    u.end_session();
    assert_eq!(
        u.units().unread,
        truncated,
        "a completed turn's report is still owed"
    );

    let mut u = bridge();
    ready(&mut u);
    send(&mut u, false, tool.clone());
    send(
        &mut u,
        false,
        json!({"usageMetadata":{"responseTokenCount":5}}),
    );
    u.end_session();
    assert_eq!(u.units().unread, None, "the open turn's report came");
    assert_eq!(u.units().totals[3], 5, "and is billed");

    let mut u = bridge();
    ready(&mut u);
    send(
        &mut u,
        false,
        json!({"usageMetadata":{"responseTokenCount":5},"serverContent":{"turnComplete":true}}),
    );
    u.end_session();
    assert_eq!(u.units().unread, None, "no turn was open");

    let mut u = bridge();
    ready(&mut u);
    send(&mut u, false, json!({"usageMetadata":false}));
    send(&mut u, false, tool);
    u.end_session();
    assert_eq!(
        u.units().unread,
        Some(crate::session_unit::UsageUnread {
            reason: crate::codec::ir::codec::UNREAD_DECODE,
            dialect: crate::provider::GEMINI_LIVE,
        }),
        "a session already marked unreadable is never marked twice"
    );
}

/// A caller item whose string carries a JSON escape is still echoed and remembered: a later item
/// may name it as its `previous_item_id`.
#[test]
fn a_caller_item_with_an_escaped_string_is_echoed_and_remembered() {
    let mut u = bridge();
    ready(&mut u);
    let mut p = Plan::default();
    let first = br#"{"type":"conversation.item.create","item":{"id":"item_esc","type":"message","role":"us\u0065r","content":[{"type":"input_text","text":"hi"}]}}"#;
    u.caller_piece_into(first, &mut p);
    assert_eq!(
        kinds(&p),
        ["conversation.item.added", "conversation.item.done"]
    );
    let p = send(
        &mut u,
        true,
        json!({"type":"conversation.item.create","previous_item_id":"item_esc","item":{"type":"message","role":"user","content":[{"type":"input_text","text":"again"}]}}),
    );
    assert_eq!(
        kinds(&p),
        ["conversation.item.added", "conversation.item.done"]
    );
}

/// The one locked tools list, its functions written in Gemini Live's own shape, still declares
/// them on the bridge to a Live member: none is lost.
#[test]
fn gemini_shaped_locked_tools_are_declared_on_the_bridge() {
    let n = Negotiated::new(SessionConfig {
        tools: vec![crate::codec::ir::config::RawJson::from_value(
            &json!({"functionDeclarations":[{"name":"lookup","description":"d"},{"name":"book"}]}),
        )],
        ..Default::default()
    });
    let names: Vec<&str> = n.functions.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(names, ["lookup", "book"]);
    assert_eq!(n.functions[0].description.as_deref(), Some("d"));
    assert!(n.lost.is_empty(), "{:?}", n.lost);
}

/// A caller's `max_output_tokens` of 0 is floored at the one token a response needs.
#[test]
fn a_negotiated_output_limit_of_zero_is_floored_at_one() {
    use crate::ir::event::{RawJson, SessionPatch};
    let mut n = Negotiated::new(SessionConfig::default());
    let patch = SessionPatch {
        max_output_tokens: Field::Value(RawJson(b"0")),
        ..Default::default()
    };
    n.patch(&patch, true);
    assert_eq!(n.limit, Some(1));
}

/// The Gemini setup spliced under a locked limit writes a caller's `maxOutputTokens` of 0 as 1.
#[test]
fn a_gemini_setup_output_limit_of_zero_is_spliced_as_one() {
    use crate::codec::ir::config::{gemini_configure_rule, MaxOutputTokens};
    let lock = SessionConfig {
        max_output_tokens: Some(MaxOutputTokens::Limit(100)),
        ..Default::default()
    };
    let caller = br#"{"setup":{"generationConfig":{"maxOutputTokens":0}}}"#;
    let merged = crate::splice::splice(caller, &gemini_configure_rule(&lock)).unwrap();
    let value: Value = serde_json::from_slice(&merged).unwrap();
    assert_eq!(value["setup"]["generationConfig"]["maxOutputTokens"], 1);
}

/// Translated responses cap accumulated text bytes, transcript bytes, content parts, and retained
/// history bytes, closing with `bridge_queue_overflow` before exceeding active-response budgets.
#[test]
fn translated_response_accumulation_and_retained_history_are_bounded() {
    // 1. Accumulated text across frames beyond `text_bytes` overflows cleanly.
    let mut u = Duplex::new(
        SessionConfig {
            model: Some("test".into()),
            ..Default::default()
        },
        Limits {
            text_bytes: 32,
            ..Default::default()
        },
    );
    ready(&mut u);
    let chunk = json!({"serverContent":{"modelTurn":{"parts":[{"text":"0123456789abcdef"}],"role":"model"}}});
    assert!(!send(&mut u, false, chunk.clone()).end);
    assert!(!send(&mut u, false, chunk.clone()).end);
    let p = send(&mut u, false, chunk);
    assert!(p.end, "text accumulation past text_bytes must close bridge");
    assert!(frames(&p, true)
        .iter()
        .any(|e| e["error"]["code"] == "bridge_queue_overflow"));

    // 2. Accumulated output transcript across frames beyond `text_bytes` overflows cleanly.
    let mut u = Duplex::new(
        SessionConfig {
            model: Some("test".into()),
            ..Default::default()
        },
        Limits {
            text_bytes: 32,
            ..Default::default()
        },
    );
    ready(&mut u);
    let audio = json!({"serverContent":{"modelTurn":{"parts":[{"inlineData":{"mimeType":"audio/pcm;rate=24000","data":"AAA="}}],"role":"model"}}});
    assert!(!send(&mut u, false, audio).end);
    let tr = json!({"serverContent":{"outputTranscription":{"text":"0123456789abcdef"}}});
    assert!(!send(&mut u, false, tr.clone()).end);
    assert!(!send(&mut u, false, tr.clone()).end);
    let p = send(&mut u, false, tr);
    assert!(
        p.end,
        "transcript accumulation past text_bytes must close bridge"
    );
    assert!(frames(&p, true)
        .iter()
        .any(|e| e["error"]["code"] == "bridge_queue_overflow"));

    // 3. Content parts alternating across frames beyond `text_items` overflows cleanly.
    let mut u = Duplex::new(
        SessionConfig {
            model: Some("test".into()),
            ..Default::default()
        },
        Limits {
            text_items: 2,
            ..Default::default()
        },
    );
    ready(&mut u);
    let text_part = json!({"serverContent":{"modelTurn":{"parts":[{"text":"a"}],"role":"model"}}});
    let audio_part = json!({"serverContent":{"modelTurn":{"parts":[{"inlineData":{"mimeType":"audio/pcm;rate=24000","data":"AAA="}}],"role":"model"}}});
    assert!(!send(&mut u, false, text_part.clone()).end);
    assert!(!send(&mut u, false, audio_part).end);
    let p = send(&mut u, false, text_part);
    assert!(p.end, "content parts past text_items must close bridge");
    assert!(frames(&p, true)
        .iter()
        .any(|e| e["error"]["code"] == "bridge_queue_overflow"));

    // 4. Retained history is bounded by bytes (not item count alone) and evicts oldest items.
    let mut u = Duplex::new(
        SessionConfig {
            model: Some("test".into()),
            ..Default::default()
        },
        Limits {
            text_bytes: 32,
            held_bytes: 40,
            item_ids: 100,
            ..Default::default()
        },
    );
    ready(&mut u);
    let mut ids = Vec::new();
    for tag in ['a', 'b', 'c'] {
        let body = std::iter::repeat_n(tag, 20).collect::<String>();
        let p = send(
            &mut u,
            false,
            json!({"serverContent":{"modelTurn":{"parts":[{"text":body}],"role":"model"},"turnComplete":true}}),
        );
        assert!(!p.end);
        let done = frames(&p, true)
            .into_iter()
            .find(|e| e["type"] == "response.done")
            .expect("response.done");
        ids.push(
            done["response"]["output"][0]["id"]
                .as_str()
                .expect("item id")
                .to_string(),
        );
    }
    let evicted = send(
        &mut u,
        true,
        json!({"type":"conversation.item.retrieve","item_id":ids[0]}),
    );
    assert_eq!(
        frames(&evicted, true)[0]["type"],
        "error",
        "oldest item must be evicted when retained history exceeds byte cap"
    );
    let kept = send(
        &mut u,
        true,
        json!({"type":"conversation.item.retrieve","item_id":ids[2]}),
    );
    assert_eq!(
        frames(&kept, true)[0]["type"],
        "conversation.item.retrieved",
        "newest item within byte cap must remain retrievable"
    );
}

#[test]
fn turn_boundary_precedence_avoids_phantom_report_debt_and_closes_reportless_counters() {
    let truncated = Some(crate::session_unit::UsageUnread {
        reason: crate::codec::ir::codec::UNREAD_TRUNCATED,
        dialect: crate::provider::GEMINI_LIVE,
    });

    // 1. A reportless turnComplete followed by a closing frame carrying usageMetadata +
    // turnComplete in the same frame settles the closing turn without creating phantom report debt;
    // the first turn's report, which never came, is lost and marked once, as at a cut.
    let mut u = bridge();
    ready(&mut u);
    send(
        &mut u,
        false,
        json!({"serverContent":{"turnComplete":true}}),
    );
    send(
        &mut u,
        false,
        json!({"usageMetadata":{"responseTokenCount":5},"serverContent":{"turnComplete":true}}),
    );
    assert!(
        !u.owed,
        "closing turnComplete with usageMetadata must not leave phantom report debt"
    );
    assert_eq!(
        u.units().unread,
        truncated,
        "the reportless turn's report is never settled by the next turn's own"
    );
    u.end_session();
    assert_eq!(u.units().unread, truncated, "one mark");
    assert_eq!(u.units().totals[3], 5);

    // 2. A reportless turnComplete closes turn 1's counters immediately so turn 2's open tool call
    // is not consumed by turn 1's delayed usageMetadata.
    let mut u = bridge();
    ready(&mut u);
    send(
        &mut u,
        true,
        json!({"type":"input_audio_buffer.append","audio":"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"}),
    );
    send(
        &mut u,
        false,
        json!({"serverContent":{"turnComplete":true}}),
    );
    send(
        &mut u,
        false,
        json!({"toolCall":{"functionCalls":[{"id":"c2","name":"f","args":{}}]}}),
    );
    send(
        &mut u,
        false,
        json!({"usageMetadata":{"responseTokenCount":7}}),
    );
    u.end_session();
    assert_eq!(
        u.units().unread,
        truncated,
        "turn 2's open tool call still has no report after turn 1's delayed usage settles"
    );
    assert_eq!(u.units().totals[3], 7);
    assert_eq!(u.units().totals[5], 1);
}

fn send_raw(unit: &mut Duplex, frame: &[u8]) -> Plan {
    let mut p = Plan::default();
    unit.far_end_piece_into(frame, &mut p);
    p.end = unit.closed();
    p
}

/// A dropped `input_audio_buffer.clear` leaves the member's manual activity open: the next append
/// starts no second activity, and the commit still ends the one that is open.
#[test]
fn a_dropped_clear_keeps_the_manual_activity_for_the_commit() {
    let mut u = Duplex::new(
        SessionConfig {
            model: Some("test".into()),
            turn_detection: Some(None),
            ..Default::default()
        },
        Default::default(),
    );
    ready(&mut u);
    let start = json!({"realtimeInput":{"activityStart":{}}});
    let append = json!({"type":"input_audio_buffer.append","audio":"AAAAAAAA"});
    let p = send(&mut u, true, append.clone());
    assert_eq!(frames(&p, false)[0], start);
    let p = send(&mut u, true, json!({"type":"input_audio_buffer.clear"}));
    assert!(p.to_far_end.is_empty());
    let p = send(&mut u, true, append);
    assert!(!frames(&p, false).contains(&start), "one activity is open");
    let p = send(&mut u, true, json!({"type":"input_audio_buffer.commit"}));
    assert!(
        frames(&p, false).contains(&json!({"realtimeInput":{"activityEnd":{}}})),
        "the commit ends the open activity"
    );
}

/// A turn end the member names before the turn's final content closes the response after that
/// content: the content is never read as a fresh response.
#[test]
fn a_turn_end_named_before_its_final_content_closes_the_response_after_it() {
    let mut u = bridge();
    ready(&mut u);
    let p = send(
        &mut u,
        false,
        json!({"serverContent":{"modelTurn":{"role":"model","parts":[{"text":"a"}]}}}),
    );
    assert!(kinds(&p).iter().any(|k| k == "response.created"));
    let p = send_raw(
        &mut u,
        br#"{"serverContent":{"turnComplete":true,"modelTurn":{"parts":[{"text":"b"}]}}}"#,
    );
    let k = kinds(&p);
    assert!(!k.iter().any(|k| k == "response.created"), "{k:?}");
    assert_eq!(k.iter().filter(|k| *k == "response.done").count(), 1);
    assert_eq!(k.last().map(String::as_str), Some("response.done"), "{k:?}");
}

/// A response the caller cancelled stays silenced through everything the object that closes it
/// carries, whatever the order of its members; the next turn is heard.
#[test]
fn a_cancelled_responses_closing_object_stays_silenced_in_either_member_order() {
    let model = json!({"serverContent":{"modelTurn":{"role":"model","parts":[{"text":"hi"}]}}});
    for closing in [
        br#"{"serverContent":{"turnComplete":true},"toolCall":{"functionCalls":[{"id":"late","name":"f","args":{}}]}}"#.as_slice(),
        br#"{"serverContent":{"turnComplete":true,"modelTurn":{"parts":[{"text":"late"}]}}}"#.as_slice(),
    ] {
        let mut u = bridge();
        ready(&mut u);
        send(&mut u, false, model.clone());
        let p = send(&mut u, true, json!({"type":"response.cancel"}));
        assert_eq!(
            frames(&p, true).last().unwrap()["response"]["status"],
            "cancelled"
        );
        let p = send_raw(&mut u, closing);
        assert!(p.to_caller.is_empty(), "{:?}", kinds(&p));
        let p = send(&mut u, false, model.clone());
        assert!(kinds(&p).iter().any(|k| k == "response.created"));
    }
}

/// An item with a part the Live API cannot carry is dropped whole: none of its earlier parts
/// reaches the member and it is not echoed.
#[test]
fn an_item_with_an_unsupported_later_part_reaches_the_member_not_at_all() {
    let mut u = bridge();
    ready(&mut u);
    let p = send(
        &mut u,
        true,
        json!({"type":"conversation.item.create","item":{"type":"message","role":"user","content":[{"type":"input_text","text":"look"},{"type":"input_image","image_url":"https://example.com/a.png"}]}}),
    );
    assert!(p.to_far_end.is_empty(), "{:?}", frames(&p, false));
    assert!(kinds(&p).is_empty(), "{:?}", kinds(&p));
    assert_eq!(rows(&p), 1);
}

/// A tool result the caller names keeps its id in the echo, and the caller may anchor its next
/// item on it.
#[test]
fn a_tool_result_echo_keeps_the_callers_item_id() {
    let mut u = bridge();
    ready(&mut u);
    send(
        &mut u,
        false,
        json!({"toolCall":{"functionCalls":[{"id":"c1","name":"weather","args":{}}]}}),
    );
    let p = send(
        &mut u,
        true,
        json!({"type":"conversation.item.create","item":{"type":"function_call_output","id":"result_1","call_id":"c1","output":"{}"}}),
    );
    assert_eq!(p.to_far_end.len(), 1);
    let added = frames(&p, true)
        .into_iter()
        .find(|e| e["type"] == "conversation.item.added")
        .expect("the result is echoed");
    assert_eq!(added["item"]["id"], "result_1");
    let p = send(
        &mut u,
        true,
        json!({"type":"conversation.item.create","previous_item_id":"result_1","item":{"type":"message","role":"user","content":[{"type":"input_text","text":"next"}]}}),
    );
    assert_eq!(
        kinds(&p),
        ["conversation.item.added", "conversation.item.done"]
    );
}

/// A caller item id is retained as the next item's anchor, so one past the id bound is never kept:
/// the item is carried and echoed under a minted id, with one degraded row.
#[test]
fn an_oversized_caller_item_id_is_replaced_not_retained() {
    let mut u = bridge();
    ready(&mut u);
    let long = "i".repeat(crate::playback::MAX_ID_BYTES + 1);
    let p = send(
        &mut u,
        true,
        json!({"type":"conversation.item.create","item":{"type":"message","id":long,"role":"user","content":[{"type":"input_text","text":"hi"}]}}),
    );
    assert_eq!(p.to_far_end.len(), 1, "the item is still carried");
    assert_eq!(rows(&p), 1);
    let added = frames(&p, true)
        .into_iter()
        .find(|e| e["type"] == "conversation.item.added")
        .expect("the item is echoed");
    let minted = added["item"]["id"].as_str().expect("an id").to_owned();
    assert!(minted.len() <= crate::playback::MAX_ID_BYTES, "{minted}");
    assert_eq!(u.caller.last(), Some(minted.as_str()));
    // An id at the bound is still the caller's own.
    let at = "j".repeat(crate::playback::MAX_ID_BYTES);
    let p = send(
        &mut u,
        true,
        json!({"type":"conversation.item.create","item":{"type":"message","id":at,"role":"user","content":[{"type":"input_text","text":"hi"}]}}),
    );
    assert_eq!(rows(&p), 0);
    assert_eq!(u.caller.last(), Some(at.as_str()));
}

/// A result for a call the member never made is dropped even when the caller positions it: it is
/// neither sent nor echoed, so it never becomes the conversation's last item.
#[test]
fn a_positioned_result_for_an_unknown_call_is_dropped_and_never_echoed() {
    let mut u = bridge();
    ready(&mut u);
    let p = send(
        &mut u,
        true,
        json!({"type":"conversation.item.create","previous_item_id":null,"item":{"type":"function_call_output","call_id":"never_asked","output":"{}"}}),
    );
    assert!(p.to_far_end.is_empty());
    assert!(kinds(&p).is_empty(), "{:?}", kinds(&p));
    assert_eq!(rows(&p), 1);
    let p = send(
        &mut u,
        true,
        json!({"type":"conversation.item.create","previous_item_id":null,"item":{"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}}),
    );
    assert_eq!(
        kinds(&p),
        ["conversation.item.added", "conversation.item.done"]
    );
}

/// A tool call the object that ends its turn also carries belongs to that turn, whatever the
/// members' order: it is told in the response the turn end closes (never in a second response
/// opened after it), and it settles with the turn's report, so a session cut after it is not
/// marked truncated.
#[test]
fn a_tool_call_in_the_object_that_ends_its_turn_settles_with_that_turn() {
    let mut u = bridge();
    ready(&mut u);
    send(
        &mut u,
        false,
        json!({"serverContent":{"modelTurn":{"role":"model","parts":[{"text":"hi"}]}}}),
    );
    let p = send_raw(
        &mut u,
        br#"{"serverContent":{"turnComplete":true},"usageMetadata":{"promptTokenCount":10,"responseTokenCount":20,"totalTokenCount":30},"toolCall":{"functionCalls":[{"id":"c","name":"f","args":{}}]}}"#,
    );
    let k = kinds(&p);
    assert!(!k.iter().any(|k| k == "response.created"), "{k:?}");
    assert_eq!(k.iter().filter(|k| *k == "response.done").count(), 1);
    assert_eq!(k.last().map(String::as_str), Some("response.done"), "{k:?}");
    u.end_session();
    assert_eq!(u.units().unread, None, "the turn's report covers its call");
    // CLASSES[5] is the tool calls.
    assert_eq!(u.units().totals[5], 1);
}

/// Model content an object carries after its `interrupted` belongs to the interrupted response:
/// it is never heard and opens no response, whether or not the caller cancelled that response
/// first. The next turn is heard.
#[test]
fn model_content_after_an_interruption_in_one_object_is_never_heard() {
    let model = json!({"serverContent":{"modelTurn":{"role":"model","parts":[{"text":"hi"}]}}});
    for cancel in [false, true] {
        let mut u = bridge();
        ready(&mut u);
        send(&mut u, false, model.clone());
        if cancel {
            send(&mut u, true, json!({"type":"response.cancel"}));
        }
        let p = send_raw(
            &mut u,
            br#"{"serverContent":{"interrupted":true,"modelTurn":{"parts":[{"text":"late"}]}}}"#,
        );
        let k = kinds(&p);
        assert!(
            !k.iter().any(|k| k == "response.created"),
            "{cancel}: {k:?}"
        );
        assert!(!k.iter().any(|k| k.ends_with(".delta")), "{cancel}: {k:?}");
        let p = send(&mut u, false, model.clone());
        assert!(
            kinds(&p).iter().any(|k| k == "response.created"),
            "{cancel}: the next turn is heard"
        );
    }
}

#[test]
fn an_active_response_rejects_create_without_leaking_metadata() {
    let mut u = bridge();
    ready(&mut u);
    let model = json!({"serverContent":{"modelTurn":{"parts":[{"text":"hello"}]}}});
    send(&mut u, false, model.clone());
    let item = json!({"type":"conversation.item.create","item":{"type":"message","role":"user",
        "content":[{"type":"input_text","text":"next"}]}});
    assert!(send(&mut u, true, item).to_far_end.is_empty());
    let p = send(
        &mut u,
        true,
        json!({"type":"response.create","event_id":"req",
        "response":{"metadata":{"tag":"rejected"}}}),
    );
    let error = &frames(&p, true)[0]["error"];
    assert_eq!(error["event_id"], "req");
    assert_eq!(error["code"], "conversation_already_has_active_response");
    assert!(p.to_far_end.is_empty());
    let p = send(
        &mut u,
        false,
        json!({"serverContent":{"turnComplete":true}}),
    );
    assert_eq!(frames(&p, false)[0]["clientContent"]["turnComplete"], false);
    let retry = send(&mut u, true, json!({"type":"response.create"}));
    assert_eq!(
        frames(&retry, false)[0]["clientContent"]["turnComplete"],
        true
    );
    let p = send(&mut u, false, model);
    let created = frames(&p, true)
        .into_iter()
        .find(|e| e["type"] == "response.created")
        .unwrap();
    assert!(created["response"]["metadata"].is_null());
}

#[test]
fn oversized_live_tool_payloads_still_bill_each_call_once() {
    let mut u = bridge();
    ready(&mut u);
    let p = send(
        &mut u,
        false,
        json!({
            "toolCall":{"functionCalls":[
                {"id":"a","name":"f","args":{"items":vec![0; crate::codec::ir::codec::peek::MAX_LITE_NODES]}},
                {"id":"b","name":"f","args":{}}
            ]},
            "usageMetadata":{"responseTokenCount":7}
        }),
    );
    assert!(p.to_caller.is_empty());
    assert_eq!(rows(&p), 1);
    assert_eq!(u.units().totals[5], 2);
    send(
        &mut u,
        false,
        json!({"serverContent":{"turnComplete":true}}),
    );
    assert_eq!(u.units().totals[5], 2);
    assert_eq!(u.units().totals[3], 7);
}

#[test]
fn a_cancelled_playout_leaves_no_resampler_history() {
    let audio = |sample: i16| {
        json!({"serverContent":{"modelTurn":{"parts":[{"inlineData":{
            "mimeType":"audio/pcm;rate=24000",
            "data":crate::media::base64_encode(&sample.to_le_bytes().repeat(480))
        }}]}}})
    };
    for (caller, event) in [
        (true, json!({"type":"response.cancel"})),
        (false, json!({"serverContent":{"interrupted":true}})),
        (false, json!({"voiceActivity":{"type":"ACTIVITY_START"}})),
    ] {
        let mut u = Duplex::new(
            SessionConfig {
                model: Some("test".into()),
                output_audio_format: Some(AudioFormat::G711Ulaw),
                ..Default::default()
            },
            Limits::default(),
        );
        ready(&mut u);
        let first = send(&mut u, false, audio(30_000));
        assert!(kinds(&first)
            .iter()
            .any(|k| k == "response.output_audio.delta"));
        send(&mut u, caller, event);
        send(
            &mut u,
            false,
            json!({"serverContent":{"turnComplete":true}}),
        );
        let next = send(&mut u, false, audio(0));
        let delta = frames(&next, true)
            .into_iter()
            .find(|e| e["type"] == "response.output_audio.delta")
            .unwrap();
        assert_eq!(delta["delta"], crate::media::base64_encode(&[0xff; 160]));
    }
}

#[test]
fn queued_mixed_content_item_preserves_input_audio_format_across_session_update() {
    use base64::Engine as _;
    let mut u = bridge();
    ready(&mut u);
    // Start an active response so a subsequent mixed text+audio item is queued in `text`.
    let active = send(
        &mut u,
        false,
        json!({"serverContent":{"modelTurn":{"parts":[{"text":"hi"}],"role":"model"}}}),
    );
    assert!(!active.end);

    // 16,000 bytes of PCM16 silence: 333ms (1 billed second) under Pcm16 vs 2000ms (2s) under G711Ulaw.
    let pcm_zeros = crate::media::base64_encode(&vec![0u8; 16_000]);
    let queued = send(
        &mut u,
        true,
        json!({
            "type": "conversation.item.create",
            "item": {
                "type": "message",
                "role": "user",
                "content": [
                    {"type": "input_text", "text": "hello"},
                    {"type": "input_audio", "audio": pcm_zeros}
                ]
            }
        }),
    );
    assert!(
        queued.to_far_end.is_empty(),
        "mixed item must queue while response is active"
    );

    // Change session input audio format to G.711 mu-law before the queued item flushes.
    send(
        &mut u,
        true,
        json!({
            "type": "session.update",
            "session": {
                "type": "realtime",
                "audio": {"input": {"format": {"type": "audio/pcmu"}}}
            }
        }),
    );

    // Completing the turn flushes the queued item.
    let flushed = send(
        &mut u,
        false,
        json!({"serverContent":{"turnComplete":true}}),
    );
    assert!(!flushed.end);
    assert_eq!(
        u.units().totals[4],
        1,
        "queued PCM16 audio must be metered at its capture format (1s), not reinterpreted as G.711 (2s)"
    );
    let far = frames(&flushed, false);
    let audio_b64 = far
        .iter()
        .find_map(|f| f["clientContent"]["turns"][0]["parts"][0]["inlineData"]["data"].as_str())
        .expect("flushed audio part sent to far end");
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(audio_b64)
        .expect("valid base64 audio");
    assert!(
        decoded.iter().all(|&b| b == 0),
        "PCM16 silence must remain silent rather than decoding as mu-law 0x00 full-scale noise"
    );
}

#[test]
fn tool_call_overflow_still_meters_all_calls_in_the_provider_frame() {
    let mut u = Duplex::new(
        SessionConfig {
            model: Some("test".into()),
            ..Default::default()
        },
        Limits {
            calls: 1,
            ..Default::default()
        },
    );
    ready(&mut u);
    let p = send(
        &mut u,
        false,
        json!({
            "toolCall": {
                "functionCalls": [
                    {"id": "c1", "name": "lookup", "args": {}},
                    {"id": "c2", "name": "lookup", "args": {}},
                    {"id": "c3", "name": "lookup", "args": {}}
                ]
            },
            "usageMetadata": {"responseTokenCount": 5}
        }),
    );
    assert!(
        p.end,
        "second tool call past limits.calls=1 overflows the bridge"
    );
    assert_eq!(
        u.units().totals[5],
        3,
        "all three provider tool calls in the frame must be metered even when rendering overflows"
    );
}

#[test]
fn suppressed_inline_function_calls_are_still_metered() {
    let mut u = bridge();
    ready(&mut u);
    // Open a response and cancel it so `suppress` is active until turnComplete.
    send(
        &mut u,
        false,
        json!({"serverContent":{"modelTurn":{"parts":[{"text":"hi"}],"role":"model"}}}),
    );
    send(&mut u, true, json!({"type": "response.cancel"}));

    let p = send(
        &mut u,
        false,
        json!({
            "serverContent": {
                "modelTurn": {
                    "role": "model",
                    "parts": [
                        {"functionCall": {"id": "f1", "name": "lookup", "args": {}}},
                        {"functionCall": {"id": "f2", "name": "lookup", "args": {}}}
                    ]
                },
                "turnComplete": true
            }
        }),
    );
    assert!(
        p.to_caller.is_empty(),
        "suppressed model turn must not render frames to caller"
    );
    assert_eq!(
        u.units().totals[5],
        2,
        "inline function calls inside a suppressed turn must still be metered"
    );
}

/// Items sent while a response is active wait for it, and an item anchored on a waiting one waits
/// behind it: both reach the member in order, and the caller is told of no error.
#[test]
fn an_item_anchored_on_a_waiting_item_waits_behind_it() {
    let mut u = bridge();
    ready(&mut u);
    send(
        &mut u,
        false,
        json!({"serverContent":{"modelTurn":{"parts":[{"text":"hi"}],"role":"model"}}}),
    );
    send(
        &mut u,
        true,
        json!({"type":"conversation.item.create","item":{"id":"a","type":"message","role":"user",
            "content":[{"type":"input_text","text":"first"}]}}),
    );
    let p = send(
        &mut u,
        true,
        json!({"type":"conversation.item.create","previous_item_id":"a","item":{"id":"b","type":"message",
            "role":"user","content":[{"type":"input_text","text":"second"}]}}),
    );
    let told = kinds(&p);
    assert!(!told.iter().any(|k| k == "error"), "{told:?}");
    let p = send(
        &mut u,
        false,
        json!({"serverContent":{"turnComplete":true}}),
    );
    let texts: Vec<String> = frames(&p, false)
        .iter()
        .filter_map(|f| {
            f["clientContent"]["turns"][0]["parts"][0]["text"]
                .as_str()
                .map(String::from)
        })
        .collect();
    assert_eq!(texts, ["first", "second"]);
}

/// One response holds no more function calls than the session's bound on calls.
#[test]
fn a_response_holds_no_more_calls_than_the_bound() {
    let mut c = Caller::new(Limits {
        calls: 2,
        ..Limits::default()
    });
    let mut p = Plan::default();
    assert!(c.tool("c1", "f", "{}", &mut p));
    assert!(c.tool("c2", "f", "{}", &mut p));
    assert!(!c.tool("c3", "f", "{}", &mut p), "a third call is refused");
}

#[test]
fn null_or_scalar_inline_function_call_does_not_bill_phantom_tool_open() {
    let mut u = bridge();
    ready(&mut u);

    let p = send(
        &mut u,
        false,
        json!({
            "serverContent": {
                "modelTurn": {
                    "role": "model",
                    "parts": [
                        {"text": "hello", "functionCall": null},
                        {"functionCall": null}
                    ]
                },
                "turnComplete": true
            }
        }),
    );
    assert_eq!(
        u.units().totals[5],
        0,
        "functionCall: null must never bill a phantom tool_calls unit"
    );
    assert!(
        frames(&p, true)
            .iter()
            .any(|f| f["type"] == "response.output_text.delta" && f["delta"] == "hello"),
        "sibling text part must still be delivered"
    );

    send(
        &mut u,
        false,
        json!({
            "serverContent": {
                "modelTurn": {
                    "role": "model",
                    "parts": [{"functionCall": 123}]
                },
                "turnComplete": true
            }
        }),
    );
    assert_eq!(
        u.units().totals[5],
        0,
        "scalar functionCall must never bill a phantom tool_calls unit"
    );
}

#[test]
fn bridged_current_turn_content_usage_marks_prior_reportless_turn_cut_and_bills_once() {
    let truncated = Some(crate::session_unit::UsageUnread {
        reason: crate::codec::ir::codec::UNREAD_TRUNCATED,
        dialect: crate::provider::GEMINI_LIVE,
    });
    let mut u = bridge();
    ready(&mut u);

    // Turn 1 ends without a usage report.
    send(
        &mut u,
        false,
        json!({"serverContent": {"modelTurn": {"role": "model", "parts": [{"text": "one"}]}}}),
    );
    send(
        &mut u,
        false,
        json!({"serverContent": {"turnComplete": true}}),
    );
    assert_eq!(u.units().unread, None);

    // Turn 2 sends model content alongside running usage (5), then closes with cumulative 9.
    send(
        &mut u,
        false,
        json!({
            "serverContent": {"modelTurn": {"role": "model", "parts": [{"text": "two"}]}},
            "usageMetadata": {"responseTokenCount": 5}
        }),
    );
    assert_eq!(u.units().unread, truncated);
    send(
        &mut u,
        false,
        json!({
            "serverContent": {"turnComplete": true},
            "usageMetadata": {"responseTokenCount": 9}
        }),
    );
    u.end_session();
    assert_eq!(
        u.units().totals[3],
        9,
        "bridged turn 2 must bill cumulative 9 once, not 5 + 9 = 14"
    );
}

fn said(p: &Plan) -> String {
    frames(p, true)
        .iter()
        .filter(|e| e["type"] == "response.output_text.delta")
        .filter_map(|e| e["delta"].as_str().map(String::from))
        .collect()
}
fn model_text(text: &str) -> Value {
    json!({"serverContent":{"modelTurn":{"role":"model","parts":[{"text":text}]}}})
}
fn user_text(text: &str) -> Value {
    json!({"type":"conversation.item.create","item":{"type":"message","role":"user",
        "content":[{"type":"input_text","text":text}]}})
}

/// A client that streams its microphone while the model talks spoke once, not once per pair of
/// frames: only the output that opens a response ends the caller's turn.
#[test]
fn microphone_audio_beside_the_models_output_is_one_user_turn() {
    let mut u = bridge();
    ready(&mut u);
    let mut committed = 0;
    for _ in 0..3 {
        send(
            &mut u,
            true,
            json!({"type":"input_audio_buffer.append","audio":"AAAAAAAA"}),
        );
        let p = send(&mut u, false, model_text("hi"));
        committed += kinds(&p)
            .iter()
            .filter(|k| *k == "input_audio_buffer.committed")
            .count();
    }
    assert_eq!(committed, 1);
}

/// The model's reasoning is never told to the caller as its answer.
#[test]
fn a_thought_part_is_dropped_with_a_row() {
    let mut u = bridge();
    ready(&mut u);
    let p = send(
        &mut u,
        false,
        json!({"serverContent":{"modelTurn":{"role":"model","parts":[
            {"text":"Let me think.","thought":true},{"text":"Hi"}]}}}),
    );
    assert_eq!(said(&p), "Hi");
    assert_eq!(rows(&p), 1);
}

/// An event the bridge cannot read is answered, by the caller's own event id, and recorded.
#[test]
fn an_unreadable_caller_event_is_answered_and_recorded() {
    let mut u = bridge();
    ready(&mut u);
    let p = send(
        &mut u,
        true,
        json!({"type":"conversation.item.create","event_id":"e7","item":{"type":"future"}}),
    );
    assert!(p.to_far_end.is_empty());
    let out = frames(&p, true);
    assert_eq!(out.len(), 1, "{out:?}");
    assert_eq!(out[0]["error"]["event_id"], "e7");
    assert_eq!(out[0]["error"]["type"], "invalid_request_error");
    assert_eq!(rows(&p), 1);
}

/// Replayed history whose assistant turn was spoken reaches the member as the words it spoke.
#[test]
fn replayed_assistant_audio_is_carried_as_its_transcript() {
    let mut u = bridge();
    ready(&mut u);
    let p = send(
        &mut u,
        true,
        json!({"type":"conversation.item.create","item":{"type":"message","role":"assistant",
            "content":[{"type":"output_audio","transcript":"hello"}]}}),
    );
    assert_eq!(
        frames(&p, false),
        [
            json!({"clientContent":{"turns":[{"role":"model","parts":[{"text":"hello"}]}],"turnComplete":false}})
        ]
    );
}

/// A format the bridge cannot convert is dropped alone: the rest of the update still applies.
#[test]
fn an_unsupported_format_does_not_drop_the_rest_of_its_update() {
    let mut u = bridge();
    let p = send(
        &mut u,
        true,
        json!({"type":"session.update","session":{"type":"realtime","output_modalities":["text"],
            "audio":{"input":{"format":{"type":"audio/pcm","rate":16000}}}}}),
    );
    let far = frames(&p, false);
    assert_eq!(far.len(), 1, "{far:?}");
    assert_eq!(
        far[0]["setup"]["generationConfig"]["responseModalities"],
        json!(["TEXT"])
    );
    assert_eq!(rows(&p), 1);
}

/// Audio that does not convert is recorded as lost, never dropped unseen.
#[test]
fn audio_that_does_not_convert_is_recorded() {
    let mut u = bridge();
    ready(&mut u);
    let p = send(
        &mut u,
        true,
        json!({"type":"input_audio_buffer.append","audio":"AAAA"}),
    );
    assert!(p.to_far_end.is_empty());
    assert_eq!(rows(&p), 1, "three bytes are no whole PCM16 samples");
}

/// The member says `interrupted` for a client message too: a caller that sent no audio did not
/// speak.
#[test]
fn an_interruption_by_text_is_no_speech_of_the_callers() {
    let mut u = bridge();
    ready(&mut u);
    send(&mut u, true, json!({"type":"response.create"}));
    send(&mut u, false, model_text("one"));
    send(&mut u, true, json!({"type":"response.cancel"}));
    send(&mut u, true, user_text("again"));
    send(&mut u, true, json!({"type":"response.create"}));
    let mut heard = kinds(&send(
        &mut u,
        false,
        json!({"serverContent":{"interrupted":true}}),
    ));
    heard.extend(kinds(&send(&mut u, false, model_text("two"))));
    assert!(
        !heard.iter().any(|k| k.starts_with("input_audio_buffer.")),
        "{heard:?}"
    );
}

/// With turn detection off the caller signals its own turns: its audio never cuts the model off.
#[test]
fn manual_turns_ask_the_member_for_no_interruption() {
    let mut u = bridge();
    let p = send(
        &mut u,
        true,
        json!({"type":"session.update","session":{"type":"realtime",
            "audio":{"input":{"turn_detection":null}}}}),
    );
    assert_eq!(
        frames(&p, false)[0]["setup"]["realtimeInputConfig"],
        json!({"automaticActivityDetection":{"disabled":true},"activityHandling":"NO_INTERRUPTION"})
    );
}

/// A tool result is answered by itself, but a text item after it leaves the member waiting for the
/// turn's completion, which the caller's `response.create` is.
#[test]
fn a_text_item_after_a_tool_result_is_completed_by_the_response_create() {
    let mut u = bridge();
    ready(&mut u);
    send(
        &mut u,
        false,
        json!({"toolCall":{"functionCalls":[{"id":"c1","name":"f","args":{}}]}}),
    );
    send(
        &mut u,
        true,
        json!({"type":"conversation.item.create","item":{"type":"function_call_output","call_id":"c1","output":"{}"}}),
    );
    send(&mut u, true, user_text("and in Lyon?"));
    let p = send(&mut u, true, json!({"type":"response.create"}));
    assert_eq!(
        frames(&p, false),
        [json!({"clientContent":{"turnComplete":true}})]
    );
}

/// Metadata names the response it was asked with: one that never came leaves none for the next.
#[test]
fn metadata_of_a_turn_with_no_output_is_not_the_next_responses() {
    let mut u = bridge();
    ready(&mut u);
    send(
        &mut u,
        true,
        json!({"type":"response.create","response":{"metadata":{"turn":"first"}}}),
    );
    send(
        &mut u,
        false,
        json!({"serverContent":{"turnComplete":true}}),
    );
    let p = send(&mut u, false, model_text("hi"));
    let created = &frames(&p, true)[0];
    assert_eq!(created["type"], "response.created");
    assert_eq!(created["response"]["metadata"], Value::Null);
}
