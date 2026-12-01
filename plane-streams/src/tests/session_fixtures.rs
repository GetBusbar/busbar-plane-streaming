// SPDX-License-Identifier: Apache-2.0
//! Exercise the socket sessions from the published fixtures through the production unit.

use crate::config::StreamsCfg;
use crate::door::Door;
use crate::plane::{locked_for, Unit};
use crate::session_unit::Plan;
use crate::tests::session_recording::{self, session_case};
use busbar_plugin_sdk::typed::plane::Staged;
use serde_json::{json, Value};
use std::collections::VecDeque;

const OPENAI: &str =
    include_str!("../../../testing/voice-conformance/fixtures/openai/transcript.jsonl");
const GEMINI: &str =
    include_str!("../../../testing/voice-conformance/fixtures/gemini/transcript.jsonl");
const TWILIO: &str =
    include_str!("../../../testing/voice-conformance/fixtures/twilio/transcript.jsonl");
const XDIALECT: &str =
    include_str!("../../../plane-streams-plugin/tests/vendor_spec/xdialect/cases/session.json");

impl Unit {
    fn caller_step(&mut self, bytes: &[u8]) -> Plan {
        let mut plan = Plan::default();
        plan.end = each!(&mut *self, |u| u.caller_piece_into(bytes, &mut plan));
        session_recording::unit_step("caller", bytes, &plan, each!(&*self, |u| u.units()));
        plan
    }

    fn far_step(&mut self, bytes: &[u8]) -> Plan {
        let mut plan = Plan::default();
        each!(&mut *self, |u| {
            u.far_end_piece_into(bytes, &mut plan);
        });
        plan.end = each!(&*self, |u| u.closed());
        session_recording::unit_step("far", bytes, &plan, each!(&*self, |u| u.units()));
        plan
    }

    fn settle(&mut self) {
        each!(&mut *self, |u| u.end_session());
        let plan = Plan {
            end: true,
            ..Default::default()
        };
        session_recording::unit_step("end", &[], &plan, each!(&*self, |u| u.units()));
    }
}

fn accepted(door: Door, cfg: &StreamsCfg, model: Option<&str>) -> Unit {
    accepted_on(door, door, cfg, model)
}

fn accepted_on(door: Door, far: Door, cfg: &StreamsCfg, model: Option<&str>) -> Unit {
    let locked = locked_for(door, cfg, cfg.session.clone(), model);
    let mut audit = Staged::new();
    crate::dialect::note_locked(
        door,
        far.provider().unwrap(),
        &cfg.session,
        &locked,
        &mut Default::default(),
        &mut audit,
    )
    .expect("opening audit fits");
    let mut unit = Unit::for_provider(door, far, locked, cfg.bridge);
    if matches!(door, Door::Realtime | Door::Gemini) {
        each!(&mut unit, |u| u.owe_lock());
    }
    session_recording::row(|| {
        json!({
            "door": door.pattern(), "model": model,
            "audit": crate::media::base64_encode(audit.as_bytes()),
            "session_fee": each!(&unit, |u| u.owes_session_fee()),
        })
    });
    unit
}

// Borrow the event exactly as written. Reserializing a transcript line would normalize
// member order and escapes before the governed splice and the same-dialect relay see it.
fn events(text: &str) -> impl Iterator<Item = (&str, &[u8])> {
    text.lines().filter(|s| !s.is_empty()).filter_map(|s| {
        let bytes = s.as_bytes();
        let mut direction = None;
        let mut event = None;
        crate::spans::scan(bytes, 0, |m| {
            let value = &bytes[m.value_start..m.value_end];
            match m.raw_key {
                br#""dir""# => {
                    direction = Some(serde_json::from_slice::<&str>(value).expect("direction"))
                }
                br#""event""# => event = Some(value),
                _ => {}
            }
        })
        .expect("transcript record");
        match (direction, event) {
            (Some("meta"), None) => None,
            (Some(dir @ ("client" | "server")), Some(event)) => Some((dir, event)),
            _ => panic!("invalid transcript record: {s}"),
        }
    })
}

