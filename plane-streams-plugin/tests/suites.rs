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
use busbar_plugin_sdk::plane::tag::{D_PROVIDER_PROTOCOL, D_PROVIDER_SCHEMA, D_UPSTREAM_PATH};
use busbar_plugin_sdk::types::{Bytes, Pair, Str};
use busbar_plugin_test::suites::harness::Harness;
use busbar_plugin_test::suites::{self, MigrateExpect, PlaneCase, PlaneIn};
use busbar_plugin_test::FakeNeeds;

/// One whole unit (a token, a second, a session) in a LEDGER row's millionths.
const MICROS: u64 = busbar_plugin_sdk::records::ledger::MICROS;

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
            auth: busbar_plugin_sdk::plane::CALLER_HOLDER,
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
                    assert_eq!(code, busbar_plugin_sdk::fail::refused::R_POLICY);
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

fn grant_answer() -> busbar_plugin_sdk::records::Reply {
    use busbar_plugin_sdk::{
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

/// Complete the named member check and verify that only now does the plane accept the offer.
macro_rules! approve_sdp {
    ($port:expr, $session:expr) => {{
        use busbar_plugin_sdk::{
            plane as wire,
            records::{Reply, Writer},
        };
        let mut granted = Reply::new();
        granted
            .put_pod(
                wire::tag::ENTITLE_ANS,
                &wire::EntitleAns {
                    check: 1,
                    granted: 1,
                },
            )
            .unwrap();
        let mut accepts = 0;
        let mut members = 0;
        $port
            .piece(
                &mut $session,
                wire::FROM_CORE,
                0,
                wire::P_ENTITLE,
                granted.as_bytes(),
                &mut |out| match out {
                    busbar_plugin_test::PlaneOut::Rendezvous {
                        flags: wire::RV_ACCEPT,
                        description,
                        ..
                    } => {
                        assert_eq!(description, "v=0\r\n");
                        accepts += 1;
                    }
                    // MEDIA-ANSWER-FIRST (row 25): the walk's member, right after the accept.
                    busbar_plugin_test::PlaneOut::Want(wire::W_MEMBER, _) if accepts == 1 => {
                        members += 1;
                    }
                    _ => panic!("expected the browser rendezvous and its walk member"),
                },
            )
            .unwrap();
        assert_eq!(accepts, 1);
        assert_eq!(members, 1, "one W_MEMBER beside the accept");
    }};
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
        let mut grants = 0;
        let mut session = port
            .request(&call.req, b"v=0\r\n", &mut |out| match out {
                busbar_plugin_test::PlaneOut::Entitle {
                    check: 1,
                    grant: "streams:realtime",
                } => grants += 1,
                _ => panic!("expected only the member grant check"),
            })
            .expect("an ungated call asks for its member");
        assert_eq!(grants, 1);
        approve_sdp!(port, session);
        drop(session);
    }
}

#[test]
fn pending_and_denied_member_checks_use_no_call_capacity() {
    use busbar_plane_streams::calls::MAX_CALLS_PER_SUBJECT;
    use busbar_plugin_sdk::{
        fail::refused,
        plane as p,
        records::{Reply, Writer},
    };
    use busbar_plugin_test::PortError;

    let harness = Harness::admit(&PLUGIN, FakeNeeds::new()).unwrap();
    let port = harness.open_plane("named-grant", SETTINGS).unwrap();
    let input = case(Door::Sdp, "/v1/realtime/calls", &[], 201);
    let mut pending = Vec::new();
    for _ in 0..=MAX_CALLS_PER_SUBJECT {
        pending.push(
            port.request(&input.req, b"v=0\r\n", &mut |out| {
                assert!(matches!(
                    out,
                    busbar_plugin_test::PlaneOut::Entitle {
                        grant: "streams:realtime",
                        ..
                    }
                ));
            })
            .unwrap(),
        );
    }
    let mut approved = pending.pop().unwrap();
    approve_sdp!(port, approved);
    for mut denied in pending {
        let mut answer = Reply::new();
        answer
            .put_pod(
                p::tag::ENTITLE_ANS,
                &p::EntitleAns {
                    check: 1,
                    granted: 0,
                },
            )
            .unwrap();
        let result = port.piece(
            &mut denied,
            p::FROM_CORE,
            0,
            p::P_ENTITLE,
            answer.as_bytes(),
            &mut |_| panic!("denied session emitted an intent"),
        );
        assert!(matches!(
            result,
            Err(PortError::Refused {
                code: refused::R_DENIED,
                ..
            })
        ));
    }
    port.end(approved, &mut |_| {}).unwrap();
}

const INVALID_OPENAI_VAD_SETTINGS: &[u8] = br#"{"models":{"realtime":{"provider":"rt","upstream_model":"gpt-realtime"},"live":{"provider":"g","upstream_model":"gemini-live"}},
    "doors":{"realtime":"realtime","twilio":"realtime","sdp":"realtime","gemini":"live"},
    "session":{"turn_detection":{"type":"semantic_vad","idle_timeout_ms":5000}}}"#;

#[test]
fn invalid_openai_vad_is_refused_at_admission() {
    use busbar_plugin_sdk::fail::refused::R_CONFIG;
    use busbar_plugin_test::PortError;

    let harness = Harness::admit(&PLUGIN, FakeNeeds::new()).expect("admit the streaming plane");
    let port = harness
        .open_plane("vad", INVALID_OPENAI_VAD_SETTINGS)
        .expect("read neutral settings");
    for (door, path) in [
        (Door::Mint, "/v1/realtime/client_secrets"),
        (Door::Sdp, "/v1/realtime/calls"),
        (Door::Twilio, "/twilio/rtc_a"),
        (Door::Realtime, "/v1/realtime"),
    ] {
        let input = case(door, path, &[], 400);
        let mut intents = 0;
        match port.request(&input.req, b"", &mut |_| intents += 1) {
            Err(PortError::Refused { code, text, .. }) => {
                assert_eq!(code, R_CONFIG);
                assert!(text.contains("streams.session.turn_detection.idle_timeout_ms"));
            }
            _ => panic!("{door:?} must refuse the unsupported timeout"),
        }
        assert_eq!(intents, 0, "{door:?}");
    }

    let input = case(Door::Gemini, "/v1/realtime/gemini/rtc_a", &[], 101);
    let session = port
        .request(&input.req, b"", &mut |_| {})
        .expect("Gemini admission still accepts the neutral settings");
    port.end(session, &mut |_| {}).expect("end Gemini session");
}

