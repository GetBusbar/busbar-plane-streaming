// SPDX-License-Identifier: Apache-2.0
use super::*;
use crate::codec::ir::codec::peek::MAX_RETAINED_ARENA_BYTES;

fn reads(frame: &[u8]) -> bool {
    Turn::default()
        .read(frame, &mut Delivery::default())
        .is_some()
}

/// The server's `interactionStatus` is a control member, alone or beside `turnComplete`; only a
/// string is one.
#[test]
fn the_gate_reads_an_interaction_status() {
    assert!(reads(
        br#"{"serverContent":{"turnComplete":true,"interactionStatus":"IDLE"}}"#
    ));
    assert!(reads(
        br#"{"serverContent":{"interactionStatus":"IN_PROGRESS"}}"#
    ));
    assert!(!reads(
        br#"{"serverContent":{"interactionStatus":{"a":1}}}"#
    ));
    assert!(!reads(br#"{"serverContent":{"interactionStatus":7}}"#));
}

/// One frame of very many members does not pin its arena for the rest of the session.
#[test]
fn the_gate_does_not_keep_a_large_frames_arena() {
    let many = format!(
        r#"{{"serverContent":{{"turnComplete":true}},"x":[{}0]}}"#,
        "0,".repeat(5000)
    );
    let mut turn = Turn::default();
    turn.read(many.as_bytes(), &mut Delivery::default());
    assert!(turn
        .read(br#"{"setupComplete":{}}"#, &mut Delivery::default())
        .is_some());
    assert!(turn.arena.allocated_bytes_including_metadata() <= MAX_RETAINED_ARENA_BYTES);
}
