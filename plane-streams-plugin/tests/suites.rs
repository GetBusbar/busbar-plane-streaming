// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! The `streaming` plane through the SDK's plane suite and `migrate` suite (IF §14), on the safe test
//! host: the generic cases (describe, open, close, the entry guard, zeroize) plus these door cases, on
//! the plane's own `PLUGIN` and, in CI, its release cdylib through admit (`BUSBAR_PLUGIN_CDYLIB`).
//! No `unsafe`, no raw door.
//!
//! These replace the old door tests (`both_ways`, `conformance`, `declares`, `alloc`, `voice_*`): the
//! old door, its Statement, ticket and unit model are gone, and what they asserted that survives is
//! kept as the rows below or as the logic crate's pure unit tests (the dialect codecs, the pump, the
//! splice, the settings, the door table). The per-frame allocation count they made with a counting
//! allocator is the suite's C-ALLOC, which runs for every plugin.

use busbar_plane_streams::door::Door;
use busbar_plane_streams::PLUGIN;
use busbar_plugin_abi::plane::tag::{D_DIALECT, D_PROVIDER_SCHEMA, D_UPSTREAM_PATH};
use busbar_plugin_abi::records::core_cfg::ROUTE_MEDIA;
use busbar_plugin_abi::types::{Bytes, Pair, Str};
use busbar_plugin_test::suites::harness::Harness;
use busbar_plugin_test::suites::{self, MigrateExpect, PlaneCase, PlaneIn};
use busbar_plugin_test::FakeNeeds;

/// The operator's settings: core's `public_url` is written at `/public_url` before `check` and `open`.
const SETTINGS: &[u8] =
    br#"{"public_url":"https://gw.example","models":{"realtime":{"provider":"rt"},"live":{"provider":"g","upstream_model":"gemini-live"}},
    "doors":{"realtime":"realtime","twilio":"realtime","sdp":"realtime","gemini":"live"}}"#;

/// The verified subject of a request, as core's auth answer states it: one `ID_SUBJECT` record.
const SUBJECT: &[u8] = &[
    0x50, 0, 0, 0, 5, 0, 0, 0, b'a', b'l', b'i', b'c', b'e', 0, 0, 0,
];

/// One request to `door` on `path` (the door's own method), by the verified subject, carrying `headers`.
fn case<'a>(
    door: Door,
    path: &'a str,
    headers: &'a [Pair<'a>],
    expect_status: u16,
) -> PlaneCase<'a> {
    PlaneCase {
        req: PlaneIn {
            route: door.route(),
            flags: 0,
            auth: 1,
            method: if door.methods() == busbar_plane_streams::door::POST {
                "POST"
            } else {
                "GET"
            },
            path,
            query: "",
            headers,
            identity: SUBJECT,
            request_id: 1,
            carrier: 0,
            work: "",
            ticket_record: &[],
        },
        body: b"",
        upstream: &[],
        lookups: &[],
        expect_status,
    }
}

fn line<'a>(name: &'a str, value: &'a str) -> Pair<'a> {
    Pair {
        name: Str::new(name),
        value: Bytes::new(value.as_bytes()),
    }
}

/// An output-gated SDP call must fail before any rendezvous or upstream intent: its media
/// path cannot yet state screened output. RQ_OUTPUT is the engine's additive flag (8), also
/// tested with each older request flag so projection cannot mask the refusal.
#[test]
fn output_gated_sdp_is_refused_before_media_or_upstream_intents() {
    let harness = Harness::admit(&PLUGIN, FakeNeeds::new()).expect("admit the streaming plane");
    let port = harness
        .open_plane("output-gated-sdp", SETTINGS)
        .expect("open the plane");
    for flags in [8, 9, 10, 12, 15] {
        for ticket in [&b""[..], &b"unread ticket"[..]] {
            let mut call = case(Door::Sdp, "/v1/realtime/calls", &[], 403);
            call.req.flags = flags;
            call.req.ticket_record = ticket;
            let mut intents = 0;
            let result = port.request(&call.req, b"v=0\r\n", &mut |_| intents += 1);
            match result {
                Err(busbar_plugin_test::PortError::Refused { code, text, .. }) => {
                    assert_eq!(code, busbar_plugin_abi::fail::refused::R_POLICY);
                    assert_eq!(text.as_ref(), "streams.output_gate_sdp_unsupported: output screening is unavailable for SDP media calls");
                }
                _ => panic!("an output-gated SDP call must be refused by policy"),
            }
            assert_eq!(intents, 0, "refusal precedes media and upstream setup");
        }
    }
    let mut call = case(Door::Sdp, "/v1/realtime/calls", &[], 403);
    call.req.flags = 8;
    call.body = b"v=0\r\n";
    suites::plane(&PLUGIN, SETTINGS, FakeNeeds::new(), &[call]);
}

