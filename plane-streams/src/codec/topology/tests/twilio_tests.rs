// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! TWILIO ENVELOPE TESTS (behind `runtime`): the JSON Media Streams envelope decodes/encodes to the

use crate::codec::topology::twilio::{assert_g711_ulaw, TwilioEnvelope, TwilioError, TwilioEvent};

fn frame(v: serde_json::Value) -> Vec<u8> {
    serde_json::to_vec(&v).unwrap()
}

#[test]
fn media_frame_round_trips_byte_stable() {
    let raw = vec![0u8, 0, 0];
    let canonical = TwilioEnvelope::encode_media("MZ1", &raw);
    assert_eq!(
        canonical,
        br#"{"event":"media","streamSid":"MZ1","media":{"payload":"AAAA"}}"#.to_vec(),
        "the outbound media envelope has a fixed, deterministic shape"
    );

    let decoded = TwilioEnvelope::decode(&canonical).expect("the canonical media frame decodes");
    let TwilioEvent::Media {
        stream_sid,
        payload,
    } = decoded
    else {
        panic!("expected a media event, got {decoded:?}");
    };
    assert_eq!(stream_sid, "MZ1");
    assert_eq!(payload, raw);

    let re_encoded = TwilioEnvelope::encode_media(&stream_sid, &payload);
    assert_eq!(re_encoded, canonical, "decode→encode is byte-stable");
}

#[test]
fn base64_payload_maps_to_raw_mulaw_bytes() {
    let inbound = frame(serde_json::json!({
        "event": "media",
        "sequenceNumber": "3",
        "media": { "track": "inbound", "chunk": "3", "timestamp": "20", "payload": "////" },
        "streamSid": "MZ1",
    }));
    let TwilioEvent::Media { payload, .. } =
        TwilioEnvelope::decode(&inbound).expect("inbound media decodes")
    else {
        panic!("expected a media event");
    };

    assert_eq!(payload, vec![0xFFu8, 0xFF, 0xFF]);

    let zeros = frame(serde_json::json!({
        "event": "media",
        "media": { "payload": "AAAA" },
        "streamSid": "MZ1",
    }));
    let TwilioEvent::Media { payload, .. } =
        TwilioEnvelope::decode(&zeros).expect("zeros media decodes")
    else {
        panic!("expected a media event");
    };
    assert_eq!(payload, vec![0u8, 0, 0]);
}

#[test]
fn lifecycle_events_decode() {
    assert_eq!(
        TwilioEnvelope::decode(&frame(serde_json::json!({"event": "connected"}))).unwrap(),
        TwilioEvent::Connected
    );
    assert_eq!(
        TwilioEnvelope::decode(&frame(
            serde_json::json!({"event": "stop", "streamSid": "MZ1"})
        ))
        .unwrap(),
        TwilioEvent::Stop
    );
    let mark = TwilioEnvelope::decode(&frame(serde_json::json!({
        "event": "mark", "streamSid": "MZ1", "mark": { "name": "playback-1" }
    })))
    .unwrap();
    assert_eq!(
        mark,
        TwilioEvent::Mark {
            stream_sid: "MZ1".into(),
            name: "playback-1".into()
        }
    );
}

/// A CALLER PRESSING A KEY IS A LIFECYCLE EVENT, NOT A HOSTILE FRAME.
#[test]
fn a_dtmf_keypress_decodes_as_a_lifecycle_event() {
    let dtmf = TwilioEnvelope::decode(&frame(serde_json::json!({
        "event": "dtmf",
        "streamSid": "MZ1",
        "sequenceNumber": "5",
        "dtmf": { "track": "inbound_track", "digit": "5" }
    })))
    .unwrap();
    assert_eq!(
        dtmf,
        TwilioEvent::Dtmf {
            stream_sid: "MZ1".into(),
            digit: "5".into()
        }
    );

    assert_eq!(
        TwilioEnvelope::decode(&frame(
            serde_json::json!({"event": "dtmf", "streamSid": "MZ1"})
        ))
        .unwrap(),
        TwilioEvent::Dtmf {
            stream_sid: "MZ1".into(),
            digit: String::new()
        }
    );
}

