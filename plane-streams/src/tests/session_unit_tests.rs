// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! Tests for `crates/busbar-plane-streams/src/session_unit.rs`.

use super::*;
use crate::codec::ir::codec::{OpenAiRealtimeCodec, WireEvent};
use crate::codec::ir::media::AudioFormat;
use crate::session::class_counts;
use crate::tests::session_recording::session_case;
use bytes::Bytes;

impl<C> SessionUnit<C> {
    /// `true` once the session has ended.
    pub(crate) fn ended(&self) -> bool {
        self.ended
    }
}

fn json(v: serde_json::Value) -> Vec<u8> {
    serde_json::to_vec(&v).expect("json")
}

fn text(frames: &[Bytes]) -> String {
    frames
        .iter()
        .map(|f| String::from_utf8_lossy(f).into_owned())
        .collect::<Vec<_>>()
        .join("\n")
}

fn start(encoding: &str) -> Vec<u8> {
    json(
        serde_json::json!({"event":"start","start":{"streamSid":"MZ1","callSid":"CA1",
        "mediaFormat":{"encoding":encoding,"sampleRate":8000,"channels":1}}}),
    )
}

fn media(sid: &str, bytes: &[u8]) -> Vec<u8> {
    json(serde_json::json!({"event":"media","streamSid":sid,
        "media":{"payload": crate::media::base64_encode(bytes)}}))
}

fn append_audio(bytes: usize) -> Vec<u8> {
    json(serde_json::json!({
        "type": "input_audio_buffer.append",
        "audio": crate::media::base64_encode(&vec![0; bytes])
    }))
}

#[test]
fn sideband_controls_do_not_choose_the_input_meter_format() {
    let mut sideband = SessionUnit::open_for(
        OpenAiRealtimeCodec,
        SessionConfig::default(),
        Door::Sideband,
    );
    let control = br#"{"type":"response.cancel","session":{"input_audio_format":"g711_ulaw"}}"#;
    assert_eq!(sideband.from_caller(control).to_far_end.len(), 1);
    assert_eq!(sideband.from_caller(&append_audio(480)).to_far_end.len(), 1);
    assert_eq!(sideband.pump.open_turn().audio_ms_in, 10);
}

#[test]
fn sidebands_meter_using_formats_observed_on_the_primary_data_channel() {
    let mut primary =
        SessionUnit::open_for(OpenAiRealtimeCodec, SessionConfig::default(), Door::Sdp);
    let input = primary.negotiated_input().expect("negotiable input");
    let attach = || {
        let mut sideband = SessionUnit::open_for(
            OpenAiRealtimeCodec,
            SessionConfig::default(),
            Door::Sideband,
        );
        sideband.follow_call_input(&input);
        sideband
    };
    let created = br#"{"type":"session.created","session":{"audio":{"input":{"format":{"type":"audio/pcmu"}}}}}"#;
    assert_eq!(
        primary.from_far_end(created).to_caller[0].as_ref(),
        created.as_slice()
    );
    let mut early = attach();
    let append = append_audio(480);
    assert_eq!(early.from_caller(&append).to_far_end.len(), 1);
    assert_eq!(early.pump.open_turn().audio_ms_in, 60);

    let request = br#"{"type":"session.update","session":{"input_audio_format":"pcm16"}}"#;
    assert_eq!(primary.from_caller(request).to_far_end.len(), 1);
    let updated = br#"{"type":"session.updated","session":{"input_audio_format":"pcm16"}}"#;
    assert_eq!(early.from_far_end(updated).to_caller.len(), 1);
    assert_eq!(early.from_caller(&append).to_far_end.len(), 1);
    assert_eq!(
        early.pump.open_turn().audio_ms_in,
        120,
        "only the primary's provider confirmation changes this rate"
    );

    assert_eq!(primary.from_far_end(updated).to_caller.len(), 1);
    let mut late = attach();
    for frame in [
        br#"{"type":"session.updated","session":{"input_audio_format":"pcm16_16khz"}}"#.as_slice(),
        br#"{"type":"session.updated","session":{"input_audio_format":"unknown"}}"#,
        br#"{"type":"session.updated","session":{"input_audio_format":"g711_ulaw"}"#,
        br#"{"type":"response.created","session":{"input_audio_format":"g711_ulaw"}}"#,
    ] {
        assert_eq!(primary.from_far_end(frame).to_caller.len(), 1);
    }
    assert_eq!(early.from_caller(&append).to_far_end.len(), 1);
    assert_eq!(late.from_caller(&append).to_far_end.len(), 1);
    assert_eq!(early.pump.open_turn().audio_ms_in, 130);
    assert_eq!(late.pump.open_turn().audio_ms_in, 10);
}

#[test]
fn explicitly_locked_call_formats_do_not_follow_provider_negotiation() {
    let locked = SessionConfig {
        input_audio_format: Some(AudioFormat::G711Alaw),
        ..Default::default()
    };
    let mut primary = SessionUnit::open_for(OpenAiRealtimeCodec, locked.clone(), Door::Sdp);
    let mut sideband = SessionUnit::open_for(OpenAiRealtimeCodec, locked, Door::Sideband);
    let updated = br#"{"type":"session.updated","session":{"input_audio_format":"pcm16"}}"#;
    assert_eq!(primary.from_far_end(updated).to_caller.len(), 1);
    assert!(primary.negotiated_input().is_none());
    assert_eq!(sideband.from_caller(&append_audio(480)).to_far_end.len(), 1);
    assert_eq!(sideband.pump.open_turn().audio_ms_in, 60);
}

fn telephony() -> SessionUnit<OpenAiRealtimeCodec> {
    let g711 = SessionConfig {
        input_audio_format: Some(AudioFormat::G711Ulaw),
        output_audio_format: Some(AudioFormat::G711Ulaw),
        ..SessionConfig::default()
    };
    SessionUnit::open(OpenAiRealtimeCodec, g711, true)
}

#[test]
fn the_callers_audio_on_the_telephony_door_reaches_the_far_end() {
    let _case = session_case!();
    let mut s = telephony();
    let started = s.from_caller(&start("audio/x-mulaw"));
    assert!(started.to_caller.is_empty() && !started.end, "{started:?}");
    assert_eq!(started.to_far_end.len(), 1, "the locked session, once");
    assert!(text(&started.to_far_end).contains("audio/pcmu"));
    let plan = s.from_caller(&media("MZ1", &[0x7f; 160]));
    let up = text(&plan.to_far_end);
    assert!(up.contains("input_audio_buffer.append"), "{up}");
    assert!(
        up.contains(&crate::media::base64_encode(&[0x7f; 160])),
        "the caller's audio passes through unchanged: {up}"
    );
}

#[test]
fn media_for_another_stream_and_unmodelled_events_reach_no_one() {
    let _case = session_case!();
    let mut s = telephony();
    let _ = s.from_caller(&start("audio/x-mulaw"));
    assert_eq!(s.from_caller(&media("MZ-forged", &[1; 8])), Plan::default());
    let unknown = s.from_caller(&json(serde_json::json!({"event":"something-new"})));
    assert!(!unknown.audit.is_empty());
    assert!(unknown.to_caller.is_empty() && unknown.to_far_end.is_empty());
    assert!(!s.ended());
}

#[test]
fn a_stop_only_ends_the_bound_stream_when_its_sid_matches_or_is_missing() {
    let stop = |sid: &str| json(serde_json::json!({"event":"stop","streamSid":sid}));
    for matching_stop in [stop("MZ1"), json(serde_json::json!({"event":"stop"}))] {
        let mut s = telephony();
        let _ = s.from_caller(&start("audio/x-mulaw"));
        assert_eq!(s.from_caller(&stop("MZ-other")), Plan::default());
        assert!(!s.ended());
        assert!(s.from_caller(&matching_stop).end);
        assert!(s.ended());
    }

    let mut s = telephony();
    assert!(s.from_caller(&stop("MZ1")).end);
    assert!(s.ended());
}

#[test]
fn a_call_in_another_media_format_ends_the_session() {
    let _case = session_case!();
    let mut s = telephony();
    assert!(s.from_caller(&start("audio/l16")).end);
    assert!(s.ended());
}

#[test]
fn model_audio_and_a_barge_in_reach_the_caller_in_the_carriers_envelope() {
    let _case = session_case!();
    let mut s = telephony();
    let _ = s.from_caller(&start("audio/x-mulaw"));
    let delta = json(serde_json::json!({"type":"response.output_audio.delta",
        "delta": crate::media::base64_encode(&[9; 16]),
        "item_id":"it1","output_index":0,"content_index":0}));
    let plan = s.from_far_end(&delta);
    let down = text(&plan.to_caller);
    assert!(
        down.contains("\"event\":\"media\"") && down.contains("MZ1"),
        "{down}"
    );
    let barge = json(
        serde_json::json!({"type":"input_audio_buffer.speech_started",
        "audio_start_ms":0,"item_id":"it1"}),
    );
    let plan = s.from_far_end(&barge);
    assert!(text(&plan.to_caller).contains("\"event\":\"clear\""));
    assert_eq!(
        plan.to_far_end
            .iter()
            .map(|f| serde_json::from_slice::<serde_json::Value>(f).expect("json"))
            .collect::<Vec<_>>(),
        [
            serde_json::json!({"type":"conversation.item.truncate","item_id":"it1",
            "content_index":0,"audio_end_ms":0})
        ],
        "the carrier played none of the item before the barge-in: the far end is told so"
    );
}