fn grant_answer() -> busbar_plugin_abi::records::Reply {
    use busbar_plugin_abi::{
        plane as p,
        records::{Reply, Writer},
    };
    let mut answer = Reply::new();
    answer
        .put_pod(
            p::tag::ENTITLE_ANS,
            &p::EntitleAns {
                check: 1,
                granted: 1,
            },
        )
        .expect("grant answer");
    answer
}

/// Older flags alone must keep the existing SDP rendezvous path available.
#[test]
fn sdp_without_an_output_gate_still_opens_media() {
    let harness = Harness::admit(&PLUGIN, FakeNeeds::new()).expect("admit the streaming plane");
    let port = harness
        .open_plane("ungated-sdp", SETTINGS)
        .expect("open the plane");
    for flags in [0, 1, 2, 4, 7] {
        let mut call = case(Door::Sdp, "/v1/realtime/calls", &[], 200);
        call.req.flags = flags;
        let mut rendezvous = 0;
        let mut session = port
            .request(&call.req, b"v=0\r\n", &mut |out| {
                if let busbar_plugin_test::PlaneOut::Rendezvous { .. } = out {
                    rendezvous += 1;
                }
            })
            .expect("an ungated call still opens");
        assert_eq!(rendezvous, 0, "wait for the selected grant");
        port.piece(
            &mut session,
            busbar_plugin_abi::plane::FROM_CORE,
            0,
            busbar_plugin_abi::plane::P_ENTITLE,
            grant_answer().as_bytes(),
            &mut |out| {
                if matches!(out, busbar_plugin_test::PlaneOut::Rendezvous { .. }) {
                    rendezvous += 1;
                }
            },
        )
        .expect("entitled offer");
        assert_eq!(rendezvous, 1);
        drop(session);
    }
}

/// The generic SDK suite exercises refusal routes without manufacturing a provider
/// model. The published-config test below opens each served door on its actual target.
#[test]
fn the_doors_answer_as_declared() {
    suites::plane(
        &PLUGIN,
        br#"{"doors":{"sdp":"voice"},"models":{"voice":{"provider":"rt"}}}"#,
        FakeNeeds::new(),
        &[
            case(Door::Gemini, "/v1/realtime/gemini/rtc_a", &[], 404),
            case(
                Door::Sideband,
                "/v1/realtime/sideband/rtc_unknown",
                &[],
                404,
            ),
            case(Door::Realtime, "/v1/realtime", &[], 404),
            case(Door::Twilio, "/twilio/rtc_a", &[], 404),
        ],
    );
}

/// An older settings bag is converted by `open` on every load path: the 1.5 wrapper is lifted to the
/// bare section, `models` and `providers` (core's own) are dropped, and the media listener leaves the
/// bag as the SDP door's route media (CORE_CFG), once. The converted bag is a fixed point and a bag
/// stamped newer than this plugin knows is refused R_VERSION by the suite's last arm.
#[test]
fn the_wrapper_and_the_media_listener_are_converted_by_open() {
    suites::migrate(
        &PLUGIN,
        br#"{"streams":{"models":{"realtime":{"provider":"rt"}},"session":{"model":"realtime"},
            "media":{"listen":"203.0.113.5:4000"}},
            "models":{"lane":{"provider":"openai"}},"providers":{"openai":{}}}"#,
        FakeNeeds::new(),
        MigrateExpect::Settled {
            config: Some(
                br#"{"models":{"realtime":{"provider":"rt"}},"session":{"model":"realtime"}}"#,
            ),
            core_cfg: &[(ROUTE_MEDIA, "2", br#"{"listen":"203.0.113.5:4000"}"#)],
        },
    );
}

