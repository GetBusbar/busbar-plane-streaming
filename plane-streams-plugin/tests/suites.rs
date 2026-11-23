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
use busbar_plugin_abi::plane::tag::{D_PROVIDER_PROTOCOL, D_PROVIDER_SCHEMA, D_UPSTREAM_PATH};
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
            auth: busbar_plugin_abi::plane::CALLER_HOLDER,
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
    let dialects: Vec<&str> = described.paths(D_PROVIDER_PROTOCOL).collect();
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

/// E01 phase 2: the admitted describe states no retired route mask. Every D_ROUTE's `RouteRec.auth`
/// word is 0 and every route states exactly one D_ROUTE_CALLER: the class is the only statement of
/// who calls a door (the SDP door's ticket holders included: a credential core issued for the mint
/// door is a holder's), so the image loads unchanged once 1.6.0 refuses a non-zero mask.
#[test]
fn the_admitted_describe_states_every_route_by_its_class_and_no_auth_mask() {
    use busbar_plugin_abi::plane::tag::{D_ROUTE, D_ROUTE_CALLER};
    let harness = match Harness::admit(&PLUGIN, FakeNeeds::new()) {
        Ok(harness) => harness,
        Err(refusal) => panic!("the image was refused at admission: {refusal:?}"),
    };
    let described = harness
        .registry()
        .described(harness.identity())
        .expect("the admitted image has a describe");
    let word = |body: &[u8], at: usize| {
        u32::from_le_bytes(body[at..at + 4].try_into().expect("a four-byte word"))
    };
    let routes: Vec<(u32, u32)> = described
        .items
        .iter()
        .filter(|(tag, _)| *tag == D_ROUTE)
        .map(|(_, body)| (word(body, 0), word(body, 12)))
        .collect();
    let callers: Vec<u32> = described
        .items
        .iter()
        .filter(|(tag, _)| *tag == D_ROUTE_CALLER)
        .map(|(_, body)| word(body, 0))
        .collect();
    assert_eq!(routes.len(), Door::ALL.len());
    for door in Door::ALL {
        let auth = routes
            .iter()
            .find(|(route, _)| *route == door.route())
            .map(|(_, auth)| *auth);
        assert_eq!(auth, Some(0), "{door:?}: RouteRec.auth");
        assert_eq!(
            callers
                .iter()
                .filter(|route| **route == door.route())
                .count(),
            1,
            "{door:?}: one D_ROUTE_CALLER"
        );
    }
}

/// A 1.5.5 keyed provider whose `protocol` this plane declares and that states no `auth:` is migrated,
/// never refused: core binds it with the admitted image's D_PROTOCOL_AUTH row for that word (the
/// style and settings, opaque to core), so the image states one row per far-end protocol, byte for
/// byte: OpenAI Realtime the bearer style, Gemini Live the api-key style in `x-goog-api-key`. The
/// telephony dialect dials no keyed provider and states none.
#[test]
fn the_admitted_image_states_the_outbound_binding_of_each_far_end_protocol() {
    use busbar_plugin_abi::plane::tag::D_PROTOCOL_AUTH;
    use busbar_plugin_abi::records::{tag as gt, Reply, Writer};
    let harness = match Harness::admit(&PLUGIN, FakeNeeds::new()) {
        Ok(harness) => harness,
        Err(refusal) => panic!("the image was refused at admission: {refusal:?}"),
    };
    let described = harness
        .registry()
        .described(harness.identity())
        .expect("the admitted image has a describe");
    let rows: Vec<&[u8]> = described
        .items
        .iter()
        .filter(|(tag, _)| *tag == D_PROTOCOL_AUTH)
        .map(|(_, body)| body.as_slice())
        .collect();
    let expected: Vec<Vec<u8>> = [
        (
            "openai_realtime",
            "bearer",
            r#"{"own":{},"passthrough":{},"families":[],"protocol":"openai_realtime"}"#,
        ),
        (
            "gemini_live",
            "api-key",
            r#"{"header":"x-goog-api-key","own":{},"passthrough":{},"families":[],"protocol":"gemini_live"}"#,
        ),
    ]
    .iter()
    .map(|(word, style, settings)| {
        let mut row = Reply::new();
        row.put_text(gt::TEXT, word).expect("word");
        row.put_text(gt::TEXT, style).expect("style");
        row.put_text(gt::TEXT, settings).expect("settings");
        row.as_bytes().to_vec()
    })
    .collect();
    assert_eq!(
        rows,
        expected.iter().map(Vec::as_slice).collect::<Vec<_>>(),
        "one row per far-end protocol, none for the telephony dialect"
    );
}

/// E01 phase 2: the admitted describe states no retired plane tag (D_DIALECT, D_DIALECT_AUTH, DA_*,
/// D_ROUTE_CRED_HEADER, D_ROUTE_CHALLENGE, MINT, CONNECT, ...): 1.6.0 refuses an image stating one.
#[test]
fn the_admitted_describe_states_no_retired_plane_tag() {
    let harness = match Harness::admit(&PLUGIN, FakeNeeds::new()) {
        Ok(harness) => harness,
        Err(refusal) => panic!("the image was refused at admission: {refusal:?}"),
    };
    let described = harness
        .registry()
        .described(harness.identity())
        .expect("the admitted image has a describe");
    let retired: Vec<u16> = described
        .items
        .iter()
        .map(|(tag, _)| *tag)
        .filter(|tag| busbar_plugin_abi::plane::RETIRED_TAGS.contains(tag))
        .collect();
    assert!(retired.is_empty(), "retired tags stated: {retired:x?}");
    assert!(
        described
            .items
            .iter()
            .any(|(tag, _)| *tag == D_PROVIDER_PROTOCOL),
        "the protocol words are stated under D_PROVIDER_PROTOCOL"
    );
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
            p::P_TEXT | p::P_FIN,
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
            model: "realtime",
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
        use busbar_plugin_abi::records::{tag, Reply, U32Rec, Writer};
        let is_call = door == Door::Sdp;
        let exchange = u32::from(is_call);
        if is_call {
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
        }
        let target = busbar_plugin_test::TargetIn {
            attempt: 0,
            flags: 0,
            dialect: door.provider().expect("provider dialect"),
            model: if door == Door::Gemini {
                "gemini-live"
            } else {
                "realtime"
            },
            base_path: "",
            upstream: "rt",
            provider: "rt",
            params: &[],
            admission: &[],
        };
        if is_call {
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
            plane
                .piece(
                    &mut session,
                    p::FROM_CORE,
                    exchange,
                    p::P_RENDEZVOUS,
                    b"client answer",
                    &mut |_| {},
                )
                .expect("client rendezvous");
        }
        plane
            .upstream(&mut session, &target, &mut |_| {})
            .expect("select provider");
        if is_call {
            plane
                .piece(
                    &mut session,
                    p::FROM_CORE,
                    0,
                    p::P_RENDEZVOUS,
                    b"provider offer",
                    &mut |_| {},
                )
                .expect("provider rendezvous");
        }
        let mut head = Reply::new();
        head.put_pod(
            tag::H_STATUS,
            &U32Rec {
                value: if is_call { 201 } else { 101 },
                _r: 0,
            },
        )
        .expect("status");
        plane
            .piece(
                &mut session,
                p::FROM_UPSTREAM,
                exchange,
                p::P_HEAD,
                head.as_bytes(),
                &mut |_| {},
            )
            .expect("provider accepts the session");
        if is_call {
            plane
                .piece(
                    &mut session,
                    p::FROM_UPSTREAM,
                    exchange,
                    p::P_BODY,
                    b"provider answer",
                    &mut |_| {},
                )
                .expect("remote description");
            let mut status = None;
            plane
                .piece(
                    &mut session,
                    p::FROM_UPSTREAM,
                    exchange,
                    p::P_END,
                    &[],
                    &mut |out| {
                        if let PlaneOut::Respond { status: code } = out {
                            status = Some(code);
                        }
                    },
                )
                .expect("answer the caller");
            assert_eq!(status, Some(201));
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

        let mut charged_audio = None;
        plane
            .piece(
                &mut session,
                p::FROM_CLIENT,
                exchange,
                p::P_TEXT,
                &frame,
                &mut |out| {
                    if let PlaneOut::Usage {
                        class: "audio_seconds_in",
                        amount,
                        ..
                    } = out
                    {
                        charged_audio = Some(amount);
                    }
                },
            )
            .expect("open turn");
        assert_eq!(
            charged_audio,
            Some(1),
            "{door:?}: open turn has metered audio"
        );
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
        let mut ending = [0; std::mem::size_of::<p::EndingRec>()];
        ending[..4].copy_from_slice(&p::END_BUDGET_EXHAUSTED.to_le_bytes());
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
        let mut totals = std::collections::BTreeMap::new();
        plane
            .end(session, &mut |out| {
                if let PlaneOut::Usage { class, amount, .. } = out {
                    assert!(totals.insert(class.to_owned(), amount).is_none());
                }
            })
            .expect("release session");
        assert_eq!(totals.get("audio_seconds_in"), Some(&1), "{door:?}");
        assert_eq!(
            totals.get(busbar_plane_streams::plane::PER_SESSION),
            Some(&1),
            "{door:?}"
        );
    }
}