#[test]
fn sideband_checks_call_ownership_and_inherits_the_placed_calls_lock_and_origin() {
    use busbar_plugin_sdk::fail::refused::R_NOT_FOUND;
    use busbar_plugin_sdk::plane as p;
    use busbar_plugin_sdk::records::{tag as gt, Reply, U32Rec, Writer};
    use busbar_plugin_test::{PlaneOut, PortError, TargetIn};

    let harness = Harness::admit(&PLUGIN, FakeNeeds::new()).expect("admit the streaming plane");
    let port = harness
        .open_plane("sideband-vad", INVALID_OPENAI_VAD_SETTINGS)
        .expect("read neutral settings");

    // Place an owned call with valid settings recovered from a ticket.
    let record = serde_json::to_vec(&serde_json::json!({
        "version": 2,
        "locked": {"turn_detection": {"type": "server_vad"}, "model": "gpt-realtime", "max_output_tokens": 90},
        "entry": "realtime",
        "provider_secret": "ek_fixture",
        "expires_at": u64::MAX,
        "target": {"provider": "rt", "upstream": "rt-upstream", "base_path": ""}
    }))
    .unwrap();
    let mut identity = Reply::new();
    identity.put_text(gt::ID_SUBJECT, "alice").unwrap();
    identity
        .put_pair(gt::ID_CLAIM, "scope", b"streams:realtime")
        .unwrap();
    let mut input = case(Door::Sdp, "/v1/realtime/calls", &[], 201);
    input.req.identity = identity.as_bytes();
    input.req.ticket_record = &record;
    let mut call = port
        .request(&input.req, b"v=0\r\n", &mut |_| {})
        .expect("place the call using the ticket lock");
    // The browser is answered at core's answer to its offer: `Location` names busbar's call.
    let mut location = String::new();
    port.piece(
        &mut call,
        p::FROM_CORE,
        1,
        p::P_RENDEZVOUS,
        b"v=0\r\n",
        &mut |out| {
            if let PlaneOut::Header("location", value) = out {
                location = std::str::from_utf8(value).unwrap().to_owned();
            }
        },
    )
    .expect("client leg");
    let target = TargetIn {
        attempt: 0,
        flags: 0,
        protocol: "openai_realtime",
        member: "gpt-realtime",
        base_path: "",
        upstream: "rt-upstream",
        provider: "rt",
        params: &[],
        admission: &[],
    };
    port.upstream(&mut call, &target, &mut |_| {})
        .expect("provider leg");
    port.piece(
        &mut call,
        p::FROM_CORE,
        0,
        p::P_RENDEZVOUS,
        b"v=0\r\n",
        &mut |_| {},
    )
    .expect("provider offer");
    let mut head = Reply::new();
    head.put_pod(gt::H_STATUS, &U32Rec { value: 201, _r: 0 })
        .unwrap();
    head.put_pair(gt::PAIR, "location", b"/v1/realtime/calls/rtc_provider")
        .unwrap();
    port.piece(
        &mut call,
        p::FROM_UPSTREAM,
        1,
        p::P_HEAD,
        head.as_bytes(),
        &mut |_| {},
    )
    .expect("provider answer head");
    port.piece(
        &mut call,
        p::FROM_UPSTREAM,
        1,
        p::P_BODY,
        b"v=0\r\n",
        &mut |_| {},
    )
    .expect("provider SDP answer");
    port.piece(&mut call, p::FROM_UPSTREAM, 1, p::P_END, &[], &mut |_| {})
        .expect("provider call accepted");
    let call_id = location
        .strip_prefix("/v1/realtime/calls/")
        .expect("local call id");
    let known = format!("/v1/realtime/sideband/{call_id}");
    let mut other = Reply::new();
    other.put_text(gt::ID_SUBJECT, "bob").unwrap();

    for (path, identity) in [
        ("/v1/realtime/sideband/rtc_unknown", SUBJECT),
        (known.as_str(), other.as_bytes()),
    ] {
        let mut input = case(Door::Sideband, path, &[], 404);
        input.req.identity = identity;
        let mut intents = 0;
        match port.request(&input.req, b"", &mut |_| intents += 1) {
            Err(PortError::Refused { code, text, .. }) => {
                assert_eq!(code, R_NOT_FOUND);
                assert_eq!(text.as_ref(), "no such realtime call for this caller");
            }
            _ => panic!("sideband request must be refused"),
        }
        assert_eq!(intents, 0);
    }

    // The provider's RTC data channel reports a negotiable format before attachment.
    // Core names the provider leg's event channel before its first message (STREAM_KIND).
    port.piece(
        &mut call,
        p::FROM_UPSTREAM,
        0,
        p::P_HEAD,
        &stream_head(9, p::SK_CHANNEL, 0, "oai-events", &[]),
        &mut |_| {},
    )
    .expect("the provider's channel opens");
    let observed = [
        9_u64.to_le_bytes().as_slice(),
        br#"{"type":"session.created","session":{"input_audio_format":"g711_ulaw"}}"#,
    ]
    .concat();
    port.piece(
        &mut call,
        p::FROM_UPSTREAM,
        0,
        p::P_TEXT | p::P_FIN,
        &observed,
        &mut |_| {},
    )
    .expect("observe the primary call's input format");

    let input = case(Door::Sideband, &known, &[], 101);
    let mut member = None;
    let mut sideband = port
        .request(&input.req, b"", &mut |out| {
            if let PlaneOut::Want(p::W_MEMBER, value) = out {
                // The test SDK re-exports the intent but keeps its FactRef type private.
                member = Some(format!("{value:?}"));
            }
        })
        .expect("owner inherits valid VAD despite invalid current settings");
    assert_eq!(member.as_deref(), Some(r#"Text("realtime")"#));

    for candidate in [
        TargetIn {
            upstream: "other-upstream",
            ..target
        },
        TargetIn {
            provider: "other-provider",
            ..target
        },
        TargetIn {
            base_path: "/other",
            ..target
        },
    ] {
        let mut declines = 0;
        port.upstream(&mut sideband, &candidate, &mut |out| match out {
            PlaneOut::Attempt {
                verdict: p::ATT_DECLINE,
                ..
            } => declines += 1,
            _ => panic!("declined attempt must emit only its verdict"),
        })
        .expect("continue the walk");
        assert_eq!(declines, 1);
    }
    let mut dialled = false;
    port.upstream(&mut sideband, &target, &mut |out| {
        if let PlaneOut::UpPath(path) = out {
            assert_eq!(path, "/v1/realtime?call_id=rtc_provider");
            dialled = true;
        }
    })
    .expect("attach at the original provider");
    assert!(dialled);
    let mut upgrade = Reply::new();
    upgrade
        .put_pod(gt::H_STATUS, &U32Rec { value: 101, _r: 0 })
        .unwrap();
    port.piece(
        &mut sideband,
        p::FROM_UPSTREAM,
        0,
        p::P_HEAD,
        upgrade.as_bytes(),
        &mut |_| {},
    )
    .expect("provider accepted the attachment");
    let mut outputs = Vec::new();
    port.piece(
        &mut sideband,
        p::FROM_CLIENT,
        0,
        p::P_TEXT | p::P_FIN,
        br#"{"type":"response.create","response":{"max_output_tokens":500}}"#,
        &mut |out| {
            if let PlaneOut::UpMsg { bytes, .. } = out {
                outputs.push(serde_json::from_slice::<serde_json::Value>(bytes).unwrap());
            }
        },
    )
    .expect("forward a governed response request");
    assert_eq!(outputs.len(), 1);
    assert_eq!(outputs[0]["response"]["max_output_tokens"], 90);
    // 24,000 decoded bytes at the observed 8 kHz G.711 rate.
    let audio = serde_json::to_vec(&serde_json::json!({
        "type": "input_audio_buffer.append",
        "audio": "A".repeat(32_000)
    }))
    .unwrap();
    let mut seconds = Vec::new();
    port.piece(
        &mut sideband,
        p::FROM_CLIENT,
        0,
        p::P_TEXT | p::P_FIN,
        &audio,
        &mut |out| {
            if let PlaneOut::Ledger {
                thing: "audio_seconds_in",
                total_micros: amount,
            } = out
            {
                seconds.push(amount / MICROS);
            }
        },
    )
    .expect("meter the sideband's own audio");
    assert_eq!(seconds, [3]);

    port.end(sideband, &mut |_| {}).expect("end the sideband");

    let mut gated = case(Door::Sideband, &known, &[], 101);
    gated.req.flags = 8;
    let mut reattached = port
        .request(&gated.req, b"", &mut |_| {})
        .expect("reattach with a gate");
    let unspecified = TargetIn {
        protocol: "",
        ..target
    };
    let mut declines = 0;
    port.upstream(&mut reattached, &unspecified, &mut |out| match out {
        PlaneOut::Attempt {
            verdict: p::ATT_DECLINE,
            ..
        } => declines += 1,
        _ => panic!("an unavailable gated dialect must emit only its decline"),
    })
    .expect("continue to a candidate with a declared dialect");
    assert_eq!(declines, 1);
    port.end(reattached, &mut |_| {})
        .expect("end gated attachment");
    port.end(call, &mut |_| {}).expect("end the SDP call");
}

#[test]
fn a_placed_sdp_call_finishes_once_on_deadline_or_rendezvous_failure() {
    use busbar_plugin_sdk::plane as p;
    use busbar_plugin_sdk::records::{tag as gt, Reply, U32Rec, Writer};
    use busbar_plugin_test::PlaneOut;

    const SETTINGS_WITH_DEADLINE: &[u8] =
        br#"{"public_url":"https://gw.example","models":{"realtime":{"provider":"rt"}},
        "doors":{"sdp":"realtime"},"session_max_secs":3}"#;
    const CLIENT_EXCHANGE: u32 = 1;
    const PROVIDER_HTTP_EXCHANGE: u32 = 1;

    for (end_flag, exchange, stream, first_source) in [
        (p::P_TIMER, 0, None, p::FROM_CLIENT),
        (p::P_TIMER, 0, Some(7u64), p::FROM_CLIENT),
        (p::P_TIMER, 0, Some(9u64), p::FROM_UPSTREAM),
        (p::P_RV_FAILED, 0, Some(7u64), p::FROM_CLIENT),
        (p::P_ERROR, CLIENT_EXCHANGE, Some(7u64), p::FROM_CLIENT),
        (p::P_ERROR, 0, Some(7u64), p::FROM_UPSTREAM),
    ] {
        let harness = Harness::admit(&PLUGIN, FakeNeeds::new()).expect("admit streaming");
        let plane = harness
            .open_plane("sdp-deadline", SETTINGS_WITH_DEADLINE)
            .expect("open streaming");
        let input = case(Door::Sdp, "/v1/realtime/calls", &[], 201);
        let mut session = plane
            .request(&input.req, b"v=0\r\n", &mut |_| {})
            .expect("open call");
        approve_sdp!(plane, session);
        let mut early_outputs = 0;
        plane
            .piece(&mut session, p::FROM_CORE, 0, p::P_TIMER, &[], &mut |_| {
                early_outputs += 1
            })
            .expect("timer before placement");
        assert_eq!(early_outputs, 0);
        // The browser is answered as soon as core's answer to its offer arrives (201, busbar's
        // call in `Location`), before the provider is dialled.
        let mut answered = Vec::new();
        let mut location = String::new();
        plane
            .piece(
                &mut session,
                p::FROM_CORE,
                CLIENT_EXCHANGE,
                p::P_RENDEZVOUS,
                b"v=0\r\n",
                &mut |out| match out {
                    PlaneOut::Respond { status } => answered.push(status),
                    PlaneOut::Header("location", value) => {
                        location = std::str::from_utf8(value).unwrap().to_owned()
                    }
                    _ => {}
                },
            )
            .expect("browser SDP answer");
        assert_eq!(answered, [201]);

        let mut head = Reply::new();
        head.put_pod(gt::H_STATUS, &U32Rec { value: 201, _r: 0 })
            .expect("status");
        let mut wakes = Vec::new();
        let mut replies = Vec::new();
        let mut fees = Vec::new();
        for (flags, data) in [
            (p::P_HEAD, head.as_bytes()),
            (p::P_BODY, b"v=0\r\n".as_slice()),
            (p::P_END, b"".as_slice()),
            (p::P_END, b"".as_slice()),
        ] {
            plane
                .piece(
                    &mut session,
                    p::FROM_UPSTREAM,
                    PROVIDER_HTTP_EXCHANGE,
                    flags,
                    data,
                    &mut |out| match out {
                        PlaneOut::WakeAt(at) => wakes.push(at),
                        PlaneOut::Respond { status } => replies.push(status),
                        PlaneOut::Header("location", _) => {
                            panic!("a media-only call has no sideband")
                        }
                        PlaneOut::Ledger {
                            thing: busbar_plane_streams::plane::PER_SESSION,
                            total_micros: amount,
                        } => fees.push(amount / MICROS),
                        _ => {}
                    },
                )
                .expect("place call");
        }
        assert!(replies.is_empty(), "the browser was answered once, already");
        assert_eq!(fees, [1]);
        assert_eq!(wakes.len(), 1);
        assert!(wakes[0] >= 3_000_000_000);
        // A media-only call (the provider named no call of its own) publishes no sideband: the
        // call the browser's `Location` names has nothing to attach to.
        let call_id = location.rsplit('/').next().expect("busbar's call id");
        let sideband_path = format!("/v1/realtime/sideband/{call_id}");
        let attach = case(Door::Sideband, &sideband_path, &[], 404);
        assert!(
            matches!(
                plane.request(&attach.req, b"", &mut |_| {}),
                Err(busbar_plugin_test::PortError::Refused {
                    code: busbar_plugin_sdk::fail::refused::R_NOT_FOUND,
                    ..
                })
            ),
            "a media-only call has no sideband"
        );

        if let Some(stream) = stream {
            // Core names each leg's channels before their first message (STREAM_KIND); the
            // dialled leg mirrors the browser's, so channel `stream` is line 0 and `stream + 1`
            // line 1 on both legs.
            for (source, exchange) in [(p::FROM_CLIENT, CLIENT_EXCHANGE), (p::FROM_UPSTREAM, 0)] {
                for (line, channel) in [(0, stream), (1, stream + 1)] {
                    plane
                        .piece(
                            &mut session,
                            source,
                            exchange,
                            p::P_HEAD,
                            &stream_head(channel, p::SK_CHANNEL, line, "oai-events", &[]),
                            &mut |_| {},
                        )
                        .expect("a channel opens");
                }
            }
            let send = |session: &mut _, source, channel: u64| {
                let (exchange, destination, body) = if source == p::FROM_CLIENT {
                    (
                        CLIENT_EXCHANGE,
                        0,
                        br#"{"type":"input_audio_buffer.append","audio":"AAAA"}"#.as_slice(),
                    )
                } else {
                    (
                        0,
                        CLIENT_EXCHANGE,
                        br#"{"type":"response.created","response":{"id":"r"}}"#.as_slice(),
                    )
                };
                let frame = [channel.to_le_bytes().as_slice(), body].concat();
                let mut forwarded = Vec::new();
                plane
                    .piece(
                        session,
                        source,
                        exchange,
                        p::P_TEXT | p::P_FIN,
                        &frame,
                        &mut |out| {
                            if let PlaneOut::ExMsg {
                                exchange,
                                stream,
                                bytes,
                                ..
                            } = out
                            {
                                if exchange == destination && bytes == body {
                                    forwarded.push(stream);
                                }
                            }
                        },
                    )
                    .expect("relay data channel");
                assert_eq!(forwarded, [channel]);
            };
            send(&mut session, first_source, stream);
            if first_source == p::FROM_CLIENT {
                send(&mut session, p::FROM_UPSTREAM, stream);
                send(&mut session, p::FROM_CLIENT, stream + 1);
                send(&mut session, p::FROM_UPSTREAM, stream + 1);
            }
        }
        let mut controls = Vec::new();
        let mut finishes = 0;
        for _ in 0..2 {
            plane
                .piece(
                    &mut session,
                    p::FROM_CORE,
                    exchange,
                    end_flag,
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
                            panic!("the call had already answered the browser");
                        }
                        _ => {}
                    },
                )
                .expect("finish the call");
        }
        assert_eq!(finishes, 1);
        let expects_control = end_flag == p::P_TIMER && stream.is_some();
        assert_eq!(controls.len(), usize::from(expects_control));
        if let Some(stream) = stream.filter(|_| expects_control) {
            let (exchange, channel, control) = &controls[0];
            assert_eq!((*exchange, *channel), (CLIENT_EXCHANGE, stream));
            assert_eq!(control["error"]["code"], "session_expired");
            assert!(control["error"]["message"]
                .as_str()
                .unwrap()
                .contains("3 s"));
        }
        let mut final_fees = Vec::new();
        plane
            .end(session, &mut |out| {
                if let PlaneOut::Ledger {
                    thing: busbar_plane_streams::plane::PER_SESSION,
                    total_micros: amount,
                } = out
                {
                    final_fees.push(amount / MICROS);
                }
            })
            .expect("release session");
        assert!(
            final_fees.is_empty(),
            "the fee, stated at acceptance, is never stated again: {final_fees:?}"
        );
    }
}

/// A placed call is checkpointed like a live session: with no wall-clock ceiling configured, the
/// provider's acceptance still asks core for a wake one checkpoint period on, and each wake states the
/// call's running `session_ms` and asks for the next one. Without it a quiet call (media only, no
/// event) states no duration until it ends, so core judges its budget only at its end (1A m1: an
/// outliving call is billed past its request's deadline and cut when its budget dries).
#[test]
fn a_placed_call_states_its_running_duration_at_each_checkpoint_wake() {
    use busbar_plugin_sdk::plane as p;
    use busbar_plugin_sdk::records::{tag as gt, Reply, U32Rec, Writer};
    use busbar_plugin_test::PlaneOut;

    const SETTINGS_NO_CEILING: &[u8] =
        br#"{"public_url":"https://gw.example","models":{"realtime":{"provider":"rt"}},
        "doors":{"sdp":"realtime"}}"#;
    const CLIENT_EXCHANGE: u32 = 1;
    const PROVIDER_HTTP_EXCHANGE: u32 = 1;
    /// The plane's checkpoint period (`CHECKPOINT_SECS`), in nanoseconds.
    const PERIOD_NS: u64 = 10_000_000_000;

    let harness = Harness::admit(&PLUGIN, FakeNeeds::new()).expect("admit streaming");
    let plane = harness
        .open_plane("sdp-checkpoint", SETTINGS_NO_CEILING)
        .expect("open streaming");
    let input = case(Door::Sdp, "/v1/realtime/calls", &[], 201);
    let mut session = plane
        .request(&input.req, b"v=0\r\n", &mut |_| {})
        .expect("open call");
    approve_sdp!(plane, session);
    plane
        .piece(
            &mut session,
            p::FROM_CORE,
            CLIENT_EXCHANGE,
            p::P_RENDEZVOUS,
            b"v=0\r\n",
            &mut |_| {},
        )
        .expect("browser SDP answer");
    plane
        .piece(&mut session, p::FROM_CORE, 0, p::P_TIMER, &[], &mut |_| {})
        .expect("the deferred FORWARD's wake");

    let mut head = Reply::new();
    head.put_pod(gt::H_STATUS, &U32Rec { value: 201, _r: 0 })
        .expect("status");
    let mut wakes = Vec::new();
    for (flags, data) in [
        (p::P_HEAD, head.as_bytes()),
        (p::P_BODY, b"v=0\r\n".as_slice()),
        (p::P_END, b"".as_slice()),
    ] {
        plane
            .piece(
                &mut session,
                p::FROM_UPSTREAM,
                PROVIDER_HTTP_EXCHANGE,
                flags,
                data,
                &mut |out| {
                    if let PlaneOut::WakeAt(at) = out {
                        wakes.push(at);
                    }
                },
            )
            .expect("place call");
    }
    assert_eq!(
        wakes.len(),
        1,
        "the accepted call asks for its first checkpoint though no ceiling is configured"
    );
    assert!(wakes[0] >= PERIOD_NS, "one period on: {}", wakes[0]);

    let mut last_wake = wakes[0];
    let mut last_ms = 0;
    for k in 1..=2 {
        std::thread::sleep(std::time::Duration::from_millis(3));
        let mut stated = Vec::new();
        let mut rearmed = Vec::new();
        let mut finishes = 0;
        plane
            .piece(
                &mut session,
                p::FROM_CORE,
                0,
                p::P_TIMER,
                &[],
                &mut |out| match out {
                    PlaneOut::Ledger {
                        thing: busbar_plane_streams::plane::SESSION_MS,
                        total_micros: amount,
                    } => stated.push(amount / MICROS),
                    PlaneOut::WakeAt(at) => rearmed.push(at),
                    PlaneOut::Finish => finishes += 1,
                    _ => {}
                },
            )
            .expect("checkpoint");
        assert_eq!(finishes, 0, "checkpoint {k} never ends an uncapped call");
        assert_eq!(
            stated.len(),
            1,
            "checkpoint {k} states the call's running session_ms"
        );
        assert!(
            stated[0] > last_ms,
            "checkpoint {k}: {stated:?} after {last_ms}"
        );
        assert_eq!(rearmed.len(), 1, "checkpoint {k} asks for the next one");
        assert!(rearmed[0] > last_wake, "checkpoint {k}: the next is later");
        last_ms = stated[0];
        last_wake = rearmed[0];
    }

    let mut final_ms = Vec::new();
    plane
        .end(session, &mut |out| {
            if let PlaneOut::Ledger {
                thing: busbar_plane_streams::plane::SESSION_MS,
                total_micros: amount,
            } = out
            {
                final_ms.push(amount / MICROS);
            }
        })
        .expect("release session");
    assert!(
        final_ms.iter().all(|ms| *ms >= last_ms),
        "the call's last word never lowers its duration: {final_ms:?}"
    );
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
    use busbar_plugin_sdk::plane::tag::{D_ROUTE, D_ROUTE_CALLER};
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