/// Core gives a plane its configured models only through the provider catalog, which it builds only
/// for an admitted plane image that states D_PROVIDER_SCHEMA (IF §8.6 provider keys): the admitted
/// image states exactly one, and a realtime model whose provider speaks `openai_realtime` or
/// `gemini_live` meets a dialect the same image declares, so the model has a walk to this plane (the
/// model plane's `openai` and `gemini` are not this plane's words). A provider
/// `protocol` is core's key (never projected to a plane): a word outside the declared dialects is
/// refused by core at resolve, so the describe states no word it cannot speak.
#[test]
fn the_admitted_images_describe_states_its_provider_schema_and_a_realtime_model_resolves() {
    let harness = match Harness::admit(&PLUGIN, FakeNeeds::new()) {
        Ok(harness) => harness,
        Err(refusal) => panic!("the image was refused at admission: {refusal:?}"),
    };
    let identity = harness.identity();
    let schemas: Vec<&str> = harness
        .registry()
        .provider_schemas()
        .into_iter()
        .filter(|(image, _)| *image == identity)
        .map(|(_, schema)| schema)
        .collect();
    assert_eq!(
        schemas.len(),
        1,
        "the plane states one D_PROVIDER_SCHEMA, so core builds it a provider catalog"
    );
    let described = harness
        .registry()
        .described(identity)
        .expect("the admitted image has a describe");
    assert_eq!(described.paths(D_PROVIDER_SCHEMA).count(), 1);
    let dialects: Vec<&str> = described.paths(D_DIALECT).collect();
    assert_eq!(
        dialects,
        ["openai_realtime", "gemini_live"],
        "a model on an `openai_realtime` or `gemini_live` provider resolves to this plane"
    );
    // The telephony caller word is an ingress dialect, never dialled: no provider protocol.
    for word in ["openai", "gemini", "anthropic", "twilio_media_streams"] {
        assert!(
            !dialects.contains(&word),
            "`{word}` is not this plane's, so core refuses it here at resolve"
        );
    }
}

/// The plane's members sit in its own block (ROOT-TERM-CUT G4): core builds a plane's provider catalog
/// only from the entries at the plane's declared member path, read with core's member grammar and
/// served on that plane alone, so a plane that states none routes no configured model (every socket
/// door's walk is a 404). The image states `/models/*`, and a `streams:` section holding the
/// `models` core reads opens as it is, converting nothing.
#[test]
fn the_plane_states_its_members_at_models_and_a_section_holding_them_opens() {
    let harness = match Harness::admit(&PLUGIN, FakeNeeds::new()) {
        Ok(harness) => harness,
        Err(refusal) => panic!("the image was refused at admission: {refusal:?}"),
    };
    let described = harness
        .registry()
        .described(harness.identity())
        .expect("the admitted image has a describe");
    let paths: Vec<&str> = described.paths(D_UPSTREAM_PATH).collect();
    assert_eq!(
        paths,
        ["/models/*"],
        "every `streams.models` entry is one member of this plane"
    );
    suites::migrate(
        &PLUGIN,
        br#"{"public_url":"https://gw.example","models":{"realtime":{"provider":"openai"}},
            "session":{"model":"realtime"}}"#,
        FakeNeeds::new(),
        MigrateExpect::Settled {
            config: None,
            core_cfg: &[],
        },
    );
}

/// A 1.5.5 keyed provider whose `protocol` this plane declares and that states no `auth:` is migrated,
/// never refused: core picks its outbound presentation from the admitted image's D_DIALECT_AUTH row
/// for that dialect (core's auth bindings), so the image states one row per far-end dialect: OpenAI
/// Realtime presents the key as `Authorization: Bearer` (no key header), Gemini Live in
/// `x-goog-api-key`. The telephony dialect dials no keyed provider and states none.
#[test]
fn the_admitted_image_states_the_outbound_presentation_of_each_far_end_dialect() {
    let harness = match Harness::admit(&PLUGIN, FakeNeeds::new()) {
        Ok(harness) => harness,
        Err(refusal) => panic!("the image was refused at admission: {refusal:?}"),
    };
    let identity = harness.identity();
    let rows: Vec<(String, String)> = harness
        .registry()
        .dialect_auth()
        .into_iter()
        .filter(|(image, _)| *image == identity)
        .flat_map(|(_, rows)| rows)
        .map(|row| (row.dialect.to_string(), format!("{:?}", row.present)))
        .collect();
    let mut dialects: Vec<&str> = rows.iter().map(|(dialect, _)| dialect.as_str()).collect();
    dialects.sort();
    assert_eq!(
        dialects,
        ["gemini_live", "openai_realtime"],
        "one row per far-end dialect, none for the telephony dialect"
    );
    for (dialect, present) in &rows {
        assert!(present.starts_with("Header"), "{dialect}: {present}");
        let key_header = if dialect.starts_with("gemini") {
            "key_header: Some(\"x-goog-api-key\")"
        } else {
            "key_header: None"
        };
        assert!(present.contains(key_header), "{dialect}: {present}");
    }
}

