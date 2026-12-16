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

/// A turn end named before the content it closes is read after that content: the turn's text is
/// never read as the start of a fresh turn.
#[test]
fn a_turn_end_named_before_its_content_is_read_after_it() {
    let arena = Bump::new();
    let frame = br#"{"serverContent":{"turnComplete":true,"modelTurn":{"parts":[{"text":"b"}]}}}"#;
    let read = whole(frame, &arena).expect("a readable frame");
    let Down::Batch(events) = &read.event.kind else {
        panic!("a server frame reads as a batch");
    };
    assert!(
        matches!(events, [Down::ItemAdded(_), Down::TurnComplete]),
        "{events:?}"
    );
}

/// A caller's `turnComplete` named before the turns it completes is read after them: the response
/// is asked for once the history it answers has been read.
#[test]
fn a_client_turn_complete_named_before_its_turns_is_read_after_them() {
    let arena = Bump::new();
    let frame = br#"{"clientContent":{"turnComplete":true,"turns":[{"parts":[{"text":"hi"}]}]}}"#;
    let read = up(frame, &arena).expect("a readable frame");
    let Up::Batch(events) = &read.event.kind else {
        panic!("a client frame reads as a batch");
    };
    assert!(
        matches!(events, [Up::Item(_), Up::Respond(_)]),
        "{events:?}"
    );
}