/// The model audio item `item` delivers, `bytes` µ-law bytes of it.
fn model_audio(item: &str, bytes: usize) -> Vec<u8> {
    json(serde_json::json!({"type":"response.output_audio.delta",
        "delta": crate::media::base64_encode(&vec![9; bytes]),
        "item_id":item,"output_index":0,"content_index":0}))
}

/// The provider finished generating a model item's audio content.
fn model_audio_done(kind: &str, item: &str, content_index: u64) -> Vec<u8> {
    json(
        serde_json::json!({"type":kind,"response_id":"r1","item_id":item,
        "output_index":0,"content_index":content_index}),
    )
}

/// The far end heard the caller start to speak.
fn speech_started() -> Vec<u8> {
    json(
        serde_json::json!({"type":"input_audio_buffer.speech_started",
        "audio_start_ms":0,"item_id":"in1"}),
    )
}

/// The echo the carrier sends once it has played (or cleared) the audio before `mark`, the mark
/// the bridge sent it: the carrier repeats the mark's name.
fn echo_of(mark: &Bytes) -> Vec<u8> {
    let v: serde_json::Value = serde_json::from_slice(mark).expect("json");
    assert_eq!(v["event"], "mark", "{v}");
    assert_eq!(v["streamSid"], "MZ1", "{v}");
    assert!(v["mark"]["name"].is_string(), "{v}");
    json(
        serde_json::json!({"event":"mark","sequenceNumber":"4","streamSid":"MZ1",
        "mark":{"name":v["mark"]["name"]}}),
    )
}

/// The far end's frames as JSON values.
fn values(frames: &[Bytes]) -> Vec<serde_json::Value> {
    frames
        .iter()
        .map(|f| serde_json::from_slice(f).expect("json"))
        .collect()
}

#[test]
fn a_repeated_older_mark_preserves_the_latest_heard_offset() {
    let mut session = telephony();
    session.from_caller(&start("audio/x-mulaw"));
    let first = session.from_far_end(&model_audio("it1", 160));
    let second = session.from_far_end(&model_audio("it1", 160));
    session.from_far_end(&model_audio("it1", 160));
    for mark in [
        &first.to_caller[1],
        &second.to_caller[1],
        &first.to_caller[1],
    ] {
        session.from_caller(&echo_of(mark));
    }
    let interrupted = session.from_far_end(&speech_started());
    assert_eq!(
        values(&interrupted.to_far_end),
        [serde_json::json!({
            "type":"conversation.item.truncate","item_id":"it1","content_index":0,"audio_end_ms":40
        })]
    );
}

fn truncate_at(item: &str, ms: u64) -> serde_json::Value {
    serde_json::json!({"type":"conversation.item.truncate","item_id":item,
        "content_index":0,"audio_end_ms":ms})
}

fn item_done(item: &str) -> Vec<u8> {
    json(
        serde_json::json!({"type":"response.output_item.done","response_id":"r1","output_index":0,
        "item":{"type":"message","role":"assistant","id":item,"status":"completed","content":[]}}),
    )
}

#[test]
fn interleaved_items_keep_their_own_marks_and_frozen_offsets() {
    let mut s = telephony();
    s.from_caller(&start("audio/x-mulaw"));
    let first_a = s.from_far_end(&model_audio("a", 160));
    let first_b = s.from_far_end(&model_audio("b", 80));
    let second_a = s.from_far_end(&model_audio("a", 80));
    let second_b = s.from_far_end(&model_audio("b", 80));
    let last_a = s.from_far_end(&model_audio("a", 80));
    s.from_caller(&echo_of(&first_b.to_caller[1]));
    s.from_caller(&echo_of(&second_a.to_caller[1]));
    s.from_caller(&echo_of(&first_a.to_caller[1]));

    let barge = s.from_far_end(&speech_started());
    assert_eq!(
        values(&barge.to_caller),
        [serde_json::json!({"event":"clear","streamSid":"MZ1"})]
    );
    assert_eq!(
        values(&barge.to_far_end),
        [truncate_at("a", 30), truncate_at("b", 10)]
    );

    s.from_caller(&echo_of(&last_a.to_caller[1]));
    s.from_caller(&echo_of(&second_b.to_caller[1]));
    let next = s.from_far_end(&model_audio("c", 80));
    assert_eq!(next.to_caller.len(), 2);
    for id in ["a", "b"] {
        assert_eq!(s.from_far_end(&model_audio(id, 80)), Plan::default());
        assert_eq!(
            s.from_far_end(&model_audio_done("response.output_audio.done", id, 0)),
            Plan::default()
        );
    }
    assert_eq!(
        values(&s.from_far_end(&speech_started()).to_far_end),
        [truncate_at("c", 0)]
    );
}

#[test]
fn a_deferred_cut_survives_another_item_and_counts_only_the_first_content_part() {
    let mut s = telephony();
    s.from_caller(&start("audio/x-mulaw"));
    let part = |id: &str, index: u64| {
        json(serde_json::json!({"type":"response.audio.delta",
        "item_id":id,"content_index":index,"delta":crate::media::base64_encode(&[1;80])}))
    };
    s.from_far_end(&part("a", 0));
    let heard = s.from_far_end(&part("a", 1));
    s.from_caller(&echo_of(&heard.to_caller[1]));
    s.from_far_end(&part("a", 1));
    s.from_far_end(&part("b", 1));
    s.from_far_end(&part("c", 1));
    let pre_cut = s.from_far_end(&part("c", 0));
    s.from_caller(&echo_of(&pre_cut.to_caller[1]));
    s.from_far_end(&part("c", 0));
    assert_eq!(
        values(&s.from_far_end(&speech_started()).to_far_end),
        [truncate_at("c", 10)]
    );

    assert_eq!(s.from_far_end(&part("b", 1)), Plan::default());
    assert_eq!(s.from_far_end(&part("a", 0)), Plan::default());
    assert_eq!(s.from_far_end(&part("d", 0)).to_caller.len(), 2);
    let done = model_audio_done("response.audio.done", "a", 0);
    assert_eq!(
        s.from_far_end(&model_audio_done("response.audio.done", "b", 0)),
        Plan::default()
    );
    assert_eq!(
        s.from_far_end(&model_audio_done("response.audio.done", "a", 1)),
        Plan::default()
    );
    assert_eq!(
        values(&s.from_far_end(&done).to_far_end),
        [truncate_at("a", 10)]
    );
    assert_eq!(s.from_far_end(&done), Plan::default());
}

#[test]
fn twilio_item_completion_uses_the_named_id_past_the_node_budget() {
    use crate::codec::ir::codec::peek::MAX_LITE_NODES;
    let mut session = telephony();
    session.from_caller(&start("audio/x-mulaw"));
    for (id, width) in [("ordinary", 0), ("wide", MAX_LITE_NODES)] {
        let audio = model_audio(id, 16);
        assert_eq!(session.from_far_end(&audio).to_caller.len(), 2);
        let mut done: serde_json::Value = serde_json::from_slice(&item_done(id)).unwrap();
        done["padding"] = serde_json::json!(vec![0; width]);
        session.from_far_end(&json(done));
        assert!(session.from_far_end(&audio).to_caller.is_empty());
    }
    assert!(!session.ended());
}

#[test]
fn item_completion_holds_queued_audio_and_releases_settled_slots() {
    let mut s = telephony();
    s.from_caller(&start("audio/x-mulaw"));
    let pending = s.from_far_end(&model_audio("pending", 16));
    s.from_far_end(&item_done("pending"));
    // Every item after the pending one finishes and plays, in either event order.
    for n in 0..crate::playback::MAX_ITEMS + 1 {
        let id = format!("played-{n}");
        let played = s.from_far_end(&model_audio(&id, 8));
        assert_eq!(played.to_caller.len(), 2);
        if n % 2 == 0 {
            s.from_far_end(&item_done(&id));
            s.from_caller(&echo_of(&played.to_caller[1]));
        } else {
            s.from_caller(&echo_of(&played.to_caller[1]));
            s.from_far_end(&item_done(&id));
        }
    }
    assert_eq!(
        values(&s.from_far_end(&speech_started()).to_far_end),
        [truncate_at("pending", 0)]
    );
    assert_eq!(s.from_far_end(&model_audio("new", 16)).to_caller.len(), 2);
    s.from_caller(&echo_of(&pending.to_caller[1]));
    assert_eq!(
        values(&s.from_far_end(&speech_started()).to_far_end),
        [truncate_at("new", 0)]
    );
}

#[test]
fn outstanding_ids_share_the_byte_budget_and_completed_ids_release_their_bytes() {
    let mut s = telephony();
    s.from_caller(&start("audio/x-mulaw"));
    let long_id = "x".repeat(crate::playback::MAX_ID_BYTES - 1);
    let long = s.from_far_end(&model_audio(&long_id, 16));
    s.from_far_end(&item_done(&long_id));
    assert_eq!(s.from_far_end(&model_audio("a", 8)).to_caller.len(), 2);
    s.from_caller(&echo_of(&long.to_caller[1]));
    let replacement = "y".repeat(crate::playback::MAX_ID_BYTES - 1);
    assert_eq!(
        s.from_far_end(&model_audio(&replacement, 16))
            .to_caller
            .len(),
        2
    );
    assert_eq!(
        s.from_far_end(&model_audio("b", 8)),
        Plan {
            end: true,
            ..Plan::default()
        }
    );
}

