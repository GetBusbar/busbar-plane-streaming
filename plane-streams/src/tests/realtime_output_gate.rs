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

/// Standard OpenAI Realtime audio parts may carry `"transcript": null`, absent `"transcript"`, or
/// `"audio": null` on `response.content_part.added` and omit `"transcript"` on
/// `response.content_part.done` after earlier transcript events supplied the text. The output gate
/// reconciles omitted transcripts against observed text while still refusing contradictory explicit
/// `""`, unscreenable audio without a transcript, and non-null inline `"audio"` payloads.
#[test]
fn the_gate_reconciles_omitted_audio_transcript_and_refuses_unscreenable_audio() {
    // Normal turn: null transcript on content_part.added, omitted transcript on content_part.done
    // reconciled against prior output_audio_transcript.done.
    let mut items = Items::default();
    let mut out = Delivery::default();
    for frame in [
        br#"{"type":"response.created","event_id":"e1","response":{"id":"r1","object":"realtime.response","status":"in_progress","output":[]}}"#.as_slice(),
        br#"{"type":"response.output_item.added","event_id":"e2","response_id":"r1","output_index":0,"item":{"id":"i1","object":"realtime.item","type":"message","status":"in_progress","role":"assistant","content":[]}}"#.as_slice(),
        br#"{"type":"response.content_part.added","event_id":"e3","response_id":"r1","item_id":"i1","output_index":0,"content_index":0,"part":{"type":"audio","transcript":null,"audio":null}}"#.as_slice(),
        br#"{"type":"response.output_audio.delta","event_id":"e4","response_id":"r1","item_id":"i1","output_index":0,"content_index":0,"delta":"AAAA"}"#.as_slice(),
        br#"{"type":"response.output_audio_transcript.delta","event_id":"e5","response_id":"r1","item_id":"i1","output_index":0,"content_index":0,"delta":"hello"}"#.as_slice(),
        br#"{"type":"response.output_audio_transcript.done","event_id":"e6","response_id":"r1","item_id":"i1","output_index":0,"content_index":0,"transcript":"hello"}"#.as_slice(),
        br#"{"type":"response.content_part.done","event_id":"e7","response_id":"r1","item_id":"i1","output_index":0,"content_index":0,"part":{"type":"audio"}}"#.as_slice(),
        br#"{"type":"response.output_item.done","event_id":"e8","response_id":"r1","output_index":0,"item":{"id":"i1","object":"realtime.item","type":"message","status":"completed","role":"assistant","content":[{"type":"audio","transcript":"hello"}]}}"#.as_slice(),
        br#"{"type":"response.done","event_id":"e9","response":{"id":"r1","object":"realtime.response","status":"completed","output":[{"id":"i1","object":"realtime.item","type":"message","status":"completed","role":"assistant","content":[{"type":"audio","transcript":"hello"}]}]}}"#.as_slice(),
    ] {
        assert!(
            items.read(frame, &mut out).is_some(),
            "valid audio part event rejected: {}",
            String::from_utf8_lossy(frame)
        );
    }

    // Omitted transcript on content_part.added and null transcript on content_part.done reconciled
    // against prior transcript delta (without a separate transcript.done event).
    let mut delta_only = Items::default();
    for frame in [
        br#"{"type":"response.created","event_id":"d1","response":{"id":"r2","object":"realtime.response","status":"in_progress","output":[]}}"#.as_slice(),
        br#"{"type":"response.output_item.added","event_id":"d2","response_id":"r2","output_index":0,"item":{"id":"i2","object":"realtime.item","type":"message","status":"in_progress","role":"assistant","content":[]}}"#.as_slice(),
        br#"{"type":"response.content_part.added","event_id":"d3","response_id":"r2","item_id":"i2","output_index":0,"content_index":0,"part":{"type":"output_audio"}}"#.as_slice(),
        br#"{"type":"response.output_audio.delta","event_id":"d4","response_id":"r2","item_id":"i2","output_index":0,"content_index":0,"delta":"AAAA"}"#.as_slice(),
        br#"{"type":"response.output_audio_transcript.delta","event_id":"d5","response_id":"r2","item_id":"i2","output_index":0,"content_index":0,"delta":"hello"}"#.as_slice(),
        br#"{"type":"response.content_part.done","event_id":"d6","response_id":"r2","item_id":"i2","output_index":0,"content_index":0,"part":{"type":"output_audio","transcript":null}}"#.as_slice(),
        br#"{"type":"response.output_item.done","event_id":"d7","response_id":"r2","output_index":0,"item":{"id":"i2","object":"realtime.item","type":"message","status":"completed","role":"assistant","content":[{"type":"output_audio","transcript":"hello"}]}}"#.as_slice(),
        br#"{"type":"response.done","event_id":"d8","response":{"id":"r2","object":"realtime.response","status":"completed","output":[{"id":"i2","object":"realtime.item","type":"message","status":"completed","role":"assistant","content":[{"type":"output_audio","transcript":"hello"}]}]}}"#.as_slice(),
    ] {
        assert!(
            delta_only.read(frame, &mut Delivery::default()).is_some(),
            "delta-reconciled audio event rejected: {}",
            String::from_utf8_lossy(frame)
        );
    }

    // Explicit empty string `""` on content_part.done still contradicts earlier nonempty transcript.
    let mut explicit_empty = Items::default();
    for frame in [
        br#"{"type":"response.output_audio.delta","event_id":"x1","response_id":"r3","item_id":"i3","output_index":0,"content_index":0,"delta":"AAAA"}"#.as_slice(),
        br#"{"type":"response.output_audio_transcript.delta","event_id":"x2","response_id":"r3","item_id":"i3","output_index":0,"content_index":0,"delta":"hello"}"#.as_slice(),
        br#"{"type":"response.output_audio_transcript.done","event_id":"x3","response_id":"r3","item_id":"i3","output_index":0,"content_index":0,"transcript":"hello"}"#.as_slice(),
    ] {
        assert!(explicit_empty.read(frame, &mut Delivery::default()).is_some());
    }
    assert!(
        explicit_empty
            .read(
                br#"{"type":"response.content_part.done","event_id":"x4","response_id":"r3","item_id":"i3","output_index":0,"content_index":0,"part":{"type":"audio","transcript":""}}"#,
                &mut Delivery::default(),
            )
            .is_none(),
        "explicit empty transcript must remain rejected when nonempty text was already observed"
    );

    // Unscreenable audio: audio deltas emitted with no transcript observed must be refused when
    // content_part.done omits the transcript.
    let mut unscreenable = Items::default();
    assert!(unscreenable
        .read(
            br#"{"type":"response.output_audio.delta","event_id":"u1","response_id":"r4","item_id":"i4","output_index":0,"content_index":0,"delta":"AAAA"}"#,
            &mut Delivery::default(),
        )
        .is_some());
    assert!(
        unscreenable
            .read(
                br#"{"type":"response.content_part.done","event_id":"u2","response_id":"r4","item_id":"i4","output_index":0,"content_index":0,"part":{"type":"audio"}}"#,
                &mut Delivery::default(),
            )
            .is_none(),
        "audio without any observed transcript must fail closed on content_part.done"
    );

    // Terminal item snapshots (output_item.done and response.done) with omitted or null audio
    // transcripts reconcile against already-observed transcript text rather than rejecting.
    let mut terminal_omitted = Items::default();
    for frame in [
        br#"{"type":"response.created","event_id":"t1","response":{"id":"rt","object":"realtime.response","status":"in_progress","output":[]}}"#.as_slice(),
        br#"{"type":"response.output_item.added","event_id":"t2","response_id":"rt","output_index":0,"item":{"id":"it1","object":"realtime.item","type":"message","status":"in_progress","role":"assistant","content":[{"type":"output_audio","transcript":null}]}}"#.as_slice(),
        br#"{"type":"response.output_audio.delta","event_id":"t3","response_id":"rt","item_id":"it1","output_index":0,"content_index":0,"delta":"AAAA"}"#.as_slice(),
        br#"{"type":"response.output_audio_transcript.delta","event_id":"t4","response_id":"rt","item_id":"it1","output_index":0,"content_index":0,"delta":"hello"}"#.as_slice(),
        br#"{"type":"response.output_audio_transcript.done","event_id":"t5","response_id":"rt","item_id":"it1","output_index":0,"content_index":0,"transcript":"hello"}"#.as_slice(),
        br#"{"type":"response.content_part.done","event_id":"t6","response_id":"rt","item_id":"it1","output_index":0,"content_index":0,"part":{"type":"output_audio"}}"#.as_slice(),
        br#"{"type":"response.output_item.done","event_id":"t7","response_id":"rt","output_index":0,"item":{"id":"it1","object":"realtime.item","type":"message","status":"completed","role":"assistant","content":[{"type":"output_audio"}]}}"#.as_slice(),
        br#"{"type":"response.done","event_id":"t8","response":{"id":"rt","object":"realtime.response","status":"completed","output":[{"id":"it1","object":"realtime.item","type":"message","status":"completed","role":"assistant","content":[{"type":"output_audio","transcript":null}]}]}}"#.as_slice(),
    ] {
        assert!(
            terminal_omitted.read(frame, &mut Delivery::default()).is_some(),
            "terminal omitted audio transcript rejected: {}",
            String::from_utf8_lossy(frame)
        );
    }

    // Completed output_item.done with null or absent transcript on audio and NO prior observed
    // transcript remains refused.
    assert!(!reads(
        br#"{"type":"response.output_item.done","event_id":"u3","response_id":"r5","output_index":0,"item":{"id":"i5","object":"realtime.item","type":"message","status":"completed","role":"assistant","content":[{"type":"output_audio","transcript":null,"audio":null}]}}"#
    ));

    // Non-null inline audio bytes in a content part remain refused (fail closed).
    assert!(!reads(
        br#"{"type":"response.content_part.added","event_id":"e10","response_id":"r6","item_id":"i6","output_index":0,"content_index":0,"part":{"type":"audio","transcript":null,"audio":"AAAA"}}"#
    ));
}

