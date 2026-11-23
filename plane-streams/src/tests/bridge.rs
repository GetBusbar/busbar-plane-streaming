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
    assert_eq!(u.units().0[4], 0);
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
                busbar_plugin_abi::records::Records::new(&p.audit).count(),
                usize::from(i == 0)
            );
        }
    }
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