#[test]
fn playback_limits_end_once_before_relay_and_empty_chunks_take_no_slots() {
    for oversized_id in [false, true] {
        let mut s = telephony();
        s.from_caller(&start("audio/x-mulaw"));
        s.from_caller(&media("MZ1", &[0x7f; 8000]));
        let running = s.units();
        assert_ne!(running, CumulativeUnits::default());
        for n in 0..=crate::playback::MAX_ITEMS {
            assert_eq!(
                s.from_far_end(&model_audio(&format!("empty-{n}"), 0)),
                Plan::default()
            );
        }
        let id = if oversized_id {
            "x".repeat(crate::playback::MAX_ID_BYTES + 1)
        } else {
            for n in 0..crate::playback::MAX_ITEMS {
                let pending = s.from_far_end(&model_audio(&format!("active-{n}"), 16));
                assert_eq!(pending.to_caller.len(), 2);
            }
            String::from("overflow")
        };
        assert_eq!(
            s.from_far_end(&model_audio(&id, 16)),
            Plan {
                end: true,
                ..Plan::default()
            }
        );
        assert!(s.ended());
        // Open turn counted audio without a final report, so the limit close records one truncated mark.
        let cut = CumulativeUnits {
            unread: Some(crate::session_unit::UsageUnread {
                reason: crate::codec::ir::codec::UNREAD_TRUNCATED,
                dialect: crate::provider::OPENAI_REALTIME,
            }),
            ..running
        };
        assert_eq!(s.units.totals, running.totals);
        assert_eq!(s.units, cut, "one truncated mark at the playback-limit end");
        assert!(s.pump.open_turn().is_empty());
        assert_eq!(s.from_far_end(&speech_started()), Plan::default());
        s.end_session();
        assert_eq!(s.units(), cut, "still one mark after the session ends");
    }
}

#[test]
fn an_assistant_item_announced_before_barge_in_cannot_resume_on_its_first_audio() {
    let mut session = telephony();
    session.from_caller(&start("audio/x-mulaw"));
    let item = br#"{"event_id":"evt1","type":"response.output_item.added","response_id":"resp1","output_index":0,"item":{"type":"message","role":"assistant","id":"it1","content":[]}}"#;
    let mut wide: serde_json::Value = serde_json::from_slice(item).unwrap();
    wide["item"]["content"] = serde_json::json!(vec![
        serde_json::json!({"type":"output_text","text":"x"});
        crate::codec::ir::codec::peek::MAX_LITE_NODES
    ]);
    assert_eq!(session.from_far_end(&json(wide)), Plan::default());
    assert_eq!(session.from_far_end(&speech_started()).to_caller.len(), 1);
    // A repeated announcement cannot reopen an interrupted item.
    assert_eq!(session.from_far_end(item), Plan::default());
    assert_eq!(
        session.from_far_end(&model_audio("it1", 80)),
        Plan::default()
    );
    let done = model_audio_done("response.output_audio.done", "it1", 0);
    assert_eq!(
        values(&session.from_far_end(&done).to_far_end),
        [serde_json::json!({
            "type":"conversation.item.truncate","item_id":"it1","content_index":0,"audio_end_ms":0
        })]
    );
    assert_eq!(
        session
            .from_far_end(&model_audio("it2", 80))
            .to_caller
            .len(),
        2
    );
}

/// O12/T3: each chunk of model audio relayed to the carrier is followed by a mark; the marks the
/// carrier echoes say how much of the item the caller heard; a barge-in clears the carrier and
/// truncates the item at that point, so the model does not believe the caller heard what was cut.
#[test]
fn a_barge_in_truncates_the_model_item_at_the_audio_the_carrier_played() {
    let _case = session_case!();
    let mut s = telephony();
    let _ = s.from_caller(&start("audio/x-mulaw"));
    // 160 µ-law bytes at 8000 Hz mono are 20 ms of audio.
    let first = s.from_far_end(&model_audio("it1", 160));
    assert_eq!(
        first.to_caller.len(),
        2,
        "the media, then its mark: {}",
        text(&first.to_caller)
    );
    assert!(text(&first.to_caller[..1]).contains("\"event\":\"media\""));
    let second = s.from_far_end(&model_audio("it1", 160));
    assert_eq!(second.to_caller.len(), 2, "{}", text(&second.to_caller));
    assert_eq!(
        s.from_caller(&echo_of(&first.to_caller[1])),
        Plan::default(),
        "an echoed mark reaches no one"
    );

    let barge = s.from_far_end(&speech_started());
    assert_eq!(
        values(&barge.to_caller),
        [serde_json::json!({"event":"clear","streamSid":"MZ1"})]
    );
    assert_eq!(
        values(&barge.to_far_end),
        [
            serde_json::json!({"type":"conversation.item.truncate","item_id":"it1",
            "content_index":0,"audio_end_ms":20})
        ],
        "the item is truncated where the carrier's echoes say the caller stopped hearing it"
    );

    // The carrier hands back the marks its clear discarded: they move nothing.
    assert_eq!(
        s.from_caller(&echo_of(&second.to_caller[1])),
        Plan::default()
    );
    assert!(
        s.from_far_end(&model_audio("it1", 160))
            .to_caller
            .is_empty(),
        "audio of the item cut at the barge-in never reaches the carrier"
    );
    let again = s.from_far_end(&speech_started());
    assert_eq!(values(&again.to_caller).len(), 1, "the carrier is cleared");
    assert!(again.to_far_end.is_empty(), "the item is truncated once");

    // The next item is measured from its own start.
    let next = s.from_far_end(&model_audio("it2", 80));
    assert_eq!(next.to_caller.len(), 2, "{}", text(&next.to_caller));
    assert_eq!(
        values(&s.from_far_end(&speech_started()).to_far_end),
        [
            serde_json::json!({"type":"conversation.item.truncate","item_id":"it2",
            "content_index":0,"audio_end_ms":0})
        ]
    );
}

/// A mark the carrier echoes for an earlier item never measures the item playing now, and a
/// barge-in after the caller heard all of an item truncates nothing.
#[test]
fn a_barge_in_after_the_whole_item_played_truncates_nothing() {
    let _case = session_case!();
    let mut s = telephony();
    let _ = s.from_caller(&start("audio/x-mulaw"));
    let old = s.from_far_end(&model_audio("it1", 160));
    assert_eq!(old.to_caller.len(), 2, "{}", text(&old.to_caller));
    let new = s.from_far_end(&model_audio("it2", 240));
    assert_eq!(new.to_caller.len(), 2, "{}", text(&new.to_caller));
    assert_eq!(s.from_caller(&echo_of(&old.to_caller[1])), Plan::default());
    assert_eq!(
        values(&s.from_far_end(&speech_started()).to_far_end),
        [
            serde_json::json!({"type":"conversation.item.truncate","item_id":"it2",
            "content_index":0,"audio_end_ms":0})
        ],
        "the earlier item's echo says nothing of the item playing now"
    );

    let heard = s.from_far_end(&model_audio("it3", 160));
    assert_eq!(heard.to_caller.len(), 2, "{}", text(&heard.to_caller));
    assert_eq!(
        s.from_caller(&echo_of(&heard.to_caller[1])),
        Plan::default()
    );
    let barge = s.from_far_end(&speech_started());
    assert_eq!(values(&barge.to_caller).len(), 1, "the carrier is cleared");
    assert!(
        barge.to_far_end.is_empty(),
        "the caller heard all of the item: nothing is truncated"
    );
    let completed = model_audio_done("response.output_audio.done", "it3", 0);
    assert_eq!(s.from_far_end(&completed), Plan::default());
}

#[test]
fn a_fully_played_item_is_truncated_on_audio_done_if_later_audio_was_suppressed() {
    for kind in ["response.output_audio.done", "response.audio.done"] {
        let mut s = telephony();
        let _ = s.from_caller(&start("audio/x-mulaw"));
        let first = s.from_far_end(&model_audio("it1", 160));
        let heard = s.from_far_end(&model_audio("it1", 80));
        assert_eq!(
            s.from_caller(&echo_of(&heard.to_caller[1])),
            Plan::default()
        );

        for _ in 0..2 {
            let barge = s.from_far_end(&speech_started());
            assert_eq!(
                values(&barge.to_caller),
                [serde_json::json!({"event":"clear","streamSid":"MZ1"})]
            );
            assert!(barge.to_far_end.is_empty());
        }

        assert_eq!(
            s.from_caller(&echo_of(&first.to_caller[1])),
            Plan::default()
        );
        for bytes in [0, 160, 80] {
            assert_eq!(s.from_far_end(&model_audio("it1", bytes)), Plan::default());
        }
        assert_eq!(
            s.from_far_end(&model_audio_done(kind, "other", 0)),
            Plan::default()
        );
        assert_eq!(
            s.from_far_end(&model_audio_done(kind, "it1", 1)),
            Plan::default()
        );

        let completed = model_audio_done(kind, "it1", 0);
        let plan = s.from_far_end(&completed);
        assert!(plan.to_caller.is_empty());
        assert_eq!(
            values(&plan.to_far_end),
            [serde_json::json!({
                "type":"conversation.item.truncate","item_id":"it1",
                "content_index":0,"audio_end_ms":30
            })]
        );
        assert_eq!(s.from_far_end(&completed), Plan::default());

        let next = s.from_far_end(&model_audio("it2", 80));
        assert_eq!(next.to_caller.len(), 2);
        assert!(next.to_far_end.is_empty());
        assert_eq!(s.from_far_end(&completed), Plan::default());
    }
}