/// A keyed provider whose `protocol` this plane declares and that states no `auth:` is bound, never
/// refused: core binds it with the admitted image's D_PROTOCOL_AUTH row for that word (the
/// style and settings, opaque to core), so the image states one row per far-end protocol, byte for
/// byte: OpenAI Realtime the bearer style, Gemini Live the api-key style in `x-goog-api-key`. The
/// telephony dialect dials no keyed provider and states none.
#[test]
fn the_admitted_image_states_the_outbound_binding_of_each_far_end_protocol() {
    use busbar_plugin_sdk::plane::tag::D_PROTOCOL_AUTH;
    use busbar_plugin_sdk::records::{tag as gt, Reply, Writer};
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
        .filter(|tag| busbar_plugin_sdk::plane::RETIRED_TAGS.contains(tag))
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

/// D-MEDIA-GENERIC-PATH: media sessions are a declared plane capability. The admitted describe states
/// exactly one D_ROUTE_MEDIA (0x01C9), for the SDP door: one RV_ACCEPT per session (`accepts` 1), the
/// dialled leg may take RV_REMOTE (MS_REMOTE) and opens by `mirror` only (MS_MIRROR_ONLY), `_r` 0. No
/// other door states one, so no other route may state RENDEZVOUS.
#[test]
fn the_admitted_describe_declares_media_sessions_on_the_sdp_door_alone() {
    use busbar_plugin_sdk::plane::tag::{D_ROUTE, D_ROUTE_MEDIA};
    use busbar_plugin_sdk::plane::{MS_MIRROR_ONLY, MS_REMOTE};
    assert_eq!(D_ROUTE_MEDIA, 0x01C9);
    let harness = match Harness::admit(&PLUGIN, FakeNeeds::new()) {
        Ok(harness) => harness,
        Err(refusal) => panic!("the image was refused at admission: {refusal:?}"),
    };
    let described = harness
        .registry()
        .described(harness.identity())
        .expect("the admitted image has a describe");
    let words = |body: &[u8]| -> Vec<u32> {
        body.chunks_exact(4)
            .map(|w| u32::from_le_bytes(w.try_into().expect("a four-byte word")))
            .collect()
    };
    let media: Vec<&[u8]> = described
        .items
        .iter()
        .filter(|(tag, _)| *tag == D_ROUTE_MEDIA)
        .map(|(_, body)| body.as_slice())
        .collect();
    assert_eq!(media.len(), 1, "one D_ROUTE_MEDIA item");
    assert_eq!(media[0].len(), 16, "a RouteMediaRec, no tail");
    assert_eq!(
        words(media[0]),
        [Door::Sdp.route(), 1, MS_REMOTE | MS_MIRROR_ONLY, 0],
        "route, accepts, flags, _r"
    );
    assert!(
        described
            .items
            .iter()
            .any(|(tag, body)| *tag == D_ROUTE && words(&body[..4])[0] == Door::Sdp.route()),
        "the media route is a declared D_ROUTE"
    );
}

/// The bytes of a core-written stream head on a rendezvous exchange: the stream id (8 bytes LE), then
/// STREAM_KIND (StreamKindRec + the opening's word), then the transport's own head pairs unchanged.
fn stream_head(stream: u64, kind: u32, line: u32, word: &str, pairs: &[(&str, &str)]) -> Vec<u8> {
    use busbar_plugin_sdk::plane as p;
    use busbar_plugin_sdk::records::{tag as gt, Reply, Writer};
    let mut records = Reply::new();
    records
        .put_pod_tail(
            p::tag::STREAM_KIND,
            &p::StreamKindRec { kind, line },
            word.as_bytes(),
        )
        .expect("stream kind");
    for (name, value) in pairs {
        records
            .put_pair(gt::PAIR, name, value.as_bytes())
            .expect("transport pair");
    }
    [stream.to_le_bytes().as_slice(), records.as_bytes()].concat()
}

/// MEDIA-ANSWER-FIRST (INTERFACE-MOVE row 25, MC2): an SDP call's accept answer is the one RV_ACCEPT
/// followed at once by its walk, W_MEMBER = the call's member, and nothing else; the deferred FORWARD
/// is never beside the browser's answer (that answer asks core to wake the session), and the
/// FROM_CORE P_TIMER wake states it alone, restating exactly that walk, every want equal.
#[test]
fn an_sdp_accept_states_its_walk_and_the_later_forward_restates_it() {
    use busbar_plugin_sdk::plane as p;
    use busbar_plugin_test::PlaneOut;

    let harness = Harness::admit(&PLUGIN, FakeNeeds::new()).expect("admit");
    let port = harness.open_plane("walk-restated", SETTINGS).expect("open");
    let offer = case(Door::Sdp, Door::Sdp.pattern(), &[], 201);
    let mut call = port
        .request(&offer.req, b"v=0\r\n", &mut |_| {})
        .expect("request");
    // Every record of the accept answer, in order.
    let mut accepted: Vec<String> = Vec::new();
    port.piece(
        &mut call,
        p::FROM_CORE,
        0,
        p::P_ENTITLE,
        grant_answer().as_bytes(),
        &mut |o| match o {
            PlaneOut::Rendezvous { flags, .. } if flags == p::RV_ACCEPT => {
                accepted.push("accept".to_owned())
            }
            PlaneOut::Want(key, value) => accepted.push(format!("want {key:#x} {value:?}")),
            _ => accepted.push("other".to_owned()),
        },
    )
    .expect("admit offer");
    assert_eq!(
        accepted.len(),
        2,
        "the accept and its one want, nothing else: {accepted:?}"
    );
    assert_eq!(accepted[0], "accept");
    assert!(
        accepted[1].starts_with(&format!("want {:#x} ", p::W_MEMBER)),
        "W_MEMBER right after the accept: {accepted:?}"
    );
    // Core's answer to the browser: no FORWARD beside it (IF `piece`, MEDIA-ANSWER-FIRST: a
    // FORWARD beside a to-client record is a FAULT); the answer asks core to wake the session.
    let mut beside = 0;
    let mut woken = 0;
    port.piece(
        &mut call,
        p::FROM_CORE,
        1,
        p::P_RENDEZVOUS,
        b"busbar answer",
        &mut |o| match o {
            PlaneOut::Forward { .. } => beside += 1,
            PlaneOut::WakeAt(_) => woken += 1,
            _ => {}
        },
    )
    .expect("client rendezvous");
    assert_eq!(beside, 0, "no FORWARD beside the browser's answer");
    assert_eq!(woken, 1, "the answer asks core to wake the session");
    // The wake: the deferred FORWARD, alone, and the wants after it.
    let mut forwarded = 0;
    let mut restated: Vec<String> = Vec::new();
    port.piece(
        &mut call,
        p::FROM_CORE,
        0,
        p::P_TIMER,
        &[],
        &mut |o| match o {
            PlaneOut::Forward { .. } => forwarded += 1,
            PlaneOut::Want(key, value) if forwarded > 0 => {
                restated.push(format!("want {key:#x} {value:?}"))
            }
            _ => restated.push("other".to_owned()),
        },
    )
    .expect("the wake after the answer");
    assert_eq!(
        forwarded, 1,
        "the deferred FORWARD is stated once, in the wake"
    );
    assert_eq!(
        restated,
        accepted[1..].to_vec(),
        "the FORWARD restates the same walk, every want equal"
    );
}

/// An SDP call tells a media line from its event channel by the core-written STREAM_KIND record alone
/// (the first record after the stream id in the stream's one P_HEAD), never by which stream spoke first
/// or by the transport's own head pairs. The browser's offer is accepted on the client exchange
/// (RV_ACCEPT), the dialled leg opens by `mirror` = the client exchange only and takes RV_REMOTE on
/// exchange 0. A frame on a media line is never read as an event (it crosses to the other leg's same line); the far end's
/// channel events reach the browser's channel, and the browser's reach the far end's.
#[test]
fn an_sdp_call_routes_its_streams_by_the_core_written_stream_kind() {
    use busbar_plugin_sdk::plane as p;
    use busbar_plugin_sdk::records::{tag as gt, Reply, U32Rec, Writer};
    use busbar_plugin_test::{PlaneOut, TargetIn};

    let harness = Harness::admit(&PLUGIN, FakeNeeds::new()).expect("admit");
    let port = harness.open_plane("stream-kind", SETTINGS).expect("open");
    let offer = case(Door::Sdp, Door::Sdp.pattern(), &[], 201);
    let mut call = port
        .request(&offer.req, b"v=0\r\n", &mut |_| {})
        .expect("request");
    let mut rendezvous: Vec<(u32, u32)> = Vec::new();
    port.piece(
        &mut call,
        p::FROM_CORE,
        0,
        p::P_ENTITLE,
        grant_answer().as_bytes(),
        &mut |o| {
            if let PlaneOut::Rendezvous {
                exchange, flags, ..
            } = o
            {
                rendezvous.push((exchange, flags));
            }
        },
    )
    .expect("admit offer");
    assert_eq!(
        rendezvous,
        [(1, p::RV_ACCEPT)],
        "the browser's offer is accepted on the client exchange"
    );
    port.piece(
        &mut call,
        p::FROM_CORE,
        1,
        p::P_RENDEZVOUS,
        b"busbar answer",
        &mut |_| {},
    )
    .expect("client rendezvous");
    let target = TargetIn {
        attempt: 0,
        flags: 0,
        protocol: "openai_realtime",
        member: "realtime",
        base_path: "",
        upstream: "rt",
        provider: "rt",
        params: &[],
        admission: &[],
    };
    let mut carriers = Vec::new();
    let mut pairs: Vec<(String, Vec<u8>)> = Vec::new();
    port.upstream(&mut call, &target, &mut |o| match o {
        PlaneOut::UpCarrier { carrier, .. } => carriers.push(carrier),
        PlaneOut::Header(name, value) => pairs.push((name.to_owned(), value.to_vec())),
        _ => {}
    })
    .expect("dial the leg");
    assert_eq!(carriers, [p::CARRIER_DATAGRAM]);
    assert_eq!(
        pairs,
        [("mirror".to_owned(), b"1".to_vec())],
        "the leg opens by mirror = the client exchange alone"
    );
    port.piece(
        &mut call,
        p::FROM_CORE,
        0,
        p::P_RENDEZVOUS,
        b"local offer",
        &mut |_| {},
    )
    .expect("the leg's local offer");
    let mut placed = Reply::new();
    placed
        .put_pod(gt::H_STATUS, &U32Rec { value: 201, _r: 0 })
        .expect("status");
    placed
        .put_pair(gt::PAIR, "location", b"/v1/realtime/calls/rtc_provider")
        .expect("location");
    port.piece(
        &mut call,
        p::FROM_UPSTREAM,
        1,
        p::P_HEAD,
        placed.as_bytes(),
        &mut |_| {},
    )
    .expect("the provider placed the call");
    port.piece(
        &mut call,
        p::FROM_UPSTREAM,
        1,
        p::P_BODY,
        b"provider answer",
        &mut |_| {},
    )
    .expect("remote description");
    let mut remote = Vec::new();
    port.piece(&mut call, p::FROM_UPSTREAM, 1, p::P_END, b"", &mut |o| {
        if let PlaneOut::Rendezvous {
            exchange,
            flags,
            description,
        } = o
        {
            remote.push((exchange, flags, description.to_owned()));
        }
    })
    .expect("answer the browser");
    assert_eq!(
        remote,
        [(0, p::RV_REMOTE, "provider answer".to_owned())],
        "RV_REMOTE on exchange 0 alone"
    );

    // The streams' heads, as core writes them: a media line first on each leg, then the channel. The
    // transport's own pairs ride after STREAM_KIND and say nothing the plane routes by.
    let heads = [
        (
            p::FROM_CLIENT,
            1,
            stream_head(2, p::SK_MEDIA, 0, "audio", &[("label", "oai-events")]),
        ),
        (
            p::FROM_CLIENT,
            1,
            stream_head(5, p::SK_CHANNEL, 1, "oai-events", &[]),
        ),
        (
            p::FROM_UPSTREAM,
            0,
            stream_head(4, p::SK_MEDIA, 0, "audio", &[]),
        ),
        (
            p::FROM_UPSTREAM,
            0,
            stream_head(9, p::SK_CHANNEL, 1, "oai-events", &[]),
        ),
    ];
    for (from, exchange, head) in &heads {
        let mut said = 0;
        port.piece(&mut call, *from, *exchange, p::P_HEAD, head, &mut |o| {
            if matches!(o, PlaneOut::ExMsg { .. } | PlaneOut::Msg { .. }) {
                said += 1;
            }
        })
        .expect("a stream head");
        assert_eq!(said, 0, "a head is no message");
    }

    let append = br#"{"type":"input_audio_buffer.append","audio":"AAAA"}"#;
    let on = |stream: u64, frame: &[u8]| [stream.to_le_bytes().as_slice(), frame].concat();
    let mut sent = |from: u32, exchange: u32, flags: u32, bytes: &[u8]| {
        let mut messages: Vec<(u32, u64)> = Vec::new();
        port.piece(&mut call, from, exchange, flags, bytes, &mut |o| {
            if let PlaneOut::ExMsg {
                exchange, stream, ..
            } = o
            {
                messages.push((exchange, stream));
            }
        })
        .expect("a message");
        messages
    };
    // A media line's frame is no channel event, even when its bytes read as one: it reaches the
    // other leg's media line of the same index and no channel.
    assert_eq!(
        sent(p::FROM_CLIENT, 1, p::P_BINARY, &on(2, append)),
        [(0, 4)],
        "the browser's media line reaches the far end's line 0 alone"
    );
    assert_eq!(
        sent(p::FROM_UPSTREAM, 0, p::P_BINARY, &on(4, append)),
        [(1, 2)],
        "the far end's media line reaches the browser's line 0 alone"
    );
    let created = br#"{"type":"session.created","event_id":"e1","session":{}}"#;
    assert_eq!(
        sent(p::FROM_UPSTREAM, 0, p::P_TEXT | p::P_FIN, &on(9, created)),
        [(1, 5)],
        "the far end's event reaches the browser's channel"
    );
    assert_eq!(
        sent(p::FROM_CLIENT, 1, p::P_TEXT | p::P_FIN, &on(5, append)),
        [(0, 9)],
        "the browser's event reaches the far end's channel"
    );
    port.end(call, &mut |_| {}).expect("end");
}

/// What one SDP-call step wrote, as readable labels in order.
fn call_labels(out: busbar_plugin_test::PlaneOut<'_>, seen: &mut Vec<String>) {
    use busbar_plugin_test::PlaneOut;
    match out {
        PlaneOut::Respond { status } => seen.push(format!("respond {status}")),
        PlaneOut::Header(name, value) => {
            seen.push(format!("{name}: {}", String::from_utf8_lossy(value)))
        }
        PlaneOut::Body(body) => seen.push(format!("body {}", String::from_utf8_lossy(body))),
        PlaneOut::End => seen.push("end".into()),
        PlaneOut::Forward { .. } => seen.push("forward".into()),
        PlaneOut::UpCarrier { carrier, .. } => seen.push(format!("open exchange 0 by {carrier}")),
        PlaneOut::UpNew { exchange, .. } => seen.push(format!("dial exchange {exchange}")),
        PlaneOut::Rendezvous {
            exchange, flags, ..
        } => seen.push(format!("rendezvous {exchange} {flags}")),
        PlaneOut::Finish => seen.push("finish".into()),
        PlaneOut::Ledger {
            thing: busbar_plane_streams::plane::PER_SESSION,
            total_micros: amount,
        } => seen.push(format!("session fee {}", amount / MICROS)),
        _ => {}
    }
}

/// Core dials the mirrored leg only once the browser's lines settle, and the browser opens them only
/// once it has busbar's answer: so the browser is answered (201 `application/sdp`, busbar's answer,
/// `location` = busbar's call) as soon as core's RV_ACCEPT answer arrives, before exchange 0 opens
/// and before any provider dial, and the session stays held. The provider's answer then rides
/// RV_REMOTE on exchange 0 and nothing more is said to the browser; a provider that refuses the call
/// ends the session in-session (FINISH, no second response), its fee never incurred.
#[test]
fn an_sdp_call_answers_the_browser_before_any_provider_dial() {
    use busbar_plugin_sdk::plane as p;
    use busbar_plugin_sdk::records::{tag as gt, Reply, U32Rec, Writer};

    let harness = Harness::admit(&PLUGIN, FakeNeeds::new()).expect("admit");
    let port = harness.open_plane("answer-first", SETTINGS).expect("open");
    for provider_status in [201, 500] {
        let offer = case(Door::Sdp, Door::Sdp.pattern(), &[], 201);
        let mut call = port
            .request(&offer.req, b"v=0\r\n", &mut |_| {})
            .expect("request");
        port.piece(
            &mut call,
            p::FROM_CORE,
            0,
            p::P_ENTITLE,
            grant_answer().as_bytes(),
            &mut |_| {},
        )
        .expect("admit offer");
        let mut answered = Vec::new();
        let mut woken = 0;
        port.piece(
            &mut call,
            p::FROM_CORE,
            1,
            p::P_RENDEZVOUS,
            b"busbar answer",
            &mut |o| {
                if matches!(o, busbar_plugin_test::PlaneOut::WakeAt(_)) {
                    woken += 1;
                }
                call_labels(o, &mut answered)
            },
        )
        .expect("core's answer to the browser's offer");
        let location = answered
            .iter()
            .find_map(|l| l.strip_prefix("location: "))
            .expect("the browser is told busbar's call")
            .to_owned();
        assert!(
            location.starts_with("/v1/realtime/calls/rtc_"),
            "{location}"
        );
        assert_eq!(
            answered,
            [
                "respond 201".to_owned(),
                "content-type: application/sdp".to_owned(),
                format!("location: {location}"),
                "body busbar answer".to_owned(),
                "end".to_owned(),
            ],
            "the browser is answered at once, with no FORWARD beside it"
        );
        // A FORWARD beside a to-client record is a FAULT (IF `piece`, MEDIA-ANSWER-FIRST): the
        // answer asks core to wake the session, and the member is selected alone in that wake.
        assert_eq!(woken, 1, "the answer asks core to wake the session");
        let mut selected = Vec::new();
        port.piece(&mut call, p::FROM_CORE, 0, p::P_TIMER, &[], &mut |o| {
            call_labels(o, &mut selected)
        })
        .expect("the wake after the answer");
        assert_eq!(
            selected,
            ["forward".to_owned()],
            "the member is selected alone, in the wake after the answer"
        );
        let target = busbar_plugin_test::TargetIn {
            attempt: 0,
            flags: 0,
            protocol: "openai_realtime",
            member: "realtime",
            base_path: "",
            upstream: "rt",
            provider: "rt",
            params: &[],
            admission: &[],
        };
        let mut dialled = Vec::new();
        port.upstream(&mut call, &target, &mut |o| call_labels(o, &mut dialled))
            .expect("dial the leg");
        assert_eq!(
            dialled,
            [
                format!("open exchange 0 by {}", p::CARRIER_DATAGRAM),
                "mirror: 1".to_owned()
            ]
        );
        let mut placing = Vec::new();
        port.piece(
            &mut call,
            p::FROM_CORE,
            0,
            p::P_RENDEZVOUS,
            b"local offer",
            &mut |o| call_labels(o, &mut placing),
        )
        .expect("the leg's local offer");
        assert_eq!(placing.first().map(String::as_str), Some("dial exchange 1"));
        assert!(!placing.iter().any(|l| l.starts_with("respond")));
        let mut placed = Reply::new();
        placed
            .put_pod(
                gt::H_STATUS,
                &U32Rec {
                    value: provider_status,
                    _r: 0,
                },
            )
            .expect("status");
        let mut after = Vec::new();
        port.piece(
            &mut call,
            p::FROM_UPSTREAM,
            1,
            p::P_HEAD,
            placed.as_bytes(),
            &mut |o| call_labels(o, &mut after),
        )
        .expect("the provider's head");
        port.piece(
            &mut call,
            p::FROM_UPSTREAM,
            1,
            p::P_BODY,
            b"provider answer",
            &mut |o| call_labels(o, &mut after),
        )
        .expect("the provider's body");
        port.piece(&mut call, p::FROM_UPSTREAM, 1, p::P_END, b"", &mut |o| {
            call_labels(o, &mut after)
        })
        .expect("the provider's answer is whole");
        assert!(
            !after.iter().any(|l| l.starts_with("respond") || l == "end"),
            "{provider_status}: the browser was answered once, already: {after:?}"
        );
        if provider_status == 201 {
            assert_eq!(
                after.first().map(String::as_str),
                Some(format!("rendezvous 0 {}", p::RV_REMOTE).as_str())
            );
            assert!(!after.contains(&"finish".to_owned()), "the call goes on");
        } else {
            assert!(after.contains(&"finish".to_owned()), "{after:?}");
            assert!(!after.iter().any(|l| l.starts_with("rendezvous")));
            assert!(!after.contains(&"session fee 1".to_owned()), "{after:?}");
        }
        port.end(call, &mut |_| {}).expect("end");
    }
}

/// An SDP call on `$port` taken to the point the provider placed it and the browser was answered:
/// the offer accepted, the leg dialled by `mirror`, the provider's answer handed on as RV_REMOTE.
macro_rules! answered_sdp_call {
    ($port:expr) => {{
        use busbar_plugin_sdk::plane as p;
        use busbar_plugin_sdk::records::{tag as gt, Reply, U32Rec, Writer};
        let port = $port;
        let offer = case(Door::Sdp, Door::Sdp.pattern(), &[], 201);
        let mut call = port
            .request(&offer.req, b"v=0\r\n", &mut |_| {})
            .expect("request");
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
            b"busbar answer",
            &mut |_| {},
        )
        .expect("client rendezvous");
        let target = busbar_plugin_test::TargetIn {
            attempt: 0,
            flags: 0,
            protocol: "openai_realtime",
            member: "realtime",
            base_path: "",
            upstream: "rt",
            provider: "rt",
            params: &[],
            admission: &[],
        };
        port.upstream(&mut call, &target, &mut |_| {})
            .expect("dial the leg");
        port.piece(
            &mut call,
            p::FROM_CORE,
            0,
            p::P_RENDEZVOUS,
            b"local offer",
            &mut |_| {},
        )
        .expect("the leg's local offer");
        let mut placed = Reply::new();
        placed
            .put_pod(gt::H_STATUS, &U32Rec { value: 201, _r: 0 })
            .expect("status");
        port.piece(
            &mut call,
            p::FROM_UPSTREAM,
            1,
            p::P_HEAD,
            placed.as_bytes(),
            &mut |_| {},
        )
        .expect("the provider placed the call");
        port.piece(
            &mut call,
            p::FROM_UPSTREAM,
            1,
            p::P_BODY,
            b"provider answer",
            &mut |_| {},
        )
        .expect("remote description");
        port.piece(&mut call, p::FROM_UPSTREAM, 1, p::P_END, b"", &mut |_| {})
            .expect("answer the browser");
        call
    }};
}

