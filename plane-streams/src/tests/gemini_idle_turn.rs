// SPDX-License-Identifier: Apache-2.0
use super::*;

/// How many turn ends the whole-frame reader reads in `frame`.
fn turn_ends(frame: &[u8]) -> usize {
    let arena = Bump::new();
    let read = whole(frame, &arena).expect("a readable frame");
    let Down::Batch(events) = &read.event.kind else {
        panic!("a server frame reads as a batch");
    };
    events
        .iter()
        .filter(|event| matches!(event, Down::TurnComplete))
        .count()
}

/// `interactionStatus` is always sent alongside `turnComplete`: the pair is one turn end.
#[test]
fn an_idle_status_beside_turn_complete_is_one_turn_end() {
    let frame = br#"{"serverContent":{"turnComplete":true,"interactionStatus":"IDLE"}}"#;
    assert_eq!(turn_ends(frame), 1);
    let frame = br#"{"serverContent":{"interactionStatus":"IDLE","turnComplete":true}}"#;
    assert_eq!(turn_ends(frame), 1);
}

/// An idle status alone still ends the turn.
#[test]
fn an_idle_status_alone_is_one_turn_end() {
    let frame = br#"{"serverContent":{"interactionStatus":"IDLE"}}"#;
    assert_eq!(turn_ends(frame), 1);
}