fn native_transcript(door: Door, text: &str) {
    let mut unit = accepted(door, &StreamsCfg::default(), None);
    for (direction, event) in events(text) {
        if direction == "client" {
            unit.caller_step(event);
        } else {
            let plan = unit.far_step(event);
            assert_eq!(plan.to_caller.len(), 1);
            assert_eq!(plan.to_caller[0].as_ref(), event);
        }
    }
    unit.settle();
    assert!(each!(&unit, |u| u.units())
        .reported_counts()
        .next()
        .is_some());
}

#[test]
fn openai_transcript() {
    let _case = session_case!();
    native_transcript(Door::Realtime, OPENAI);
}

#[test]
fn gemini_transcript() {
    let _case = session_case!();
    native_transcript(Door::Gemini, GEMINI);
}

#[test]
fn sideband_transcript() {
    let _case = session_case!();
    native_transcript(Door::Sideband, OPENAI);
}

#[test]
fn twilio_transcript() {
    let _case = session_case!();
    let mut unit = accepted(Door::Twilio, &StreamsCfg::default(), None);
    let mut produced = VecDeque::new();
    for (direction, bytes) in events(TWILIO) {
        if direction == "client" {
            // Keep even the literal mark name from the transcript. The recording
            // captures the bridge's audit decision for that incoming name.
            unit.caller_step(bytes);
            continue;
        }
        // The server half of this transcript is on the Twilio leg. Supply its audio
        // on the provider leg, then consume the corresponding media and mark in order.
        let event: Value = serde_json::from_slice(bytes).expect("Twilio event");
        if event["event"] == "media" {
            let delta = json!({"type":"response.output_audio.delta","item_id":"transcript",
                               "delta":event["media"]["payload"]});
            let frame = serde_json::to_vec(&delta).expect("provider audio");
            produced.extend(unit.far_step(&frame).to_caller);
        }
        let frame = produced.pop_front().expect("frame owed to carrier");
        let actual: Value = serde_json::from_slice(&frame).expect("carrier frame");
        assert_eq!(actual["event"], event["event"]);
        assert_eq!(actual["streamSid"], event["streamSid"]);
        if event["event"] == "media" {
            assert_eq!(actual["media"], event["media"]);
        }
    }
    assert!(produced.is_empty());
    unit.settle();
    assert_eq!(
        each!(&unit, |u| u.units())
            .reported_counts()
            .collect::<Vec<_>>(),
        [(4, 1)]
    );
}

struct Peer<'a> {
    steps: &'a [Value],
    received: VecDeque<bytes::Bytes>,
}

impl<'a> Peer<'a> {
    fn new(script: &'a Value) -> Self {
        Self {
            steps: script["whole"]["session"]
                .as_array()
                .expect("session script"),
            received: VecDeque::new(),
        }
    }

    fn advance(&mut self, other: &mut Self, unit: &mut Unit, caller: bool) -> bool {
        let Some((step, rest)) = self.steps.split_first() else {
            return false;
        };
        if let Some(event) = step.get("send") {
            let frame = serde_json::to_vec(event).expect("script frame");
            let plan: Plan = if caller {
                unit.caller_step(&frame)
            } else {
                unit.far_step(&frame)
            };
            let (to_self, to_other) = if caller {
                (plan.to_caller, plan.to_far_end)
            } else {
                (plan.to_far_end, plan.to_caller)
            };
            self.received.extend(to_self);
            other.received.extend(to_other);
        } else {
            let wait = step.get("await").expect("send or await");
            let pointer = wait["pointer"].as_str().expect("await pointer");
            loop {
                let Some(frame) = self.received.pop_front() else {
                    return false;
                };
                let received: Value = serde_json::from_slice(&frame).expect("peer frame");
                if received.pointer(pointer) == Some(&wait["value"]) {
                    break;
                }
            }
        }
        self.steps = rest;
        true
    }
}

