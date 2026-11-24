// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! The streaming plane's golden fixtures against the VENDORS' DOCUMENTS (card CM-13). These are our own
//! tests: no third-party suite exists for the realtime dialects, so the proof is ours, and what ties
//! it to the vendors is that every document it rests on is kept in `vendor_spec/` under its SHA-256.
//! A case states what a document says; a fixture that disagrees with its document is wrong, never the
//! document.
//!
//! - OpenAI Realtime: the client and server event schemas, extracted unchanged from the openai-openapi
//!   document at commit 91cc0564f0e7ea0c53890061f1847162cf93cea7 (the one plane-llm pins), with the
//!   extraction recorded in `vendor_spec/openai-realtime-extraction.txt`. Every fixture under
//!   `fixtures/openai` is validated against its event schema with the documented GA
//!   conversation enum used for that field's overlapping alternatives.
//! - Gemini Live: the Live API WebSockets reference (<https://ai.google.dev/api/live>), fetched 19 Nov
//!   2026. Every fixture's messages are checked against the message and field names it names.
//! - Twilio Media Streams: the WebSocket messages reference
//!   (<https://www.twilio.com/docs/voice/media-streams/websocket-messages>), fetched 19 Nov 2026.
//!   Every fixture carries only documented members; a frame sent to Twilio carries exactly them.
//!
//! The frames the plane itself writes are held to the same documents (and the same checker) by the
//! plane's own `vendor_spec` tests in `plane-streams/src/tests/vendor_spec.rs`: the codec is not
//! reachable from here.

#[path = "vendor_spec/check.rs"]
mod check;

use std::path::{Path, PathBuf};

use check::{GeminiDoc, OpenAi, Side, TwilioDoc};
use serde_json::{json, Value};

/// The golden fixtures' directory.
fn fixtures(dialect: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../testing/voice-conformance/fixtures")
        .join(dialect)
}

/// A fixture directory's files, by name.
fn files(dialect: &str) -> Vec<(String, Vec<u8>)> {
    let mut found: Vec<(String, Vec<u8>)> = std::fs::read_dir(fixtures(dialect))
        .unwrap_or_else(|e| panic!("the {dialect} fixtures are readable: {e}"))
        .map(|entry| {
            let path = entry.expect("a directory entry").path();
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .expect("a UTF-8 file name")
                .to_owned();
            let bytes = std::fs::read(&path).expect("a fixture reads");
            (name, bytes)
        })
        .collect();
    found.sort();
    assert!(!found.is_empty(), "{dialect} has fixtures");
    found
}

/// One message a fixture carries: where it is, which way it went, and what it says.
struct Case {
    at: String,
    /// The fixture file the message is in.
    file: String,
    /// `client`/`server` as the transcript records it (single files: `None`).
    dir: Option<String>,
    message: Value,
}

fn transcript_event(record: &Value) -> Result<Option<(&str, &Value)>, &'static str> {
    match (record["dir"].as_str(), record.get("event")) {
        (Some("meta"), None) => Ok(None),
        (Some(dir @ ("client" | "server")), Some(event)) if event.is_object() => {
            Ok(Some((dir, event)))
        }
        _ => Err("expected a meta note or a client/server event"),
    }
}

/// Every message of a dialect's fixtures: each single-message file, and each transcript record that
/// carries an `event`.
fn cases(dialect: &str) -> Vec<Case> {
    let mut found = Vec::new();
    for (name, bytes) in files(dialect) {
        if name == "transcript.jsonl" {
            for (n, line) in String::from_utf8(bytes)
                .expect("a transcript is UTF-8")
                .lines()
                .enumerate()
            {
                let record: Value = serde_json::from_str(line).expect("a transcript line is JSON");
                let at = format!("{dialect}/{name}:{}", n + 1);
                if let Some((dir, event)) =
                    transcript_event(&record).unwrap_or_else(|why| panic!("{at}: {why}"))
                {
                    found.push(Case {
                        at,
                        file: name.clone(),
                        dir: Some(dir.to_owned()),
                        message: event.clone(),
                    });
                }
            }
        } else {
            found.push(Case {
                at: format!("{dialect}/{name}"),
                file: name.clone(),
                dir: None,
                message: serde_json::from_slice(&bytes)
                    .unwrap_or_else(|e| panic!("{name} is JSON: {e}")),
            });
        }
    }
    found
}