#[derive(Default)]
struct Delivery {
    messages: Vec<Vec<u8>>,
    output: Vec<u8>,
    unread: bool,
    finish: bool,
}

fn socket_pieces(door: Door, flags: u32, pieces: &[(u32, u32, &[u8])]) -> Vec<Delivery> {
    socket_pieces_to(door, door.provider().unwrap(), flags, pieces)
}

/// `pieces` on a session of `door` whose attempt dials the `far` dialect.
fn socket_pieces_to(
    door: Door,
    far: &'static str,
    flags: u32,
    pieces: &[(u32, u32, &[u8])],
) -> Vec<Delivery> {
    use busbar_plugin_abi::plane as p;
    use busbar_plugin_abi::records::{tag as gt, Reply, U32Rec, Writer};
    use busbar_plugin_test::{PlaneOut, TargetIn};

    let live = far == "gemini_live";
    let mut settings: serde_json::Value = serde_json::from_slice(SETTINGS).unwrap();
    if live && door == Door::Twilio {
        settings["doors"]["twilio"] = "live".into();
    }
    let settings = serde_json::to_vec(&settings).unwrap();
    let harness = Harness::admit(&PLUGIN, FakeNeeds::new()).expect("admit");
    let port = harness
        .open_plane("socket-output", &settings)
        .expect("open");
    assert_eq!(port.output_content_type(), Some("streams.output+json-seq"));
    let target = TargetIn {
        attempt: 0,
        flags: 0,
        dialect: far,
        model: if live { "gemini-live" } else { "realtime" },
        base_path: "",
        upstream: "voice",
        provider: "{}",
        params: &[],
        admission: &[],
    };
    let mut path = door.pattern().replace("{call_id}", "rtc_one");
    let mut brokered = None;
    if door == Door::Sideband {
        let offer = case(Door::Sdp, Door::Sdp.pattern(), &[], 201);
        let mut call = port.request(&offer.req, b"v=0\r\n", &mut |_| {}).unwrap();
        port.piece(
            &mut call,
            p::FROM_CORE,
            0,
            p::P_ENTITLE,
            grant_answer().as_bytes(),
            &mut |_| {},
        )
        .expect("admit offer");
        port.piece(
            &mut call,
            p::FROM_CORE,
            1,
            p::P_RENDEZVOUS,
            b"browser answer",
            &mut |_| {},
        )
        .unwrap();
        port.upstream(&mut call, &target, &mut |_| {}).unwrap();
        port.piece(
            &mut call,
            p::FROM_CORE,
            0,
            p::P_RENDEZVOUS,
            b"far offer",
            &mut |_| {},
        )
        .unwrap();
        let mut placed = Reply::new();
        placed
            .put_pod(gt::H_STATUS, &U32Rec { value: 201, _r: 0 })
            .unwrap();
        placed
            .put_pair(gt::PAIR, "location", b"/v1/realtime/calls/rtc_provider")
            .unwrap();
        port.piece(
            &mut call,
            p::FROM_UPSTREAM,
            1,
            p::P_HEAD,
            placed.as_bytes(),
            &mut |_| {},
        )
        .unwrap();
        port.piece(
            &mut call,
            p::FROM_UPSTREAM,
            1,
            p::P_BODY,
            b"far answer",
            &mut |_| {},
        )
        .unwrap();
        port.piece(&mut call, p::FROM_UPSTREAM, 1, p::P_END, b"", &mut |out| {
            if let PlaneOut::Header("location", value) = out {
                let id = std::str::from_utf8(value)
                    .unwrap()
                    .rsplit('/')
                    .next()
                    .unwrap();
                path = door.pattern().replace("{call_id}", id);
            }
        })
        .unwrap();
        brokered = Some(call);
    }
    let headers = [line("x-twilio-signature", "c2lnbmF0dXJl")];
    let mut input = case(door, &path, &headers, 101);
    input.req.flags = flags;
    let mut session = port.request(&input.req, b"", &mut |_| {}).expect("request");
    port.upstream(&mut session, &target, &mut |_| {})
        .expect("dial");
    let mut head = Reply::new();
    head.put_pod(gt::H_STATUS, &U32Rec { value: 101, _r: 0 })
        .unwrap();
    port.piece(
        &mut session,
        p::FROM_UPSTREAM,
        0,
        p::P_HEAD,
        head.as_bytes(),
        &mut |_| {},
    )
    .expect("upgrade");
    let deliveries = pieces
        .iter()
        .map(|&(from, flags, bytes)| {
            let mut delivery = Delivery::default();
            port.piece(
                &mut session,
                from,
                0,
                flags,
                bytes,
                &mut |record| match record {
                    PlaneOut::Msg { bytes, .. } => delivery.messages.push(bytes.to_vec()),
                    PlaneOut::Output { bytes, .. } => delivery.output.extend_from_slice(bytes),
                    PlaneOut::OutputUnread => delivery.unread = true,
                    PlaneOut::Finish => delivery.finish = true,
                    _ => {}
                },
            )
            .expect("piece");
            delivery
        })
        .collect();
    port.end(session, &mut |_| {}).unwrap();
    if let Some(call) = brokered {
        port.end(call, &mut |_| {}).unwrap();
    }
    deliveries
}

