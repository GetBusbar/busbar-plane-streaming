// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

use crate::dialect::output::Gate;
use crate::door::Door;

/// A synchronously delivered frame remains borrowed from the caller, not retained as an owned copy.
#[test]
fn a_current_control_frame_needs_no_owned_delivery_copy() {
    let mut gate = Gate::new(Door::Realtime);
    let frame = br#"{"type":"input_audio_buffer.speech_started","event_id":"e1","item_id":"i","audio_start_ms":5}"#;
    let delivery = gate.read(frame).expect("valid control frame");
    assert!(
        delivery.frames.is_empty(),
        "the current frame must not be copied into owned delivery storage"
    );
    assert!(delivery.current, "the frame is delivered as it arrived");
}

/// Only earlier frames need ownership while an item is incomplete; its completing frame stays borrowed.
#[test]
fn an_item_completion_retains_only_the_two_earlier_frames() {
    let mut gate = Gate::new(Door::Realtime);
    let added = br#"{"type":"response.output_item.added","event_id":"e2","response_id":"r","output_index":0,"item":{"id":"m1","object":"realtime.item","type":"message","role":"assistant","status":"in_progress","content":[]}}"#;
    let delta = br#"{"type":"response.output_text.delta","event_id":"e3","response_id":"r","item_id":"m1","output_index":0,"content_index":0,"delta":"hi"}"#;
    let done = br#"{"type":"response.output_item.done","event_id":"e4","response_id":"r","output_index":0,"item":{"id":"m1","object":"realtime.item","type":"message","role":"assistant","status":"completed","content":[{"type":"text","text":"hi"}]}}"#;
    assert!(gate.read(added).expect("added").frames.is_empty());
    assert!(gate.read(delta).expect("delta").frames.is_empty());
    let delivery = gate.read(done).expect("complete item");
    assert_eq!(
        delivery.frames.len(),
        2,
        "the completing frame must not become a third owned copy"
    );
    assert_eq!(delivery.frames[0], added);
    assert_eq!(delivery.frames[1], delta);
    assert!(delivery.current, "the completing frame follows them");
    assert!(!gate.incomplete());
}

/// A Gemini frame that is exactly one member the gate would re-envelope is delivered as it
/// arrived: no envelope is rebuilt for it.
#[test]
fn a_gemini_frame_of_one_member_is_delivered_as_it_arrived() {
    let mut gate = Gate::new(Door::Gemini);
    let frame = br#"{"setupComplete":{}}"#;
    let delivery = gate.read(frame).expect("valid control frame");
    assert!(
        delivery.frames.is_empty(),
        "the frame must not be rebuilt into owned delivery storage"
    );
    assert!(delivery.current, "the frame is delivered as it arrived");
}