#[test]
fn start_media_format_guard_refuses_non_g711() {
    let good = frame(serde_json::json!({
        "event": "start",
        "start": {
            "streamSid": "MZ1",
            "callSid": "CA1",
            "mediaFormat": { "encoding": "audio/x-mulaw", "sampleRate": 8000, "channels": 1 }
        },
        "streamSid": "MZ1",
    }));
    let TwilioEvent::Start(start) = TwilioEnvelope::decode(&good).unwrap() else {
        panic!("expected a start event");
    };
    assert_eq!(start.stream_sid, "MZ1");
    assert_eq!(start.call_sid, "CA1");
    assert!(assert_g711_ulaw(&start.media_format).is_ok());

    let bad = frame(serde_json::json!({
        "event": "start",
        "start": {
            "streamSid": "MZ1",
            "callSid": "CA1",
            "mediaFormat": { "encoding": "audio/l16", "sampleRate": 16000, "channels": 1 }
        },
        "streamSid": "MZ1",
    }));
    let TwilioEvent::Start(start) = TwilioEnvelope::decode(&bad).unwrap() else {
        panic!("expected a start event");
    };
    assert!(
        matches!(
            assert_g711_ulaw(&start.media_format),
            Err(TwilioError::FormatMismatch { .. })
        ),
        "a non-g711 mediaFormat is refused outright"
    );
}

