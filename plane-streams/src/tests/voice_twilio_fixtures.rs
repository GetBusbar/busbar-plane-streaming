// SPDX-License-Identifier: Apache-2.0
//! Published Twilio fixture and route predicates over the owning private implementation.

use crate::dialect::twilio_media_streams::{read, write, FORMAT};
use crate::ir::event::{Carrier, Chunk, Payload, Up};
use crate::media::base64_decode;
use serde_json::Value;
fn fixture(name: &str) -> Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../testing/voice-conformance/fixtures/twilio")
        .join(name);
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}
fn bytes(v: &Value) -> Vec<u8> {
    serde_json::to_vec(v).unwrap()
}
fn codec_fixture(name: &str, v: &Value) {
    let kind = v["event"].as_str().unwrap();
    assert!(name.ends_with(&format!(".{kind}.json")));
    let sid = v["streamSid"].as_str().unwrap_or_default();
    if kind != "connected" {
        assert!(!sid.is_empty());
    }
    let data = bytes(v);
    let arena = bumpalo::Bump::new();
    if name.starts_with("from-twilio.") {
        let mut read = read::up(&data, &arena).unwrap();
        read.event.origin.bytes = &[];
        let mut out = bytes::BytesMut::new();
        write::up(&read, &mut out).unwrap();
        assert_eq!(serde_json::from_slice::<Value>(&out).unwrap(), *v);
        assert_eq!(read.stream_sid, sid);
        match (kind, read.event.kind) {
            ("connected", Up::Carrier(Carrier::Connected))
            | ("stop", Up::Carrier(Carrier::Stop)) => {}
            ("start", Up::Carrier(Carrier::Start { call_id, format })) => {
                assert_eq!(call_id, v["start"]["callSid"].as_str());
                assert_eq!(format, FORMAT);
            }
            ("media", Up::Audio(chunk)) => {
                let (payload, len) = write::audio(chunk).unwrap();
                assert_eq!(Some(payload), v["media"]["payload"].as_str());
                assert_eq!(len, base64_decode(payload).unwrap().len());
                assert!(len > 0);
            }
            ("mark", Up::Carrier(Carrier::Mark(name))) => {
                assert_eq!(Some(name), v["mark"]["name"].as_str())
            }
            ("dtmf", Up::Carrier(Carrier::Dtmf(digit))) => {
                assert_eq!(Some(digit), v["dtmf"]["digit"].as_str())
            }
            other => panic!("wrong IR event {other:?}"),
        }
    } else {
        let mut out = bytes::BytesMut::new();
        let envelope = write::Envelope::new(sid, &mut out);
        match kind {
            "clear" => out.extend_from_slice(&envelope.clear),
            "mark" => envelope.mark(v["mark"]["name"].as_str().unwrap(), &mut out),
            "media" => {
                let payload = Payload::Base64(v["media"]["payload"].as_str().unwrap());
                envelope
                    .media(
                        Chunk {
                            format: FORMAT,
                            payload,
                        },
                        &mut out,
                    )
                    .unwrap();
            }
            _ => panic!("unexpected outbound event {kind}"),
        }
        assert_eq!(serde_json::from_slice::<Value>(&out).unwrap(), *v);
    }
}

#[test]
fn from_twilio_connected() {
    codec_fixture(
        "from-twilio.connected.json",
        &fixture("from-twilio.connected.json"),
    );
}
#[test]
fn from_twilio_start() {
    codec_fixture("from-twilio.start.json", &fixture("from-twilio.start.json"));
}
#[test]
fn from_twilio_media() {
    codec_fixture("from-twilio.media.json", &fixture("from-twilio.media.json"));
}
#[test]
fn from_twilio_stop() {
    codec_fixture("from-twilio.stop.json", &fixture("from-twilio.stop.json"));
}
#[test]
fn from_twilio_dtmf() {
    codec_fixture("from-twilio.dtmf.json", &fixture("from-twilio.dtmf.json"));
}
#[test]
fn from_twilio_mark() {
    codec_fixture("from-twilio.mark.json", &fixture("from-twilio.mark.json"));
}
#[test]
fn to_twilio_media() {
    codec_fixture("to-twilio.media.json", &fixture("to-twilio.media.json"));
}
#[test]
fn to_twilio_mark() {
    codec_fixture("to-twilio.mark.json", &fixture("to-twilio.mark.json"));
}
#[test]
fn to_twilio_clear() {
    codec_fixture("to-twilio.clear.json", &fixture("to-twilio.clear.json"));
}
#[test]
fn published_transcript_inbound_codec_reads() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../testing/voice-conformance/fixtures/twilio/transcript.jsonl");
    let text = std::fs::read_to_string(path).unwrap();
    let lines: Vec<Value> = text
        .lines()
        .filter(|s| !s.trim().is_empty())
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    assert_eq!(lines.len(), 11);
    for index in [1, 2, 3, 4, 5, 6, 9, 10] {
        read::up(&bytes(&lines[index]["event"]), &bumpalo::Bump::new()).unwrap();
    }
}