#[test]
fn socket_holds_function_frames_until_the_whole_call_can_be_screened() {
    use busbar_plugin_abi::plane as p;
    let frames: &[&[u8]] = &[
        br#"{"type":"response.output_item.added","item":{"id":"i","type":"function_call","call_id":"c","name":"lookup","arguments":""}}"#,
        br#"{"type":"response.function_call_arguments.delta","item_id":"i","call_id":"c","delta":"{\"city\":"}"#,
        br#"{"type":"response.function_call_arguments.delta","item_id":"i","call_id":"c","delta":"\"Paris\"}"}"#,
        br#"{"type":"response.output_item.done","item":{"id":"i","type":"function_call","call_id":"c","name":"lookup","arguments":"{\"city\":\"Paris\"}"}}"#,
    ];
    let pieces: Vec<_> = frames
        .iter()
        .map(|f| (p::FROM_UPSTREAM, p::P_TEXT | p::P_FIN, *f))
        .collect();
    let gated = socket_pieces(Door::Realtime, p::RQ_OUTPUT, &pieces);
    assert!(gated[..3]
        .iter()
        .all(|d| d.messages.is_empty() && d.output.is_empty()));
    assert!(gated[3]
        .messages
        .iter()
        .map(Vec::as_slice)
        .eq(frames.iter().copied()));
    let facts = std::str::from_utf8(&gated[3].output).unwrap();
    assert!(facts.contains("lookup") && facts.contains("Paris"));
    assert!(!gated[3].unread);
    let plain = socket_pieces(Door::Realtime, 0, &pieces);
    for (actual, frame) in plain.iter().zip(frames) {
        assert_eq!(actual.messages.len(), 1);
        assert_eq!(actual.messages[0].as_slice(), *frame);
        assert!(actual.output.is_empty() && !actual.unread);
    }
}

