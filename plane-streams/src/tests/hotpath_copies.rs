// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! The realtime output gate copies a frame only when it must wait for its item, and reads each
//! frame in an arena it keeps. Each guard prints the measured count.

use crate::counts::{get, GATE_ARENAS, GATE_FRAME_COPIES};
use crate::dialect::output::{Delivery, Gate};
use crate::door::Door;

/// The frames `delivery` hands the client for the read of `input`, in order.
fn delivered(delivery: &Delivery, input: &[u8]) -> Vec<Vec<u8>> {
    delivery.each(input).map(<[u8]>::to_vec).collect()
}

const SPEECH: &[u8] = br#"{"type":"input_audio_buffer.speech_started","event_id":"e1","item_id":"i","audio_start_ms":5}"#;
const ADDED: &[u8] = br#"{"type":"response.output_item.added","event_id":"e2","response_id":"r","output_index":0,"item":{"id":"m1","object":"realtime.item","type":"message","role":"assistant","status":"in_progress","content":[]}}"#;
const DELTA: &[u8] = br#"{"type":"response.output_text.delta","event_id":"e3","response_id":"r","item_id":"m1","output_index":0,"content_index":0,"delta":"hi"}"#;
const DONE: &[u8] = br#"{"type":"response.output_item.done","event_id":"e4","response_id":"r","output_index":0,"item":{"id":"m1","object":"realtime.item","type":"message","role":"assistant","status":"completed","content":[{"type":"text","text":"hi"}]}}"#;

/// A frame delivered as it arrived is not copied, and the gate builds no arena to read it.
#[test]
fn a_frame_delivered_as_it_arrived_is_not_copied() {
    let mut gate = Gate::new(Door::Realtime);
    let (copies, arenas) = (get(&GATE_FRAME_COPIES), get(&GATE_ARENAS));
    for _ in 0..10 {
        let delivery = gate.read(SPEECH).expect("read");
        assert_eq!(delivered(&delivery, SPEECH), vec![SPEECH.to_vec()]);
    }
    let (copied, built) = (get(&GATE_FRAME_COPIES) - copies, get(&GATE_ARENAS) - arenas);
    println!("as-is frames: 10 reads, {copied} frame copies, {built} arenas built");
    assert_eq!(copied, 0, "an as-is frame needs no copy");
    assert_eq!(built, 0, "the gate reads every frame in the arena it keeps");
}

/// A held frame is copied once, the frame that completes its item is not, and the item's frames
/// come out whole and in order.
#[test]
fn held_frames_are_copied_once_and_the_completing_frame_not_at_all() {
    let mut gate = Gate::new(Door::Realtime);
    let copies = get(&GATE_FRAME_COPIES);
    let first = gate.read(ADDED).expect("added");
    assert!(delivered(&first, ADDED).is_empty());
    let second = gate.read(DELTA).expect("delta");
    assert!(delivered(&second, DELTA).is_empty());
    let last = gate.read(DONE).expect("done");
    assert_eq!(
        delivered(&last, DONE),
        vec![ADDED.to_vec(), DELTA.to_vec(), DONE.to_vec()]
    );
    assert!(!gate.incomplete());
    let copied = get(&GATE_FRAME_COPIES) - copies;
    println!("held item: 3 frames, {copied} frame copies");
    assert_eq!(
        copied, 2,
        "the two held frames are copied; the completing frame is not"
    );
}