/// The truncate is written in the far end's dialect: a far end whose dialect has no way to cut an
/// item at the audio the caller heard (Gemini Live) is never sent another dialect's truncate. The
/// carrier is still cleared, the cut audio's marks measure nothing after the clear, and the
/// far end's next audio plays under marks of its own. The far end speaks its own dialect here:
/// Live answers the setup with `setupComplete`, its audio is 24 kHz PCM in `modelTurn`, and it
/// says the caller spoke over it with `interrupted`.
#[test]
fn a_barge_in_sends_no_truncate_to_a_far_end_whose_dialect_has_none() {
    let _case = session_case!();
    let g711 = SessionConfig {
        model: Some("live".into()),
        input_audio_format: Some(AudioFormat::G711Ulaw),
        output_audio_format: Some(AudioFormat::G711Ulaw),
        ..SessionConfig::default()
    };
    let mut s = SessionUnit::open(crate::codec::ir::codec::gemini::GeminiLiveCodec, g711, true);
    let _ = s.from_caller(&start("audio/x-mulaw"));
    assert!(s
        .from_far_end(br#"{"setupComplete":{}}"#)
        .to_caller
        .is_empty());
    let first = s.from_far_end(&live_audio(480));
    assert_eq!(first.to_caller.len(), 2, "{}", text(&first.to_caller));
    let second = s.from_far_end(&live_audio(480));
    assert_eq!(second.to_caller.len(), 2, "{}", text(&second.to_caller));
    assert_eq!(
        s.from_caller(&echo_of(&first.to_caller[1])),
        Plan::default()
    );

    let barge = s.from_far_end(br#"{"serverContent":{"interrupted":true}}"#);
    assert_eq!(
        values(&barge.to_caller),
        [serde_json::json!({"event":"clear","streamSid":"MZ1"})]
    );
    assert!(
        barge.to_far_end.is_empty(),
        "no OpenAI frame reaches a Gemini socket: {}",
        text(&barge.to_far_end)
    );
    assert!(
        String::from_utf8_lossy(&barge.audit).contains("truncate on gemini_live"),
        "the cut Live has no frame for is recorded as dropped"
    );
    // The carrier echoes the cleared audio's mark: it measures nothing.
    assert_eq!(
        s.from_caller(&echo_of(&second.to_caller[1])),
        Plan::default()
    );
    let _ = s.from_far_end(br#"{"serverContent":{"turnComplete":true}}"#);

    let next = s.from_far_end(&live_audio(480));
    assert_eq!(next.to_caller.len(), 2, "{}", text(&next.to_caller));
    let cut_marks = values(&[first.to_caller[1].clone(), second.to_caller[1].clone()]);
    let next_mark = values(&next.to_caller[1..]);
    assert_eq!(next_mark[0]["event"], "mark", "{}", text(&next.to_caller));
    assert!(
        !cut_marks.contains(&next_mark[0]),
        "the next audio's mark is not one of the cut audio's"
    );
    let again = s.from_far_end(br#"{"serverContent":{"interrupted":true}}"#);
    assert_eq!(values(&again.to_caller).len(), 1, "the carrier is cleared");
    assert!(
        again.to_far_end.is_empty(),
        "no truncate on a later barge-in either: {}",
        text(&again.to_far_end)
    );
}

/// Live model audio: `samples` samples of 24 kHz PCM in one `modelTurn` part.
fn live_audio(samples: usize) -> Vec<u8> {
    json(
        serde_json::json!({"serverContent":{"modelTurn":{"role":"model","parts":[
        {"inlineData":{"mimeType":"audio/pcm;rate=24000",
        "data": crate::media::base64_encode(&32124i16.to_le_bytes().repeat(samples))}}]}}}),
    )
}

/// A tool call on a telephony session is filtered: the carrier speaks only media, mark and clear,
/// and relaying tool names or arguments would leak data to the telephony transport.
#[test]
fn a_tool_call_on_a_telephony_session_is_filtered_not_relayed() {
    let _case = session_case!();
    let mut s = telephony();
    let _ = s.from_caller(&start("audio/x-mulaw"));
    let frames = [
        r#"{"type":"response.output_item.added","event_id":"e1","response_id":"r1","output_index":0,"item":{"id":"fc1","type":"function_call","call_id":"call_1","name":"lookup","arguments":""}}"#,
        r#"{"type":"response.function_call_arguments.delta","event_id":"e2","item_id":"fc1","call_id":"call_1","delta":"{\"q\":"}"#,
        r#"{"type":"response.function_call_arguments.done","event_id":"e3","item_id":"fc1","call_id":"call_1","name":"lookup","arguments":"{\"q\":1}"}"#,
        r#"{"type":"response.output_item.done","event_id":"e4","response_id":"r1","output_index":0,"item":{"id":"fc1","type":"function_call","call_id":"call_1","name":"lookup","arguments":"{\"q\":1}"}}"#,
    ];
    for frame in frames {
        let plan = s.from_far_end(frame.as_bytes());
        assert!(
            plan.to_caller.is_empty(),
            "tool call frames are filtered on the telephony path"
        );
        assert!(
            plan.to_far_end.is_empty(),
            "busbar answers nothing (Law 11)"
        );
    }
    let message =
        r#"{"type":"response.output_item.added","item":{"type":"message","role":"assistant"}}"#;
    assert!(s.from_far_end(message.as_bytes()).to_caller.is_empty());
}

#[test]
fn a_stop_settles_the_open_turns_counters_once() {
    let _case = session_case!();
    let mut s = telephony();
    let _ = s.from_caller(&start("audio/x-mulaw"));

    let _ = s.from_caller(&media("MZ1", &vec![0; 16_000]));
    let seconds = CLASSES
        .iter()
        .position(|c| *c == meta::CLASS_AUDIO_SECONDS_IN)
        .expect("declared");
    assert_eq!(s.units().totals[seconds], 2, "the open turn, running");
    assert!(
        s.from_caller(&json(serde_json::json!({"event":"stop"})))
            .end
    );
    assert_eq!(s.units().totals[seconds], 2, "settled once, not twice");
    let _ = s.end();
    assert_eq!(s.units().totals[seconds], 2, "a second end settles nothing");
}

#[test]
fn usage_reports_accumulate_across_turns() {
    let _case = session_case!();
    let mut s = SessionUnit::open(OpenAiRealtimeCodec, SessionConfig::default(), false);
    let done = json(
        serde_json::json!({"type":"response.done","response":{"usage":{"input_tokens":13,"output_tokens":24,
        "input_token_details":{"audio_tokens":10,"text_tokens":3,"cached_tokens":2},
        "output_token_details":{"audio_tokens":20,"text_tokens":4}}}}),
    );
    let _ = s.from_far_end(&done);
    let _ = s.from_far_end(&done);
    assert_eq!(
        s.units().totals,
        [20, 40, 6, 8, 0, 0, 0, 0, 0, 0],
        "cached tokens are attribution, never billed"
    );
}

#[test]
fn a_session_past_its_ceiling_is_told_why_and_ends() {
    let _case = session_case!();
    let mut s = SessionUnit::open(OpenAiRealtimeCodec, SessionConfig::default(), false);
    let plan = s.close_at_ceiling(2);
    assert!(plan.end);
    assert!(text(&plan.to_caller).contains(crate::session_pump::SESSION_CEILING_REASON));
    assert!(s.ended());
    assert_eq!(
        s.close_at_ceiling(2),
        Plan::default(),
        "an ended session is told once"
    );
}

#[test]
fn admitted_milliseconds_meter_as_whole_seconds_rounded_up() {
    assert_eq!(meta::audio_seconds_in(0), 0);
    assert_eq!(meta::audio_seconds_in(1), 1);
    assert_eq!(meta::audio_seconds_in(1_500), 2);
    assert_eq!(meta::audio_seconds_in(3_000), 3);
}

#[test]
fn a_stop_settles_the_open_turns_tool_calls_too() {
    let _case = session_case!();
    let mut s = telephony();
    let _ = s.from_caller(&start("audio/x-mulaw"));
    let _ = s.from_caller(&media("MZ1", &vec![0; 8_000]));
    let open = json(serde_json::json!({"type":"response.output_item.added",
        "item":{"type":"function_call","call_id":"c1","name":"lookup"}}));
    let _ = s.from_far_end(&open);
    assert!(
        s.from_caller(&json(serde_json::json!({"event":"stop"})))
            .end
    );
    assert_eq!(s.units().totals, [0, 0, 0, 0, 1, 1, 0, 0, 0, 0]);
}

#[test]
fn one_full_turn_reports_the_six_classes_the_served_plane_metered() {
    let _case = session_case!();
    let mut s = SessionUnit::open(OpenAiRealtimeCodec, SessionConfig::default(), false);
    let pcm = crate::media::base64_encode(&vec![0u8; 48_000]);
    let _ = s.from_caller(&json(
        serde_json::json!({"type":"input_audio_buffer.append","audio":pcm}),
    ));
    let open = json(serde_json::json!({"type":"response.output_item.added",
        "item":{"type":"function_call","call_id":"c1","name":"lookup"}}));
    let _ = s.from_far_end(&open);
    let done = json(
        serde_json::json!({"type":"response.done","response":{"usage":{"input_tokens":13,"output_tokens":24,
        "input_token_details":{"audio_tokens":10,"text_tokens":3,"cached_tokens":1},
        "output_token_details":{"audio_tokens":20,"text_tokens":4}}}}),
    );
    let _ = s.from_far_end(&done);
    assert_eq!(s.units().totals, [10, 20, 3, 4, 1, 1, 0, 0, 0, 0]);
}

#[test]
fn a_start_with_no_stream_id_refuses_the_call() {
    let _case = session_case!();
    let mut s = telephony();
    let empty = json(
        serde_json::json!({"event":"start","start":{"streamSid":"","callSid":"CA1",
        "mediaFormat":{"encoding":"audio/x-mulaw","sampleRate":8000,"channels":1}}}),
    );
    assert!(s.from_caller(&empty).end);
    assert!(s.ended());
    assert_eq!(
        s.from_caller(&media("", &[1; 80])),
        Plan::default(),
        "no binding was opened for an empty stream id"
    );
}

#[test]
fn a_media_payload_resuming_after_padding_is_refused_and_never_billed() {
    let _case = session_case!();
    for payload in ["QQ==QQ==".to_string(), "QQ==".repeat(2_000)] {
        let mut s = telephony();
        let _ = s.from_caller(&start("audio/x-mulaw"));
        let frame = json(serde_json::json!({"event":"media","streamSid":"MZ1",
            "media":{"payload": payload}}));
        let plan = s.from_caller(&frame);
        assert!(plan.end && plan.to_far_end.is_empty());
        assert_eq!(s.units(), CumulativeUnits::default(), "nothing is billed");
    }
}

/// A frame is read by its bytes, never its opcode: the same Gemini JSON, as Gemini's server sends
/// it in a binary message or as a text message would carry it, reads alike, and is relayed whole.
#[test]
fn a_frame_is_read_by_its_bytes_whatever_message_carried_it() {
    let _case = session_case!();
    let usage = json(serde_json::json!({"serverContent": {"turnComplete": true},
        "usageMetadata": {"promptTokenCount": 3, "responseTokenCount": 2}}));
    let mut units = Vec::new();
    for frame in [usage.clone(), usage.clone()] {
        let mut s = SessionUnit::open(
            crate::codec::ir::codec::gemini::GeminiLiveCodec,
            SessionConfig::default(),
            false,
        );
        let plan = s.from_far_end(&frame);
        assert_eq!(plan.to_caller, vec![usage.clone()], "relayed as it came");
        assert!(plan.to_far_end.is_empty());
        units.push(s.units());
    }
    assert_eq!(units[0], units[1]);
    assert_ne!(units[0], CumulativeUnits::default(), "the usage is read");
}

/// The output text class index names the output text class in the class list, and every class a
/// closed turn counts is a class the session reports (none is dropped on the way).
#[test]
fn the_class_indices_name_the_classes_a_turn_counts() {
    assert_eq!(
        CLASSES[TEXT_TOKENS_OUT as usize],
        crate::meta::CLASS_TEXT_TOKENS_OUT
    );
    let mut counters = crate::session::TurnCounters::default();
    counters.admit_audio(AudioFormat::Pcm16, 48_000);
    counters.open_tool_calls(1);
    let usage = IrDuplexUsage {
        audio_in: 1,
        audio_out: 1,
        text_in: 1,
        text_out: 1,
        image_in: 1,
        video_in: 1,
        cached: 1,
        tool_use_prompt: 1,
        unitemized: 1,
    };
    for (class, _) in class_counts(Some(&usage), counters) {
        assert!(CLASSES.contains(&class), "{class:?} is reported");
    }
}

#[test]
fn an_unreadable_usage_report_states_nothing_and_marks_the_session_unread_once() {
    let _case = session_case!();
    let mut s = SessionUnit::open(OpenAiRealtimeCodec, SessionConfig::default(), false);
    let report = serde_json::json!({"type":"response.done","response":{"usage":{
        "input_tokens":"1500","output_tokens":9}}});
    let done = json(report);
    let plan = s.from_far_end(&done);
    assert!(!plan.end, "the session goes on: {plan:?}");
    let down = text(&plan.to_caller);
    assert!(
        down.contains("response.done"),
        "the report reaches the caller: {down}"
    );
    assert!(!s.ended());
    assert_eq!(s.units().reported(), Vec::new(), "nothing is stated");
    let mark = Some(crate::session_unit::UsageUnread {
        reason: crate::codec::ir::codec::UNREAD_DECODE,
        dialect: crate::provider::OPENAI_REALTIME,
    });
    assert_eq!(s.units().unread, mark, "marked unread with its reason");
    let again = s.from_far_end(&done);
    assert!(!again.end, "the session goes on: {again:?}");
    assert_eq!(s.units().reported(), Vec::new(), "still nothing is stated");
    assert_eq!(s.units().unread, mark, "one mark, once");
}

/// The call-constant `streamSid` is JSON-escaped once per call, not once per model audio frame,
/// and each downlink frame's head is read once (the meter and the envelope share it). The frames
/// the caller receives are byte-identical either way, also for a sid that needs escaping.
#[test]
fn twilio_down_escapes_sid_once_per_call() {
    let _case = session_case!();
    use crate::counts::{get, HEAD_READS, SID_ESCAPES};
    for (sid, sid_json) in [("MZ1", r#""MZ1""#), ("MZ\"q\\1", r#""MZ\"q\\1""#)] {
        let mut s = telephony();
        let escapes = get(&SID_ESCAPES);
        let _ = s.from_caller(&json(serde_json::json!({"event":"start","start":{
            "streamSid":sid,"callSid":"CA1",
            "mediaFormat":{"encoding":"audio/x-mulaw","sampleRate":8000,"channels":1}}})));
        let delta = json(serde_json::json!({"type":"response.output_audio.delta","delta":"AQID"}));
        let heads = get(&HEAD_READS);
        let mut down = Vec::new();
        for _ in 0..500 {
            down.extend(s.from_far_end(&delta).to_caller);
        }
        assert_eq!(
            get(&HEAD_READS) - heads,
            500,
            "one head read per downlink frame"
        );
        let barge = json(
            serde_json::json!({"type":"input_audio_buffer.speech_started",
            "audio_start_ms":0,"item_id":"it1"}),
        );
        let clear = s.from_far_end(&barge).to_caller;
        assert_eq!(
            get(&SID_ESCAPES) - escapes,
            1,
            "the streamSid is escaped once per call"
        );
        let media =
            format!(r#"{{"event":"media","streamSid":{sid_json},"media":{{"payload":"AQID"}}}}"#);
        assert_eq!(down.len(), 500);
        assert!(
            down.iter().all(|f| f == media.as_bytes()),
            "{:?}",
            text(&down[..1])
        );
        assert_eq!(
            text(&clear),
            format!(r#"{{"event":"clear","streamSid":{sid_json}}}"#)
        );
    }
}

/// Each 20 ms uplink frame is read once and base64-scanned once: the bridge hands the count it
/// already made to the pump rather than the pump re-reading the append the bridge just wrote.
#[test]
fn twilio_up_reads_each_frame_once() {
    let _case = session_case!();
    use crate::counts::{get, BASE64_LENS, LITE_READS};
    let mut s = telephony();
    let _ = s.from_caller(&start("audio/x-mulaw"));
    let frame = media("MZ1", &[0x7f; 160]);
    let (reads, scans) = (get(&LITE_READS), get(&BASE64_LENS));
    for _ in 0..500 {
        assert_eq!(s.from_caller(&frame).to_far_end.len(), 1);
    }
    assert_eq!(
        get(&LITE_READS) - reads,
        500,
        "one JSON read per uplink frame"
    );
    assert_eq!(
        get(&BASE64_LENS) - scans,
        500,
        "one base64 scan per uplink frame"
    );
    // 500 frames × 160 µ-law bytes at 8 bytes per ms.
    assert_eq!(s.pump.open_turn().audio_ms_in, 10_000);
}

/// The bridge's count of an uplink append equals what the pump counts re-reading the frame the
/// bridge wrote, including payloads Twilio wrote with JSON escapes (`\/`) and whitespace.
#[test]
fn known_append_counts_match_reread() {
    let _case = session_case!();
    let g711 = SessionConfig {
        input_audio_format: Some(AudioFormat::G711Ulaw),
        output_audio_format: Some(AudioFormat::G711Ulaw),
        ..SessionConfig::default()
    };
    let payloads: [&[u8]; 5] = [
        br#""\/\/\/\/""#,
        br#""AAAA\/\/""#,
        br#""AA AA""#,
        br#""AQ==""#,
        br#""AQIDAAAA""#,
    ];
    for payload in payloads {
        let mut s = telephony();
        let _ = s.from_caller(&start("audio/x-mulaw"));
        let mut frame = br#"{"event":"media","streamSid":"MZ1","media":{"payload":"#.to_vec();
        frame.extend_from_slice(payload);
        frame.extend_from_slice(b"}}");
        let mut reread = SessionPump::new(OpenAiRealtimeCodec, Some(g711.clone()));
        for _ in 0..7 {
            let plan = s.from_caller(&frame);
            assert_eq!(
                plan.to_far_end.len(),
                1,
                "{}",
                String::from_utf8_lossy(&frame)
            );
            for up in plan.to_far_end {
                let out = reread.on_client_frame(WireEvent(up));
                assert_eq!(out.upstream.len(), 1);
            }
        }
        assert_eq!(
            s.pump.open_turn(),
            reread.open_turn(),
            "{}",
            String::from_utf8_lossy(payload)
        );
    }
}

/// A plain OpenAI Realtime socket whose far end just accepted it, locked to an output ceiling of
/// 100 tokens: the locked session is owed to the far end.
fn accepted_realtime() -> SessionUnit<OpenAiRealtimeCodec> {
    let locked = SessionConfig {
        max_output_tokens: Some(crate::codec::ir::config::MaxOutputTokens::Limit(100)),
        ..SessionConfig::default()
    };
    let mut s = SessionUnit::open(OpenAiRealtimeCodec, locked, false);
    s.owe_lock();
    s
}

fn kinds(frames: &[Bytes]) -> Vec<String> {
    frames
        .iter()
        .map(|f| {
            serde_json::from_slice::<serde_json::Value>(f).expect("a JSON frame")["type"]
                .as_str()
                .unwrap_or_default()
                .to_owned()
        })
        .collect()
}

/// The caller's own `session.update`, its first frame, reaches the far end ONCE, in its place, with
/// the locked session spliced over it: the far end sees the protocol's order (one client
/// configuration, then the turn), and the ceiling holds.
#[test]
fn the_callers_own_session_update_carries_the_lock_in_its_place() {
    let _case = session_case!();
    let mut s = accepted_realtime();
    let update = json(serde_json::json!({"type":"session.update",
        "session":{"type":"realtime","output_modalities":["text"],"instructions":"Answer in one word."}}));
    let plan = s.from_caller(&update);
    assert_eq!(kinds(&plan.to_far_end), ["session.update"], "{plan:?}");
    let up: serde_json::Value = serde_json::from_slice(&plan.to_far_end[0]).unwrap();
    assert_eq!(
        up["session"]["output_modalities"],
        serde_json::json!(["text"]),
        "the caller's own ungoverned keys ride: {up}"
    );
    assert_eq!(
        up["session"]["instructions"],
        serde_json::Value::Null,
        "the caller never authors the instructions the lock holds: {up}"
    );
    assert_eq!(
        up["session"]["max_output_tokens"], 100,
        "the lock rides the caller's own update: {up}"
    );
    let taken = json(serde_json::json!({"type":"session.updated","session":{"type":"realtime"}}));
    assert!(s.from_far_end(&taken).to_far_end.is_empty());
    let item = json(serde_json::json!({"type":"conversation.item.create",
        "item":{"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}}));
    assert_eq!(
        kinds(&s.from_caller(&item).to_far_end),
        ["conversation.item.create"],
        "the lock is told once"
    );
}

/// MONEY: a caller that never configures the session cannot reach the far end ahead of the lock:
/// its first frame is preceded by the locked session, and the lock is not told again.
#[test]
fn a_caller_that_never_configures_the_session_is_preceded_by_the_lock() {
    let _case = session_case!();
    let mut s = accepted_realtime();
    let create = json(serde_json::json!({"type":"response.create"}));
    let plan = s.from_caller(&create);
    assert_eq!(
        kinds(&plan.to_far_end),
        ["session.update", "response.create"],
        "{plan:?}"
    );
    let lock: serde_json::Value = serde_json::from_slice(&plan.to_far_end[0]).unwrap();
    assert_eq!(lock["session"]["max_output_tokens"], 100, "{lock}");
    assert_eq!(
        kinds(&s.from_caller(&create).to_far_end),
        ["response.create"]
    );
}

#[test]
fn session_member_on_a_different_event_does_not_satisfy_the_realtime_lock() {
    let mut session = accepted_realtime();
    let frame = br#"{"type":"response.create","session":{}}"#;
    assert_eq!(
        kinds(&session.from_caller(frame).to_far_end),
        ["session.update", "response.create"]
    );
}

#[test]
fn a_dropped_first_frame_preserves_gemini_setup_for_the_callers_first_relay() {
    use crate::codec::ir::codec::gemini::GeminiLiveCodec;
    let mut session = SessionUnit::open(GeminiLiveCodec, SessionConfig::default(), false);
    session.owe_lock();
    assert!(session.from_caller(b"unreadable").to_far_end.is_empty());
    let frames = session
        .from_caller(br#"{"setup":{"model":"models/voice"}}"#)
        .to_far_end;
    assert_eq!(frames.len(), 1);
    let setup: serde_json::Value = serde_json::from_slice(&frames[0]).unwrap();
    assert_eq!(setup["setup"]["model"], "models/voice");
    assert!(session
        .from_caller(br#"{"setup":{}}"#)
        .to_far_end
        .is_empty());

    let mut session = SessionUnit::open(GeminiLiveCodec, SessionConfig::default(), false);
    session.owe_lock();
    assert!(session.from_caller(b"unreadable").to_far_end.is_empty());
    let content = br#"{"clientContent":{"turnComplete":true}}"#;
    let frames = session.from_caller(content).to_far_end;
    assert_eq!(frames.len(), 2);
    let setup: serde_json::Value = serde_json::from_slice(&frames[0]).unwrap();
    assert!(setup["setup"].is_object());
    assert_eq!(frames[1].as_ref(), content.as_slice());
    let next = session.from_caller(content).to_far_end;
    assert_eq!(next.len(), 1);
    assert_eq!(next[0].as_ref(), content.as_slice());
}

/// The lock owed to the far end goes nowhere until the caller speaks: the far end's own frames
/// (its `session.created`) reach the caller and send nothing upstream.
#[test]
fn the_far_ends_frames_send_no_lock_upstream() {
    let _case = session_case!();
    let mut s = accepted_realtime();
    let created = json(serde_json::json!({"type":"session.created","session":{"id":"sess"}}));
    let plan = s.from_far_end(&created);
    assert!(plan.to_far_end.is_empty(), "{plan:?}");
    assert_eq!(kinds(&plan.to_caller), ["session.created"]);
}

/// The provider's organisation rate limits are its own: `rate_limits.updated` never reaches the
/// caller, and the frames around it still do.
#[test]
fn a_rate_limits_update_never_reaches_the_caller() {
    let _case = session_case!();
    let mut s = SessionUnit::open(OpenAiRealtimeCodec, SessionConfig::default(), false);
    let limits = json(
        serde_json::json!({"type":"rate_limits.updated","rate_limits":[
        {"name":"tokens","limit":100,"remaining":90,"reset_seconds":1.5}]}),
    );
    let plan = s.from_far_end(&limits);
    assert!(!plan.end, "the session goes on: {plan:?}");
    assert!(
        plan.to_caller.is_empty(),
        "the upstream organisation limits are not relayed: {}",
        text(&plan.to_caller)
    );
    let delta =
        json(serde_json::json!({"type":"response.output_audio_transcript.delta","delta":"hi"}));
    assert!(text(&s.from_far_end(&delta).to_caller).contains("transcript.delta"));
}

#[test]
fn session_end_frames_belong_to_the_callers_dialect() {
    let _case = session_case!();
    use crate::codec::ir::codec::gemini::GeminiLiveCodec;
    let mut realtime =
        SessionUnit::open_for(GeminiLiveCodec, SessionConfig::default(), Door::Realtime);
    let plan = realtime.close_at_ceiling(2);
    let value: serde_json::Value = serde_json::from_slice(&plan.to_caller[0]).expect("json");
    assert_eq!(value["type"], "error");
    assert_eq!(
        value["error"]["code"],
        crate::session_pump::SESSION_CEILING_REASON
    );
    let mut gemini =
        SessionUnit::open_for(OpenAiRealtimeCodec, SessionConfig::default(), Door::Gemini);
    let plan = gemini.close_at_ceiling(2);
    let value: serde_json::Value = serde_json::from_slice(&plan.to_caller[0]).expect("json");
    assert_eq!(value["goAway"]["timeLeft"], "0s");
    let mut twilio = SessionUnit::open_for(GeminiLiveCodec, SessionConfig::default(), Door::Twilio);
    assert!(twilio.close_at_ceiling(2).to_caller.is_empty());
}

#[test]
fn ungated_native_text_delta_relays_with_only_the_meter_head_read() {
    use crate::counts::{get, HEAD_READS, LITE_READS};
    let mut s = accepted_realtime();
    let delta = br#"{"type":"response.output_text.delta","item_id":"i","delta":"hello"}"#;
    let head = get(&HEAD_READS);
    let deep = get(&LITE_READS);
    let plan = s.from_far_end(delta);
    assert_eq!(get(&HEAD_READS) - head, 1);
    assert_eq!(get(&LITE_READS), deep);
    assert_eq!(plan.to_caller.len(), 1);
    assert_eq!(plan.to_caller[0].as_ref(), delta.as_slice());
}

#[test]
fn telephony_transcript_emits_exactly_the_declared_degraded_rows() {
    compare_carrier_audit(
        telephony(),
        "openai_realtime",
        include_str!("../../../plane-streams-plugin/tests/vendor_spec/xdialect/cases/session.json"),
    );
    compare_carrier_audit(
        SessionUnit::open_for(
            crate::codec::ir::codec::gemini::GeminiLiveCodec,
            SessionConfig::default(),
            Door::Twilio,
        ),
        "gemini_live",
        include_str!(
            "../../../plane-streams-plugin/tests/vendor_spec/xdialect/cases/carrier_live.json"
        ),
    );
}

fn compare_carrier_audit<C: DuplexReader + LockedKeys>(
    mut session: SessionUnit<C>,
    far: &str,
    fixture: &str,
) {
    use busbar_plugin_sdk::plane::{self as p, tag};
    use busbar_plugin_sdk::records::Records;
    let case: serde_json::Value = serde_json::from_str(fixture).unwrap();
    let mut audit = Vec::new();
    for (side, dialect) in [("caller", "twilio_media_streams"), ("upstream", far)] {
        for step in case[side][dialect]["whole"]["session"].as_array().unwrap() {
            if let Some(send) = step.get("send") {
                let wire = serde_json::to_vec(send).unwrap();
                let plan = if side == "caller" {
                    session.from_caller(&wire)
                } else {
                    session.from_far_end(&wire)
                };
                audit.extend_from_slice(&plan.audit);
            }
        }
    }
    let mut actual = Vec::new();
    for record in Records::new(&audit) {
        let record = record.unwrap();
        assert_eq!(record.tag, tag::AUDIT);
        let (row, tail) = record.pod_tail::<p::AuditRec>().unwrap();
        assert_eq!(row.verdict, p::AUDIT_DEGRADED);
        let (action, detail) = tail.split_at(row.action_len as usize);
        actual.push((
            std::str::from_utf8(action).unwrap().to_owned(),
            std::str::from_utf8(detail).unwrap().to_owned(),
        ));
    }
    let mut declared = Vec::new();
    for drop in case["dropped"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|drop| drop["caller"] == "twilio_media_streams" && drop["upstream"] == far)
    {
        let action = drop["audit"].as_str().unwrap();
        let path = drop["fact"].as_str().unwrap();
        let direction = match action {
            "streams.request_unrepresentable" => "on",
            "streams.response_unrepresentable" => "from",
            other => panic!("unexpected action {other}"),
        };
        declared.push((action.to_owned(), format!("{path} {direction} {far}")));
    }
    actual.sort();
    declared.sort();
    assert_eq!(actual, declared);
}

#[test]
fn carrier_audio_crosses_live_in_both_directions_and_only_playout_reaches_the_phone() {
    use crate::codec::ir::codec::gemini::GeminiLiveCodec;
    use crate::media::{base64_decode, base64_encode};
    use serde_json::{json, Value};

    let locked = SessionConfig {
        model: Some("live".into()),
        input_audio_format: Some(AudioFormat::G711Ulaw),
        ..SessionConfig::default()
    };
    let mut session = SessionUnit::open_for(GeminiLiveCodec, locked, Door::Twilio);
    let setup = session.from_caller(&start("audio/x-mulaw"));
    let setup: Value = serde_json::from_slice(&setup.to_far_end[0]).unwrap();
    assert_eq!(setup["setup"]["model"], "models/live");

    // 0x80 is the G.711 positive full-scale reconstruction value, +32124.
    // Prime the FIR, then check every sample of the following chunk against DC.
    for size in [160, 80] {
        let held = session.from_caller(&media("MZ1", &vec![0x80; size]));
        assert!(held.to_far_end.is_empty());
    }
    assert_eq!(session.units().totals[4], 0);
    let flushed = session.from_far_end(br#"{"setupComplete":{}}"#);
    assert_eq!(flushed.to_far_end.len(), 2);
    assert!(flushed.to_caller.is_empty());
    let up: Value = serde_json::from_slice(&flushed.to_far_end[1]).unwrap();
    let audio = &up["realtimeInput"]["audio"];
    assert_eq!(audio["mimeType"], "audio/pcm;rate=16000");
    assert_eq!(
        base64_decode(audio["data"].as_str().unwrap()).unwrap(),
        32124i16.to_le_bytes().repeat(160)
    );
    assert_eq!(session.units().totals[4], 1);

    let part = json!({"inlineData":{"mimeType":"audio/pcm;rate=24000",
        "data":base64_encode(&32124i16.to_le_bytes().repeat(480))}});
    let burst = serde_json::to_vec(&json!({"serverContent":{"modelTurn":{"role":"model",
        "parts":[&part,&part]}}}))
    .unwrap();
    let interrupt = br#"{"serverContent":{"interrupted":true}}"#;
    for turn in 0..2 {
        let down = session.from_far_end(&burst);
        let frames: Vec<Value> = down
            .to_caller
            .iter()
            .map(|f| serde_json::from_slice(f).unwrap())
            .collect();
        assert_eq!(frames.len(), 4);
        for pair in frames.as_chunks::<2>().0 {
            assert_eq!(pair[0]["event"], "media");
            assert_eq!(pair[1]["event"], "mark");
            assert_eq!(pair[0]["streamSid"], "MZ1");
        }
        assert_ne!(frames[1]["mark"], frames[3]["mark"]);
        assert_eq!(
            base64_decode(frames[2]["media"]["payload"].as_str().unwrap()).unwrap(),
            vec![0x80; 160]
        );
        session.from_caller(&serde_json::to_vec(&frames[1]).unwrap());
        let cleared = session.from_far_end(interrupt);
        assert_eq!(
            cleared.to_caller.as_slice(),
            &[Bytes::from_static(
                br#"{"event":"clear","streamSid":"MZ1"}"#
            )]
        );
        assert!(cleared.to_far_end.is_empty());
        assert_eq!(
            String::from_utf8_lossy(&cleared.audit).contains("truncate on gemini_live"),
            turn == 0
        );
        if turn == 0 {
            session.from_far_end(br#"{"serverContent":{"turnComplete":true},"usageMetadata":{"promptTokenCount":0,"responseTokenCount":0}}"#);
        }
    }
    session.from_far_end(
        br#"{"usageMetadata":{"promptTokenCount":9,"responseTokenCount":5,"totalTokenCount":14}}"#,
    );
    session.from_far_end(
        br#"{"usageMetadata":{"promptTokenCount":11,"responseTokenCount":7,"totalTokenCount":18}}"#,
    );
    let ended = session.close_at_ceiling(60);
    assert!(ended.end && ended.to_caller.is_empty() && ended.to_far_end.is_empty());
    assert_eq!(&session.units().totals[2..4], &[11, 7]);
    assert!(session.from_far_end(&burst).to_caller.is_empty());
}

/// A Gemini Live report for a turn the far end has not yet ended is stated with the open turn's
/// units as it arrives: a caller that leaves before `turnComplete` has the reported tokens on its
/// unit whatever the last statement core reads. The end settles that report once, not twice.
#[test]
fn an_open_gemini_turns_report_is_stated_as_it_arrives_and_settles_once() {
    let mut s = SessionUnit::open(
        crate::codec::ir::codec::gemini::GeminiLiveCodec,
        SessionConfig::default(),
        false,
    );
    let _ = s.from_far_end(
        br#"{"usageMetadata":{"promptTokenCount":9,"responseTokenCount":5,"totalTokenCount":14}}"#,
    );
    assert_eq!(&s.units().totals[2..4], &[9, 5], "the open turn's report");
    let _ = s.from_far_end(
        br#"{"usageMetadata":{"promptTokenCount":11,"responseTokenCount":7,"totalTokenCount":18}}"#,
    );
    assert_eq!(
        &s.units().totals[2..4],
        &[11, 7],
        "a later report replaces it"
    );
    let _ = s.end();
    assert_eq!(&s.units().totals[2..4], &[11, 7], "settled once, not twice");
}

#[test]
fn output_text_fits_the_ledger() {
    let mut units = CumulativeUnits::default();
    for text_out in [MAX_WHOLE_UNITS - 2, 5, 3] {
        units.turn_closed(
            Some(&IrDuplexUsage {
                text_out,
                ..Default::default()
            }),
            TurnCounters::default(),
        );
    }
    assert!(units.overflowed);
    assert_eq!(units.totals[TEXT_TOKENS_OUT as usize], MAX_WHOLE_UNITS);
}

#[test]
fn crossing_the_host_subtotal_limit_ends_once() {
    let report = |n: u64| {
        serde_json::to_vec(&serde_json::json!({
            "type":"response.done","response":{"usage":{"input_tokens":0,"output_tokens":n}}
        }))
        .unwrap()
    };
    for already_reported in [0, MAX_WHOLE_UNITS] {
        let mut session = SessionUnit::open(OpenAiRealtimeCodec, SessionConfig::default(), false);
        assert!(!session.from_far_end(&report(already_reported)).end);
        assert!(
            session
                .from_far_end(&report(MAX_WHOLE_UNITS - already_reported + 1))
                .end
        );
        let units = session.units();
        assert_eq!(units.totals[TEXT_TOKENS_OUT as usize], MAX_WHOLE_UNITS);
        assert!(!session.from_far_end(&report(1)).end);
    }
}

#[test]
fn a_wide_provider_control_still_interrupts_carrier_playback() {
    let mut session = telephony();
    session.from_caller(&start("audio/x-mulaw"));
    session.from_far_end(&model_audio("it1", 160));
    let nesting = 160;
    let extension = format!(
        "{}\"{}\"{}",
        "[".repeat(nesting),
        "x".repeat(65536),
        "]".repeat(nesting)
    );
    let event =
        format!(r#"{{"extension":{extension},"type":"input_audio_buffer.speech_started"}}"#);
    let plan = session.from_far_end(event.as_bytes());
    assert_eq!(
        values(&plan.to_caller),
        [serde_json::json!({"event":"clear","streamSid":"MZ1"})]
    );
    assert_eq!(
        values(&plan.to_far_end),
        [
            serde_json::json!({"type":"conversation.item.truncate","item_id":"it1","content_index":0,"audio_end_ms":0})
        ]
    );
}

#[test]
fn a_session_cut_with_a_turn_open_and_no_report_is_marked_truncated_once() {
    let gemini = || {
        SessionUnit::open(
            crate::codec::ir::codec::gemini::GeminiLiveCodec,
            SessionConfig::default(),
            false,
        )
    };
    let tool = br#"{"toolCall":{"functionCalls":[{"id":"f"}]}}"#;
    let mut s = gemini();
    let _ = s.from_far_end(tool);
    let _ = s.end();
    assert_eq!(
        s.units().unread,
        Some(crate::session_unit::UsageUnread {
            reason: crate::codec::ir::codec::UNREAD_TRUNCATED,
            dialect: crate::provider::GEMINI_LIVE,
        }),
        "the open turn's report never came"
    );
    // CLASSES[5] is the tool calls.
    assert_eq!(s.units().totals[5], 1, "the rows read stand");
    let _ = s.end();
    assert_eq!(
        s.units().unread.map(|mark| mark.reason),
        Some(crate::codec::ir::codec::UNREAD_TRUNCATED),
        "one mark"
    );

    let mut s = gemini();
    let _ = s.from_far_end(tool);
    let _ = s.from_far_end(br#"{"usageMetadata":{"responseTokenCount":5}}"#);
    let _ = s.end();
    assert_eq!(s.units().unread, None, "the open turn's report came");

    let mut s = gemini();
    let _ = s.from_far_end(
        br#"{"usageMetadata":{"responseTokenCount":5},"serverContent":{"turnComplete":true}}"#,
    );
    let _ = s.end();
    assert_eq!(s.units().unread, None, "no turn was open");
}

/// A closed turn whose report never came is marked truncated when the next turn closes with a
/// report of its own, exactly as when the session ends first: that report is the next turn's, so
/// the earlier one is lost either way.
#[test]
fn a_reportless_turn_is_marked_truncated_when_the_next_turn_closes_with_its_own_report() {
    let truncated = Some(crate::session_unit::UsageUnread {
        reason: crate::codec::ir::codec::UNREAD_TRUNCATED,
        dialect: crate::provider::GEMINI_LIVE,
    });
    let mut s = SessionUnit::open(
        crate::codec::ir::codec::gemini::GeminiLiveCodec,
        SessionConfig::default(),
        false,
    );
    let _ = s.from_far_end(br#"{"serverContent":{"turnComplete":true}}"#);
    assert_eq!(s.units().unread, None, "the report may still follow");
    let _ = s.from_far_end(
        br#"{"serverContent":{"turnComplete":true},"usageMetadata":{"responseTokenCount":5}}"#,
    );
    assert_eq!(s.units().unread, truncated);
    let _ = s.end();
    assert_eq!(s.units().unread, truncated, "one mark");
}

#[test]
fn a_later_lower_report_of_an_open_turn_never_lowers_its_stated_units() {
    let mut s = SessionUnit::open(
        crate::codec::ir::codec::gemini::GeminiLiveCodec,
        SessionConfig::default(),
        false,
    );
    let out = TEXT_TOKENS_OUT as usize;
    let _ = s.from_far_end(br#"{"usageMetadata":{"responseTokenCount":7}}"#);
    assert_eq!(s.units().totals[out], 7, "the open turn's report");
    let _ = s.from_far_end(br#"{"usageMetadata":{"responseTokenCount":3}}"#);
    assert_eq!(s.units().totals[out], 7, "a lower report never lowers it");
    let _ = s.from_far_end(
        br#"{"usageMetadata":{"responseTokenCount":2},"serverContent":{"turnComplete":true}}"#,
    );
    assert_eq!(s.units().totals[out], 7, "nor does a lower closing report");
    let _ = s.from_far_end(br#"{"usageMetadata":{"responseTokenCount":4}}"#);
    assert_eq!(s.units().totals[out], 11, "the next turn adds its own");
    let _ = s.end();
    assert_eq!(s.units().totals[out], 11, "settled once");
}

/// MONEY: OpenAI Realtime refuses a whole update it cannot apply, the lock it carries included. The
/// refusal is answered with the lock on its own, so nothing after it runs on the provider's defaults.
#[test]
fn a_refused_first_update_is_answered_with_the_lock_on_its_own() {
    let mut s = accepted_realtime();
    let update = json(serde_json::json!({"type":"session.update",
        "session":{"type":"realtime","bogus":1}}));
    assert_eq!(
        kinds(&s.from_caller(&update).to_far_end),
        ["session.update"]
    );
    let refused = json(serde_json::json!({"type":"error","event_id":"e1","error":{
        "type":"invalid_request_error","code":"unknown_parameter","message":"Unknown parameter: 'session.bogus'."}}));
    let plan = s.from_far_end(&refused);
    assert_eq!(kinds(&plan.to_caller), ["error"], "the caller is told");
    assert_eq!(kinds(&plan.to_far_end), ["session.update"], "{plan:?}");
    let lock: serde_json::Value = serde_json::from_slice(&plan.to_far_end[0]).unwrap();
    assert_eq!(lock["session"]["max_output_tokens"], 100, "{lock}");
    assert!(lock["session"].get("bogus").is_none(), "{lock}");
    let create = json(serde_json::json!({"type":"response.create"}));
    assert_eq!(
        kinds(&s.from_caller(&create).to_far_end),
        ["response.create"]
    );
}

/// Until the provider takes the caller's own update, the lock it carries is not in force: the next
/// caller frame is preceded by the lock on its own.
#[test]
fn a_frame_sent_before_the_update_is_taken_is_preceded_by_the_lock() {
    let update = json(serde_json::json!({"type":"session.update",
        "session":{"type":"realtime","output_modalities":["text"]}}));
    let create = json(serde_json::json!({"type":"response.create"}));
    let mut s = accepted_realtime();
    s.from_caller(&update);
    assert_eq!(
        kinds(&s.from_caller(&create).to_far_end),
        ["session.update", "response.create"]
    );
    assert_eq!(
        kinds(&s.from_caller(&create).to_far_end),
        ["response.create"]
    );
}

/// A Gemini Live frame on the telephony door is parsed once, for its meter and its carrier envelope.
#[test]
fn a_gemini_carrier_frame_is_parsed_once() {
    use crate::codec::ir::codec::gemini::GeminiLiveCodec;
    use crate::counts::{get, LITE_READS};
    let mut s = SessionUnit::open_for(GeminiLiveCodec, SessionConfig::default(), Door::Twilio);
    s.from_caller(&start("audio/x-mulaw"));
    s.from_far_end(br#"{"setupComplete":{}}"#);
    let audio = json(
        serde_json::json!({"serverContent":{"modelTurn":{"parts":[{"inlineData":{
        "mimeType":"audio/pcm;rate=24000","data":crate::media::base64_encode(&[0; 960])}}]}}}),
    );
    let before = get(&LITE_READS);
    let plan = s.from_far_end(&audio);
    assert!(!plan.to_caller.is_empty(), "the carrier hears it");
    assert_eq!(get(&LITE_READS) - before, 1);
}

/// Each Gemini Live frame is parsed into the session's one head arena, kept between frames.
#[test]
fn gemini_provider_meter_reuses_frame_storage() {
    use crate::codec::ir::codec::gemini::GeminiLiveCodec;
    use crate::codec::ir::codec::peek::MAX_RETAINED_ARENA_BYTES;
    let mut s = SessionUnit::open(GeminiLiveCodec, SessionConfig::default(), false);
    let delta = br#"{"serverContent":{"outputTranscription":{"text":"hello"}}}"#;
    s.from_far_end(delta);
    assert!(s.head_arena.allocated_bytes() > 0);
    let limit = Some(2 * MAX_RETAINED_ARENA_BYTES);
    s.head_arena.set_allocation_limit(limit);
    s.from_far_end(delta);
    assert_eq!(s.head_arena.allocation_limit(), limit);
}
