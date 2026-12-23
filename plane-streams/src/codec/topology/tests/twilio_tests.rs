// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! Twilio event translation, playback state and wire refusals.

use crate::dialect::twilio_media_streams::{read, write, FORMAT};
use crate::ir::event::{Carrier, Payload, Up};

fn frame(v: serde_json::Value) -> Vec<u8> {
    serde_json::to_vec(&v).unwrap()
}

#[test]
fn media_reconstructs_from_its_typed_chunk_without_origin_bytes() {
    let arena = bumpalo::Bump::new();
    let mut media = read::up(
        br#"{"event":"media","streamSid":"MZ1","media":{"payload":"AAAA"}}"#,
        &arena,
    )
    .unwrap();
    media.event.origin.bytes = &[];
    let Up::Audio(mut chunk) = media.event.kind else {
        panic!("audio chunk")
    };
    assert_eq!(chunk.format, FORMAT);
    assert_eq!(chunk.payload, Payload::Base64("AAAA"));
    chunk.payload = Payload::Base64("////");
    let mut out = bytes::BytesMut::new();
    let envelope = write::Envelope::new(media.stream_sid, &mut out);
    assert_eq!(envelope.media(chunk, &mut out), Some(3));
    assert_eq!(
        &out[..],
        br#"{"event":"media","streamSid":"MZ1","media":{"payload":"////"}}"#
    );
    chunk.format.rate = 16000;
    let before = out.clone();
    assert_eq!(envelope.media(chunk, &mut out), None);
    assert_eq!(out, before);
}