/// A canonical bag is read as it is and written nowhere: no CONFIG, no CORE_CFG.
#[test]
fn a_canonical_bag_converts_nothing() {
    suites::migrate(
        &PLUGIN,
        SETTINGS,
        FakeNeeds::new(),
        MigrateExpect::Settled {
            config: None,
            core_cfg: &[],
        },
    );
}

/// Exercise the real request, attempt and caller-update path through the admitted image.
fn voice_updates(flags: u32, dialect: &str, updates: &[&[u8]]) -> Vec<serde_json::Value> {
    use busbar_plugin_abi::plane as p;
    use busbar_plugin_test::{PlaneOut, TargetIn};
    let harness = Harness::admit(&PLUGIN, FakeNeeds::new()).expect("admit streaming");
    let port = harness
        .open_plane("voice-gate", SETTINGS)
        .expect("open streaming");
    let mut input = case(Door::Gemini, "/v1/realtime/gemini/rtc_a", &[], 101);
    input.req.flags = flags;
    let mut session = port.request(&input.req, b"", &mut |_| {}).expect("request");
    let target = TargetIn {
        attempt: 0,
        flags: 0,
        dialect,
        model: "gemini-live",
        base_path: "",
        upstream: "voice",
        provider: "{}",
        params: &[],
        admission: &[],
    };
    port.upstream(&mut session, &target, &mut |_| {})
        .expect("attempt");
    // Accept the socket so the real unit owes its initial locked setup.
    use busbar_plugin_abi::records::{tag as gt, Reply, U32Rec, Writer};
    let mut head = Reply::new();
    head.put_pod(gt::H_STATUS, &U32Rec { value: 101, _r: 0 })
        .expect("status");
    port.piece(
        &mut session,
        p::FROM_UPSTREAM,
        0,
        p::P_HEAD,
        head.as_bytes(),
        &mut |_| {},
    )
    .expect("accepted socket");
    let mut frames = Vec::new();

    for update in updates {
        port.piece(
            &mut session,
            p::FROM_CLIENT,
            0,
            p::P_TEXT,
            update,
            &mut |out| {
                if let PlaneOut::UpMsg { bytes, .. } = out {
                    frames.push(serde_json::from_slice(bytes).expect("JSON setup"));
                }
            },
        )
        .expect("caller update");
    }
    frames
}

#[test]
fn gated_voice_forces_output_transcription_on_every_setup() {
    // RQ_OUTPUT = 8, engine's additive output-gate ABI flag (kinds/plane.rs).
    let frames = voice_updates(
        8,
        "gemini_live",
        &[
            br#"{"setup":{"model":"models/gemini-live"}}"#,
            br#"{"setup":{"outputAudioTranscription":null}}"#,
            br#"{"setup":{"output_audio_transcription":null}}"#,
            br#"{"setup":{"outputAudioTranscription":null,"output_audio_transcription":null}}"#,
        ],
    );
    assert_eq!(frames.len(), 4);
    for frame in frames {
        assert_eq!(
            frame["setup"]["outputAudioTranscription"],
            serde_json::json!({})
        );
        assert_eq!(frame["setup"].get("output_audio_transcription"), None);
    }
}

#[test]
fn ungated_voice_keeps_the_callers_transcription_setting() {
    let frames = voice_updates(
        0,
        "gemini_live",
        &[
            br#"{"setup":{"model":"models/gemini-live"}}"#,
            br#"{"setup":{"outputAudioTranscription":null}}"#,
        ],
    );
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[0]["setup"].get("outputAudioTranscription"), None);
    assert_eq!(
        frames[1]["setup"]["outputAudioTranscription"],
        serde_json::Value::Null
    );
}

#[test]
fn gated_voice_authors_transcription_in_the_initial_setup() {
    let frames = voice_updates(8, "gemini_live", &[
        br#"{"clientContent":{"turns":[{"role":"user","parts":[{"text":"hello"}]}],"turnComplete":true}}"#,
    ]);
    assert_eq!(frames.len(), 2);
    assert_eq!(
        frames[0]["setup"]["outputAudioTranscription"],
        serde_json::json!({})
    );
    assert_eq!(frames[1]["clientContent"]["turnComplete"], true);
}