/// The EX_MSGs one piece answered: (exchange, flags, stream, payload).
type Sent = Vec<(u32, u32, u64, Vec<u8>)>;

/// A placed call carries its audio: each media line of one leg is relayed to the other leg's media
/// line of the same STREAM_KIND line index (the browser's line 0 to the provider's line 0 on exchange
/// 0, and back on exchange 1), its message flags as the piece said. Nothing crosses before both
/// lines' heads have arrived, a line with no peer reaches nothing, and a media frame is never sent on
/// a stream without a head.
#[test]
fn an_sdp_call_relays_each_media_line_to_the_other_legs_same_line() {
    use busbar_plugin_sdk::plane as p;
    use busbar_plugin_test::PlaneOut;

    let harness = Harness::admit(&PLUGIN, FakeNeeds::new()).expect("admit");
    let port = harness.open_plane("media-relay", SETTINGS).expect("open");
    let mut call = answered_sdp_call!(&port);
    let mut piece = |from: u32, exchange: u32, flags: u32, bytes: &[u8]| -> Sent {
        let mut sent = Sent::new();
        port.piece(&mut call, from, exchange, flags, bytes, &mut |o| {
            if let PlaneOut::ExMsg {
                exchange,
                flags,
                stream,
                bytes,
            } = o
            {
                sent.push((exchange, flags, stream, bytes.to_vec()));
            }
        })
        .expect("a piece");
        sent
    };
    let on = |stream: u64, frame: &[u8]| [stream.to_le_bytes().as_slice(), frame].concat();
    let rtp_in: &[u8] = b"\x80\x6f\x00\x01caller audio";
    let rtp_out: &[u8] = b"\x80\x6f\x00\x01provider audio";

    // The provider's line 0 is named first: its audio has no peer on the browser's leg yet.
    let far_line = stream_head(4, p::SK_MEDIA, 0, "audio", &[]);
    assert!(piece(p::FROM_UPSTREAM, 0, p::P_HEAD, &far_line).is_empty());
    assert!(
        piece(p::FROM_UPSTREAM, 0, p::P_BINARY | p::P_FIN, &on(4, rtp_out)).is_empty(),
        "nothing crosses before both heads"
    );
    // A browser frame on a stream with no head yet crosses nowhere.
    assert!(
        piece(p::FROM_CLIENT, 1, p::P_BINARY | p::P_FIN, &on(2, rtp_in)).is_empty(),
        "no frame on a stream without a head"
    );
    for head in [
        stream_head(2, p::SK_MEDIA, 0, "audio", &[]),
        stream_head(5, p::SK_CHANNEL, 1, "oai-events", &[]),
        stream_head(7, p::SK_MEDIA, 2, "video", &[]),
    ] {
        assert!(piece(p::FROM_CLIENT, 1, p::P_HEAD, &head).is_empty());
    }
    assert_eq!(
        piece(p::FROM_CLIENT, 1, p::P_BINARY | p::P_FIN, &on(2, rtp_in)),
        [(0, p::MSG_BINARY | p::MSG_FIN, 4, rtp_in.to_vec())],
        "the browser's line 0 reaches the provider's line 0"
    );
    assert_eq!(
        piece(p::FROM_UPSTREAM, 0, p::P_BINARY, &on(4, rtp_out)),
        [(1, p::MSG_BINARY, 2, rtp_out.to_vec())],
        "the provider's line 0 reaches the browser's line 0, flags as the piece said"
    );
    assert!(
        piece(p::FROM_CLIENT, 1, p::P_BINARY | p::P_FIN, &on(7, rtp_in)).is_empty(),
        "a line with no peer on the other leg reaches nothing"
    );
    port.end(call, &mut |_| {}).expect("end");
}

