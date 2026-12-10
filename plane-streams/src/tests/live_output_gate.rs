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

/// The output gate only admits documented `InteractionStatus` enum values and rejects arbitrary
/// strings that would otherwise bypass text screening.
#[test]
fn the_gate_rejects_unknown_interaction_status_values() {
    for valid in [
        br#"{"serverContent":{"interactionStatus":"INTERACTION_STATUS_UNSPECIFIED"}}"#.as_slice(),
        br#"{"serverContent":{"interactionStatus":"IN_PROGRESS"}}"#.as_slice(),
        br#"{"serverContent":{"interactionStatus":"REQUIRES_ACTION"}}"#.as_slice(),
        br#"{"serverContent":{"interactionStatus":"IDLE"}}"#.as_slice(),
    ] {
        assert!(reads(valid), "documented enum value must be accepted");
    }
    for invalid in [
        br#"{"serverContent":{"interactionStatus":"ARBITRARY_SECRET"}}"#.as_slice(),
        br#"{"serverContent":{"interactionStatus":""}}"#.as_slice(),
        br#"{"serverContent":{"interactionStatus":"idle"}}"#.as_slice(),
    ] {
        assert!(!reads(invalid), "out-of-enum string must be rejected");
    }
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
