// SPDX-License-Identifier: Apache-2.0
use super::*;
use crate::codec::ir::codec::peek::MAX_RETAINED_ARENA_BYTES;

fn reads(frame: &[u8]) -> bool {
    Items::default()
        .read(frame, &mut Delivery::default())
        .is_some()
}

/// The idle-timeout prompt the server sends is a control event the gate delivers.
#[test]
fn the_gate_reads_an_idle_timeout_event() {
    assert!(reads(
        br#"{"type":"input_audio_buffer.timeout_triggered","event_id":"e1","item_id":"i","audio_start_ms":5,"audio_end_ms":9}"#
    ));
    assert!(!reads(
        br#"{"type":"input_audio_buffer.timeout_triggered","event_id":"e1","item_id":"i","audio_start_ms":5,"audio_end_ms":9,"extra":1}"#
    ));
}

/// One frame of very many members does not pin its arena for the rest of the session.
#[test]
fn the_gate_does_not_keep_a_large_frames_arena() {
    let many = format!(
        r#"{{"type":"input_audio_buffer.cleared","x":[{}0]}}"#,
        "0,".repeat(5000)
    );
    let mut items = Items::default();
    items.read(many.as_bytes(), &mut Delivery::default());
    assert!(items
        .read(
            br#"{"type":"input_audio_buffer.cleared"}"#,
            &mut Delivery::default()
        )
        .is_some());
    assert!(items.arena.allocated_bytes_including_metadata() <= MAX_RETAINED_ARENA_BYTES);
}