/// An event is never sent to a leg on a stream that leg's STREAM_KIND did not name its channel: one
/// that arrives before the channel's head is held (at most eight, oldest first) and sent on the
/// channel once its head arrives; the ninth and later are dropped.
#[test]
fn an_sdp_call_holds_events_until_the_other_legs_channel_is_named() {
    use busbar_plugin_sdk::plane as p;
    use busbar_plugin_test::PlaneOut;

    let harness = Harness::admit(&PLUGIN, FakeNeeds::new()).expect("admit");
    let port = harness.open_plane("held-events", SETTINGS).expect("open");
    let mut call = answered_sdp_call!(&port);
    let mut piece = |from: u32, exchange: u32, flags: u32, bytes: &[u8]| -> Sent {
        let mut sent = Sent::new();
        port.piece(&mut call, from, exchange, flags, bytes, &mut |o| {
            if let PlaneOut::ExMsg {
                exchange,
                flags,
                stream,
                bytes,
            } = o
            {
                sent.push((exchange, flags, stream, bytes.to_vec()));
            }
        })
        .expect("a piece");
        sent
    };
    let on = |stream: u64, frame: &[u8]| [stream.to_le_bytes().as_slice(), frame].concat();
    let append = |n: usize| {
        format!(r#"{{"type":"input_audio_buffer.append","event_id":"e{n}","audio":"AAAA"}}"#)
    };

    let channel = stream_head(5, p::SK_CHANNEL, 1, "oai-events", &[]);
    assert!(piece(p::FROM_CLIENT, 1, p::P_HEAD, &channel).is_empty());
    for n in 0..10 {
        assert!(
            piece(
                p::FROM_CLIENT,
                1,
                p::P_TEXT | p::P_FIN,
                &on(5, append(n).as_bytes())
            )
            .is_empty(),
            "event {n}: the provider's channel has no head yet"
        );
    }
    let released = piece(
        p::FROM_UPSTREAM,
        0,
        p::P_HEAD,
        &stream_head(9, p::SK_CHANNEL, 1, "oai-events", &[]),
    );
    assert_eq!(released.len(), 8, "at most eight events are held");
    for (n, (exchange, _, stream, bytes)) in released.iter().enumerate() {
        assert_eq!((*exchange, *stream), (0, 9), "event {n}");
        let event: serde_json::Value = serde_json::from_slice(bytes).expect("an event");
        assert_eq!(event["event_id"], format!("e{n}"), "oldest first");
    }
    port.end(call, &mut |_| {}).expect("end");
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
fn gemini_frames(settings: &[u8], flags: u32, messages: &[&[u8]]) -> Vec<serde_json::Value> {
    use busbar_plugin_sdk::plane as p;
    gemini_messages(
        settings,
        flags,
        messages
            .iter()
            .map(|frame| (p::FROM_CLIENT, p::P_TEXT | p::P_FIN, *frame)),
    )
}

fn gemini_messages<'a>(
    settings: &[u8],
    flags: u32,
    messages: impl IntoIterator<Item = (u32, u32, &'a [u8])>,
) -> Vec<serde_json::Value> {
    use busbar_plugin_sdk::plane as p;
    use busbar_plugin_test::{PlaneOut, TargetIn};
    let harness = Harness::admit(&PLUGIN, FakeNeeds::new()).expect("admit streaming");
    let port = harness
        .open_plane("voice-gate", settings)
        .expect("open streaming");
    let mut input = case(Door::Gemini, "/v1/realtime/gemini/rtc_a", &[], 101);
    input.req.flags = flags;
    let mut session = port.request(&input.req, b"", &mut |_| {}).expect("request");
    let target = TargetIn {
        attempt: 0,
        flags: 0,
        protocol: "gemini_live",
        member: "gemini-live",
        base_path: "",
        upstream: "voice",
        provider: "{}",
        params: &[],
        admission: &[],
    };
    port.upstream(&mut session, &target, &mut |_| {})
        .expect("attempt");
    // Accept the socket so the real unit owes its initial locked setup.
    use busbar_plugin_sdk::records::{tag as gt, Reply, U32Rec, Writer};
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
    for (from, flags, message) in messages {
        port.piece(&mut session, from, 0, flags, message, &mut |out| {
            assert_ne!(flags & p::P_FIN, 0, "an unfinished message produced output");
            match out {
                PlaneOut::UpMsg { flags, bytes } if from == p::FROM_CLIENT => {
                    assert_eq!(flags, p::MSG_TEXT | p::MSG_FIN);
                    frames.push(serde_json::from_slice(bytes).expect("upstream JSON"));
                }
                PlaneOut::Msg { flags, bytes } if from == p::FROM_UPSTREAM => {
                    assert_eq!(flags, p::MSG_TEXT | p::MSG_FIN);
                    frames.push(serde_json::from_slice(bytes).expect("caller JSON"));
                }
                _ => {}
            }
        })
        .expect("session frame");
    }
    port.end(session, &mut |_| {}).expect("release session");
    frames
}

#[test]
fn gemini_reassembles_both_directions_before_relaying_text_or_binary_json() {
    use busbar_plugin_sdk::plane as p;
    let provider = r#"{"usageMetadata":{"promptTokenCount":3},"label":"café"}"#.as_bytes();
    // The admitted wire model (another name is refused, 1ce58fa); the split falls in the label.
    let caller = r#"{"setup":{"model":"models/gemini-live","label":"café"}}"#.as_bytes();
    let split = |frame: &[u8]| frame.iter().position(|byte| *byte == 0xc3).unwrap() + 1;
    let (provider_start, provider_end) = provider.split_at(split(provider));
    let (caller_start, caller_end) = caller.split_at(split(caller));
    let frames = gemini_messages(
        SETTINGS,
        0,
        [
            (p::FROM_UPSTREAM, p::P_BINARY, provider_start),
            (p::FROM_CLIENT, p::P_TEXT, caller_start),
            (p::FROM_UPSTREAM, p::P_BINARY | p::P_FIN, provider_end),
            (p::FROM_CLIENT, p::P_TEXT | p::P_FIN, caller_end),
            (p::FROM_UPSTREAM, p::P_BINARY, b"{".as_slice()),
            (p::FROM_UPSTREAM, p::P_BINARY | p::P_FIN, &[0xff][..]),
            (p::FROM_UPSTREAM, p::P_TEXT | p::P_FIN, provider),
            (p::FROM_UPSTREAM, p::P_BINARY | p::P_FIN, provider),
        ],
    );
    let expected: serde_json::Value = serde_json::from_slice(provider).unwrap();
    assert_eq!(frames.len(), 4);
    assert_eq!(frames[0], expected);
    assert_eq!(frames[1]["setup"]["model"], "models/gemini-live");
    assert_eq!(frames[2], expected);
    assert_eq!(frames[3], expected);
}

#[test]
fn gemini_setup_uses_the_wire_model_when_the_section_has_no_default() {
    let settings = br#"{"models":{"voice":{"provider":"g","upstream_model":"gemini-live"}},"doors":{"gemini":"voice"}}"#;
    let frames = gemini_frames(
        settings,
        0,
        &[
            br#"{"clientContent":{"turns":[{"role":"user","parts":[{"text":"hello"}]}],"turnComplete":true}}"#,
            br#"{"setup":{"model":"models/client-model"}}"#,
        ],
    );
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[0]["setup"]["model"], "models/gemini-live");
    assert_eq!(frames[1]["clientContent"]["turnComplete"], true);
}

#[test]
fn gated_voice_forces_output_transcription_on_every_setup() {
    // RQ_OUTPUT = 8, engine's additive output-gate ABI flag (kinds/plane.rs).
    for setup in [
        br#"{"setup":{"model":"models/gemini-live"}}"#.as_slice(),
        br#"{"setup":{"outputAudioTranscription":null}}"#,
        br#"{"setup":{"output_audio_transcription":null}}"#,
        br#"{"setup":{"outputAudioTranscription":null,"output_audio_transcription":null}}"#,
    ] {
        let frames = gemini_frames(SETTINGS, 8, &[setup]);
        assert_eq!(frames.len(), 1);
        let frame = &frames[0];
        assert_eq!(
            frame["setup"]["outputAudioTranscription"],
            serde_json::json!({})
        );
        assert_eq!(frame["setup"].get("output_audio_transcription"), None);
    }
}

#[test]
fn ungated_voice_keeps_the_callers_transcription_setting() {
    for (setup, expected) in [
        (
            br#"{"setup":{"model":"models/gemini-live"}}"#.as_slice(),
            None,
        ),
        (
            br#"{"setup":{"outputAudioTranscription":null}}"#,
            Some(serde_json::Value::Null),
        ),
    ] {
        let frames = gemini_frames(SETTINGS, 0, &[setup]);
        assert_eq!(frames.len(), 1);
        assert_eq!(
            frames[0]["setup"].get("outputAudioTranscription"),
            expected.as_ref()
        );
    }
}

#[test]
fn gated_voice_authors_transcription_in_the_initial_setup() {
    let frames = gemini_frames(SETTINGS, 8, &[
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
fn gated_voice_declines_incompatible_candidates_without_aborting_the_walk() {
    use busbar_plugin_sdk::plane as p;
    use busbar_plugin_test::{PlaneOut, TargetIn};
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
            protocol: dialect,
            member: "gemini-live",
            base_path: "",
            upstream: "voice",
            provider: "{}",
            params: &[],
            admission: &[],
        };
        let mut declined = false;
        port.upstream(&mut session, &target, &mut |out| match out {
            PlaneOut::Attempt { verdict, .. } => declined = verdict == p::ATT_DECLINE,
            _ => panic!("unexpected dial for an incompatible candidate"),
        })
        .unwrap();
        assert!(declined);
        let mut eligible = target;
        eligible.protocol = "gemini_live";
        let mut dialled = false;
        port.upstream(&mut session, &eligible, &mut |out| {
            if let PlaneOut::UpPath(_) = out {
                dialled = true;
            }
        })
        .unwrap();
        assert!(dialled);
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
    use busbar_plugin_sdk::plane as p;
    use busbar_plugin_sdk::records::{tag, Reply, U32Rec, Writer};
    use busbar_plugin_test::{PlaneOut, TargetIn};

    let harness = Harness::admit(&PLUGIN, FakeNeeds::new()).expect("admit streaming");
    let port = harness
        .open_plane("ending", SETTINGS)
        .expect("open streaming");
    for (reason, code) in [
        (p::END_DRAINING, "server_draining"),
        (p::END_REVOKED, "credential_revoked"),
        // A budget cut is core's close too: without the producer END its answer ends in a body
        // failure and core resets the feed holding the crossing report and this error.
        (p::END_BUDGET_EXHAUSTED, "budget_exhausted"),
    ] {
        let input = case(Door::Realtime, "/v1/realtime", &[], 101);
        let mut session = port.request(&input.req, b"", &mut |_| {}).expect("request");
        let target = TargetIn {
            attempt: 0,
            flags: 0,
            protocol: "openai_realtime",
            member: "realtime",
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

#[test]
fn a_socket_deadline_logs_once_when_it_renders_the_caller_frame() {
    use busbar_plugin_sdk::plane as p;
    use busbar_plugin_sdk::records::{tag as gt, Reply, U32Rec, Writer};
    use busbar_plugin_test::{PlaneOut, TargetIn};

    for door in [Door::Realtime, Door::Twilio] {
        let harness = Harness::admit(&PLUGIN, FakeNeeds::new()).expect("admit streaming");
        let plane = harness
            .open_plane(
                "socket-deadline",
                br#"{"models":{"voice":{"provider":"rt","upstream_model":"gpt-realtime"}},"doors":{"realtime":"voice","twilio":"voice"},"session_max_secs":3}"#,
            )
            .expect("open streaming");
        let path = door.pattern().replace("{call_id}", "rtc_timer");
        let input = case(door, &path, &[], 101);
        let mut session = plane
            .request(&input.req, b"", &mut |_| {})
            .expect("request");
        let target = TargetIn {
            attempt: 0,
            flags: 0,
            protocol: "openai_realtime",
            member: "gpt-realtime",
            base_path: "",
            upstream: "voice",
            provider: "rt",
            params: &[],
            admission: &[],
        };
        plane
            .upstream(&mut session, &target, &mut |_| {})
            .expect("attempt");
        let mut head = Reply::new();
        head.put_pod(gt::H_STATUS, &U32Rec { value: 101, _r: 0 })
            .expect("status");
        plane
            .piece(
                &mut session,
                p::FROM_UPSTREAM,
                0,
                p::P_HEAD,
                head.as_bytes(),
                &mut |_| {},
            )
            .expect("upgrade");

        let mut finishes = 0;
        for _ in 0..2 {
            plane
                .piece(&mut session, p::FROM_CORE, 0, p::P_TIMER, &[], &mut |out| {
                    finishes += usize::from(matches!(out, PlaneOut::Finish));
                })
                .expect("deadline");
        }
        assert_eq!(finishes, 1);
        let cuts = harness
            .logs()
            .iter()
            .filter(|line| line.code.ends_with("-7113"))
            .count();
        assert_eq!(cuts, usize::from(door == Door::Realtime), "{door:?}");
        plane.end(session, &mut |_| {}).expect("release session");
    }
}

#[test]
fn rejected_initial_media_offer_keeps_the_host_status() {
    use busbar_plugin_sdk::{
        fail::refused,
        plane as p,
        records::{Reply, Writer},
    };
    use busbar_plugin_test::PlaneOut;
    let harness = Harness::admit(&PLUGIN, FakeNeeds::new()).unwrap();
    let plane = harness.open_plane("sdp-refused", SETTINGS).unwrap();
    let input = case(Door::Sdp, "/v1/realtime/calls", &[], 400);
    let mut session = plane.request(&input.req, b"v=0\r\n", &mut |_| {}).unwrap();
    approve_sdp!(plane, session);
    let mut refusal = Reply::new();
    refusal
        .put_pod_tail(
            p::tag::REFUSAL,
            &p::RefusalRec {
                status: 400,
                code: refused::R_INVALID,
            },
            b"the media session description was refused",
        )
        .unwrap();
    let mut status = None;
    plane
        .piece(
            &mut session,
            p::FROM_CORE,
            1,
            p::P_RV_FAILED,
            refusal.as_bytes(),
            &mut |out| {
                if let PlaneOut::Respond { status: code } = out {
                    status = Some(code);
                }
            },
        )
        .unwrap();
    assert_eq!(status, Some(400));
}

#[test]
fn exhausted_socket_and_sdp_walks_return_the_dialect_quota_status() {
    use busbar_plugin_sdk::{
        fail::refused,
        plane as p,
        records::{Reply, Writer},
    };
    use busbar_plugin_test::PlaneOut;

    let harness = Harness::admit(&PLUGIN, FakeNeeds::new()).expect("admit streaming");
    let plane = harness
        .open_plane("socket-budget", SETTINGS)
        .expect("open streaming");
    let mut refusal = Reply::new();
    refusal
        .put_pod_tail(
            p::tag::REFUSAL,
            &p::RefusalRec {
                status: 402,
                code: refused::R_BUDGET,
            },
            b"spent",
        )
        .expect("refusal");

    // An SDP call whose browser already has its answer (core's RV_ACCEPT answer, sent at once)
    // ends in-session instead: no second response, one FINISH.
    for (door, path, answered) in [
        (Door::Realtime, "/v1/realtime", false),
        (Door::Sdp, "/v1/realtime/calls", false),
        (Door::Sdp, "/v1/realtime/calls", true),
    ] {
        let input = case(door, path, &[], 429);
        let mut session = plane
            .request(&input.req, b"v=0\r\n", &mut |_| {})
            .expect("request");
        if door == Door::Sdp {
            approve_sdp!(plane, session);
        }
        if answered {
            plane
                .piece(
                    &mut session,
                    p::FROM_CORE,
                    1,
                    p::P_RENDEZVOUS,
                    b"v=0\r\n",
                    &mut |_| {},
                )
                .expect("local answer");
        }
        let mut status = None;
        let mut body = Vec::new();
        let mut finishes = 0;
        plane
            .piece(
                &mut session,
                p::FROM_CORE,
                0,
                p::P_EXHAUSTED,
                refusal.as_bytes(),
                &mut |out| match out {
                    PlaneOut::Respond { status: code } => status = Some(code),
                    PlaneOut::Body(bytes) => body.extend_from_slice(bytes),
                    PlaneOut::Finish => finishes += 1,
                    _ => {}
                },
            )
            .expect("exhausted walk");
        if answered {
            assert_eq!(status, None, "the browser was answered once, already");
            assert!(body.is_empty(), "{body:?}");
        } else {
            assert_eq!(status, Some(429));
            let body: serde_json::Value = serde_json::from_slice(&body).expect("quota response");
            assert_eq!(body["error"]["code"], "insufficient_quota");
        }
        assert_eq!(finishes, 1);
        plane.end(session, &mut |_| {}).expect("release session");
    }
}

/// Monetary notices are core observations, never synthetic vendor rate limits or turn ends.
#[test]
fn low_balance_preserves_live_and_call_turns_and_rendered_cuts_are_diagnosed_once() {
    use busbar_plugin_sdk::plane as p;
    use busbar_plugin_test::PlaneOut;
    use serde_json::json;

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
        use busbar_plugin_sdk::records::{tag, Reply, U32Rec, Writer};
        let is_call = door == Door::Sdp;
        let exchange = u32::from(is_call);
        if is_call {
            approve_sdp!(plane, session);
        }
        let target = busbar_plugin_test::TargetIn {
            attempt: 0,
            flags: 0,
            protocol: door.provider().expect("provider dialect"),
            member: if door == Door::Gemini {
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
            // The browser is answered as soon as core's answer to its offer arrives.
            let mut answered = None;
            plane
                .piece(
                    &mut session,
                    p::FROM_CORE,
                    exchange,
                    p::P_RENDEZVOUS,
                    b"client answer",
                    &mut |out| {
                        if let PlaneOut::Respond { status: code } = out {
                            answered = Some(code);
                        }
                    },
                )
                .expect("client rendezvous");
            assert_eq!(answered, Some(201));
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
                .expect("the provider placed the call");
            assert_eq!(status, None, "the browser was answered already");
        }
        // 375 ms per frame in each door's wire format. Two open-turn frames bill one
        // second, then one more frame crosses the next billing boundary.
        let audio = match door {
            Door::Gemini => json!({"realtimeInput":{"audio":{
                "mimeType":"audio/pcm;rate=16000","data":"AAAA".repeat(4000)
            }}}),
            Door::Twilio => json!({
                "event":"media","streamSid":"MZ1","media":{"payload":"////".repeat(1000)}
            }),
            _ => json!({"type":"input_audio_buffer.append","audio":"AAAA".repeat(6000)}),
        };
        let audio = serde_json::to_vec(&audio).expect("audio frame");
        let frame = if door == Door::Sdp {
            [1u64.to_le_bytes().as_slice(), audio.as_slice()].concat()
        } else {
            audio
        };
        if door == Door::Twilio {
            let start = br#"{"event":"start","start":{"streamSid":"MZ1","callSid":"CA1","mediaFormat":{"encoding":"audio/x-mulaw","sampleRate":8000,"channels":1}}}"#;
            plane
                .piece(
                    &mut session,
                    p::FROM_CLIENT,
                    0,
                    p::P_TEXT | p::P_FIN,
                    start,
                    &mut |_| {},
                )
                .expect("start carrier");
            let mut losses = Vec::new();
            for _ in 0..2 {
                for frame in [
                    br#"{"event":"mark","streamSid":"MZ1","mark":{"name":"caller-mark"}}"#
                        .as_slice(),
                    br#"{"event":"dtmf","streamSid":"MZ1","dtmf":{"digit":"5"}}"#.as_slice(),
                ] {
                    plane
                        .piece(
                            &mut session,
                            p::FROM_CLIENT,
                            0,
                            p::P_TEXT | p::P_FIN,
                            frame,
                            &mut |out| {
                                if let PlaneOut::Audit {
                                    verdict,
                                    action,
                                    resource,
                                } = out
                                {
                                    assert_eq!(verdict, p::AUDIT_DEGRADED);
                                    assert_eq!(action, "streams.request_unrepresentable");
                                    losses.push(resource.to_owned());
                                }
                            },
                        )
                        .expect("translate carrier event");
                }
            }
            assert_eq!(
                losses,
                ["mark on openai_realtime", "dtmf on openai_realtime"]
            );
        }
        if is_call {
            // Core states each rendezvous stream's kind before its first message (STREAM_KIND).
            plane
                .piece(
                    &mut session,
                    p::FROM_CLIENT,
                    exchange,
                    p::P_HEAD,
                    &stream_head(1, p::SK_CHANNEL, 0, "oai-events", &[]),
                    &mut |_| {},
                )
                .expect("the browser's channel opens");
            plane
                .piece(
                    &mut session,
                    p::FROM_UPSTREAM,
                    0,
                    p::P_HEAD,
                    &stream_head(1, p::SK_CHANNEL, 0, "oai-events", &[]),
                    &mut |_| {},
                )
                .expect("the provider's channel opens");
        }

        // What this session stated for each thing: its latest LEDGER row (the latest total stands).
        let mut stated = std::collections::BTreeMap::<String, u64>::new();
        let mut open_seconds = Vec::new();
        for _ in 0..2 {
            let tail = if door == Door::Sdp {
                // Each RTC data-channel delivery from this transport is a whole message.
                frame.as_slice()
            } else {
                let (prefix, tail) = frame.split_at(frame.len() / 2);
                plane
                    .piece(
                        &mut session,
                        p::FROM_CLIENT,
                        exchange,
                        p::P_TEXT,
                        prefix,
                        &mut |_| panic!("unfinished audio produced an output"),
                    )
                    .expect("first half of audio");
                tail
            };
            plane
                .piece(
                    &mut session,
                    p::FROM_CLIENT,
                    exchange,
                    p::P_TEXT | p::P_FIN,
                    tail,
                    &mut |out| {
                        if let PlaneOut::Ledger {
                            thing: class,
                            total_micros: amount,
                        } = out
                        {
                            stated.insert(class.to_owned(), amount);
                            if class == "audio_seconds_in" {
                                open_seconds.push(amount / MICROS);
                            }
                        }
                    },
                )
                .expect("open turn");
        }
        assert_eq!(open_seconds, [1], "{door:?}: open turn has billable audio");

        if door == Door::Gemini {
            // Gemini can report usage before turnComplete. The open turn's report is stated with
            // the session's units as it arrives and settles once at the turn's end (60e9ffb,
            // a43f403, docs/voice.md): a caller leaving mid-turn never loses the reported tokens.
            let mut reported = Vec::new();
            plane
                .piece(
                    &mut session,
                    p::FROM_UPSTREAM,
                    0,
                    p::P_TEXT | p::P_FIN,
                    br#"{"usageMetadata":{"responseTokenCount":7,"totalTokenCount":7}}"#,
                    &mut |out| {
                        if let PlaneOut::Ledger {
                            thing: class,
                            total_micros: amount,
                        } = out
                        {
                            stated.insert(class.to_owned(), amount);
                            if class == "text_tokens_out" {
                                reported.push(amount / MICROS);
                            }
                        }
                    },
                )
                .expect("open-turn Gemini usage");
            assert_eq!(
                reported,
                [7],
                "the open turn's report is stated as it arrives"
            );
        }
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
        let mut continued_seconds = Vec::new();
        plane
            .piece(
                &mut session,
                p::FROM_CLIENT,
                exchange,
                p::P_TEXT | p::P_FIN,
                &frame,
                &mut |out| match out {
                    PlaneOut::UpMsg { .. } | PlaneOut::ExMsg { .. } => relayed += 1,
                    PlaneOut::Ledger {
                        thing: "text_tokens_out",
                        total_micros: amount,
                    } => {
                        panic!(
                            "{door:?}: tokens told already are never stated again: {}",
                            amount / MICROS
                        );
                    }
                    PlaneOut::Ledger {
                        thing: class,
                        total_micros: amount,
                    } => {
                        stated.insert(class.to_owned(), amount);
                        if class == "audio_seconds_in" {
                            continued_seconds.push(amount / MICROS);
                        }
                    }
                    _ => {}
                },
            )
            .expect("turn continues");
        assert!(relayed > 0, "{door:?}: warning preserves the open turn");
        assert_eq!(
            continued_seconds,
            [2],
            "{door:?}: the audio total after the audio admitted since, the warning aside"
        );
        assert_eq!(
            stated.get("audio_seconds_in"),
            Some(&(2 * MICROS)),
            "{door:?}: the latest row is the audio admitted before and after the warning"
        );
        let mut ending = [0; std::mem::size_of::<p::EndingRec>()];
        ending[..4].copy_from_slice(&p::END_BUDGET_EXHAUSTED.to_le_bytes());
        let mut finishes = 0;
        let mut settled_seconds = Vec::new();
        let mut settled_tokens = Vec::new();
        let mut rows = Vec::new();
        let mut marks = Vec::new();
        plane
            .piece(
                &mut session,
                p::FROM_CORE,
                0,
                p::P_ENDING,
                &ending,
                &mut |out| match out {
                    PlaneOut::Finish => finishes += 1,
                    PlaneOut::Ledger {
                        thing: class,
                        total_micros: amount,
                    } => {
                        match class {
                            "audio_seconds_in" => settled_seconds.push(amount),
                            "text_tokens_out" => settled_tokens.push(amount),
                            _ => {}
                        }
                        rows.push((class.to_owned(), amount));
                        stated.insert(class.to_owned(), amount);
                    }
                    PlaneOut::LedgerUnread { reason } => marks.push(reason),
                    _ => {}
                },
            )
            .expect("budget cut");
        assert_eq!(finishes, 1);
        // The cut states only the totals that moved since the session last told core
        // (session_ms, measured again at the cut, aside), so no row repeats audio or a report
        // already stated; a turn whose report came is not truncated (CUT RULE s3 for one whose
        // report never came).
        let grown: Vec<_> = rows
            .iter()
            .filter(|(class, _)| class != "session_ms")
            .collect();
        println!("{door:?}: P_ENDING rows {rows:?}, marks {marks:?}, stated {stated:?}");
        assert!(
            grown.is_empty() && settled_seconds.is_empty() && settled_tokens.is_empty(),
            "{door:?}: the cut restates nothing already told: {rows:?}"
        );
        assert_eq!(
            stated.get("audio_seconds_in"),
            Some(&(2 * MICROS)),
            "{door:?}"
        );
        if door == Door::Gemini {
            assert!(marks.is_empty(), "{door:?}: the report came: {marks:?}");
            assert_eq!(stated.get("text_tokens_out"), Some(&(7 * MICROS)));
        } else {
            assert_eq!(
                marks,
                [busbar_plugin_sdk::records::ledger::LU_TRUNCATED],
                "{door:?}: one truncated mark"
            );
        }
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
        // The last word states only totals that moved: the audio and the report, told already, are not
        // stated again, and the latest rows over the session are their totals.
        let mut last = std::collections::BTreeMap::<String, u64>::new();
        plane
            .end(session, &mut |out| {
                if let PlaneOut::Ledger {
                    thing: class,
                    total_micros: amount,
                } = out
                {
                    last.insert(class.to_owned(), amount);
                    stated.insert(class.to_owned(), amount);
                }
            })
            .expect("release session");
        assert_eq!(last.get("audio_seconds_in"), None, "{door:?}: {last:?}");
        assert_eq!(last.get("text_tokens_out"), None, "{door:?}: {last:?}");
        assert_eq!(
            stated.get("audio_seconds_in"),
            Some(&(2 * MICROS)),
            "{door:?}"
        );
        if door == Door::Gemini {
            assert_eq!(
                stated.get("text_tokens_out"),
                Some(&(7 * MICROS)),
                "the report, settled once"
            );
        }
        assert!(
            last.get(busbar_plane_streams::plane::PER_SESSION)
                .copied()
                .unwrap_or(0)
                <= MICROS,
            "{door:?}: never a second fee: {last:?}"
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
    use busbar_plugin_sdk::plane as p;
    use busbar_plugin_sdk::records::{tag as gt, Reply, U32Rec, Writer};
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
        protocol: far,
        member: if live { "gemini-live" } else { "realtime" },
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
            // The browser is answered here, before the call is placed: `Location` names busbar's call.
            &mut |out| {
                if let PlaneOut::Header("location", value) = out {
                    let id = std::str::from_utf8(value)
                        .unwrap()
                        .rsplit('/')
                        .next()
                        .unwrap();
                    path = door.pattern().replace("{call_id}", id);
                }
            },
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
        port.piece(&mut call, p::FROM_UPSTREAM, 1, p::P_END, b"", &mut |_| {})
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
    use busbar_plugin_sdk::plane as p;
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
    use busbar_plugin_sdk::plane as p;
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
    use busbar_plugin_sdk::plane as p;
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
    use busbar_plugin_sdk::plane as p;
    let fin = p::P_TEXT | p::P_FIN;
    let deliveries = socket_pieces(Door::Twilio,p::RQ_OUTPUT,&[
        (p::FROM_UPSTREAM,fin,br#"{"type":"session.created","session":{"id":"s"}}"#),
        (p::FROM_CLIENT,fin,br#"{"event":"start","start":{"streamSid":"MZ1","callSid":"CA1","mediaFormat":{"encoding":"audio/x-mulaw","sampleRate":8000,"channels":1}}}"#),
        // Realtime truncates only content part 0, stated explicitly (66764cc): the mark counts it.
        (p::FROM_UPSTREAM,fin,br#"{"type":"response.output_audio.delta","item_id":"i","output_index":0,"content_index":0,"delta":"AAA="}"#),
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
    use busbar_plugin_sdk::plane as p;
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
    use busbar_plugin_sdk::plane as p;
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
    use busbar_plugin_sdk::plane as p;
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
    use busbar_plugin_sdk::plane as p;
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
    use busbar_plugin_sdk::plane as p;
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
    use busbar_plugin_sdk::plane as p;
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
    use busbar_plugin_sdk::plane as p;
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
    use busbar_plugin_sdk::plane as p;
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
    use busbar_plugin_sdk::{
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
        protocol: "gemini_live",
        member: "wire",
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
                    PlaneOut::Ledger {
                        thing: busbar_plane_streams::plane::PER_SESSION,
                        total_micros: amount,
                    } => panic!(
                        "no fee is owed here, so none is stated: {}",
                        amount / MICROS
                    ),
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
                    PlaneOut::Ledger {
                        thing: busbar_plane_streams::plane::PER_SESSION,
                        total_micros: amount,
                    } => fee += amount / MICROS,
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
                if let PlaneOut::Ledger {
                    thing: busbar_plane_streams::plane::PER_SESSION,
                    total_micros: amount,
                    } = o
                {
                    panic!("the fee was stated with the setup (or never owed): the last word states none: {}", amount / MICROS);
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
                    busbar_plugin_sdk::plane::W_MEMBER,
                    value,
                ) = o
                {
                    walked = Some(format!("{value:?}"));
                }
            })
            .expect("configured door");
        assert_eq!(walked, Some(format!("Text({entry:?})")));
        use busbar_plugin_sdk::{
            plane as p,
            records::{tag as gt, Reply, U32Rec, Writer},
        };
        use busbar_plugin_test::{PlaneOut, TargetIn};
        let target = TargetIn {
            attempt: 0,
            flags: 0,
            protocol: door.provider().unwrap(),
            member: if door == Door::Gemini {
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
    use busbar_plugin_sdk::plane as p;
    use busbar_plugin_sdk::records::{tag as gt, Reply, U32Rec, Writer};
    use busbar_plugin_test::{PlaneOut, TargetIn};

    let harness = Harness::admit(&PLUGIN, FakeNeeds::new()).expect("admit");
    let port = harness.open_plane("bridge", SETTINGS).expect("open");
    let mut input = case(Door::Realtime, "/v1/realtime", &[], 101);
    input.req.query = "model=live";
    let mut session = port.request(&input.req, b"", &mut |_| {}).expect("request");
    let target = TargetIn {
        attempt: 0,
        flags: 0,
        protocol: "gemini_live",
        member: "gemini-live",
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
    let configured = translated_piece!(
        port,
        &mut session,
        p::FROM_CLIENT,
        p::P_TEXT | p::P_FIN,
        update
    );
    let setup: Vec<_> = configured.iter().filter(|(l, _)| l == "far").collect();
    assert_eq!(setup.len(), 1, "one setup: {configured:?}");
    assert_eq!(setup[0].1["setup"]["model"], "models/gemini-live");

    let ready = translated_piece!(
        port,
        &mut session,
        p::FROM_UPSTREAM,
        p::P_TEXT | p::P_FIN,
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
        p::P_TEXT | p::P_FIN,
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
        p::P_TEXT | p::P_FIN,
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
    use busbar_plugin_sdk::fail::refused;
    use busbar_plugin_sdk::plane as p;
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
        protocol: "gemini_live",
        member: "gemini-live",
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
    use busbar_plugin_sdk::plane as p;
    use busbar_plugin_sdk::records::{tag, Reply, U32Rec, Writer};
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
            protocol: "gemini_live",
            member: "gemini-live",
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
        port.piece(&mut session,p::FROM_CLIENT,0,p::P_TEXT | p::P_FIN,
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
        use busbar_plugin_sdk::plane as p;
        use busbar_plugin_sdk::records::{tag as gt, Reply, U32Rec, Writer};
        use busbar_plugin_test::{PlaneOut, TargetIn};
        let input = case(Door::Gemini, "/v1/realtime/gemini/rtc_a", &[], 101);
        let mut session = port.request(&input.req, b"", &mut |_| {}).expect("request");
        let target = TargetIn {
            attempt: 0,
            flags: 0,
            protocol: "openai_realtime",
            member: "realtime",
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
    use busbar_plugin_sdk::plane as p;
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
        p::P_TEXT | p::P_FIN,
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
        p::P_TEXT | p::P_FIN,
        br#"{"setup":{"model":"models/realtime"}}"#
    );
    let far: Vec<_> = configured.iter().filter(|(l, _)| l == "far").collect();
    assert_eq!(far.len(), 1, "one session.update: {configured:?}");
    assert_eq!(far[0].1["type"], "session.update");
    let ready = translated_piece!(
        port,
        &mut session,
        p::FROM_UPSTREAM,
        p::P_TEXT | p::P_FIN,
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
    use busbar_plugin_sdk::{fail::refused, plane as p};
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
        p::P_TEXT | p::P_FIN,
        br#"{"setup":{"model":"models/another"}}"#,
        &mut |o| match o {
            PlaneOut::Ledger {
                thing: busbar_plane_streams::plane::PER_SESSION,
                total_micros: amount,
            } => fee += amount / MICROS,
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
        if let PlaneOut::Ledger {
            thing: busbar_plane_streams::plane::PER_SESSION,
            total_micros: amount,
        } = o
        {
            panic!(
                "no fee is owed here, so none is stated: {}",
                amount / MICROS
            );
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
    use busbar_plugin_sdk::plane as p;
    use busbar_plugin_sdk::records::{tag, Reply, U32Rec, Writer};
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
            protocol: "gemini_live",
            member: "gemini-live",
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
            p::P_TEXT | p::P_FIN,
            start,
            &mut |_| {},
        )
        .expect("start the carrier");
        // The piece may end the session or refuse the frame; what it logged is the point here.
        let ended = port.piece(
            &mut session,
            from,
            0,
            p::P_TEXT | p::P_FIN,
            frame,
            &mut |_| {},
        );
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

/// The latest LEDGER row per thing, over every piece and the final answer, is its total. Owner rule UNREADABLE USAGE: a
/// report that cannot be read states nothing (no floor is ever stated), the turn it rides on still ends,
/// and the session states one LEDGER_UNREAD record (INTERFACE-MOVE row 11, reason LU_UNREADABLE),
/// exactly once, however many unreadable reports it sees.
#[test]
fn gemini_checkpoints_preserve_the_sources_of_settled_output_text() {
    use busbar_plugin_sdk::plane as p;
    use busbar_plugin_sdk::records::{tag as gt, Reply, U32Rec, Writer};
    use busbar_plugin_test::{PlaneOut, TargetIn};
    use std::collections::BTreeMap;

    const COMPLETE: &[u8] = br#"{"serverContent":{"turnComplete":true}}"#;
    const TEN: &[u8] =
        br#"{"usageMetadata":{"responseTokenCount":10},"serverContent":{"turnComplete":true}}"#;
    const FIVE: &[u8] = br#"{"usageMetadata":{"responseTokenCount":5}}"#;
    const UNREAD: &[u8] = br#"{"usageMetadata":false}"#;
    const FINAL_UNREAD: &[u8] = br#"{"usageMetadata":false,"serverContent":{"turnComplete":true}}"#;
    // (frame, the reported output text tokens stated after it, the session is marked unread).
    type Step = (&'static [u8], u64, bool);
    // Each row gives every piece's expected reported subtotal and mark, and the final end answer.
    let cases: &[(&[Step], (u64, bool))] = &[
        (
            &[
                (TEN, 10, false),
                (UNREAD, 10, true),
                (FIVE, 15, true),
                (COMPLETE, 15, true),
            ],
            (15, true),
        ),
        (
            &[
                (TEN, 10, false),
                (FIVE, 15, false),
                (FINAL_UNREAD, 15, true),
                (FIVE, 20, true),
                (COMPLETE, 20, true),
                (UNREAD, 20, true),
                (COMPLETE, 20, true),
            ],
            (20, true),
        ),
        (
            &[
                (FINAL_UNREAD, 0, true),
                (FIVE, 5, true),
                (COMPLETE, 5, true),
            ],
            (5, true),
        ),
        (&[(TEN, 10, false), (UNREAD, 10, true)], (10, true)),
        (
            &[(COMPLETE, 0, false), (UNREAD, 0, true), (b"{}", 0, true)],
            (0, true),
        ),
    ];
    let harness = Harness::admit(&PLUGIN, FakeNeeds::new()).expect("admit streaming");
    let plane = harness.open_plane("settlement", SETTINGS).expect("open");
    let input = case(Door::Gemini, "/v1/realtime/gemini/rtc_a", &[], 101);
    let target = TargetIn {
        attempt: 0,
        flags: 0,
        protocol: "gemini_live",
        member: "gemini-live",
        base_path: "",
        upstream: "voice",
        provider: "{}",
        params: &[],
        admission: &[],
    };
    let mut head = Reply::new();
    head.put_pod(gt::H_STATUS, &U32Rec { value: 101, _r: 0 })
        .expect("status");
    for &(steps, final_totals) in cases {
        let mut session = plane
            .request(&input.req, b"", &mut |_| {})
            .expect("request");
        plane
            .upstream(&mut session, &target, &mut |_| {})
            .expect("attempt");
        let mut totals = BTreeMap::new();
        // The LEDGER_UNREAD records the session stated, over its whole life.
        let mut marks = 0usize;
        // The latest LEDGER row the session stated per thing, in whole units (the latest total stands).
        let observe =
            |totals: &mut BTreeMap<String, u64>, marks: &mut usize, out: PlaneOut<'_>| match out {
                PlaneOut::Ledger {
                    thing,
                    total_micros,
                } => {
                    totals.insert(thing.to_owned(), total_micros / MICROS);
                }
                PlaneOut::LedgerUnread { reason } => {
                    assert_eq!(reason, busbar_plugin_sdk::records::ledger::LU_UNREADABLE);
                    *marks += 1;
                }
                _ => {}
            };
        // One session, one fee: per_session (85a046f), owed once the far end accepted and the
        // caller's setup carried the lock to it (7d5ef68); there is no separate `session` row.
        let expected = |reported| {
            let mut totals =
                BTreeMap::from([("per_session".to_owned(), 1), ("tool_calls".to_owned(), 1)]);
            if reported != 0 {
                totals.insert("text_tokens_out".to_owned(), reported);
            }
            totals
        };
        plane
            .piece(
                &mut session,
                p::FROM_UPSTREAM,
                0,
                p::P_HEAD,
                head.as_bytes(),
                &mut |out| observe(&mut totals, &mut marks, out),
            )
            .expect("accept");
        // Reviewer 1 (FINAL-REPIN money b): no fee is stated before the caller's setup.
        assert!(
            totals
                .keys()
                .all(|class| class != "per_session" && class != "session"),
            "no fee before the setup: {totals:?}"
        );
        plane
            .piece(
                &mut session,
                p::FROM_CLIENT,
                0,
                p::P_TEXT | p::P_FIN,
                br#"{"setup":{"model":"models/gemini-live"}}"#,
                &mut |out| observe(&mut totals, &mut marks, out),
            )
            .expect("the caller's setup");
        plane
            .piece(
                &mut session,
                p::FROM_UPSTREAM,
                0,
                p::P_TEXT | p::P_FIN,
                br#"{"toolCall":{"functionCalls":[{"id":"f"}]}}"#,
                &mut |out| observe(&mut totals, &mut marks, out),
            )
            .expect("tool");
        assert_eq!(totals, expected(0));
        assert_eq!(marks, 0);
        for &(frame, reported, marked) in steps {
            plane
                .piece(
                    &mut session,
                    p::FROM_UPSTREAM,
                    0,
                    p::P_TEXT | p::P_FIN,
                    frame,
                    &mut |out| observe(&mut totals, &mut marks, out),
                )
                .expect("upstream frame");
            assert_eq!(totals, expected(reported), "frame {frame:?}");
            assert_eq!(
                marks,
                usize::from(marked),
                "frame {frame:?}: one mark, once"
            );
        }
        // Core can receive both a transport close and the final answer. The final answer
        // must also stand alone when a pending report first settles there.
        if final_totals == (0, true) {
            for _ in 0..2 {
                plane
                    .piece(
                        &mut session,
                        p::FROM_UPSTREAM,
                        0,
                        p::P_END,
                        &[],
                        &mut |out| observe(&mut totals, &mut marks, out),
                    )
                    .expect("close");
                assert_eq!(totals, expected(final_totals.0));
                assert_eq!(marks, usize::from(final_totals.1), "one mark, once");
            }
        }
        // The last word states only totals that moved: the totals stand as they were.
        plane
            .end(session, &mut |out| observe(&mut totals, &mut marks, out))
            .expect("end");
        assert_eq!(totals, expected(final_totals.0));
        assert_eq!(
            marks,
            usize::from(final_totals.1),
            "the final answer restates no mark"
        );
    }
}

/// CUT RULE (INTERFACE-MOVE row 11): a Gemini session cut with a turn open whose report never came
/// states ONE LEDGER_UNREAD, reason LU_TRUNCATED, in its final answer; the rows it read stand (the
/// turn's tool call, the session fee), and never two marks in one answer.
#[test]
fn a_session_cut_with_its_turn_open_and_no_report_states_one_truncated_mark() {
    use busbar_plugin_sdk::plane as p;
    use busbar_plugin_sdk::records::{tag as gt, Reply, U32Rec, Writer};
    use busbar_plugin_test::{PlaneOut, TargetIn};

    let harness = Harness::admit(&PLUGIN, FakeNeeds::new()).expect("admit streaming");
    let plane = harness.open_plane("cut", SETTINGS).expect("open");
    let input = case(Door::Gemini, "/v1/realtime/gemini/rtc_a", &[], 101);
    let target = TargetIn {
        attempt: 0,
        flags: 0,
        protocol: "gemini_live",
        member: "gemini-live",
        base_path: "",
        upstream: "voice",
        provider: "{}",
        params: &[],
        admission: &[],
    };
    let mut head = Reply::new();
    head.put_pod(gt::H_STATUS, &U32Rec { value: 101, _r: 0 })
        .expect("status");
    let mut session = plane
        .request(&input.req, b"", &mut |_| {})
        .expect("request");
    plane
        .upstream(&mut session, &target, &mut |_| {})
        .expect("attempt");
    let mut marks: Vec<u8> = Vec::new();
    // Every thing the session stated a LEDGER row for, over its whole life (a total stated on a piece
    // is not stated again at the end unless it moved).
    let mut stated: Vec<String> = Vec::new();
    plane
        .piece(
            &mut session,
            p::FROM_UPSTREAM,
            0,
            p::P_HEAD,
            head.as_bytes(),
            &mut |out| match out {
                PlaneOut::LedgerUnread { reason } => marks.push(reason),
                PlaneOut::Ledger { thing, .. } => stated.push(thing.to_owned()),
                _ => {}
            },
        )
        .expect("accept");
    plane
        .piece(
            &mut session,
            p::FROM_UPSTREAM,
            0,
            p::P_TEXT | p::P_FIN,
            br#"{"toolCall":{"functionCalls":[{"id":"f"}]}}"#,
            &mut |out| match out {
                PlaneOut::LedgerUnread { reason } => marks.push(reason),
                PlaneOut::Ledger { thing, .. } => stated.push(thing.to_owned()),
                _ => {}
            },
        )
        .expect("tool");
    assert!(marks.is_empty(), "nothing is marked while the turn is open");
    plane
        .end(session, &mut |out| match out {
            PlaneOut::LedgerUnread { reason } => marks.push(reason),
            PlaneOut::Ledger { thing: class, .. } => stated.push(class.to_owned()),
            _ => {}
        })
        .expect("end");
    assert_eq!(
        marks,
        [busbar_plugin_sdk::records::ledger::LU_TRUNCATED],
        "one truncated mark: the open turn's report never came"
    );
    assert!(
        stated.iter().any(|class| class == "tool_calls"),
        "the rows read stand: {stated:?}"
    );
}

/// CUT RULE (INTERFACE-MOVE row 11), the bridge door (designer ruling 1A, 24 Nov 21:52, s6): an
/// OpenAI Realtime caller bridged to a Live member, cut with a turn open whose report never came,
/// states the same ONE LEDGER_UNREAD, reason LU_TRUNCATED, in its final answer; the rows it read stand
/// (the turn's tool call), and never two marks in one answer.
#[test]
fn a_bridged_session_cut_with_its_turn_open_and_no_report_states_one_truncated_mark() {
    use busbar_plugin_sdk::plane as p;
    use busbar_plugin_sdk::records::{tag as gt, Reply, U32Rec, Writer};
    use busbar_plugin_test::{PlaneOut, TargetIn};

    let harness = Harness::admit(&PLUGIN, FakeNeeds::new()).expect("admit streaming");
    let plane = harness.open_plane("bridge-cut", SETTINGS).expect("open");
    let mut input = case(Door::Realtime, "/v1/realtime", &[], 101);
    input.req.query = "model=live";
    let target = TargetIn {
        attempt: 0,
        flags: 0,
        protocol: "gemini_live",
        member: "gemini-live",
        base_path: "",
        upstream: "live",
        provider: "g",
        params: &[],
        admission: &[],
    };
    let mut head = Reply::new();
    head.put_pod(gt::H_STATUS, &U32Rec { value: 101, _r: 0 })
        .expect("status");
    let mut session = plane
        .request(&input.req, b"", &mut |_| {})
        .expect("request");
    plane
        .upstream(&mut session, &target, &mut |_| {})
        .expect("attempt");
    let mut marks: Vec<u8> = Vec::new();
    // Every thing the session stated a LEDGER row for, over its whole life (a total stated on a piece
    // is not stated again at the end unless it moved).
    let mut stated: Vec<String> = Vec::new();
    for (from, flags, bytes) in [
        (p::FROM_UPSTREAM, p::P_HEAD, head.as_bytes()),
        (
            p::FROM_CLIENT,
            p::P_TEXT | p::P_FIN,
            br#"{"type":"session.update","event_id":"e1","session":{"type":"realtime","instructions":"hi"}}"#
                .as_slice(),
        ),
        (
            p::FROM_UPSTREAM,
            p::P_TEXT | p::P_FIN,
            br#"{"setupComplete":{}}"#.as_slice(),
        ),
        (
            p::FROM_UPSTREAM,
            p::P_TEXT | p::P_FIN,
            br#"{"toolCall":{"functionCalls":[{"id":"c","name":"f","args":{}}]}}"#.as_slice(),
        ),
    ] {
        plane
            .piece(&mut session, from, 0, flags, bytes, &mut |out| {
                match out {
                    PlaneOut::LedgerUnread { reason } => marks.push(reason),
                    PlaneOut::Ledger { thing, .. } => stated.push(thing.to_owned()),
                    _ => {}
                }
            })
            .expect("piece");
    }
    assert!(marks.is_empty(), "nothing is marked while the turn is open");
    plane
        .end(session, &mut |out| match out {
            PlaneOut::LedgerUnread { reason } => marks.push(reason),
            PlaneOut::Ledger { thing: class, .. } => stated.push(class.to_owned()),
            _ => {}
        })
        .expect("end");
    assert_eq!(
        marks,
        [busbar_plugin_sdk::records::ledger::LU_TRUNCATED],
        "one truncated mark: the open turn's report never came"
    );
    assert!(
        stated.iter().any(|class| class == "tool_calls"),
        "the rows read stand: {stated:?}"
    );
}

#[test]
fn the_plane_states_no_member_set_path_and_the_words_it_names_its_members_by() {
    let harness = match Harness::admit(&PLUGIN, FakeNeeds::new()) {
        Ok(harness) => harness,
        Err(refusal) => panic!("the image was refused at admission: {refusal:?}"),
    };
    let described = harness
        .registry()
        .described(harness.identity())
        .expect("the admitted image has a describe");
    let groups: Vec<&str> = described
        .paths(busbar_plugin_sdk::plane::tag::D_GROUP_PATH)
        .collect();
    // No member set sits in the plane's block (its settings refuse a `pools` key), so it states no path
    // and no word for a member set.
    assert!(groups.is_empty(), "no member-set path: {groups:?}");
    let words: Vec<(String, String)> = described
        .items
        .iter()
        .filter(|(t, _)| *t == 0x01B6)
        .map(|(_, bytes)| {
            let (mut slot, mut word) = (String::new(), String::new());
            for rec in busbar_plugin_sdk::records::Records::new(&bytes[..]).flatten() {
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
        ("noun.member", "model"),
        ("noun.members", "models"),
    ]
    .iter()
    .map(|(a, b)| (a.to_string(), b.to_string()))
    .collect();
    assert_eq!(words, want);
}
