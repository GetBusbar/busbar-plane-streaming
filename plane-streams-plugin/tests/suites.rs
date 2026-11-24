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
    br#"{"public_url":"https://gw.example","models":{"realtime":{"provider":"rt"}},
    "session":{"model":"realtime"}}"#;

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

#[test]
fn a_placed_sdp_call_schedules_and_handles_the_configured_deadline_once() {
    use busbar_plugin_abi::plane as p;
    use busbar_plugin_abi::records::{tag as gt, Reply, U32Rec, Writer};
    use busbar_plugin_test::PlaneOut;

    const SETTINGS_WITH_DEADLINE: &[u8] =
        br#"{"public_url":"https://gw.example","models":{"realtime":{"provider":"rt"}},
        "session":{"model":"realtime"},"session_max_secs":3}"#;
    const CLIENT_EXCHANGE: u32 = 1;
    const PROVIDER_HTTP_EXCHANGE: u32 = 1;

    for stream in [None, Some(7u64)] {
        let harness = Harness::admit(&PLUGIN, FakeNeeds::new()).expect("admit streaming");
        let plane = harness
            .open_plane("sdp-deadline", SETTINGS_WITH_DEADLINE)
            .expect("open streaming");
        let input = case(Door::Sdp, "/v1/realtime/calls", &[], 201);
        let mut session = plane
            .request(&input.req, b"v=0\r\n", &mut |_| {})
            .expect("open call");
        let mut early_outputs = 0;
        plane
            .piece(&mut session, p::FROM_CORE, 0, p::P_TIMER, &[], &mut |_| {
                early_outputs += 1
            })
            .expect("timer before placement");
        assert_eq!(early_outputs, 0);

        let mut head = Reply::new();
        head.put_pod(gt::H_STATUS, &U32Rec { value: 201, _r: 0 })
            .expect("status");
        let mut wakes = Vec::new();
        let mut replies = Vec::new();
        let mut fees = Vec::new();
        for flags in [p::P_HEAD | p::P_END, p::P_END] {
            plane
                .piece(
                    &mut session,
                    p::FROM_UPSTREAM,
                    PROVIDER_HTTP_EXCHANGE,
                    flags,
                    head.as_bytes(),
                    &mut |out| match out {
                        PlaneOut::WakeAt(at) => wakes.push(at),
                        PlaneOut::Respond { status } => replies.push(status),
                        PlaneOut::Usage {
                            class: "session",
                            amount,
                            ..
                        } => fees.push(amount),
                        _ => {}
                    },
                )
                .expect("place call");
        }
        assert_eq!(replies, [201]);
        assert_eq!(fees, [1]);
        assert_eq!(wakes.len(), 1);
        assert!(wakes[0] >= 3_000_000_000);

        if let Some(stream) = stream {
            let frame = [
                stream.to_le_bytes().as_slice(),
                br#"{"type":"input_audio_buffer.append","audio":"AAAA"}"#,
            ]
            .concat();
            plane
                .piece(
                    &mut session,
                    p::FROM_CLIENT,
                    CLIENT_EXCHANGE,
                    p::P_TEXT,
                    &frame,
                    &mut |_| {},
                )
                .expect("browser data channel");
        }
        let mut controls = Vec::new();
        let mut finishes = 0;
        for _ in 0..2 {
            plane
                .piece(
                    &mut session,
                    p::FROM_CORE,
                    0,
                    p::P_TIMER,
                    &[],
                    &mut |out| match out {
                        PlaneOut::ExMsg {
                            exchange,
                            stream,
                            bytes,
                            ..
                        } => {
                            let control: serde_json::Value =
                                serde_json::from_slice(bytes).expect("control frame");
                            controls.push((exchange, stream, control));
                        }
                        PlaneOut::Finish => finishes += 1,
                        PlaneOut::Respond { .. } | PlaneOut::End => {
                            panic!("call expiry follows the completed HTTP response");
                        }
                        _ => {}
                    },
                )
                .expect("deadline");
        }
        assert_eq!(finishes, 1);
        assert_eq!(controls.len(), usize::from(stream.is_some()));
        if let Some(stream) = stream {
            let (exchange, channel, control) = &controls[0];
            assert_eq!((*exchange, *channel), (CLIENT_EXCHANGE, stream));
            assert_eq!(control["error"]["code"], "session_expired");
            assert!(control["error"]["message"]
                .as_str()
                .unwrap()
                .contains("3 s"));
        }
        plane.end(session, &mut |_| {}).expect("release session");
    }
}