#[test]
fn gated_voice_refuses_a_far_end_without_transcription_capability() {
    use busbar_plugin_abi::fail::refused;
    use busbar_plugin_test::{PortError, TargetIn};
    for dialect in ["", "unknown_voice", "openai_realtime"] {
        let harness = Harness::admit(&PLUGIN, FakeNeeds::new()).expect("admit streaming");
        let port = harness
            .open_plane("voice-gate", SETTINGS)
            .expect("open streaming");
        let mut input = case(Door::Gemini, "/v1/realtime/gemini/rtc_a", &[], 101);
        input.req.flags = 8; // Engine RQ_OUTPUT.
        let mut session = port.request(&input.req, b"", &mut |_| {}).expect("request");
        let target = TargetIn {
            attempt: 0,
            flags: 0,
            dialect,
            model: "voice",
            base_path: "",
            upstream: "voice",
            provider: "{}",
            params: &[],
            admission: &[],
        };
        let mut dialled = false;
        let result = port.upstream(&mut session, &target, &mut |_| dialled = true);
        assert!(matches!(
            result,
            Err(PortError::Refused {
                code: refused::R_UNSUPPORTED,
                ..
            })
        ));
        assert!(!dialled);
    }
}

#[test]
fn core_ending_is_declared_by_the_admitted_streaming_plane() {
    let harness = Harness::admit(&PLUGIN, FakeNeeds::new()).expect("admit streaming");
    let plane = harness
        .open_plane("ending", SETTINGS)
        .expect("open streaming");
    assert!(plane.ending());
}

#[test]
fn a_committed_session_ends_its_output_before_finishing_a_requested_close() {
    use busbar_plugin_abi::plane as p;
    use busbar_plugin_abi::records::{tag, Reply, U32Rec, Writer};
    use busbar_plugin_test::{PlaneOut, TargetIn};

    let harness = Harness::admit(&PLUGIN, FakeNeeds::new()).expect("admit streaming");
    let port = harness
        .open_plane("ending", SETTINGS)
        .expect("open streaming");
    for (reason, code) in [
        (p::END_DRAINING, "server_draining"),
        (p::END_REVOKED, "credential_revoked"),
    ] {
        let input = case(Door::Realtime, "/v1/realtime", &[], 101);
        let mut session = port.request(&input.req, b"", &mut |_| {}).expect("request");
        let target = TargetIn {
            attempt: 0,
            flags: 0,
            dialect: "openai_realtime",
            model: "voice",
            base_path: "",
            upstream: "voice",
            provider: "{}",
            params: &[],
            admission: &[],
        };
        port.upstream(&mut session, &target, &mut |_| {})
            .expect("attempt");
        let mut head = Reply::new();
        head.put_pod(tag::H_STATUS, &U32Rec { value: 101, _r: 0 })
            .expect("status");
        port.piece(
            &mut session,
            p::FROM_UPSTREAM,
            0,
            p::P_HEAD,
            head.as_bytes(),
            &mut |_| {},
        )
        .expect("committed upgrade");

        let mut order = Vec::new();
        let record = [reason.to_le_bytes(), 0u32.to_le_bytes()].concat();
        port.piece(
            &mut session,
            p::FROM_CORE,
            0,
            p::P_ENDING,
            &record,
            &mut |item| match item {
                PlaneOut::Msg { bytes, .. } => {
                    let event: serde_json::Value =
                        serde_json::from_slice(bytes).expect("Realtime event");
                    assert_eq!(event["error"]["code"], code);
                    order.push("error");
                }
                PlaneOut::End => order.push("end"),
                PlaneOut::Finish => order.push("finish"),
                _ => {}
            },
        )
        .expect("session ending");
        assert_eq!(order, ["error", "end", "finish"]);
    }
}