fn assert_none(failures: &[String]) {
    assert!(
        failures.is_empty(),
        "{} message(s) disagree with their documents:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

/// The cases, named `vendor_spec::...` so the card's filter (`-t vendor_spec`) selects them.
mod vendor_spec {
    use super::*;

    #[test]
    fn the_pinned_documents_are_the_pinned_documents() {
        check::assert_pinned();
    }

    // ---------------------------------------------------------------------------------------------
    // OpenAI Realtime
    // ---------------------------------------------------------------------------------------------

    #[test]
    fn transcript_events_need_a_recorded_direction() {
        let event = json!({"type": "input_audio_buffer.append", "audio": "AQID"});
        for bad in [
            json!({"event":event}),
            json!({"dir":1,"event":event}),
            json!({"dir":"meta","event":event}),
        ] {
            assert!(transcript_event(&bad).is_err());
        }
    }

    #[test]
    fn every_openai_fixture_is_an_instance_of_its_documented_event() {
        let openai = OpenAi::new();
        let mut failures = Vec::new();
        let mut checked = 0;
        for case in cases("openai") {
            checked += 1;
            let Some(event_type) = case.message["type"].as_str() else {
                failures.push(format!("{}: no string `type`", case.at));
                continue;
            };
            let Some(side) = openai.side_of(event_type) else {
                failures.push(format!(
                "{}: the document gives `{event_type}` to neither client nor server, or to both",
                case.at
            ));
                continue;
            };
            let way = match side {
                Side::Client => "client",
                Side::Server => "server",
            };
            if case.dir.as_deref().is_some_and(|dir| dir != way) {
                failures.push(format!(
                    "{}: recorded as {:?} but the document's `{event_type}` is a {way} event",
                    case.at, case.dir
                ));
            }
            if let Err(why) = openai.check(side, &case.message) {
                failures.push(format!("{}: {why}", case.at));
            }
        }
        assert!(checked >= 20, "the openai fixtures were read ({checked})");
        assert_none(&failures);
    }

    #[test]
    fn openai_response_create_accepts_the_documented_conversation_modes() {
        let openai = OpenAi::new();
        let event = |conversation: Value| {
            json!({
                "type": "response.create",
                "response": {"conversation": conversation}
            })
        };
        for mode in ["auto", "none"] {
            openai
                .check(Side::Client, &event(json!(mode)))
                .expect("documented conversation mode");
        }
        for invalid in [
            json!("other"),
            Value::Null,
            json!(false),
            json!(0),
            json!([]),
            json!({}),
        ] {
            assert!(
                openai.check(Side::Client, &event(invalid.clone())).is_err(),
                "invalid conversation mode {invalid}"
            );
        }
    }

    #[test]
    fn openai_transcript_enables_input_transcription_before_reporting_it() {
        fn assert_settings(requested: &Value, effective: &Value, path: &str) {
            if let Some(fields) = requested.as_object() {
                for (name, value) in fields {
                    let child = effective
                        .get(name)
                        .unwrap_or_else(|| panic!("missing {path}/{name}"));
                    assert_settings(value, child, &format!("{path}/{name}"));
                }
            } else {
                assert_eq!(requested, effective, "{path}");
            }
        }

        let transcript = cases("openai");
        let mut requested = None;
        let mut enabled = false;
        let mut completions = 0;
        for case in transcript
            .iter()
            .filter(|case| case.file == "transcript.jsonl")
        {
            let event = &case.message;
            match event["type"].as_str() {
                Some("session.update") => {
                    requested = Some(&event["session"]);
                    enabled = false;
                }
                Some("session.updated") => {
                    let settings = requested
                        .take()
                        .expect("session.updated must follow its request");
                    assert_settings(settings, &event["session"], &case.at);
                    enabled = settings
                        .pointer("/audio/input/transcription/model")
                        .and_then(Value::as_str)
                        .is_some();
                }
                Some("conversation.item.input_audio_transcription.completed") => {
                    assert!(
                        enabled,
                        "{}: expected acknowledged input transcription",
                        case.at
                    );
                    completions += 1;
                }
                _ => {}
            }
        }
        assert!(completions > 0, "expected an input transcription");
    }

    /// The members the beta Realtime API kept flat on a session; GA nests audio under `audio` and
    /// renames `modalities` to `output_modalities` (the vendored GA schema has none of these).
    const BETA_FLAT_SESSION: &[&str] = &[
        "modalities",
        "input_audio_format",
        "output_audio_format",
        "input_audio_transcription",
        "turn_detection",
        "voice",
        "temperature",
        "max_response_output_tokens",
    ];

    /// The corresponding retired members of a client or server response object.
    const BETA_FLAT_RESPONSE: &[&str] =
        &["modalities", "voice", "output_audio_format", "temperature"];

    #[test]
    fn every_openai_fixture_is_ga_shaped() {
        let mut failures = Vec::new();
        // No beta model anywhere in a fixture, as a file:line (a transcript is one record per line).
        for (name, bytes) in files("openai") {
            let text = String::from_utf8(bytes).expect("a fixture is UTF-8");
            for (n, line) in text.lines().enumerate() {
                if line.contains("realtime-preview") {
                    failures.push(format!(
                        "openai/{name}:{}: a beta `realtime-preview` model",
                        n + 1
                    ));
                }
            }
        }
        for case in cases("openai") {
            let (key, retired_members) = match case.message["type"].as_str() {
                Some(t) if t.starts_with("session.") => ("session", BETA_FLAT_SESSION),
                Some("response.create" | "response.created" | "response.done") => {
                    ("response", BETA_FLAT_RESPONSE)
                }
                _ => continue,
            };
            for member in retired_members {
                if case.message[key].get(*member).is_some() {
                    failures.push(format!("{}: flat beta `{key}.{member}`", case.at));
                }
            }
        }
        assert_none(&failures);
    }

    #[test]
    fn openai_append_uses_the_ga_event_id_limit() {
        let openai = OpenAi::new();
        let mut append = json!({
            "type": "input_audio_buffer.append",
            "audio": "AQID",
            "event_id": "a".repeat(512),
        });
        assert_eq!(
            openai
                .check(Side::Client, &append)
                .expect("512-character event ID"),
            "RealtimeClientEventInputAudioBufferAppend"
        );
        append["event_id"] = json!("a".repeat(513));
        assert!(openai.check(Side::Client, &append).is_err());
    }

    #[test]
    fn the_ga_event_unions_exclude_legacy_transcription_session_events() {
        let openai = OpenAi::new();
        for (side, event_type) in [
            (Side::Client, "transcription_session.update"),
            (Side::Server, "transcription_session.updated"),
        ] {
            assert!(
                openai.candidates(side, event_type).is_empty(),
                "{event_type}"
            );
        }
    }

    #[test]
    fn the_openai_checker_refuses_what_the_document_does_not_say() {
        let openai = OpenAi::new();
        let append = json!({"type": "input_audio_buffer.append", "audio": "AQID"});
        assert!(openai.check(Side::Client, &append).is_ok());
        for (side, event, why) in [
            (
                Side::Client,
                json!({"type": "input_audio_buffer.append"}),
                "a required member (`audio`) is absent",
            ),
            (
                Side::Client,
                json!({"type": "input_audio_buffer.append", "audio": 5}),
                "a member of the wrong type",
            ),
            (
                Side::Client,
                json!({"type": "response.not_an_event"}),
                "a type the document does not have",
            ),
            (
                Side::Server,
                append.clone(),
                "a client event sent as a server event",
            ),
            (
                Side::Client,
                json!({"type": "session.update", "session": {"type": "realtime",
                "audio": {"input": {"format": "pcm16"}}}}),
                "a GA audio format spelled as a string, not as the document's object",
            ),
            (
                Side::Server,
                json!({"type": "response.audio.delta", "response_id": "r", "item_id": "i",
                "output_index": 0, "content_index": 0, "delta": "AQID", "event_id": "e"}),
                "the pre-GA type name the document no longer has",
            ),
        ] {
            assert!(openai.check(side, &event).is_err(), "{why}: {event}");
        }
    }

    // ---------------------------------------------------------------------------------------------
    // Gemini Live
    // ---------------------------------------------------------------------------------------------

    /// The data models and fields the Live API reference states, which the cases below rest on: each
    /// named message type, and the fields of it the plane reads or writes.
    const GEMINI_NAMES: &[(&str, &[&str])] = &[
        (
            "BidiGenerateContentSetup",
            &[
                "model",
                "generationConfig",
                "systemInstruction",
                "tools",
                "realtimeInputConfig",
                "inputAudioTranscription",
                "outputAudioTranscription",
            ],
        ),
        (
            "BidiGenerateContentClientContent",
            &["turns", "turnComplete"],
        ),
        (
            "BidiGenerateContentRealtimeInput",
            &["mediaChunks", "audio", "audioStreamEnd", "text"],
        ),
        ("BidiGenerateContentToolResponse", &["functionResponses"]),
        (
            "BidiGenerateContentServerContent",
            &[
                "turnComplete",
                "interrupted",
                "modelTurn",
                "inputTranscription",
                "outputTranscription",
            ],
        ),
        ("BidiGenerateContentToolCall", &["functionCalls"]),
        ("BidiGenerateContentToolCallCancellation", &["ids"]),
        ("GoAway", &["timeLeft"]),
        (
            "UsageMetadata",
            &[
                "promptTokenCount",
                "responseTokenCount",
                "totalTokenCount",
                "promptTokensDetails",
                "responseTokensDetails",
            ],
        ),
        (
            "BidiGenerateContentServerMessage",
            &[
                "setupComplete",
                "serverContent",
                "toolCall",
                "toolCallCancellation",
                "goAway",
                "usageMetadata",
            ],
        ),
    ];

    #[test]
    fn the_gemini_reference_states_the_messages_and_fields_the_fixtures_rest_on() {
        let doc = GeminiDoc::pinned();
        for (message, fields) in GEMINI_NAMES {
            let documented = doc
                .fields(message)
                .unwrap_or_else(|| panic!("the reference has no data model {message}"));
            for field in *fields {
                assert!(
                    documented.contains_key(*field),
                    "the reference gives {message} no field `{field}`"
                );
            }
        }
        // The document's own naming rule the client side is read by: each server member names the data
        // model `BidiGenerateContent<Member>`.
        let server = doc.server_messages();
        for (member, linked) in &server {
            if let Some(model) = linked
                .as_deref()
                .filter(|m| m.starts_with("BidiGenerateContent"))
            {
                let mut expected = member.clone();
                expected[..1].make_ascii_uppercase();
                assert_eq!(model, format!("BidiGenerateContent{expected}"), "{member}");
            }
        }
        let client = doc.client_messages();
        assert_eq!(
            client.keys().map(String::as_str).collect::<Vec<_>>(),
            ["clientContent", "realtimeInput", "setup", "toolResponse"],
            "the four client messages of the Live API"
        );
    }

    #[test]
    fn every_gemini_fixture_names_only_what_the_reference_names() {
        let doc = GeminiDoc::pinned();
        let mut failures = Vec::new();
        let mut checked = 0;
        for case in cases("gemini") {
            checked += 1;
            let side = doc.side_of(&case.message);
            let way = match side {
                Side::Client => "client",
                Side::Server => "server",
            };
            if case.dir.as_deref().is_some_and(|dir| dir != way) {
                failures.push(format!(
                    "{}: recorded as {:?} but its members are a {way} message's",
                    case.at, case.dir
                ));
            }
            if let Err(why) = doc.check(side, &case.message) {
                failures.push(format!("{}: {why}", case.at));
            }
        }
        assert!(checked >= 15, "the gemini fixtures were read ({checked})");
        assert_none(&failures);
    }

    #[test]
    fn the_gemini_checker_refuses_what_the_reference_does_not_say() {
        let doc = GeminiDoc::pinned();
        assert!(doc
        .check(
            Side::Client,
            &json!({"realtimeInput": {"audio": {"mimeType": "audio/pcm;rate=16000", "data": "AQID"}}})
        )
        .is_ok());
        let usage = json!({"responseTokenCount": 3});
        assert!(doc
            .check(Side::Server, &json!({"usageMetadata": usage}))
            .is_ok());
        assert!(doc
            .check(
                Side::Server,
                &json!({
                    "serverContent": {"turnComplete": true},
                    "usageMetadata": usage,
                    "voiceActivity": {"audioOffset": "0.25s"},
                }),
            )
            .is_ok());
        for (side, message, why) in [
            (
                Side::Client,
                json!({"setup": {"model": "models/m", "modelName": "x"}}),
                "a setup member the reference does not name",
            ),
            (
                Side::Client,
                json!({"realtimeInput": {"activityStart": {"at": 1}}}),
                "a member of a nested type the reference defines (ActivityStart has no fields)",
            ),
            (
                Side::Client,
                json!({"setup": {"model": "m"}, "clientContent": {"turnComplete": true}}),
                "two messages in one",
            ),
            (
                Side::Client,
                json!({"setupComplete": {}}),
                "a server message sent as a client message",
            ),
            (
                Side::Server,
                json!({"serverContent": {"turnFinished": true}}),
                "a serverContent member the reference does not name",
            ),
            (
                Side::Server,
                json!({"serverContent": {"turnComplete": true}, "toolCall": {"functionCalls": []}}),
                "two server messageType members",
            ),
            (
                Side::Server,
                json!({"usageMetadata": {"totalTokens": 3}}),
                "a usageMetadata member the reference does not name",
            ),
        ] {
            assert!(doc.check(side, &message).is_err(), "{why}: {message}");
        }
    }

    // ---------------------------------------------------------------------------------------------
    // Twilio Media Streams
    // ---------------------------------------------------------------------------------------------

    /// The values the reference states in so many words: (message, path, the value, the sentence it is
    /// stated in). A fixture carrying the path must carry the value.
    const TWILIO_VALUES: &[(&str, &str, &str, &str)] = &[
        ("dtmf", "dtmf.track", "inbound", "Value is always `inbound`"),
        (
            "start",
            "start.mediaFormat.encoding",
            "audio/x-mulaw",
            "Value is always `audio/x-mulaw`",
        ),
    ];

    /// The values the reference states for a frame Twilio sends: the constants of `TWILIO_VALUES`, the
    /// media format, the tracks, and `sequenceNumber` as a string.
    fn twilio_values(frame: &Value) -> Result<(), String> {
        let document = check::text(check::TWILIO_DOC);
        let event = frame["event"].as_str().unwrap_or_default();
        for (message, path, value, sentence) in TWILIO_VALUES {
            if *message != event {
                continue;
            }
            assert!(
                document.contains(sentence),
                "the reference says: {sentence}"
            );
            let found = path.split('.').try_fold(frame, |v, key| v.get(key));
            if found.is_some_and(|v| v.as_str() != Some(*value)) {
                return Err(format!(
                    "{path} is {found:?}; the reference says {sentence}"
                ));
            }
        }
        if event == "start" {
            for (path, number) in [
                ("start.mediaFormat.sampleRate", 8000),
                ("start.mediaFormat.channels", 1),
            ] {
                let found = path.split('.').try_fold(frame, |v, key| v.get(key));
                assert!(
                    document.contains(&format!("Value is always `{number}`")),
                    "the reference says: Value is always `{number}`"
                );
                if found.is_some_and(|v| v.as_u64() != Some(number)) {
                    return Err(format!("{path} is {found:?}; the reference says {number}"));
                }
            }
        }
        if let Some(track) = frame["media"].get("track") {
            assert!(
                document.contains("One of `inbound` or `outbound`"),
                "the reference says: One of `inbound` or `outbound`"
            );
            if !matches!(track.as_str(), Some("inbound" | "outbound")) {
                return Err(format!(
                    "media.track is {track}; the reference says inbound or outbound"
                ));
            }
        }
        if frame.get("sequenceNumber").is_some_and(|n| !n.is_string()) {
            return Err(
                "sequenceNumber is not a string, which the reference says it is".to_owned(),
            );
        }
        Ok(())
    }

    #[test]
    fn every_twilio_fixture_carries_only_what_the_reference_names() {
        let doc = TwilioDoc::pinned();
        let mut failures = Vec::new();
        let mut checked = 0;
        for case in cases("twilio") {
            checked += 1;
            // The file name (`from-twilio.start.json`, `to-twilio.media.json`) or the transcript record
            // (`client` is Twilio's side of the socket) says which way the frame went.
            let from_twilio = match &case.dir {
                Some(dir) => dir == "client",
                None => case.file.starts_with("from-twilio."),
            };
            if let Err(why) = doc.check(from_twilio, &case.message, !from_twilio) {
                failures.push(format!("{}: {why}", case.at));
            }
            if from_twilio {
                if let Err(why) = twilio_values(&case.message) {
                    failures.push(format!("{}: {why}", case.at));
                }
            }
        }
        assert!(checked >= 15, "the twilio fixtures were read ({checked})");
        assert_none(&failures);
    }

    #[test]
    fn the_twilio_checker_refuses_what_the_reference_does_not_say() {
        let doc = TwilioDoc::pinned();
        let media = json!({"event": "media", "streamSid": "MZ1", "media": {"payload": "AQID"}});
        assert!(doc.check(false, &media, true).is_ok());
        for (from_twilio, frame, exact, why) in [
            (
                false,
                json!({"event": "media", "streamSid": "MZ1", "media": {"payload": "AQID", "track": "outbound"}}),
                true,
                "a member the reference does not give the media message sent to Twilio",
            ),
            (
                false,
                json!({"event": "media", "media": {"payload": "AQID"}}),
                true,
                "a documented member (streamSid) absent from a frame sent to Twilio",
            ),
            (
                false,
                json!({"event": "connected", "protocol": "Call", "version": "1.0.0"}),
                false,
                "a message Twilio sends, sent to Twilio",
            ),
            (
                true,
                json!({"event": "clear", "streamSid": "MZ1"}),
                false,
                "a message sent to Twilio, read as sent by Twilio",
            ),
            (
                true,
                json!({"event": "mark", "streamSid": "MZ1", "mark": {"name": "a", "label": "b"}}),
                false,
                "a mark member the reference does not name",
            ),
        ] {
            assert!(
                doc.check(from_twilio, &frame, exact).is_err(),
                "{why}: {frame}"
            );
        }
        for frame in [
            json!({"event": "dtmf", "dtmf": {"track": 1}}),
            json!({"event": "start", "start": {"mediaFormat": {"encoding": null}}}),
            json!({"event": "start", "start": {"mediaFormat": {"channels": "1"}}}),
            json!({"event": "start", "start": {"mediaFormat": {"sampleRate": "8000"}}}),
            json!({"event": "media", "media": {"track": 1}}),
        ] {
            assert!(twilio_values(&frame).is_err(), "wrong wire type: {frame}");
        }
        assert!(
            twilio_values(
                &json!({"event": "dtmf", "dtmf": {"track": "inbound_track", "digit": "5"}})
            )
            .is_err(),
            "a dtmf track other than `inbound`"
        );
        assert!(twilio_values(
            &json!({"event": "dtmf", "dtmf": {"track": "inbound", "digit": "5"}})
        )
        .is_ok());
    }
}

/// The strict reading names what the document does not (STREAMS-P3-S3-COVERAGE holds every event the
/// plane synthesizes to it): a documented event passes, and the same event with a member its schema
/// never names is refused, with that member's pointer.
#[test]
fn the_strict_openai_reading_names_every_undocumented_member() {
    let openai = OpenAi::new();
    let append = json!({"type": "input_audio_buffer.append", "audio": "AAAA"});
    if let Err(why) = openai.check_strict(Side::Client, &append) {
        panic!("a documented append is strict: {why}");
    }
    let extra = json!({"type": "input_audio_buffer.append", "audio": "AAAA", "bogus": 1});
    assert!(
        openai.check(Side::Client, &extra).is_ok(),
        "the schema alone admits the extra member"
    );
    let why = openai
        .check_strict(Side::Client, &extra)
        .expect_err("the strict reading refuses it");
    assert!(why.contains("/bogus"), "{why}");
    let nested = json!({"type": "session.update", "session": {"type": "realtime", "bogus": true}});
    let why = openai
        .check_strict(Side::Client, &nested)
        .expect_err("a nested member the session schema never names is refused");
    assert!(why.contains("/session/bogus"), "{why}");
    // The plane speaks GA: a GA session (its `type` and `audio`) is read against the GA schema,
    // never refused for members only the Beta schema lacks.
    let created = json!({"type": "session.created", "event_id": "evt_1", "session": {
        "type": "realtime", "id": "sess_1", "object": "realtime.session",
        "audio": {"output": {"format": {"type": "audio/pcm", "rate": 24000}}}}});
    match openai.check_strict(Side::Server, &created) {
        Ok(schema) => assert_eq!(schema, "RealtimeServerEventSessionCreated"),
        Err(why) => panic!("a GA session.created is strict: {why}"),
    }
}