/// The doors the plane declares answer as they did: the three socket doors that need no brokered call
/// go on to a member and commit their upgrade (101) as it accepts, the telephony door among them with
/// its signature line present; a sideband for a call no offer placed is refused, and a request for a
/// route the plane never declared is refused too.
#[test]
fn the_doors_answer_as_declared() {
    let twilio = [line("x-twilio-signature", "c2lnbmF0dXJl")];
    suites::plane(
        &PLUGIN,
        SETTINGS,
        FakeNeeds::new(),
        &[
            case(Door::Realtime, "/v1/realtime", &[], 101),
            case(Door::Gemini, "/v1/realtime/gemini/rtc_a", &[], 101),
            case(Door::Twilio, "/twilio/rtc_a", &twilio, 101),
            case(
                Door::Sideband,
                "/v1/realtime/sideband/rtc_unknown",
                &[],
                404,
            ),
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
    dialects.sort_unstable();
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

/// A same-owner sideband inherits the accepted call's route and ticket policy.
#[test]
fn a_sideband_inherits_its_accepted_calls_route_and_policy() {
    use busbar_plugin_abi::plane as p;
    use busbar_plugin_abi::records::{tag as gt, Reply, U32Rec, Writer};
    use busbar_plugin_test::{PlaneOut, TargetIn};

    let harness = Harness::admit(&PLUGIN, FakeNeeds::new()).expect("admitted image");
    let port = harness
        .open_plane("streams", SETTINGS)
        .expect("opened plane");
    let mut offer = case(Door::Sdp, "/v1/realtime/calls", &[], 201);
    offer.req.ticket_record =
        br#"{"model":"ticket-route","instructions":"Keep the accepted policy","voice":"cedar"}"#;
    let mut call = port
        .request(&offer.req, b"browser offer", &mut |_| {})
        .expect("owned offer");
    port.piece(
        &mut call,
        p::FROM_CORE,
        1,
        p::P_RENDEZVOUS,
        b"browser answer",
        &mut |_| {},
    )
    .expect("answer");
    let target = TargetIn {
        attempt: 0,
        flags: 0,
        dialect: "",
        model: "wire-model",
        base_path: "/voice",
        upstream: "voice-primary",
        provider: "rt",
        params: &[],
        admission: &[],
    };
    port.upstream(&mut call, &target, &mut |_| {})
        .expect("selected call target");
    port.piece(
        &mut call,
        p::FROM_CORE,
        0,
        p::P_RENDEZVOUS,
        b"provider offer",
        &mut |_| {},
    )
    .expect("provider offer");
    let mut head = Reply::new();
    head.put_pod(gt::H_STATUS, &U32Rec { value: 201, _r: 0 })
        .expect("status");
    head.put_pair(gt::PAIR, "location", b"/v1/realtime/calls/rtc_provider")
        .expect("location");
    port.piece(
        &mut call,
        p::FROM_UPSTREAM,
        1,
        p::P_HEAD,
        head.as_bytes(),
        &mut |_| {},
    )
    .expect("provider head");
    let mut location = String::new();
    port.piece(&mut call, p::FROM_UPSTREAM, 1, p::P_END, b"", &mut |out| {
        if let PlaneOut::Header(name, value) = out {
            if name == "location" {
                location = String::from_utf8(value.to_vec()).expect("call location");
            }
        }
    })
    .expect("accepted call");
    let observed = [
        9_u64.to_le_bytes().as_slice(),
        br#"{"type":"session.created","session":{"audio":{"input":{"format":{"type":"audio/pcmu"}}}}}"#,
    ]
    .concat();
    port.piece(
        &mut call,
        p::FROM_UPSTREAM,
        0,
        p::P_TEXT,
        &observed,
        &mut |_| {},
    )
    .expect("primary negotiates before attachment");
    let id = location.rsplit('/').next().expect("call id");
    let path = format!("/v1/realtime/sideband/{id}");
    let sideband = case(Door::Sideband, &path, &[], 101);
    let mut route = String::new();
    let mut attached = port
        .request(&sideband.req, b"", &mut |out| {
            if let PlaneOut::Want(key, value) = out {
                if key == p::W_MODEL {
                    route = format!("{value:?}");
                }
            }
        })
        .expect("same-owner sideband");
    assert!(
        route.contains("ticket-route"),
        "saved catalog member: {route}"
    );
    port.upstream(&mut attached, &target, &mut |_| {})
        .expect("original target");
    // Three seconds of G.711, then one second of PCM after the primary changes format.
    for (format, encoded_bytes) in [(None, 32_000), (Some("pcm16"), 64_000)] {
        if format.is_some() {
            let event = serde_json::to_vec(&serde_json::json!({
                "type": "session.updated", "session": {"audio": {"input": {"format": {"type": "audio/pcm", "rate": 24000}}}}
            }))
            .unwrap();
            let observed = [9_u64.to_le_bytes().as_slice(), &event].concat();
            port.piece(
                &mut call,
                p::FROM_UPSTREAM,
                0,
                p::P_TEXT,
                &observed,
                &mut |_| {},
            )
            .expect("primary negotiates after attachment");
        }
        let audio = serde_json::to_vec(&serde_json::json!({
            "type": "input_audio_buffer.append", "audio": "A".repeat(encoded_bytes)
        }))
        .unwrap();
        let mut seconds = Vec::new();
        port.piece(
            &mut attached,
            p::FROM_CLIENT,
            0,
            p::P_TEXT,
            &audio,
            &mut |out| {
                if let PlaneOut::Usage {
                    class: "audio_seconds_in",
                    amount,
                    ..
                } = out
                {
                    seconds.push(amount);
                }
            },
        )
        .expect("meter sideband audio in the accepted primary format");
        assert_eq!(seconds, [if format.is_none() { 3 } else { 4 }]);
    }
    let mut updates = Vec::new();
    port.piece(
        &mut attached,
        p::FROM_CLIENT,
        0,
        p::P_TEXT,
        br#"{"type":"session.update","session":{"instructions":"A normal later update"}}"#,
        &mut |out| {
            if let PlaneOut::UpMsg { bytes, .. } = out {
                updates.extend_from_slice(bytes);
            }
        },
    )
    .expect("session update");
    assert!(
        updates.is_empty(),
        "the sideband consumes session configuration locally"
    );
    port.piece(
        &mut attached,
        p::FROM_CLIENT,
        0,
        p::P_TEXT,
        br#"{"type":"response.create","response":{}}"#,
        &mut |out| {
            if let PlaneOut::UpMsg { bytes, .. } = out {
                updates.extend_from_slice(bytes);
            }
        },
    )
    .expect("response request");
    let response: serde_json::Value = serde_json::from_slice(&updates).expect("response request");
    assert_eq!(response["response"]["audio"]["output"]["voice"], "cedar");
}