/// Monetary notices are core observations, never synthetic vendor rate limits or turn ends.
#[test]
fn low_balance_preserves_live_and_call_turns_and_rendered_cuts_are_diagnosed_once() {
    use busbar_plugin_abi::plane as p;
    use busbar_plugin_test::PlaneOut;

    for door in [Door::Realtime, Door::Gemini, Door::Twilio, Door::Sdp] {
        let harness = Harness::admit(&PLUGIN, FakeNeeds::new()).expect("admit streaming");
        let plane = harness
            .open_plane("notice", SETTINGS)
            .expect("open streaming");
        let headers = [line("x-twilio-signature", "c2lnbmF0dXJl")];
        let path = door.pattern().replace("{call_id}", "rtc_notice");
        let input = case(door, &path, &headers, 101);
        let mut session = plane
            .request(&input.req, b"v=0\r\n", &mut |_| {})
            .expect("session");
        if door == Door::Sdp {
            plane
                .piece(
                    &mut session,
                    p::FROM_CORE,
                    0,
                    p::P_ENTITLE,
                    grant_answer().as_bytes(),
                    &mut |_| {},
                )
                .expect("admit offer");
        } else {
            use busbar_plugin_abi::records::{tag as gt, Reply, U32Rec, Writer};
            use busbar_plugin_test::TargetIn;
            let target = TargetIn {
                attempt: 0,
                flags: 0,
                dialect: door.provider().unwrap(),
                model: if door == Door::Gemini {
                    "gemini-live"
                } else {
                    "realtime"
                },
                base_path: "",
                upstream: "voice",
                provider: "{}",
                params: &[],
                admission: &[],
            };
            plane
                .upstream(&mut session, &target, &mut |_| {})
                .expect("dial");
            let mut head = Reply::new();
            head.put_pod(gt::H_STATUS, &U32Rec { value: 101, _r: 0 })
                .unwrap();
            plane
                .piece(
                    &mut session,
                    p::FROM_UPSTREAM,
                    0,
                    p::P_HEAD,
                    head.as_bytes(),
                    &mut |_| {},
                )
                .expect("accept socket");
        }
        let audio = br#"{"type":"input_audio_buffer.append","audio":"AAAA"}"#;
        let frame = if door == Door::Sdp {
            [1u64.to_le_bytes().as_slice(), audio].concat()
        } else if door == Door::Gemini {
            br#"{"realtimeInput":{"audio":{"mimeType":"audio/pcm;rate=16000","data":"AAAA"}}}"#
                .to_vec()
        } else if door == Door::Twilio {
            br#"{"event":"media","streamSid":"MZ1","media":{"payload":"AAAA"}}"#.to_vec()
        } else {
            audio.to_vec()
        };
        let exchange = u32::from(door == Door::Sdp);
        if door == Door::Twilio {
            let start = br#"{"event":"start","start":{"streamSid":"MZ1","callSid":"CA1","mediaFormat":{"encoding":"audio/x-mulaw","sampleRate":8000,"channels":1}}}"#;
            plane
                .piece(
                    &mut session,
                    p::FROM_CLIENT,
                    0,
                    p::P_TEXT,
                    start,
                    &mut |_| {},
                )
                .expect("start carrier");
        }

        plane
            .piece(
                &mut session,
                p::FROM_CLIENT,
                exchange,
                p::P_TEXT,
                &frame,
                &mut |_| {},
            )
            .expect("open turn");
        let notice = [
            100u64.to_le_bytes().as_slice(),
            20u64.to_le_bytes().as_slice(),
            20u32.to_le_bytes().as_slice(),
            0u32.to_le_bytes().as_slice(),
        ]
        .concat();
        for _ in 0..2 {
            let mut outputs = 0;
            plane
                .piece(
                    &mut session,
                    p::FROM_CORE,
                    0,
                    p::P_LOW_BALANCE,
                    &notice,
                    &mut |_| outputs += 1,
                )
                .expect("notice");
            assert_eq!(
                outputs, 0,
                "{door:?}: no frame, settlement, audit, metric or export duplicated by the plane"
            );
        }
        let mut relayed = 0;
        plane
            .piece(
                &mut session,
                p::FROM_CLIENT,
                exchange,
                p::P_TEXT,
                &frame,
                &mut |out| {
                    if matches!(out, PlaneOut::UpMsg { .. } | PlaneOut::ExMsg { .. }) {
                        relayed += 1;
                    }
                },
            )
            .expect("turn continues");
        assert!(relayed > 0, "{door:?}: warning preserves the open turn");
        let ending = [p::END_BUDGET_EXHAUSTED.to_le_bytes(), 0u32.to_le_bytes()].concat();
        let mut finishes = 0;
        plane
            .piece(
                &mut session,
                p::FROM_CORE,
                0,
                p::P_ENDING,
                &ending,
                &mut |out| {
                    if matches!(out, PlaneOut::Finish) {
                        finishes += 1;
                    }
                },
            )
            .expect("budget cut");
        assert_eq!(finishes, 1);
        let mut repeated = 0;
        plane
            .piece(
                &mut session,
                p::FROM_CORE,
                0,
                p::P_ENDING,
                &ending,
                &mut |_| repeated += 1,
            )
            .expect("repeat cut");
        assert_eq!(repeated, 0, "ending settles once");
        let logs = harness.logs();
        let cuts: Vec<_> = logs
            .iter()
            .filter(|line| line.code.ends_with("-7113"))
            .collect();
        assert_eq!(
            cuts.len(),
            usize::from(door != Door::Twilio),
            "{door:?}: one diagnostic per rendered cut"
        );
        assert!(
            harness.undeclared().is_empty(),
            "7113 is declared in the plugin namespace"
        );
        plane.end(session, &mut |_| {}).expect("release session");
    }
}