fn xdialect(door: Door, caller: &str, far: &str, model: &str, script: &str) {
    let case: Value = serde_json::from_str(script).expect("xdialect case");
    let mut caller = Peer::new(&case["caller"][caller]);
    let mut far_end = Peer::new(&case["upstream"][far]);
    // The lock and window from the xdialect deployment, resolved to the cell's member.
    let cfg = serde_json::from_value(json!({
        "context_window_tokens": 16384,
        "session": {"modalities": ["audio"], "instructions": "Answer in one word."}
    }))
    .expect("xdialect configuration");
    let mut unit = accepted_on(door, crate::dialect::far_door(door, far), &cfg, Some(model));
    while !(caller.steps.is_empty() && far_end.steps.is_empty()) {
        let from_caller = caller.advance(&mut far_end, &mut unit, true);
        let from_far = far_end.advance(&mut caller, &mut unit, false);
        assert!(
            from_caller || from_far,
            "peers stalled at {:?} / {:?}",
            caller.steps.first(),
            far_end.steps.first()
        );
    }
    unit.settle();
    let units = each!(&unit, |u| u.units());
    // Both provider scripts report the same token split and receive one audio burst.
    // The recording also compares the per-cell tool count and every intermediate turn.
    for (name, amount) in crate::session_unit::CLASSES.into_iter().zip(units.totals) {
        if matches!(
            name,
            "audio_tokens_in" | "audio_tokens_out" | "text_tokens_in" | "audio_seconds_in"
        ) {
            assert_eq!(Some(amount), case["units"][name].as_u64(), "{name}");
        }
    }
}

#[test]
fn session_end_frames_on_socket_doors() {
    let _case = session_case!();
    for door in [Door::Realtime, Door::Gemini, Door::Twilio, Door::Sideband] {
        for (reason, seconds) in [
            (crate::session_pump::SESSION_CEILING_REASON, 2),
            ("budget_exhausted", 0),
            ("server_draining", 17),
        ] {
            let mut unit = accepted(door, &StreamsCfg::default(), None);
            let mut plan = Plan::default();
            // A protocol bridge states the window in whole seconds; a session unit takes the
            // Duration core gave.
            let window = std::time::Duration::from_secs(seconds);
            match &mut unit {
                Unit::Translated(b) => b.close_with_reason_into(reason, seconds, &mut plan),
                Unit::Realtime(u) => u.close_with_reason_into(reason, window, &mut plan),
                Unit::Gemini(u) => u.close_with_reason_into(reason, window, &mut plan),
            }
            plan.end = each!(&unit, |u| u.closed());
            session_recording::unit_step(
                reason,
                &seconds.to_le_bytes(),
                &plan,
                each!(&unit, |u| u.units()),
            );
            assert!(plan.end);
            assert_eq!(plan.to_caller.len(), usize::from(door != Door::Twilio));
            assert!(plan.to_far_end.is_empty());
        }
    }
}

#[test]
fn openai_xdialect_session() {
    let _case = session_case!();
    xdialect(
        Door::Realtime,
        "openai_realtime",
        "openai_realtime",
        "gpt-realtime-test",
        XDIALECT,
    );
}

#[test]
fn gemini_xdialect_session() {
    let _case = session_case!();
    xdialect(
        Door::Gemini,
        "gemini_live",
        "gemini_live",
        "gemini-live-test",
        XDIALECT,
    );
}

#[test]
fn twilio_xdialect_session() {
    let _case = session_case!();
    xdialect(
        Door::Twilio,
        "twilio_media_streams",
        "openai_realtime",
        "gpt-realtime-test",
        XDIALECT,
    );
}

#[test]
fn twilio_live_xdialect_session() {
    xdialect(
        Door::Twilio,
        "twilio_media_streams",
        "gemini_live",
        "gemini-live-test",
        include_str!(
            "../../../plane-streams-plugin/tests/vendor_spec/xdialect/cases/carrier_live.json"
        ),
    );
}

/// The cross-dialect case's Live caller against its OpenAI Realtime member, through the bridge:
/// setup to setupComplete, 16 kHz audio to an append, the member's function call to toolCall and
/// its speech_started to interrupted, with the member's usage billed.
#[test]
fn gemini_openai_xdialect_session() {
    xdialect(
        Door::Gemini,
        "gemini_live",
        "openai_realtime",
        "gpt-realtime-test",
        XDIALECT,
    );
}
