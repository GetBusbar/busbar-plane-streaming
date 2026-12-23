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

/// Non-setup caller frames that contain JSON escapes or a nested `"setup"` substring must not
/// trigger a full `Lite` parse, while literal and escaped top-level `setup` keys must still work.
#[test]
fn setup_scan_skips_nested_escapes_and_detects_escaped_top_level_setup() {
    use crate::counts::{get, LITE_READS};

    let mut turn = Turn::default();
    let mut out = Delivery::default();

    let before = get(&LITE_READS);
    turn.setup(
        br#"{"clientContent":{"turns":[{"parts":[{"text":"line1\nline2 \"setup\""}]}]}}"#,
        &mut out,
    );
    turn.setup(br#"{"realtimeInput":{"text":"hello\nworld"}}"#, &mut out);
    assert_eq!(
        get(&LITE_READS) - before,
        0,
        "non-setup caller frames with escapes or nested \"setup\" must not trigger Lite::read_in"
    );
    assert!(!turn.requested);

    turn.setup(
        br#"{"s\u0065tup":{"outputAudioTranscription":{}}}"#,
        &mut out,
    );
    assert!(turn.requested, "escaped top-level setup must be detected");

    turn.setup(
        br#"{"other":1,"\u0073\u0065\u0074\u0075\u0070":{}}"#,
        &mut out,
    );
    assert!(
        !turn.requested,
        "fully escaped top-level setup after another key must be detected"
    );

    turn.setup(br#"{"setup":{"output_audio_transcription":{}}}"#, &mut out);
    assert!(turn.requested, "literal top-level setup must be detected");
}

/// A transcription may state its language and where its speech starts and ends: the gate reads them,
/// and screens them as it does any other text of the frame.
#[test]
fn the_gate_reads_a_transcriptions_documented_members() {
    let mut turn = Turn::default();
    let mut out = Delivery::default();
    for frame in [
        &br#"{"serverContent":{"inputTranscription":{"text":"hello","languageCode":"en-GB","startOffset":"0s","endOffset":"0.5s"}}}"#[..],
        br#"{"serverContent":{"outputTranscription":{"text":"hi","finished":true,"languageCode":"fr-FR"}}}"#,
        br#"{"serverContent":{"turnComplete":true}}"#,
    ] {
        assert!(
            turn.read(frame, &mut out).is_some(),
            "{}",
            String::from_utf8_lossy(frame)
        );
    }
    let facts = String::from_utf8_lossy(out.facts.bytes());
    for word in ["en-GB", "0.5s", "fr-FR"] {
        assert!(facts.contains(word), "{word} is screened: {facts}");
    }
    assert!(!reads(
        br#"{"serverContent":{"inputTranscription":{"text":"hello","languageCode":7}}}"#
    ));
}

/// Interim transcripts revise the same speech: the screened transcript is the final one alone.
#[test]
fn interim_input_transcripts_are_not_joined_to_the_final_one() {
    let mut turn = Turn::default();
    let mut out = Delivery::default();
    for frame in [
        &br#"{"serverContent":{"interimInputTranscription":{"text":"my card"}}}"#[..],
        br#"{"serverContent":{"interimInputTranscription":{"text":"my card is"}}}"#,
        br#"{"serverContent":{"inputTranscription":{"text":"my card is 42"}}}"#,
        br#"{"serverContent":{"turnComplete":true}}"#,
    ] {
        assert!(turn.read(frame, &mut out).is_some());
    }
    let facts = String::from_utf8_lossy(out.facts.bytes());
    assert!(facts.contains(r#""text":"my card is 42""#), "{facts}");
    assert!(!facts.contains("my cardmy card"), "{facts}");
}