#[test]
fn socket_hidden_transcript_is_screened_with_turn_completion() {
    use busbar_plugin_abi::plane as p;
    let server = p::FROM_UPSTREAM;
    let text = p::P_TEXT | p::P_FIN;
    let deliveries = socket_pieces(Door::Gemini, p::RQ_OUTPUT, &[
        (server, text, br#"{"serverContent":{"modelTurn":{"parts":[{"inlineData":{"mimeType":"audio/pcm;rate=24000","data":"AAA="}}]}}}"#),
        (server, text, br#"{"serverContent":{"outputTranscription":{"text":"sec"}}}"#),
        (server, text, br#"{"serverContent":{"outputTranscription":{"text":"ret"},"turnComplete":true}}"#),
    ]);
    assert!(deliveries[0].unread);
    assert_eq!(deliveries[0].messages.len(), 1);
    assert!(deliveries[1].messages.is_empty());
    assert!(std::str::from_utf8(&deliveries[2].output)
        .unwrap()
        .contains("secret"));
    assert_eq!(deliveries[2].messages.len(), 1);
    let visible: serde_json::Value = serde_json::from_slice(&deliveries[2].messages[0]).unwrap();
    assert_eq!(
        visible,
        serde_json::json!({"serverContent":{"turnComplete":true}})
    );
}

#[test]
fn mirrored_and_native_sockets_only_deliver_matching_complete_text() {
    use busbar_plugin_abi::plane as p;
    let up = p::FROM_UPSTREAM;
    let fin = p::P_TEXT | p::P_FIN;
    for door in [Door::Realtime, Door::Sideband] {
        let first = br#"{"type":"response.output_text.delta","item_id":"i","delta":"secret"}"#;
        let done = br#"{"type":"response.output_item.done","item":{"type":"message","id":"i","role":"assistant","content":[{"type":"output_text","text":"secret"}]}}"#;
        let delivery = socket_pieces(
            door,
            p::RQ_OUTPUT,
            &[
                (up, p::P_TEXT, &first[..19]),
                (up, fin, &first[19..]),
                (up, fin, done),
            ],
        );
        assert!(delivery[..2]
            .iter()
            .all(|d| d.messages.is_empty() && d.output.is_empty()));
        assert_eq!(delivery[2].messages, vec![first.to_vec(), done.to_vec()]);
        assert!(std::str::from_utf8(&delivery[2].output)
            .unwrap()
            .contains("secret"));
        let blocked = socket_pieces(
            door,
            p::RQ_OUTPUT,
            &[
                (
                    up,
                    fin,
                    br#"{"type":"response.output_text.delta","item_id":"i","delta":"undisclosed"}"#,
                ),
                (up, fin, done),
                (up, fin, done),
            ],
        );
        assert!(blocked[0].messages.is_empty());
        assert!(blocked[1].finish);
        assert!(!std::str::from_utf8(&blocked[1].messages.concat())
            .unwrap()
            .contains("undisclosed"));
        assert!(blocked[2].messages.is_empty());
    }
}

#[test]
fn carrier_screens_the_transcript_at_a_playback_checkpoint() {
    use busbar_plugin_abi::plane as p;
    let fin = p::P_TEXT | p::P_FIN;
    let deliveries = socket_pieces(Door::Twilio,p::RQ_OUTPUT,&[
        (p::FROM_UPSTREAM,fin,br#"{"type":"session.created","session":{"id":"s"}}"#),
        (p::FROM_CLIENT,fin,br#"{"event":"start","start":{"streamSid":"MZ1","callSid":"CA1","mediaFormat":{"encoding":"audio/x-mulaw","sampleRate":8000,"channels":1}}}"#),
        (p::FROM_UPSTREAM,fin,br#"{"type":"response.output_audio.delta","item_id":"i","delta":"AAA="}"#),
        (p::FROM_UPSTREAM,fin,br#"{"type":"response.output_item.done","item":{"id":"i","type":"message","content":[{"type":"audio","transcript":"sensitive"}]}}"#),
    ]);
    assert!(deliveries[0].messages.is_empty() && !deliveries[0].finish);
    assert!(deliveries[2].unread);
    assert!(deliveries[2]
        .messages
        .iter()
        .any(|m| serde_json::from_slice::<serde_json::Value>(m).unwrap()["event"] == "media"));
    assert!(std::str::from_utf8(&deliveries[3].output)
        .unwrap()
        .contains("sensitive"));
    let checkpoint: serde_json::Value = serde_json::from_slice(&deliveries[3].messages[0]).unwrap();
    assert_eq!(
        checkpoint,
        serde_json::json!({"event":"mark","streamSid":"MZ1","mark":{"name":"1:2"}})
    );
}

/// A gated call carried to Gemini Live is screened in the far end's dialect: its audio reaches the
/// carrier as media, and the turn's transcript is stated at a playback checkpoint the carrier echoes.
#[test]
fn carrier_bridged_to_live_screens_the_turn_transcript_at_a_playback_checkpoint() {
    use busbar_plugin_abi::plane as p;
    let fin = p::P_TEXT | p::P_FIN;
    // 100 ms of 24 kHz PCM silence, enough to leave the downlink filter as 8 kHz media.
    let audio = format!(
        r#"{{"serverContent":{{"modelTurn":{{"parts":[{{"inlineData":{{"mimeType":"audio/pcm;rate=24000","data":"{}"}}}}]}}}}}}"#,
        "A".repeat(6400)
    );
    let deliveries = socket_pieces_to(Door::Twilio, "gemini_live", p::RQ_OUTPUT, &[
        (p::FROM_CLIENT, fin, br#"{"event":"start","start":{"streamSid":"MZ1","callSid":"CA1","mediaFormat":{"encoding":"audio/x-mulaw","sampleRate":8000,"channels":1}}}"#),
        (p::FROM_UPSTREAM, fin, br#"{"setupComplete":{}}"#),
        (p::FROM_UPSTREAM, fin, audio.as_bytes()),
        (p::FROM_UPSTREAM, fin, br#"{"serverContent":{"outputTranscription":{"text":"sensitive"},"turnComplete":true}}"#),
    ]);
    assert!(deliveries.iter().all(|d| !d.finish));
    let events = |d: &Delivery| -> Vec<serde_json::Value> {
        d.messages
            .iter()
            .map(|m| serde_json::from_slice(m).unwrap())
            .collect()
    };
    assert!(deliveries[..2].iter().all(|d| d.messages.is_empty()));
    assert!(deliveries[2].unread);
    assert!(events(&deliveries[2])
        .iter()
        .any(|e| e["event"] == "media" && e["streamSid"] == "MZ1"));
    assert!(std::str::from_utf8(&deliveries[3].output)
        .unwrap()
        .contains("sensitive"));
    let checkpoint = events(&deliveries[3]);
    assert_eq!(checkpoint.len(), 1, "{checkpoint:?}");
    assert_eq!(checkpoint[0]["event"], "mark");
    assert_eq!(checkpoint[0]["streamSid"], "MZ1");
}

#[test]
fn socket_blocks_a_missing_transcript_and_unreadable_output() {
    use busbar_plugin_abi::plane as p;
    let up = p::FROM_UPSTREAM;
    let fin = p::P_TEXT | p::P_FIN;
    let audio = br#"{"serverContent":{"modelTurn":{"parts":[{"inlineData":{"mimeType":"audio/pcm;rate=24000","data":"AAA="}}]}}}"#;
    let end = br#"{"serverContent":{"turnComplete":true}}"#;
    for boundary in [(up, fin, end.as_slice()), (up, p::P_END, b"".as_slice())] {
        let d = socket_pieces(
            Door::Gemini,
            p::RQ_OUTPUT,
            &[(up, fin, audio), boundary, (up, fin, audio)],
        );
        assert!(d[0].unread && !d[0].messages.is_empty());
        assert!(d[1].finish);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&d[1].messages[0]).unwrap(),
            serde_json::json!({"goAway":{"timeLeft":"0s"}})
        );
        assert!(d[2].messages.is_empty());
    }
    for bytes in [
        br#"{"serverContent":{"modelTurn":{"parts":[{"text":"read","future":"unread"}]}}}"#
            .as_slice(),
        br#"{"toolCall":{"functionCalls":[{"id":"a","name":"one","name":"two","args":{}}]}}"#,
        br#"{"serverContent":{"outputTranscription":{"text":false}}}"#,
    ] {
        let d = socket_pieces(Door::Gemini, p::RQ_OUTPUT, &[(up, fin, bytes)]);
        assert!(d[0].finish && !d[0].unread);
        assert!(!d[0].messages.iter().any(|m| m == bytes));
    }
}

#[test]
fn requested_transcripts_wait_for_the_gate_and_policy_ending_drops_pending_items() {
    use busbar_plugin_abi::plane as p;
    let fin = p::P_TEXT | p::P_FIN;
    let up = p::FROM_UPSTREAM;
    let d = socket_pieces(
        Door::Gemini,
        p::RQ_OUTPUT,
        &[
            (p::FROM_CLIENT, p::P_TEXT, br#"{"setup":{"outputAudio"#),
            (p::FROM_CLIENT, fin, br#"Transcription":{}}}"#),
            (
                up,
                fin,
                br#"{"serverContent":{"outputTranscription":{"text":"blue "}}}"#,
            ),
            (
                up,
                fin,
                br#"{"serverContent":{"outputTranscription":{"text":"sky"},"turnComplete":true}}"#,
            ),
        ],
    );
    assert!(d[..3].iter().all(|d| d.messages.is_empty()));
    assert!(std::str::from_utf8(&d[3].output)
        .unwrap()
        .contains("blue sky"));
    assert_eq!(d[3].messages.len(), 3);
    let ending = [p::END_POLICY_BLOCKED.to_le_bytes(), 0u32.to_le_bytes()].concat();
    let delta = br#"{"type":"response.output_text.delta","item_id":"i","delta":"private"}"#;
    let d = socket_pieces(
        Door::Realtime,
        p::RQ_OUTPUT,
        &[
            (up, fin, delta),
            (p::FROM_CORE, p::P_ENDING, &ending),
            (up, fin, delta),
            (p::FROM_CORE, p::P_ENDING, &ending),
        ],
    );
    assert!(d[0].messages.is_empty() && d[1].finish);
    let error: serde_json::Value = serde_json::from_slice(&d[1].messages[0]).unwrap();
    assert_eq!(error["error"]["code"], "policy_blocked");
    let facts = std::str::from_utf8(&d[1].output).unwrap();
    assert!(facts.contains("policy_blocked") && !facts.contains("private"));
    assert!(d[2..]
        .iter()
        .all(|d| d.messages.is_empty() && !d.finish && d.output.is_empty()));
}

#[test]
fn conversation_echoes_and_input_transcriptions_have_separate_boundaries() {
    use busbar_plugin_abi::plane as p;
    let fin = p::P_TEXT | p::P_FIN;
    let up = p::FROM_UPSTREAM;
    let echo = br#"{"type":"conversation.item.created","item":{"id":"user","type":"message","role":"user","content":[{"type":"input_audio","transcript":null}]}}"#;
    let result = br#"{"type":"conversation.item.created","item":{"id":"r","type":"function_call_output","call_id":"c","output":"forecast"}}"#;
    let delta = br#"{"type":"conversation.item.input_audio_transcription.delta","item_id":"user","delta":"rain"}"#;
    let done = br#"{"type":"conversation.item.input_audio_transcription.completed","item_id":"user","transcript":"rain today"}"#;
    let d = socket_pieces(
        Door::Realtime,
        p::RQ_OUTPUT,
        &[
            (up, fin, echo.as_slice()),
            (up, fin, result),
            (up, fin, delta),
            (up, fin, done),
        ],
    );
    assert_eq!(d[0].messages, [echo.to_vec()]);
    assert_eq!(d[1].messages, [result.to_vec()]);
    assert!(std::str::from_utf8(&d[1].output)
        .unwrap()
        .contains("forecast"));
    assert!(d[2].messages.is_empty() && d[2].output.is_empty());
    assert_eq!(d[3].messages, [delta.to_vec(), done.to_vec()]);
    assert!(std::str::from_utf8(&d[3].output)
        .unwrap()
        .contains("rain today"));
}

#[test]
fn a_coalesced_live_turn_screens_complete_parts_and_structured_arguments() {
    use busbar_plugin_abi::plane as p;
    let fin = p::P_TEXT | p::P_FIN;
    let up = p::FROM_UPSTREAM;
    let d = socket_pieces(Door::Gemini, p::RQ_OUTPUT, &[
        (up, fin, br#"{"serverContent":{"modelTurn":{"parts":[{"thought":true,"text":"plan"},{"text":"hel"}]}}}"#),
        (up, fin, br#"{"serverContent":{"turnComplete":true,"modelTurn":{"parts":[{"text":"lo"}]},"interrupted":true},"toolCall":{"functionCalls":[{"name":"lookup","args":{"nested":{"key":"\u0063ity"},"count":123456789012345678901234}}]}}"#),
    ]);
    assert!(d[0].messages.is_empty() && d[0].output.is_empty());
    assert!(!d[1].finish);
    let records: Vec<serde_json::Value> = d[1]
        .output
        .split(|b| *b == 0x1e)
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_slice(line).unwrap())
        .collect();
    let function = records
        .iter()
        .find(|v| v["kind"] == "function_call")
        .unwrap();
    assert_eq!(function["arguments"]["nested"]["key"], "city");
    assert_eq!(
        function["arguments"]["count"].to_string(),
        "123456789012345678901234"
    );
    for word in ["plan", "hello", "city"] {
        assert!(records.iter().any(|v| v["text"] == word));
    }
    assert_eq!(d[1].messages.len(), 6);
}

#[test]
fn an_unknown_sibling_on_an_otherwise_recognized_event_closes_the_socket() {
    use busbar_plugin_abi::plane as p;
    for frame in [
        br#"{"type":"session.updated","session":{},"unexpected":{"name":"unread"}}"#.as_slice(),
        br#"{"type":"response.created","response":{"output":[{"id":"i","type":"message","content":[{"type":"output_text","text":"unread"}]}]}}"#,
    ] {
        let d = socket_pieces(Door::Realtime, p::RQ_OUTPUT, &[(p::FROM_UPSTREAM, p::P_TEXT | p::P_FIN, frame)]);
        assert!(d[0].finish);
        assert!(!std::str::from_utf8(&d[0].messages.concat()).unwrap().contains("unread"));
    }
}

#[test]
fn complete_arguments_release_the_named_call_and_malformed_arguments_refuse_it() {
    use busbar_plugin_abi::plane as p;
    let fin = p::P_TEXT | p::P_FIN;
    let up = p::FROM_UPSTREAM;
    let delta = br#"{"type":"response.function_call_arguments.delta","item_id":"i","call_id":"c","delta":"{"}"#;
    for (args, expected) in [("{}", true), ("{unfinished", false)] {
        let done = serde_json::to_vec(&serde_json::json!({
            "type":"response.function_call_arguments.done","item_id":"i","call_id":"c","name":"lookup","arguments":args
        })).unwrap();
        let d = socket_pieces(
            Door::Realtime,
            p::RQ_OUTPUT,
            &[(up, fin, delta), (up, fin, done.as_slice())],
        );
        assert!(d[0].messages.is_empty() && d[0].output.is_empty());
        if expected {
            assert_eq!(d[1].messages, [delta.to_vec(), done]);
            let fact: serde_json::Value = serde_json::from_slice(&d[1].output[1..]).unwrap();
            assert_eq!(
                fact,
                serde_json::json!({"kind":"function_call","name":"lookup","arguments":{}})
            );
        } else {
            assert!(d[1].finish);
            assert!(!std::str::from_utf8(&d[1].messages.concat())
                .unwrap()
                .contains("unfinished"));
        }
    }
}

#[test]
fn completing_one_response_keeps_another_responses_partial_item_private() {
    use busbar_plugin_abi::plane as p;
    let fin = p::P_TEXT | p::P_FIN;
    let up = p::FROM_UPSTREAM;
    let delta = br#"{"type":"response.output_text.delta","response_id":"b","item_id":"i","delta":"private"}"#;
    let a = br#"{"type":"response.done","response":{"id":"a","output":[]}}"#;
    let b = br#"{"type":"response.done","response":{"id":"b","output":[{"type":"message","id":"i","content":[{"type":"output_text","text":"private answer"}]}]}}"#;
    let d = socket_pieces(
        Door::Realtime,
        p::RQ_OUTPUT,
        &[(up, fin, delta), (up, fin, a), (up, fin, b)],
    );
    assert!(d[0].messages.is_empty());
    assert_eq!(d[1].messages, [a.to_vec()]);
    assert!(!std::str::from_utf8(&d[1].output)
        .unwrap()
        .contains("private"));
    assert_eq!(d[2].messages, [delta.to_vec(), b.to_vec()]);
    assert!(std::str::from_utf8(&d[2].output)
        .unwrap()
        .contains("private answer"));
}

#[test]
fn live_setup_must_name_the_admitted_entry_or_the_session_is_refused_before_the_first_fee() {
    use busbar_plugin_abi::{
        fail::refused,
        plane as p,
        records::{tag as gt, Reply, U32Rec, Writer},
    };
    use busbar_plugin_test::{PlaneOut, PortError, TargetIn};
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
    let named =
        |name: &str| serde_json::to_vec(&serde_json::json!({"setup":{"model":name}})).unwrap();
    // `None` opens the admitted model; a rejected setup is the session's REFUSED answer, so core
    // ends the committed session refused in its words (close 1008 with the reason), not 1011.
    let cases: [(Vec<u8>, Option<u32>); 6] = [
        (named("local"), None),
        (named("models/wire"), None),
        (named("unknown"), Some(refused::R_NOT_FOUND)),
        (named("models/another"), Some(refused::R_DENIED)),
        (named(""), Some(refused::R_INVALID)),
        (b"not a Live message".to_vec(), Some(refused::R_INVALID)),
    ];
    for flags in [0, p::RQ_OUTPUT] {
        for (frame, refusal) in &cases {
            let valid = refusal.is_none();
            let mut req = case(Door::Gemini, "/v1/realtime/gemini/rtc_s", &[], 101);
            req.req.flags = flags;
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
            let mut to_caller = 0;
            let result = port.piece(
                &mut session,
                p::FROM_CLIENT,
                0,
                p::P_TEXT | p::P_FIN,
                frame,
                &mut |o| match o {
                    PlaneOut::Usage {
                        class: busbar_plane_streams::plane::PER_SESSION,
                        amount,
                        ..
                    } => fee += amount,
                    PlaneOut::UpMsg { bytes, .. } => {
                        frames.push(serde_json::from_slice::<serde_json::Value>(bytes).unwrap())
                    }
                    PlaneOut::Msg { .. } => to_caller += 1,
                    PlaneOut::Finish => finished = true,
                    _ => {}
                },
            );
            match refusal {
                None => {
                    result.expect("setup opens the admitted model");
                    assert_eq!(frames.len(), 1);
                    assert_eq!(frames[0]["setup"]["model"], "models/wire");
                }
                Some(expected) => {
                    assert!(
                        matches!(&result, Err(PortError::Refused { code, .. }) if code == expected),
                        "flags {flags}: a rejected setup is REFUSED with {expected}, got {result:?}"
                    );
                    assert!(frames.is_empty(), "nothing reaches the far end");
                    assert_eq!(to_caller, 0, "no goAway: core writes the close");
                    assert!(!finished, "core ends the refused session, not the plane");
                }
            }
            assert_eq!(fee, u64::from(valid));
            // A refused session is over: a later frame reaches neither end.
            if !valid {
                let mut later = 0;
                port.piece(
                    &mut session,
                    p::FROM_CLIENT,
                    0,
                    p::P_TEXT | p::P_FIN,
                    &named("local"),
                    &mut |o| {
                        if matches!(o, PlaneOut::UpMsg { .. } | PlaneOut::Msg { .. }) {
                            later += 1;
                        }
                    },
                )
                .expect("ended session ignores the caller");
                assert_eq!(later, 0);
            }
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
}

#[test]
fn published_models_and_doors_open_together() {
    let h = Harness::admit(&PLUGIN, FakeNeeds::new()).expect("admit");
    let settings =
        include_bytes!("../../plane-streams/tests/fixtures/streams-model-selection.json");
    let port = h
        .open_plane("streams", settings)
        .expect("open the canonical example with both providers");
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

/// What one translated piece wrote, in order, as readable labels with any JSON frame.
macro_rules! translated_piece {
    ($port:expr, $session:expr, $from:expr, $flags:expr, $bytes:expr $(,)?) => {{
        use busbar_plugin_test::PlaneOut;
        let mut seen: Vec<(String, serde_json::Value)> = Vec::new();
        let json = |b: &[u8]| serde_json::from_slice(b).unwrap_or(serde_json::Value::Null);
        $port
            .piece($session, $from, 0, $flags, $bytes, &mut |out| match out {
                PlaneOut::Respond { status } => {
                    seen.push((format!("respond {status}"), serde_json::Value::Null))
                }
                PlaneOut::Msg { bytes, .. } => seen.push(("caller".into(), json(bytes))),
                PlaneOut::UpMsg { bytes, .. } => seen.push(("far".into(), json(bytes))),
                PlaneOut::Fact(key, value) => {
                    seen.push((format!("fact {key:#x} {value:?}"), serde_json::Value::Null))
                }
                PlaneOut::WakeAt(_) => seen.push(("wake".into(), serde_json::Value::Null)),
                PlaneOut::Finish => seen.push(("finish".into(), serde_json::Value::Null)),
                _ => {}
            })
            .expect("piece");
        seen
    }};
}

/// An OpenAI Realtime caller selecting a Gemini Live entry is bridged: the 101 answer carries
/// `session.created` after the 101 and the translation facts, the configure timer is armed, the
/// caller's `session.update` becomes the Live `setup`, `setupComplete` becomes `session.updated`, and
/// the model's turn is synthesized as an OpenAI response.
#[test]
fn a_realtime_caller_is_bridged_to_a_live_member_through_the_event_ir() {
    use busbar_plugin_abi::plane as p;
    use busbar_plugin_abi::records::{tag as gt, Reply, U32Rec, Writer};
    use busbar_plugin_test::{PlaneOut, TargetIn};

    let harness = Harness::admit(&PLUGIN, FakeNeeds::new()).expect("admit");
    let port = harness.open_plane("bridge", SETTINGS).expect("open");
    let mut input = case(Door::Realtime, "/v1/realtime", &[], 101);
    input.req.query = "model=live";
    let mut session = port.request(&input.req, b"", &mut |_| {}).expect("request");
    let target = TargetIn {
        attempt: 0,
        flags: 0,
        dialect: "gemini_live",
        model: "gemini-live",
        base_path: "",
        upstream: "live",
        provider: "g",
        params: &[],
        admission: &[],
    };
    let mut path = String::new();
    port.upstream(&mut session, &target, &mut |out| {
        if let PlaneOut::UpPath(dialled) = out {
            path = dialled.to_owned();
        }
    })
    .expect("a Live member is dialled for the realtime door");
    assert!(
        path.contains("BidiGenerateContent"),
        "the far end is dialled on the Live socket: {path}"
    );

    let mut head = Reply::new();
    head.put_pod(gt::H_STATUS, &U32Rec { value: 101, _r: 0 })
        .unwrap();
    let opened = translated_piece!(
        port,
        &mut session,
        p::FROM_UPSTREAM,
        p::P_HEAD,
        head.as_bytes()
    );
    let labels: Vec<&str> = opened.iter().map(|(label, _)| label.as_str()).collect();
    let respond = labels
        .iter()
        .position(|l| *l == "respond 101")
        .expect("101");
    let created = labels
        .iter()
        .position(|l| *l == "caller")
        .expect("session.created");
    assert!(
        respond < created,
        "MSG items follow RESPOND(101): {labels:?}"
    );
    assert_eq!(opened[created].1["type"], "session.created");
    assert!(
        labels.contains(&"fact 0x20c Text(\"openai_realtime\")"),
        "{labels:?}"
    );
    assert!(
        labels.contains(&"fact 0x20d Text(\"gemini_live\")"),
        "{labels:?}"
    );
    assert!(
        labels.contains(&"wake"),
        "the configure timer is armed: {labels:?}"
    );
    assert!(
        !labels.contains(&"far"),
        "nothing reaches the member before configure"
    );

    let update = br#"{"type":"session.update","event_id":"e1","session":{"type":"realtime","instructions":"hi"}}"#;
    let configured = translated_piece!(port, &mut session, p::FROM_CLIENT, p::P_TEXT, update);
    let setup: Vec<_> = configured.iter().filter(|(l, _)| l == "far").collect();
    assert_eq!(setup.len(), 1, "one setup: {configured:?}");
    assert_eq!(setup[0].1["setup"]["model"], "models/gemini-live");

    let ready = translated_piece!(
        port,
        &mut session,
        p::FROM_UPSTREAM,
        p::P_TEXT,
        br#"{"setupComplete":{}}"#,
    );
    assert!(
        ready
            .iter()
            .any(|(l, v)| l == "caller" && v["type"] == "session.updated"),
        "{ready:?}"
    );

    let turn = translated_piece!(
        port,
        &mut session,
        p::FROM_UPSTREAM,
        p::P_TEXT,
        br#"{"serverContent":{"modelTurn":{"role":"model","parts":[{"text":"hello"}]}}}"#,
    );
    let kinds: Vec<&str> = turn
        .iter()
        .filter(|(l, _)| l == "caller")
        .filter_map(|(_, v)| v["type"].as_str())
        .collect();
    assert_eq!(
        kinds,
        [
            "response.created",
            "conversation.item.added",
            "response.output_item.added",
            "response.content_part.added",
            "response.output_text.delta",
        ]
    );
    let done = translated_piece!(
        port,
        &mut session,
        p::FROM_UPSTREAM,
        p::P_TEXT,
        br#"{"serverContent":{"turnComplete":true}}"#,
    );
    assert_eq!(
        done.iter()
            .filter(|(l, v)| l == "caller" && v["type"] == "response.done")
            .count(),
        1,
        "{done:?}"
    );
    port.end(session, &mut |_| {}).expect("end");
}

/// A gated session (RQ_OUTPUT) screens far frames in the caller's own dialect, so it is never
/// bridged: the attempt on a Live member is refused before any dial.
#[test]
fn a_gated_realtime_session_is_not_bridged() {
    use busbar_plugin_abi::fail::refused;
    use busbar_plugin_abi::plane as p;
    use busbar_plugin_test::{PortError, TargetIn};

    let harness = Harness::admit(&PLUGIN, FakeNeeds::new()).expect("admit");
    let port = harness.open_plane("bridge-gated", SETTINGS).expect("open");
    let mut input = case(Door::Realtime, "/v1/realtime", &[], 101);
    input.req.query = "model=live";
    input.req.flags = p::RQ_OUTPUT;
    let mut session = port.request(&input.req, b"", &mut |_| {}).expect("request");
    let target = TargetIn {
        attempt: 0,
        flags: 0,
        dialect: "gemini_live",
        model: "gemini-live",
        base_path: "",
        upstream: "live",
        provider: "g",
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

/// The Live door whose entry is an OpenAI Realtime member: the settings of the bridged tests.
const LIVE_ON_REALTIME: &[u8] =
    br#"{"public_url":"https://gw.example","models":{"realtime":{"provider":"rt"},"live":{"provider":"g","upstream_model":"gemini-live"}},
    "doors":{"realtime":"realtime","twilio":"realtime","sdp":"realtime","gemini":"realtime"}}"#;

/// A Live caller whose entry is an OpenAI Realtime member, dialled and accepted: the session and
/// what the 101 answer wrote.
macro_rules! live_on_realtime {
    ($port:expr) => {{
        let port = &$port;
        use busbar_plugin_abi::plane as p;
        use busbar_plugin_abi::records::{tag as gt, Reply, U32Rec, Writer};
        use busbar_plugin_test::{PlaneOut, TargetIn};
        let input = case(Door::Gemini, "/v1/realtime/gemini/rtc_a", &[], 101);
        let mut session = port.request(&input.req, b"", &mut |_| {}).expect("request");
        let target = TargetIn {
            attempt: 0,
            flags: 0,
            dialect: "openai_realtime",
            model: "realtime",
            base_path: "",
            upstream: "voice",
            provider: "rt",
            params: &[],
            admission: &[],
        };
        let mut path = String::new();
        port.upstream(&mut session, &target, &mut |out| {
            if let PlaneOut::UpPath(dialled) = out {
                path = dialled.to_owned();
            }
        })
        .expect("a Realtime member is dialled for the Live door");
        assert_eq!(path, "/v1/realtime?model=realtime", "the Realtime socket");
        let mut head = Reply::new();
        head.put_pod(gt::H_STATUS, &U32Rec { value: 101, _r: 0 })
            .unwrap();
        let opened = translated_piece!(
            port,
            &mut session,
            p::FROM_UPSTREAM,
            p::P_HEAD,
            head.as_bytes()
        );
        (session, opened)
    }};
}

/// A Live caller selecting an OpenAI Realtime entry is bridged through the event IR: the 101
/// answer carries the translation facts and nothing for the caller (Live speaks after `setup`),
/// the member's `session.created` is swallowed, the caller's `setup` becomes one
/// `session.update`, and the member's `session.updated` is the caller's `setupComplete`.
#[test]
fn a_live_caller_is_bridged_to_a_realtime_member_through_the_event_ir() {
    use busbar_plugin_abi::plane as p;
    let harness = Harness::admit(&PLUGIN, FakeNeeds::new()).expect("admit");
    let port = harness
        .open_plane("live-bridge", LIVE_ON_REALTIME)
        .expect("open");
    let (mut session, opened) = live_on_realtime!(port);
    let labels: Vec<&str> = opened.iter().map(|(label, _)| label.as_str()).collect();
    assert!(labels.contains(&"respond 101"), "{labels:?}");
    assert!(
        labels.contains(&"fact 0x20c Text(\"gemini_live\")"),
        "{labels:?}"
    );
    assert!(
        labels.contains(&"fact 0x20d Text(\"openai_realtime\")"),
        "{labels:?}"
    );
    assert!(
        !labels.contains(&"caller") && !labels.contains(&"far"),
        "nothing is said before the caller's setup: {labels:?}"
    );

    let created = translated_piece!(
        port,
        &mut session,
        p::FROM_UPSTREAM,
        p::P_TEXT,
        br#"{"type":"session.created","event_id":"e0","session":{"type":"realtime"}}"#
    );
    assert!(
        !created.iter().any(|(l, _)| l == "caller"),
        "the member's session.created is swallowed: {created:?}"
    );
    let configured = translated_piece!(
        port,
        &mut session,
        p::FROM_CLIENT,
        p::P_TEXT,
        br#"{"setup":{"model":"models/realtime"}}"#
    );
    let far: Vec<_> = configured.iter().filter(|(l, _)| l == "far").collect();
    assert_eq!(far.len(), 1, "one session.update: {configured:?}");
    assert_eq!(far[0].1["type"], "session.update");
    let ready = translated_piece!(
        port,
        &mut session,
        p::FROM_UPSTREAM,
        p::P_TEXT,
        br#"{"type":"session.updated","event_id":"e1","session":{"type":"realtime"}}"#
    );
    let caller: Vec<_> = ready.iter().filter(|(l, _)| l == "caller").collect();
    assert_eq!(caller.len(), 1, "{ready:?}");
    assert_eq!(caller[0].1, serde_json::json!({"setupComplete":{}}));
    port.end(session, &mut |_| {}).expect("end");
}

/// STREAMS-P2-PLANE-REFUSE on the bridge: the member is dialled before the Live caller's `setup`
/// names a model, so a `setup.model` naming no entry on the door is the session's REFUSED answer
/// (R_NOT_FOUND) before anything reaches the member, as on the native Live door: no goAway (core
/// writes the close), no session fee.
#[test]
fn a_bridged_live_setup_naming_another_model_is_refused_with_no_session_fee() {
    use busbar_plugin_abi::{fail::refused, plane as p};
    use busbar_plugin_test::{PlaneOut, PortError};
    let harness = Harness::admit(&PLUGIN, FakeNeeds::new()).expect("admit");
    let port = harness
        .open_plane("live-bridge-model", LIVE_ON_REALTIME)
        .expect("open");
    let (mut session, _) = live_on_realtime!(port);
    let mut fee = 0;
    let mut far = 0;
    let mut to_caller = 0;
    let mut finished = false;
    let result = port.piece(
        &mut session,
        p::FROM_CLIENT,
        0,
        p::P_TEXT,
        br#"{"setup":{"model":"models/another"}}"#,
        &mut |o| match o {
            PlaneOut::Usage {
                class: busbar_plane_streams::plane::PER_SESSION,
                amount,
                ..
            } => fee += amount,
            PlaneOut::UpMsg { .. } => far += 1,
            PlaneOut::Msg { .. } => to_caller += 1,
            PlaneOut::Finish => finished = true,
            _ => {}
        },
    );
    assert!(
        matches!(&result, Err(PortError::Refused { code, .. }) if *code == refused::R_NOT_FOUND),
        "{result:?}"
    );
    assert_eq!(far, 0, "nothing reaches the member");
    assert_eq!(to_caller, 0, "no goAway: core writes the close");
    assert!(!finished, "core ends the refused session, not the plane");
    assert_eq!(fee, 0, "no session fee for a refused setup");
    port.end(session, &mut |o| {
        if let PlaneOut::Usage {
            class: busbar_plane_streams::plane::PER_SESSION,
            amount,
            ..
        } = o
        {
            assert_eq!(amount, 0);
        }
    })
    .expect("settle");
}

/// The plane's own diagnostics reach core's log on a linked image. A Twilio carrier bridged to a
/// Live member raises 7111 when the member refuses the setup and 7117 when the carrier's audio
/// overruns what the bridge may hold before setup. Both are raised inside a piece, under the
/// plane's log bridge, where core's log sink cannot write them (`tracing` dispatches nothing from
/// inside a subscriber's event): the piece holds them and they reach core's log, once each, after
/// it returns.
#[test]
fn a_linked_image_logs_its_own_bridge_diagnostics_to_core() {
    use busbar_plugin_abi::plane as p;
    use busbar_plugin_abi::records::{tag, Reply, U32Rec, Writer};
    use busbar_plugin_test::TargetIn;

    let start = br#"{"event":"start","start":{"streamSid":"MZ1","callSid":"CA1","mediaFormat":{"encoding":"audio/x-mulaw","sampleRate":8000,"channels":1}}}"#;
    // 12 bytes of µ-law: more than the 1 ms (8 bytes) the bridge may hold before setup.
    let media = br#"{"event":"media","streamSid":"MZ1","media":{"payload":"AAAAAAAAAAAAAAAA"}}"#;
    let refusal = br#"{"error":{"message":"bad setup"}}"#;
    for (number, from, frame) in [
        ("-7111", p::FROM_UPSTREAM, &refusal[..]),
        ("-7117", p::FROM_CLIENT, &media[..]),
    ] {
        let harness = Harness::admit(&PLUGIN, FakeNeeds::new()).expect("admit streaming");
        let mut settings: serde_json::Value = serde_json::from_slice(SETTINGS).unwrap();
        settings["doors"]["twilio"] = "live".into();
        settings["bridge"] = serde_json::json!({"held_audio_ms": 1});
        let port = harness
            .open_plane("diagnostics", &serde_json::to_vec(&settings).unwrap())
            .expect("open streaming");
        let input = case(Door::Twilio, "/twilio/call", &[], 101);
        let mut session = port.request(&input.req, b"", &mut |_| {}).expect("request");
        let target = TargetIn {
            attempt: 0,
            flags: 0,
            dialect: "gemini_live",
            model: "gemini-live",
            base_path: "",
            upstream: "live",
            provider: "g",
            params: &[],
            admission: &[],
        };
        port.upstream(&mut session, &target, &mut |_| {})
            .expect("dial the Live member");
        let mut head = Reply::new();
        head.put_pod(tag::H_STATUS, &U32Rec { value: 101, _r: 0 })
            .unwrap();
        port.piece(
            &mut session,
            p::FROM_UPSTREAM,
            0,
            p::P_HEAD,
            head.as_bytes(),
            &mut |_| {},
        )
        .expect("the member accepts the socket");
        port.piece(
            &mut session,
            p::FROM_CLIENT,
            0,
            p::P_TEXT,
            start,
            &mut |_| {},
        )
        .expect("start the carrier");
        // The piece may end the session or refuse the frame; what it logged is the point here.
        let ended = port.piece(&mut session, from, 0, p::P_TEXT, frame, &mut |_| {});
        let logs = harness.logs();
        assert_eq!(
            logs.iter()
                .filter(|line| line.code.ends_with(number))
                .count(),
            1,
            "{number} reaches core's log once ({ended:?}): {logs:?}"
        );
        assert!(
            harness.undeclared().is_empty(),
            "{number} is declared in the plugin namespace"
        );
    }
}

#[test]
fn the_plane_states_its_member_sets_and_the_words_it_names_them_by() {
    let harness = match Harness::admit(&PLUGIN, FakeNeeds::new()) {
        Ok(harness) => harness,
        Err(refusal) => panic!("the image was refused at admission: {refusal:?}"),
    };
    let described = harness
        .registry()
        .described(harness.identity())
        .expect("the admitted image has a describe");
    let groups: Vec<&str> = described
        .paths(busbar_plugin_abi::plane::tag::D_GROUP_PATH)
        .collect();
    assert_eq!(groups, ["/pools/*"]);
    let words: Vec<(String, String)> = described
        .items
        .iter()
        .filter(|(t, _)| *t == 0x01B6)
        .map(|(_, bytes)| {
            let (mut slot, mut word) = (String::new(), String::new());
            for rec in busbar_plugin_abi::records::Records::new(&bytes[..]).flatten() {
                let text = String::from_utf8(rec.body.to_vec()).expect("text");
                if rec.tag == 0x01B7 {
                    slot = text;
                } else if rec.tag == 0x01B8 {
                    word = text;
                }
            }
            (slot, word)
        })
        .collect();
    let want: Vec<(String, String)> = [
        ("member_set_label", "pool"),
        ("member_label", "model"),
        ("noun.member_set", "pool"),
        ("noun.member_sets", "pools"),
        ("noun.member", "model"),
        ("noun.members", "models"),
    ]
    .iter()
    .map(|(a, b)| (a.to_string(), b.to_string()))
    .collect();
    assert_eq!(words, want);
}