#[test]
fn missing_digit_is_still_a_keypress_and_unknown_events_are_distinct_from_malformed_frames() {
    let arena = bumpalo::Bump::new();
    let read = read::up(br#"{"event":"dtmf","streamSid":"MZ1"}"#, &arena).unwrap();
    assert!(matches!(read.event.kind, Up::Carrier(Carrier::Dtmf(""))));
    assert_eq!(read.stream_sid, "MZ1");
    assert_eq!(
        read::up(b"not json", &arena).unwrap_err(),
        read::Error::Malformed
    );
    assert_eq!(
        read::up(br#"{"event":"teleport"}"#, &arena).unwrap_err(),
        read::Error::Unknown("teleport")
    );
}

fn start_of(sid: &str, encoding: &str, rate: u32) -> Vec<u8> {
    frame(serde_json::json!({
        "event": "start",
        "start": {
            "streamSid": sid,
            "callSid": "CA1",
            "mediaFormat": { "encoding": encoding, "sampleRate": rate, "channels": 1 }
        },
        "streamSid": sid,
    }))
}

fn media_of(sid: &str) -> Vec<u8> {
    frame(serde_json::json!({
        "event": "media",
        "streamSid": sid,
        "media": { "payload": crate::media::base64_encode(&[0xff; 160]) },
    }))
}

/// A refused carrier frame is logged once with its reason.
#[test]
fn a_refused_carrier_frame_is_said_in_one_log_line_naming_why() {
    use crate::codec::topology::twilio::{CallerStep, TwilioBridge};
    struct Log(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for Log {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let output = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let writer = std::sync::Arc::clone(&output);
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .with_writer(move || Log(std::sync::Arc::clone(&writer)))
        .finish();
    let steps = tracing::subscriber::with_default(subscriber, || {
        let mut bridge = TwilioBridge::default();
        [
            bridge.caller_event(&start_of("MZ1", "audio/l16", 16_000)),
            TwilioBridge::default().caller_event(b"not json"),
        ]
    });
    assert!(steps.iter().all(|s| matches!(s, CallerStep::Refused)));
    let lines = String::from_utf8(output.lock().unwrap().clone()).expect("UTF-8 diagnostics");
    assert_eq!(lines.lines().count(), 2, "{lines}");
    assert!(lines.contains("16000Hz"), "the format is named: {lines}");
    assert!(lines.contains("malformed"), "{lines}");
}

/// A second start frame cannot rebind the call's stream.
#[test]
fn a_second_start_does_not_rebind_the_calls_stream() {
    use crate::codec::topology::twilio::{CallerStep, TwilioBridge};
    let mut bridge = TwilioBridge::default();
    assert!(matches!(
        bridge.caller_event(&start_of("MZa", "audio/x-mulaw", 8000)),
        CallerStep::Nothing
    ));
    assert!(matches!(
        bridge.caller_event(&start_of("MZb", "audio/x-mulaw", 8000)),
        CallerStep::Nothing
    ));
    assert!(
        matches!(bridge.caller_event(&media_of("MZb")), CallerStep::Nothing),
        "media for a stream the call did not start is not admitted"
    );
    assert!(
        matches!(
            bridge.caller_event(&media_of("MZa")),
            CallerStep::Append { .. }
        ),
        "the stream the call started still is"
    );
}

#[test]
fn audit_carrier_diagnostics_escape_and_bound_input() {
    let encoding = format!("bad\n{}", "x".repeat(1000));
    let error = read::Error::FormatMismatch {
        encoding: &encoding,
        sample_rate: 1,
        channels: 1,
    };
    let text = error.to_string();
    assert!(!text.contains('\n'));
    assert!(text.contains("\\n"));
    assert!(text.len() < 200);
}

#[test]
fn audit_bridge_preserves_base64_without_decode_encode() {
    use crate::codec::topology::twilio::{CallerStep, TwilioBridge};
    let mut bridge = TwilioBridge::default();
    bridge.caller_event(br#"{"event":"start","start":{"streamSid":"MZ1","mediaFormat":{"encoding":"audio/x-mulaw","sampleRate":8000,"channels":1}}}"#);
    let CallerStep::Append {
        frame: wire,
        audio_len,
    } = bridge.caller_event(br#"{"event":"media","streamSid":"MZ1","media":{"payload":"AQID"}}"#)
    else {
        panic!("audio");
    };
    assert_eq!(
        audio_len, 3,
        "the count the bridge made while reading the frame"
    );
    let value: serde_json::Value = serde_json::from_slice(&wire.0).unwrap();
    assert_eq!(value["audio"], "AQID");
    let wire = bridge
        .carry_to_caller(br#"{"type":"response.output_audio.delta","delta":"AQID"}"#)
        .unwrap();
    let value: serde_json::Value = serde_json::from_slice(&wire).unwrap();
    assert_eq!(value["media"]["payload"], "AQID");
    assert!(bridge
        .carry_to_caller(br#"{"type":"response.output_audio.delta","delta":"!"}"#)
        .is_none());
}

#[test]
fn audit_twilio_owned_decode_and_item_paths_enforce_node_budget() {
    use crate::codec::ir::codec::peek::MAX_LITE_NODES;
    use crate::codec::topology::twilio::{CallerStep, TwilioBridge};
    let padding = vec![0; MAX_LITE_NODES];
    let start = serde_json::to_vec(&serde_json::json!({"event":"start","padding":padding,"start":{"streamSid":"MZ1","mediaFormat":{"encoding":"audio/x-mulaw","sampleRate":8000,"channels":1}}})).unwrap();
    assert!(read::up(&start, &bumpalo::Bump::new()).is_err());
    let mut bridge = TwilioBridge::default();
    assert!(matches!(bridge.caller_event(&start), CallerStep::Refused));
    assert!(!bridge.started());
    let limit = crate::codec::ir::codec::peek::MAX_RETAINED_ARENA_BYTES;
    assert!(bridge.arena.allocated_bytes_including_metadata() <= limit);
    // An item past the budget is still tracked, so a barge-in before its audio silences it.
    bridge.caller_event(&start_of("MZ1", "audio/x-mulaw", 8000));
    let mut playback = crate::playback::Playback::default();
    let mut carried = |bridge: &mut TwilioBridge, event: serde_json::Value| {
        let mut plan = crate::session_unit::Plan::default();
        let event = serde_json::to_vec(&event).unwrap();
        assert!(bridge
            .rewrite_for_caller(&event, None, &mut playback, &mut plan, |_, _| {})
            .is_ok());
        plan.to_caller.len()
    };
    let audio = |id: &str| serde_json::json!({"type":"response.output_audio.delta","item_id":id,"content_index":0,"delta":"AQID"});
    let item = serde_json::json!({"type":"response.output_item.added","item":{"id":"i1","type":"message","role":"assistant","content":[]},"padding":padding});
    assert_eq!(carried(&mut bridge, item), 0);
    assert!(bridge.arena.allocated_bytes_including_metadata() <= limit);
    let speech = serde_json::json!({"type":"input_audio_buffer.speech_started","audio_start_ms":0,"item_id":"u1"});
    assert_eq!(carried(&mut bridge, speech), 1, "the carrier is cleared");
    assert_eq!(carried(&mut bridge, audio("i1")), 0, "the item was cut");
    assert_eq!(
        carried(&mut bridge, audio("i2")),
        2,
        "another item is played, and marked"
    );
}

/// The envelopes the bridge writes are, byte for byte, the ones its templates wrote: the uplink
/// append, and the caller's media event for any admitted stream id (escaped as a JSON string),
/// for every audio a far end sends.
#[test]
fn the_written_envelopes_are_the_templates_bytes() {
    use crate::codec::ir::codec::openai_wire as wire;
    use crate::codec::topology::twilio::{CallerStep, TwilioBridge};

    for sid in [
        "MZ1",
        "MZ\"quoted\"",
        "MZ\\back",
        "MZ\u{1}ctl",
        "MZ\u{e9}\u{1F600}",
        "MZ/x",
    ] {
        let mut bridge = TwilioBridge::default();
        assert_eq!(
            bridge.caller_event(&start_of(sid, "audio/x-mulaw", 8000)),
            CallerStep::Nothing
        );
        for audio in ["", "AQID", "QU\\/D", "AQ ID", "QUJD\\u0041"] {
            let delta = format!(r#"{{"type":"response.output_audio.delta","delta":"{audio}"}}"#);
            let decoded: serde_json::Value = serde_json::from_str(&delta).expect("json");
            let decoded = decoded["delta"].as_str().expect("a string");
            let written = bridge.carry_to_caller(delta.as_bytes());
            let template = crate::codec::ir::codec::peek::base64_len(decoded).map(|_| {
                format!(
                    r#"{{"event":"media","streamSid":{},"media":{{"payload":"{}"}}}}"#,
                    serde_json::to_string(sid).expect("a string serializes"),
                    decoded
                )
                .into_bytes()
            });
            assert_eq!(
                written.as_deref(),
                template.as_deref(),
                "{sid:?} / {audio:?}"
            );
        }
        let media = frame(serde_json::json!({
            "event": "media",
            "streamSid": sid,
            "media": { "payload": "AQID" },
        }));
        let CallerStep::Append { frame: append, .. } = bridge.caller_event(&media) else {
            panic!("the admitted stream's media is audio");
        };
        assert_eq!(
            &append.0[..],
            format!(
                r#"{{"type":"{}","audio":"{}"}}"#,
                wire::INPUT_AUDIO_APPEND,
                "AQID"
            )
            .as_bytes()
        );
    }
}

#[test]
fn seam_twilio_marks_and_keypresses_warn_once_per_session_and_type() {
    use crate::codec::topology::twilio::TwilioBridge;
    struct Log(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for Log {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let output = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let writer = std::sync::Arc::clone(&output);
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .with_writer(move || Log(std::sync::Arc::clone(&writer)))
        .finish();
    tracing::subscriber::with_default(subscriber, || {
        for _ in 0..2 {
            let mut bridge = TwilioBridge::default();
            bridge.caller_event(&start_of("MZ1", "audio/x-mulaw", 8000));
            for _ in 0..3 {
                bridge.caller_event(
                    br#"{"event":"mark","streamSid":"MZ1","mark":{"name":"played"}}"#,
                );
                bridge.caller_event(br#"{"event":"dtmf","streamSid":"MZ1","dtmf":{"digit":"5"}}"#);
            }
        }
    });
    let lines = String::from_utf8(output.lock().unwrap().clone()).unwrap();
    assert_eq!(lines.lines().count(), 6, "{lines}");
    assert_eq!(lines.matches("diag=7110").count(), 6, "{lines}");
    assert_eq!(lines.matches("path=mark").count(), 2, "{lines}");
    assert_eq!(lines.matches("path=dtmf").count(), 2, "{lines}");
}

#[test]
fn model_audio_with_escaped_control_bytes_cannot_write_invalid_carrier_json() {
    use crate::codec::topology::twilio::TwilioBridge;
    let mut bridge = TwilioBridge::default();
    bridge.caller_event(&start_of("MZ1", "audio/x-mulaw", 8000));
    assert!(bridge
        .carry_to_caller(br#"{"type":"response.output_audio.delta","delta":"AQ\nID"}"#)
        .is_none());
}

#[test]
fn governed_fields_have_one_interpretation_for_both_writers() {
    let arena = bumpalo::Bump::new();
    for frame in [
        br#"{"event":"media","streamSid":"s","media":{"payload":"AAAA","payload":"AQID"}}"#.as_slice(),
        br#"{"event":"start","streamSid":"other","start":{"streamSid":"s","mediaFormat":{"encoding":"audio/x-mulaw","sampleRate":8000,"channels":1}}}"#,
    ] {
        assert_eq!(read::up(frame, &arena).unwrap_err(), read::Error::Malformed);
    }
    let mut read = read::up(br#"{"event":"media","streamSid":"old","media":{"track":"inbound","payload":"AAAA"},"future":{"a":[1,2]}}"#, &arena).unwrap();
    read.event.origin.bytes = &[];
    read.stream_sid = "new";
    let Up::Audio(chunk) = &mut read.event.kind else {
        panic!("audio chunk")
    };
    chunk.payload = Payload::Base64("AQID");
    let mut out = bytes::BytesMut::new();
    write::up(&read, &mut out).unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&out).unwrap(),
        serde_json::json!({
            "event":"media","streamSid":"new","media":{"track":"inbound","payload":"AQID"},"future":{"a":[1,2]}
        })
    );
}

/// A stream identity that is no string is malformed, never read as an absent one.
#[test]
fn a_stream_sid_that_is_not_a_string_is_malformed() {
    let arena = bumpalo::Bump::new();
    for frame in [
        br#"{"event":"media","streamSid":123,"media":{"payload":"AAAA"}}"#.as_slice(),
        br#"{"event":"start","streamSid":"MZ1","start":{"streamSid":123,"mediaFormat":{"encoding":"audio/x-mulaw","sampleRate":8000,"channels":1}}}"#,
    ] {
        assert_eq!(
            read::up(frame, &arena).err(),
            Some(read::Error::Malformed),
            "{}",
            String::from_utf8_lossy(frame)
        );
    }
}

#[test]
fn ordinary_carrier_audio_after_large_frame_releases_peak_capacity() {
    use super::{TwilioBridge, MAX_RETAINED_FRAME_BYTES};
    let mut bridge = TwilioBridge::default();
    bridge.caller_event(&start_of("MZ1", "audio/x-mulaw", 8000));
    let audio = "AQID".repeat(MAX_RETAINED_FRAME_BYTES / 4 + 1);
    let event = frame(serde_json::json!({"type":"response.output_audio.delta", "delta":audio}));
    let wire = bridge.carry_to_caller(&event).unwrap();
    let delivered: serde_json::Value = serde_json::from_slice(&wire).unwrap();
    assert_eq!(delivered["media"]["payload"], audio);
    assert!(bridge.out.capacity() <= MAX_RETAINED_FRAME_BYTES);
}

#[test]
fn a_start_naming_a_stream_sid_over_eight_kib_is_refused() {
    use crate::codec::topology::twilio::{CallerStep, TwilioBridge};
    let longest = "M".repeat(8 * 1024);
    let mut bridge = TwilioBridge::default();
    assert!(matches!(
        bridge.caller_event(&start_of(&longest, "audio/x-mulaw", 8000)),
        CallerStep::Nothing
    ));
    assert!(bridge.started(), "an 8 KiB streamSid starts the call");
    let over = "M".repeat(8 * 1024 + 1);
    let mut bridge = TwilioBridge::default();
    assert!(matches!(
        bridge.caller_event(&start_of(&over, "audio/x-mulaw", 8000)),
        CallerStep::Refused
    ));
    assert!(!bridge.started(), "a longer one is refused");
}

#[test]
fn gemini_go_away_keeps_playing_url_safe_audio_until_expiry() {
    use super::TwilioBridge;
    use base64::Engine as _;
    let mut bridge = TwilioBridge::new(crate::provider::GEMINI_LIVE);
    bridge.caller_event(&start_of("MZ1", "audio/x-mulaw", 8000));
    bridge.carry(br#"{"setupComplete":{}}"#);
    bridge.carry(br#"{"goAway":{"timeLeft":"1.250s"}}"#);
    assert!(!bridge.closed);
    assert_eq!(bridge.go_away_ns.take(), Some(1_250_000_000));
    let data = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode([0xfb, 0xff].repeat(480));
    assert!(data.contains('-') && data.contains('_'));
    let p = bridge.carry(&frame(
        serde_json::json!({"serverContent":{"modelTurn":{"parts":[
            {"inlineData":{"mimeType":"audio/pcm;rate=24000","data":data}}
        ]}}}),
    ));
    let media: serde_json::Value = serde_json::from_slice(&p.to_caller[0]).unwrap();
    assert_eq!(media["event"], "media");
    assert!(p.audit.is_empty());
    bridge.carry(br#"{"goAway":{"timeLeft":"0s"}}"#);
    assert!(bridge.closed);
}

/// A provider that refuses the locked session leaves the call on its own instructions, ceiling and
/// audio format: the call ends. An error after the session was taken ends nothing.
#[test]
fn a_provider_that_refuses_the_lock_ends_the_call() {
    use super::TwilioBridge;
    let error =
        br#"{"type":"error","error":{"type":"invalid_request_error","message":"no such voice"}}"#;
    let started = || {
        let mut bridge = TwilioBridge::default();
        bridge.caller_event(&start_of("MZ1", "audio/x-mulaw", 8000));
        bridge
    };
    let mut refused = started();
    refused.carry(error);
    assert!(refused.closed, "the lock was refused");
    let mut taken = started();
    taken.carry(br#"{"type":"session.updated","session":{"type":"realtime"}}"#);
    taken.carry(error);
    assert!(!taken.closed, "a later error is not the lock's");
}