fn retrieved_call(n: usize, arguments: &str) -> String {
    serde_json::json!({
        "type":"conversation.item.retrieved",
        "item":{"id":format!("fc{n}"),"type":"function_call","call_id":format!("c{n}"),
            "name":"f","arguments":arguments}
    })
    .to_string()
}

/// Calls read back out of a response belong to none that will close, so their bytes never use up
/// the budget kept for the calls of the response in progress.
#[test]
fn retrieved_calls_never_exhaust_the_completed_call_budget() {
    let arguments = format!(r#"{{"x":"{}"}}"#, "a".repeat(8 * 1024));
    let mut items = Items::default();
    for n in 0..20 {
        assert!(
            items
                .read(
                    retrieved_call(n, &arguments).as_bytes(),
                    &mut Delivery::default()
                )
                .is_some(),
            "retrieved call {n} is refused"
        );
    }
}

#[test]
fn a_retrieved_call_is_released_when_a_response_closes() {
    let mut items = Items::default();
    for frame in [
        retrieved_call(0, "{}").as_str(),
        r#"{"type":"response.done","response":{"id":"r1","output":[]}}"#,
    ] {
        assert!(
            items
                .read(frame.as_bytes(), &mut Delivery::default())
                .is_some(),
            "{frame}"
        );
    }
    assert_eq!(items.completed_call_bytes, 0);
}

/// `conversation.item.done` names no response: its omitted transcript is the one observed for the
/// item, whichever response it completed in. A frame naming another response still contradicts it.
#[test]
fn an_item_echoed_without_its_response_reconciles_its_omitted_transcript() {
    let mut items = Items::default();
    let mut read = |frame: &str| {
        items
            .read(frame.as_bytes(), &mut Delivery::default())
            .is_some()
    };
    assert!(read(
        r#"{"type":"response.output_item.done","response_id":"r1","item":{"id":"i1","type":"message","role":"assistant","content":[{"type":"output_audio","transcript":"hello"}]}}"#
    ));
    assert!(
        read(
            r#"{"type":"conversation.item.done","item":{"id":"i1","type":"message","role":"assistant","content":[{"type":"output_audio"}]}}"#
        ),
        "the item's own transcript was observed"
    );
    assert!(!read(
        r#"{"type":"response.output_item.done","response_id":"r2","item":{"id":"i1","type":"message","role":"assistant","content":[{"type":"output_audio"}]}}"#
    ));
}

/// An item created already completed (history the caller wrote as the assistant) is delivered as it
/// arrives: no later event completes it, so holding it would refuse the next response's end.
#[test]
fn a_completed_item_created_in_the_conversation_is_delivered_at_once() {
    for frame in [
        r#"{"type":"conversation.item.created","item":{"id":"i1","type":"message","status":"completed","role":"assistant","content":[{"type":"text","text":"hi"}]}}"#,
        r#"{"type":"conversation.item.created","item":{"id":"i1","type":"function_call","status":"completed","call_id":"c1","name":"f","arguments":"{}"}}"#,
    ] {
        let mut items = Items::default();
        let mut out = Delivery::default();
        assert!(items.read(frame.as_bytes(), &mut out).is_some(), "{frame}");
        assert!(out.current, "held: {frame}");
        assert!(
            items
                .read(
                    br#"{"type":"response.done","response":{"id":"r1","output":[]}}"#,
                    &mut Delivery::default()
                )
                .is_some(),
            "the response's end is refused after {frame}"
        );
    }
}

/// An item retrieved while its response is open is kept once, under that response, and released
/// with it.
#[test]
fn a_retrieved_item_keeps_no_transcript_past_its_response() {
    let mut items = Items::default();
    for frame in [
        r#"{"type":"response.output_item.done","response_id":"r1","item":{"id":"i1","type":"message","role":"assistant","content":[{"type":"output_audio","transcript":"hello"}]}}"#,
        r#"{"type":"conversation.item.retrieved","item":{"id":"i1","type":"message","role":"assistant","content":[{"type":"output_audio","transcript":"hello"}]}}"#,
        r#"{"type":"response.done","response":{"id":"r1","output":[]}}"#,
    ] {
        assert!(
            items
                .read(frame.as_bytes(), &mut Delivery::default())
                .is_some(),
            "{frame}"
        );
    }
    assert_eq!(items.completed_bytes, 0);
}

#[test]
fn replacing_completed_audio_releases_the_last_response_entry() {
    let mut items = Items::default();
    let audio = |text: &str| serde_json::json!({"type":"audio","transcript":text});
    let done = |part: serde_json::Value| {
        serde_json::json!({
            "type":"response.output_item.done", "response_id":"r",
            "item":{"id":"i","type":"message","role":"assistant","content":[part]}
        })
        .to_string()
    };
    for replacement in [
        audio(&"x".repeat(COMPLETED_AUDIO_LIMIT)),
        serde_json::json!({"type":"text","text":"updated"}),
    ] {
        items
            .read(done(audio("hello")).as_bytes(), &mut Delivery::default())
            .unwrap();
        assert!(items.completed_bytes > 0);
        items
            .read(done(replacement).as_bytes(), &mut Delivery::default())
            .unwrap();
        assert_eq!(items.completed_bytes, 0);
        assert!(items.completed.is_empty());
    }
}

/// Read `frames` in order: whether each was accepted, and how many frames the gate delivered.
fn gate(items: &mut Items, frames: &[&str]) -> Vec<Option<usize>> {
    frames
        .iter()
        .map(|frame| {
            let mut out = Delivery::default();
            items.read(frame.as_bytes(), &mut out)?;
            Some(out.each(frame.as_bytes()).count())
        })
        .collect()
}

const CUT_CALL: [&str; 3] = [
    r#"{"type":"response.output_item.added","response_id":"r1","item":{"id":"i1","type":"function_call","status":"in_progress","call_id":"c1","name":"pay","arguments":""}}"#,
    r#"{"type":"response.function_call_arguments.delta","response_id":"r1","item_id":"i1","call_id":"c1","delta":"{\"amount\":1"}"#,
    r#"{"type":"response.function_call_arguments.done","response_id":"r1","item_id":"i1","call_id":"c1","name":"pay","arguments":"{\"amount\":1"}"#,
];

/// A function call cut short by a barge-in or a token limit is no call: it is dropped, and the gated
/// session goes on. The same arguments on a completed item are still refused.
#[test]
fn a_function_call_cut_short_is_dropped_and_ends_nothing() {
    let item = |status: &str| {
        format!(
            r#"{{"id":"i1","type":"function_call","status":"{status}","call_id":"c1","name":"pay","arguments":"{{\"amount\":1"}}"#
        )
    };
    let done = |status: &str| {
        format!(
            r#"{{"type":"response.output_item.done","response_id":"r1","item":{}}}"#,
            item(status)
        )
    };
    let closing = |status: &str| {
        format!(
            r#"{{"type":"response.done","response":{{"id":"r1","status":"cancelled","output":[{}]}}}}"#,
            item(status)
        )
    };
    let mut items = Items::default();
    assert_eq!(gate(&mut items, &CUT_CALL), [Some(0), Some(0), Some(0)]);
    assert_eq!(gate(&mut items, &[&done("incomplete")]), [Some(0)]);
    assert_eq!(gate(&mut items, &[&closing("incomplete")]), [Some(1)]);
    assert!(!items.incomplete());

    // The response's own end can be the first to say so.
    let mut items = Items::default();
    gate(&mut items, &CUT_CALL);
    assert_eq!(gate(&mut items, &[&closing("incomplete")]), [Some(1)]);
    assert_eq!(items.bytes, 0);

    let mut items = Items::default();
    gate(&mut items, &CUT_CALL);
    assert_eq!(gate(&mut items, &[&done("completed")]), [None]);
}

/// The provider's echo of the caller's own image is delivered, stated as unread media.
#[test]
fn the_gate_delivers_the_callers_own_image_as_unread() {
    let frame = br#"{"type":"conversation.item.added","item":{"id":"i1","type":"message","role":"user","content":[{"type":"input_image","image_url":"data:image/png;base64,AAAA","detail":"auto"}]}}"#;
    let mut out = Delivery::default();
    assert!(Items::default().read(frame, &mut out).is_some());
    assert!(out.current && out.unread);
    assert!(!String::from_utf8_lossy(out.facts.bytes()).contains("AAAA"));
}

/// A provider that completes one item again and again under new responses it never closes keeps
/// nothing but the last.
#[test]
fn an_item_completed_again_leaves_nothing_under_its_old_response() {
    let mut items = Items::default();
    for n in 0..8 {
        for item in [
            r#"{"id":"i1","type":"message","role":"assistant","content":[{"type":"output_audio","transcript":"hello"}]}"#,
            r#"{"id":"i2","type":"function_call","call_id":"c1","name":"f","arguments":"{}"}"#,
        ] {
            let frame = format!(
                r#"{{"type":"conversation.item.done","response_id":"r{n}","item":{item}}}"#
            );
            // A call completed under another response contradicts the kept one.
            items.take_completed_call("i2");
            assert_eq!(gate(&mut items, &[&frame]), [Some(1)], "{frame}");
        }
    }
    assert_eq!(items.completed_responses.len(), 1);
    assert_eq!(items.completed_call_responses.len(), 1);
}

/// A response's end that omits one part's transcript is held to the others it restates.
#[test]
fn a_responses_end_cannot_restate_a_completed_part_with_other_words() {
    let done = r#"{"type":"response.output_item.done","response_id":"r1","item":{"id":"i1","type":"message","role":"assistant","content":[{"type":"output_audio","transcript":"hello"},{"type":"output_audio","transcript":"there"}]}}"#;
    let end = |first: &str| {
        format!(
            r#"{{"type":"response.done","response":{{"id":"r1","output":[{{"id":"i1","type":"message","role":"assistant","content":[{{"type":"output_audio","transcript":"{first}"}},{{"type":"output_audio"}}]}}]}}}}"#
        )
    };
    let mut items = Items::default();
    assert_eq!(gate(&mut items, &[done, &end("goodbye")]), [Some(1), None]);
    let mut items = Items::default();
    assert_eq!(gate(&mut items, &[done, &end("hello")]), [Some(1), Some(1)]);
}