#[test]
fn live_setup_must_name_the_admitted_entry_before_the_first_fee() {
    use busbar_plugin_abi::{
        plane as p,
        records::{tag as gt, Reply, U32Rec, Writer},
    };
    use busbar_plugin_test::{PlaneOut, TargetIn};
    let h = Harness::admit(&PLUGIN, FakeNeeds::new()).expect("admit");
    let port = h.open_plane("selection", br#"{"doors":{"gemini":"local"},"models":{"local":{"provider":"g","upstream_model":"wire"},"another":{"provider":"g"}}}"#).expect("open");
    let target = TargetIn {
        attempt: 0,
        flags: 0,
        dialect: "gemini_live",
        model: "wire",
        base_path: "",
        upstream: "local",
        provider: "{}",
        params: &[],
        admission: &[],
    };
    let mut head = Reply::new();
    head.put_pod(gt::H_STATUS, &U32Rec { value: 101, _r: 0 })
        .unwrap();
    for (name, valid) in [
        ("local", true),
        ("models/wire", true),
        ("unknown", false),
        ("models/another", false),
        ("", false),
    ] {
        let req = case(Door::Gemini, "/v1/realtime/gemini/rtc_s", &[], 101);
        let mut session = port.request(&req.req, b"", &mut |_| {}).expect("request");
        port.upstream(&mut session, &target, &mut |_| {})
            .expect("attempt");
        let mut upgraded = false;
        port.piece(
            &mut session,
            p::FROM_UPSTREAM,
            0,
            p::P_HEAD,
            head.as_bytes(),
            &mut |o| match o {
                PlaneOut::Respond { status: 101 } => upgraded = true,
                PlaneOut::Usage {
                    class: busbar_plane_streams::plane::PER_SESSION,
                    amount,
                    ..
                } => assert_eq!(amount, 0),
                _ => {}
            },
        )
        .expect("accepted far end");
        assert!(upgraded);
        let mut fee = 0;
        let mut finished = false;
        let mut frames = Vec::new();
        let mut ended_notice = false;
        let frame = serde_json::to_vec(&serde_json::json!({"setup":{"model":name}})).unwrap();
        port.piece(
            &mut session,
            p::FROM_CLIENT,
            0,
            p::P_TEXT,
            &frame,
            &mut |o| match o {
                PlaneOut::Usage {
                    class: busbar_plane_streams::plane::PER_SESSION,
                    amount,
                    ..
                } => fee += amount,
                PlaneOut::UpMsg { bytes, .. } => {
                    frames.push(serde_json::from_slice::<serde_json::Value>(bytes).unwrap())
                }
                PlaneOut::Msg { bytes, .. } => {
                    ended_notice = serde_json::from_slice::<serde_json::Value>(bytes).unwrap()
                        ["goAway"]["timeLeft"]
                        == "0s"
                }
                PlaneOut::Finish => finished = true,
                _ => {}
            },
        )
        .expect("setup decision");
        assert_eq!(finished, !valid);
        assert_eq!(ended_notice, !valid);
        assert_eq!(frames.len(), usize::from(valid));
        if valid {
            assert_eq!(frames[0]["setup"]["model"], "models/wire");
        }
        assert_eq!(fee, u64::from(valid));
        port.end(session, &mut |o| {
            if let PlaneOut::Usage {
                class: busbar_plane_streams::plane::PER_SESSION,
                amount,
                ..
            } = o
            {
                assert_eq!(amount, u64::from(valid));
            }
        })
        .expect("settle");
    }
}

#[test]
fn published_models_and_doors_open_together() {
    let h = Harness::admit(&PLUGIN, FakeNeeds::new()).expect("admit");
    let settings =
        include_bytes!("../../plane-streams/tests/fixtures/streams-model-selection.json");
    let port = h
        .open_plane("streams", settings)
        .expect("open example with both providers and media migration");
    for (door, entry) in [
        (Door::Realtime, "gpt-realtime-2"),
        (Door::Gemini, "gemini-live"),
        (Door::Twilio, "gpt-realtime-2"),
    ] {
        let path = door.pattern().replace("{call_id}", "rtc_example");
        let input = case(door, &path, &[], 101);
        let mut walked = None;
        let mut session = port
            .request(&input.req, b"", &mut |o| {
                if let busbar_plugin_test::PlaneOut::Want(
                    busbar_plugin_abi::plane::W_MODEL,
                    value,
                ) = o
                {
                    walked = Some(format!("{value:?}"));
                }
            })
            .expect("configured door");
        assert_eq!(walked, Some(format!("Text({entry:?})")));
        use busbar_plugin_abi::{
            plane as p,
            records::{tag as gt, Reply, U32Rec, Writer},
        };
        use busbar_plugin_test::{PlaneOut, TargetIn};
        let target = TargetIn {
            attempt: 0,
            flags: 0,
            dialect: door.provider().unwrap(),
            model: if door == Door::Gemini {
                "gemini-live-2.5-flash"
            } else {
                "gpt-realtime-2"
            },
            base_path: "",
            upstream: entry,
            provider: "{}",
            params: &[],
            admission: &[],
        };
        port.upstream(&mut session, &target, &mut |_| {})
            .expect("dial selected model");
        let mut head = Reply::new();
        head.put_pod(gt::H_STATUS, &U32Rec { value: 101, _r: 0 })
            .unwrap();
        let mut upgraded = false;
        port.piece(
            &mut session,
            p::FROM_UPSTREAM,
            0,
            p::P_HEAD,
            head.as_bytes(),
            &mut |o| upgraded |= matches!(o, PlaneOut::Respond { status: 101 }),
        )
        .expect("provider accepted");
        assert!(upgraded);
        port.end(session, &mut |_| {}).expect("end");
    }
}

#[test]
fn twilio_dials_the_live_endpoint_and_drops_configured_tools_once_per_session() {
    use busbar_plugin_abi::plane as p;
    use busbar_plugin_abi::records::{tag, Reply, U32Rec, Writer};
    use busbar_plugin_test::{PlaneOut, TargetIn};
    let harness = Harness::admit(&PLUGIN, FakeNeeds::new()).unwrap();
    let mut settings: serde_json::Value = serde_json::from_slice(SETTINGS).unwrap();
    settings["doors"]["twilio"] = "live".into();
    settings["session"]["voice"] =
        serde_json::json!({"openai_realtime":"alloy","gemini_live":"Kore"});
    settings["session"]["tools"] = serde_json::json!([{"type":"function","name":"lookup"}]);
    let port = harness
        .open_plane("voice", &serde_json::to_vec(&settings).unwrap())
        .unwrap();
    let mut head = Reply::new();
    head.put_pod(tag::H_STATUS, &U32Rec { value: 101, _r: 0 })
        .unwrap();
    for _ in 0..2 {
        let input = case(Door::Twilio, "/twilio/call", &[], 101);
        let mut session = port.request(&input.req, b"", &mut |_| {}).unwrap();
        let target = TargetIn {
            attempt: 0,
            flags: 0,
            dialect: "gemini_live",
            model: "gemini-live",
            base_path: "/proxy",
            upstream: "live",
            provider: "{}",
            params: &[],
            admission: &[],
        };
        let mut path = String::new();
        port.upstream(&mut session, &target, &mut |output| {
            if let PlaneOut::UpPath(p) = output {
                path.push_str(p);
            }
        })
        .unwrap();
        assert_eq!(path, format!("/proxy{}", Door::Gemini.dial_path()));
        let mut losses = 0;
        for _ in 0..2 {
            port.piece(
                &mut session,
                p::FROM_UPSTREAM,
                0,
                p::P_HEAD,
                head.as_bytes(),
                &mut |output| {
                    if let PlaneOut::Audit {
                        verdict,
                        action,
                        resource,
                    } = output
                    {
                        if resource == "tools on gemini_live" {
                            assert_eq!(verdict, p::AUDIT_DEGRADED);
                            assert_eq!(action, "streams.request_unrepresentable");
                            losses += 1;
                        }
                    }
                },
            )
            .unwrap();
        }
        assert_eq!(losses, 1);
        let mut setup = Vec::new();
        port.piece(&mut session,p::FROM_CLIENT,0,p::P_TEXT,
            br#"{"event":"start","start":{"streamSid":"MZ1","callSid":"CA1","mediaFormat":{"encoding":"audio/x-mulaw","sampleRate":8000,"channels":1}}}"#,
            &mut |output| if let PlaneOut::UpMsg { bytes,.. }=output {setup.extend_from_slice(bytes);}
        ).unwrap();
        let value: serde_json::Value = serde_json::from_slice(&setup).unwrap();
        assert_eq!(value["setup"]["model"], "models/gemini-live");
        assert!(value["setup"].get("tools").is_none());
        assert_eq!(
            value["setup"]["generationConfig"]["speechConfig"]["voiceConfig"]
                ["prebuiltVoiceConfig"]["voiceName"],
            "Kore"
        );
        port.end(session, &mut |_| {}).unwrap();
    }
}