#[test]
fn malformed_and_unknown_frames_fail_closed() {
    assert_eq!(
        TwilioEnvelope::decode(b"not json"),
        Err(TwilioError::Malformed)
    );
    assert_eq!(
        TwilioEnvelope::decode(&frame(serde_json::json!({"event": "teleport"}))),
        Err(TwilioError::UnknownEvent("teleport".into()))
    );

    assert_eq!(
        TwilioEnvelope::decode(&frame(serde_json::json!({
            "event": "media", "streamSid": "MZ1", "media": { "payload": "*not*base64*" }
        }))),
        Err(TwilioError::BadPayload)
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

fn warnings(record: impl FnOnce()) -> String {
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
    tracing::subscriber::with_default(subscriber, record);
    let bytes = output.lock().unwrap().clone();
    String::from_utf8(bytes).expect("UTF-8 diagnostics")
}

/// A refused carrier frame is logged once with its reason.
#[test]
fn a_refused_carrier_frame_is_said_in_one_log_line_naming_why() {
    use crate::codec::topology::twilio::{CallerStep, TwilioBridge};
    let lines = warnings(|| {
        let mut bridge = TwilioBridge::default();
        assert!(matches!(
            bridge.read_caller(&start_of("MZ1", "audio/l16", 16_000)),
            CallerStep::Refused
        ));
        assert!(matches!(
            TwilioBridge::default().read_caller(b"not json"),
            CallerStep::Refused
        ));
    });
    assert_eq!(lines.lines().count(), 2, "{lines}");
    assert!(lines.contains("16000Hz"), "the format is named: {lines}");
    assert!(lines.contains("malformed"), "{lines}");
}

#[test]
fn provider_errors_and_unreadable_audio_each_warn_once_and_keep_the_carrier_open() {
    let mut bridge = super::TwilioBridge::default();
    bridge.read_caller(&start_of("MZ1", "audio/x-mulaw", 8_000));
    let lines = warnings(|| {
        let error = br#"{"type":"error","error":{"type":"invalid_request_error","code":"invalid_audio","event_id":"evt1","message":"private text"}}"#;
        for _ in 0..2 {
            assert_eq!(bridge.carry(error), crate::session_unit::Plan::default());
        }
        // Exercise a whole-frame read failure after dispatch selected an audio delta.
        let mut plan = crate::session_unit::Plan::default();
        bridge
            .relay_audio(b"{", &mut super::Playback::default(), &mut plan)
            .unwrap();
        assert_eq!(plan, crate::session_unit::Plan::default());
        assert!(bridge
            .to_caller(br#"{"type":"response.output_audio.delta","delta":null}"#)
            .is_none());
        assert!(bridge
            .to_caller(br#"{"type":"response.output_audio.delta","delta":"AAAA"}"#)
            .is_some());
    });
    assert_eq!(lines.lines().count(), 2, "{lines}");
    assert!(
        lines.contains("invalid_audio") && lines.contains("evt1"),
        "{lines}"
    );
    assert!(
        lines.contains("carrier hears a gap") && !lines.contains("private text"),
        "{lines}"
    );
}

#[test]
fn live_stream_identity_uses_a_byte_budget() {
    use super::{CallerStep, TwilioBridge, MAX_STREAM_SID_BYTES};

    let at_limit = "é".repeat(MAX_STREAM_SID_BYTES / 2);
    let mut bridge = TwilioBridge::default();
    assert_eq!(
        bridge.read_caller(&start_of(&at_limit, "audio/x-mulaw", 8000)),
        CallerStep::Nothing
    );
    let mut over = TwilioBridge::default();
    assert_eq!(
        over.read_caller(&start_of(&(at_limit + "a"), "audio/x-mulaw", 8000)),
        CallerStep::Refused
    );
    assert!(!over.started());
}

#[test]
fn ordinary_carrier_audio_after_large_frame_releases_peak_capacity() {
    use super::{TwilioBridge, MAX_RETAINED_FRAME_BYTES};
    let mut bridge = TwilioBridge::default();
    bridge.read_caller(&start_of("MZ1", "audio/x-mulaw", 8000));
    let audio = "AQID".repeat(MAX_RETAINED_FRAME_BYTES / 4 + 1);
    let event = frame(serde_json::json!({"type":"response.output_audio.delta", "delta":audio}));
    let wire = bridge.to_caller(&event).unwrap();
    let delivered: serde_json::Value = serde_json::from_slice(&wire).unwrap();
    assert_eq!(delivered["media"]["payload"], audio);
    assert!(bridge.out.capacity() <= MAX_RETAINED_FRAME_BYTES);
}

/// A second start frame cannot rebind the call's stream.
#[test]
fn a_second_start_does_not_rebind_the_calls_stream() {
    use crate::codec::topology::twilio::{CallerStep, TwilioBridge};
    let mut bridge = TwilioBridge::default();
    assert!(matches!(
        bridge.read_caller(&start_of("MZa", "audio/x-mulaw", 8000)),
        CallerStep::Nothing
    ));
    assert!(matches!(
        bridge.read_caller(&start_of("MZb", "audio/x-mulaw", 8000)),
        CallerStep::Nothing
    ));
    assert!(
        matches!(bridge.read_caller(&media_of("MZb")), CallerStep::Nothing),
        "media for a stream the call did not start is not admitted"
    );
    assert!(
        matches!(
            bridge.read_caller(&media_of("MZa")),
            CallerStep::Append { .. }
        ),
        "the stream the call started still is"
    );
}

#[test]
fn audit_carrier_diagnostics_escape_and_bound_input() {
    let format = super::MediaFormat {
        encoding: format!("bad\n{}", "é".repeat(1000)),
        sample_rate: 1,
        channels: 1,
    };
    let error = assert_g711_ulaw(&format).expect_err("invalid audio format");
    assert_eq!(
        error,
        TwilioError::FormatMismatch {
            encoding: format.encoding.clone(),
            sample_rate: format.sample_rate,
            channels: format.channels,
        }
    );
    let borrowed = super::FormatRefusal {
        encoding: &format.encoding,
        sample_rate: format.sample_rate,
        channels: format.channels,
    };
    let text = error.to_string();
    assert_eq!(borrowed.to_string(), text);
    assert!(!text.contains('\n'));
    assert!(text.contains("\\n"));
    let prefix = format!(r"bad\n{}...", "é".repeat(60));
    assert!(text.contains(prefix.as_str()));
}

#[test]
fn audit_bridge_preserves_base64_without_decode_encode() {
    use crate::codec::topology::twilio::{CallerStep, TwilioBridge};
    let mut bridge = TwilioBridge::default();
    bridge.read_caller(br#"{"event":"start","start":{"streamSid":"MZ1","mediaFormat":{"encoding":"audio/x-mulaw","sampleRate":8000,"channels":1}}}"#);
    let CallerStep::Append {
        frame: wire,
        audio_len,
    } = bridge.read_caller(br#"{"event":"media","streamSid":"MZ1","media":{"payload":"AQID"}}"#)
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
        .to_caller(br#"{"type":"response.output_audio.delta","delta":"AQID"}"#)
        .unwrap();
    let value: serde_json::Value = serde_json::from_slice(&wire).unwrap();
    assert_eq!(value["media"]["payload"], "AQID");
    assert!(bridge
        .to_caller(br#"{"type":"response.output_audio.delta","delta":"!"}"#)
        .is_none());
}

#[test]
fn audit_twilio_owned_decode_and_item_paths_enforce_node_budget() {
    use crate::codec::ir::codec::peek::MAX_LITE_NODES;
    use crate::codec::topology::twilio::{CallerStep, TwilioBridge};
    let padding = vec![0; MAX_LITE_NODES];
    let start = serde_json::to_vec(&serde_json::json!({"event":"start","padding":padding,"start":{"streamSid":"MZ1","mediaFormat":{"encoding":"audio/x-mulaw","sampleRate":8000,"channels":1}}})).unwrap();
    assert!(TwilioEnvelope::decode(&start).is_err());
    let mut bridge = TwilioBridge::default();
    assert!(matches!(bridge.read_caller(&start), CallerStep::Refused));
    assert!(!bridge.started());
    let item = serde_json::to_vec(&serde_json::json!({"type":"response.output_item.added","item":{"type":"function_call"},"padding":padding})).unwrap();
    assert!(bridge.to_caller(&item).is_none());
}

/// The envelopes the bridge writes are, byte for byte, the ones its templates wrote: the uplink
/// append, and the caller's media event for any admitted stream id (escaped as a JSON string),
/// for every audio a far end sends.
#[test]
fn the_written_envelopes_are_the_templates_bytes() {
    use crate::codec::ir::codec::openai_wire::INPUT_AUDIO_APPEND;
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
            bridge.read_caller(&start_of(sid, "audio/x-mulaw", 8000)),
            CallerStep::Nothing
        );
        for audio in [
            "",
            "AQID",
            "QU\\/D",
            "AQ ID",
            "A\\tQ\\r\\nID",
            "QUJD\\u0041",
        ] {
            let delta = format!(r#"{{"type":"response.output_audio.delta","delta":"{audio}"}}"#);
            let decoded: serde_json::Value = serde_json::from_str(&delta).expect("json");
            let decoded = decoded["delta"].as_str().expect("a string");
            let written = bridge.to_caller(delta.as_bytes());
            let template = crate::codec::ir::codec::peek::base64_len(decoded).map(|_| {
                format!(
                    r#"{{"event":"media","streamSid":{},"media":{{"payload":"{}"}}}}"#,
                    serde_json::to_string(sid).expect("a string serializes"),
                    decoded
                        .chars()
                        .filter(|c| !c.is_ascii_whitespace())
                        .collect::<String>()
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
        let CallerStep::Append { frame: append, .. } = bridge.read_caller(&media) else {
            panic!("the admitted stream's media is audio");
        };
        assert_eq!(
            &append.0[..],
            format!(
                r#"{{"type":"{}","audio":"{}"}}"#,
                INPUT_AUDIO_APPEND, "AQID"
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
            bridge.read_caller(&start_of("MZ1", "audio/x-mulaw", 8000));
            for _ in 0..3 {
                bridge
                    .read_caller(br#"{"event":"mark","streamSid":"MZ1","mark":{"name":"played"}}"#);
                bridge.read_caller(br#"{"event":"dtmf","streamSid":"MZ1","dtmf":{"digit":"5"}}"#);
            }
        }
    });
    let lines = String::from_utf8(output.lock().unwrap().clone()).unwrap();
    assert_eq!(lines.lines().count(), 4, "{lines}");
    assert_eq!(lines.matches("diag=7110").count(), 4, "{lines}");
    assert_eq!(lines.matches("path=mark").count(), 2, "{lines}");
    assert_eq!(lines.matches("path=dtmf").count(), 2, "{lines}");
}

#[test]
fn both_carrier_directions_reuse_bounded_parser_storage() {
    use super::{CallerStep, TwilioBridge};
    use crate::codec::ir::codec::peek::MAX_RETAINED_ARENA_BYTES;

    let mut bridge = TwilioBridge::default();
    bridge.read_caller(&start_of("MZ1", "audio/x-mulaw", 8000));
    let inbound = media_of("MZ1");
    let outbound = br#"{"type":"response.output_audio.delta","delta":"AAAA"}"#;
    assert!(matches!(
        bridge.read_caller(&inbound),
        CallerStep::Append { .. }
    ));
    assert!(bridge.to_caller(outbound).is_some());
    assert!(bridge.arena.allocated_bytes() > 0);
    let limit = Some(2 * MAX_RETAINED_ARENA_BYTES);
    bridge.arena.set_allocation_limit(limit);
    assert!(matches!(
        bridge.read_caller(&inbound),
        CallerStep::Append { .. }
    ));
    assert!(bridge.to_caller(outbound).is_some());
    assert_eq!(bridge.arena.allocation_limit(), limit);
    bridge.arena.set_allocation_limit(None);
    let escaped = r"\u005a".repeat(MAX_RETAINED_ARENA_BYTES + 1);
    let large =
        format!(r#"{{"type":"response.output_audio.delta","delta":"AAAA","other":"{escaped}"}}"#);
    assert!(bridge.to_caller(large.as_bytes()).is_some());
    assert_eq!(bridge.arena.allocated_bytes_including_metadata(), 0);
}
