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

/// Complete the named member check and verify that only now does the plane accept the offer.
macro_rules! approve_sdp {
    ($port:expr, $session:expr) => {{
        use busbar_plugin_abi::{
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
                    _ => panic!("expected the browser rendezvous"),
                },
            )
            .unwrap();
        assert_eq!(accepts, 1);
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
    use busbar_plugin_abi::{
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

const INVALID_OPENAI_VAD_SETTINGS: &[u8] = br#"{"models":{"realtime":{"provider":"rt"}},"session":{
    "model":"realtime","turn_detection":{"type":"semantic_vad","idle_timeout_ms":5000}}}"#;

#[test]
fn invalid_openai_vad_is_refused_at_admission() {
    use busbar_plugin_abi::fail::refused::R_CONFIG;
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
    use busbar_plugin_abi::fail::refused::R_NOT_FOUND;
    use busbar_plugin_abi::plane as p;
    use busbar_plugin_abi::records::{tag as gt, Reply, U32Rec, Writer};
    use busbar_plugin_test::{PlaneOut, PortError, TargetIn};

    let harness = Harness::admit(&PLUGIN, FakeNeeds::new()).expect("admit the streaming plane");
    let port = harness
        .open_plane("sideband-vad", INVALID_OPENAI_VAD_SETTINGS)
        .expect("read neutral settings");

    // Place an owned call with valid settings recovered from a ticket.
    let record = serde_json::to_vec(&serde_json::json!({
        "version": 2,
        "locked": {"turn_detection": {"type": "server_vad"}, "model": "ticket-wire", "max_output_tokens": 90},
        "member": "ticket-alias",
        "provider_secret": "ek_fixture",
        "expires_at": u64::MAX,
        "target": {"provider": "rt", "upstream": "rt-upstream", "base_path": ""}
    }))
    .unwrap();
    let mut identity = Reply::new();
    identity.put_text(gt::ID_SUBJECT, "alice").unwrap();
    identity
        .put_pair(gt::ID_CLAIM, "scope", b"streams:ticket-alias")
        .unwrap();
    let mut input = case(Door::Sdp, "/v1/realtime/calls", &[], 201);
    input.req.auth = p::AUTH_TICKET;
    input.req.identity = identity.as_bytes();
    input.req.ticket_record = &record;
    let mut call = port
        .request(&input.req, b"v=0\r\n", &mut |_| {})
        .expect("place the call using the ticket lock");
    port.piece(
        &mut call,
        p::FROM_CORE,
        1,
        p::P_RENDEZVOUS,
        b"v=0\r\n",
        &mut |_| {},
    )
    .expect("client leg");
    let target = TargetIn {
        attempt: 0,
        flags: 0,
        dialect: "openai_realtime",
        model: "gpt-realtime",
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
    let mut location = String::new();
    port.piece(&mut call, p::FROM_UPSTREAM, 1, p::P_END, &[], &mut |out| {
        if let PlaneOut::Header("location", value) = out {
            location = std::str::from_utf8(value).unwrap().to_owned();
        }
    })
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
            if let PlaneOut::Want(p::W_MODEL, value) = out {
                // The test SDK re-exports the intent but keeps its FactRef type private.
                member = Some(format!("{value:?}"));
            }
        })
        .expect("owner inherits valid VAD despite invalid current settings");
    assert_eq!(member.as_deref(), Some(r#"Text("ticket-alias")"#));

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
    .expect("meter the sideband's own audio");
    assert_eq!(seconds, [3]);

    port.end(sideband, &mut |_| {}).expect("end the sideband");

    let mut gated = case(Door::Sideband, &known, &[], 101);
    gated.req.flags = 8;
    let mut reattached = port
        .request(&gated.req, b"", &mut |_| {})
        .expect("reattach with a gate");
    let unspecified = TargetIn {
        dialect: "",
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
    use busbar_plugin_abi::plane as p;
    use busbar_plugin_abi::records::{tag as gt, Reply, U32Rec, Writer};
    use busbar_plugin_test::PlaneOut;

    const SETTINGS_WITH_DEADLINE: &[u8] =
        br#"{"public_url":"https://gw.example","models":{"realtime":{"provider":"rt"}},
        "session":{"model":"realtime"},"session_max_secs":3}"#;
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
        assert_eq!(replies, [200]);
        assert_eq!(fees, [1]);
        assert_eq!(wakes.len(), 1);
        assert!(wakes[0] >= 3_000_000_000);

        if let Some(stream) = stream {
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
                if let PlaneOut::Usage {
                    class: "session",
                    amount,
                    ..
                } = out
                {
                    final_fees.push(amount);
                }
            })
            .expect("release session");
        assert_eq!(final_fees, [1], "the final totals retain the accepted fee");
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
fn gemini_frames(settings: &[u8], flags: u32, messages: &[&[u8]]) -> Vec<serde_json::Value> {
    use busbar_plugin_abi::plane as p;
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
    use busbar_plugin_abi::plane as p;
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
        dialect: "gemini_live",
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
    use busbar_plugin_abi::plane as p;
    let provider = r#"{"usageMetadata":{"promptTokenCount":3},"label":"café"}"#.as_bytes();
    let caller = r#"{"setup":{"model":"models/café"}}"#.as_bytes();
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
    let settings = br#"{"models":{"voice":{"provider":"rt"}}}"#;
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
    use busbar_plugin_abi::plane as p;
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
            dialect,
            model: "voice",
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
        eligible.dialect = "gemini_live";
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
fn a_socket_deadline_logs_once_when_it_renders_the_caller_frame() {
    use busbar_plugin_abi::plane as p;
    use busbar_plugin_abi::records::{tag as gt, Reply, U32Rec, Writer};
    use busbar_plugin_test::{PlaneOut, TargetIn};

    for door in [Door::Realtime, Door::Twilio] {
        let harness = Harness::admit(&PLUGIN, FakeNeeds::new()).expect("admit streaming");
        let plane = harness
            .open_plane("socket-deadline", br#"{"session_max_secs":3}"#)
            .expect("open streaming");
        let path = door.pattern().replace("{call_id}", "rtc_timer");
        let input = case(door, &path, &[], 101);
        let mut session = plane
            .request(&input.req, b"", &mut |_| {})
            .expect("request");
        let target = TargetIn {
            attempt: 0,
            flags: 0,
            dialect: "openai_realtime",
            model: "gpt-realtime",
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
    use busbar_plugin_abi::{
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
    use busbar_plugin_abi::{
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

    for (door, path) in [
        (Door::Realtime, "/v1/realtime"),
        (Door::Sdp, "/v1/realtime/calls"),
    ] {
        let input = case(door, path, &[], 429);
        let mut session = plane
            .request(&input.req, b"v=0\r\n", &mut |_| {})
            .expect("request");
        if door == Door::Sdp {
            approve_sdp!(plane, session);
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
        assert_eq!(status, Some(429));
        let body: serde_json::Value = serde_json::from_slice(&body).expect("quota response");
        assert_eq!(body["error"]["code"], "insufficient_quota");
        assert_eq!(finishes, 1);
        plane.end(session, &mut |_| {}).expect("release session");
    }
}

/// Monetary notices are core observations, never synthetic vendor rate limits or turn ends.
#[test]
fn low_balance_preserves_live_and_call_turns_and_rendered_cuts_are_diagnosed_once() {
    use busbar_plugin_abi::plane as p;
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
        if door == Door::Sdp {
            approve_sdp!(plane, session);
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
        let exchange = u32::from(door == Door::Sdp);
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
                        if let PlaneOut::Usage {
                            class: "audio_seconds_in",
                            amount,
                            ..
                        } = out
                        {
                            open_seconds.push(amount);
                        }
                    },
                )
                .expect("open turn");
        }
        assert_eq!(open_seconds, [1], "{door:?}: open turn has billable audio");

        if door == Door::Gemini {
            // Gemini can report usage before turnComplete. This report is still pending.
            plane
                .piece(
                    &mut session,
                    p::FROM_UPSTREAM,
                    0,
                    p::P_TEXT | p::P_FIN,
                    br#"{"usageMetadata":{"responseTokenCount":7,"totalTokenCount":7}}"#,
                    &mut |out| assert!(!matches!(out, PlaneOut::Usage { .. })),
                )
                .expect("pending Gemini usage");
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
                    PlaneOut::Usage {
                        class: "audio_seconds_in",
                        amount,
                        ..
                    } => {
                        continued_seconds.push(amount);
                    }
                    PlaneOut::Usage {
                        class: "text_tokens_out",
                        ..
                    } => {
                        panic!("{door:?}: provider usage must stay pending until settlement");
                    }
                    _ => {}
                },
            )
            .expect("turn continues");
        assert!(relayed > 0, "{door:?}: warning preserves the open turn");
        assert_eq!(
            continued_seconds,
            [2],
            "{door:?}: usage still includes the audio admitted before the warning"
        );
        let ending = [p::END_BUDGET_EXHAUSTED.to_le_bytes(), 0u32.to_le_bytes()].concat();
        let mut finishes = 0;
        let mut settled_seconds = Vec::new();
        let mut settled_tokens = Vec::new();
        plane
            .piece(
                &mut session,
                p::FROM_CORE,
                0,
                p::P_ENDING,
                &ending,
                &mut |out| match out {
                    PlaneOut::Finish => finishes += 1,
                    PlaneOut::Usage {
                        class: "audio_seconds_in",
                        amount,
                        ..
                    } => {
                        settled_seconds.push(amount);
                    }
                    PlaneOut::Usage {
                        class: "text_tokens_out",
                        amount,
                        ..
                    } => {
                        settled_tokens.push(amount);
                    }
                    _ => {}
                },
            )
            .expect("budget cut");
        assert_eq!(finishes, 1);
        if door == Door::Gemini {
            assert_eq!(settled_seconds, [2], "settlement retains cumulative audio");
            assert_eq!(settled_tokens, [7], "settlement includes pending usage");
        } else {
            assert!(settled_seconds.is_empty() && settled_tokens.is_empty());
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
        plane.end(session, &mut |_| {}).expect("release session");
    }
}

/// Core replaces each (class, source) separately on every piece and on the final answer.
#[test]
fn gemini_checkpoints_preserve_the_sources_of_settled_output_text() {
    use busbar_plugin_abi::plane as p;
    use busbar_plugin_abi::records::{tag as gt, Reply, U32Rec, Writer};
    use busbar_plugin_test::{PlaneOut, TargetIn};
    use std::collections::BTreeMap;

    const COMPLETE: &[u8] = br#"{"serverContent":{"turnComplete":true}}"#;
    const TEN: &[u8] =
        br#"{"usageMetadata":{"responseTokenCount":10},"serverContent":{"turnComplete":true}}"#;
    const FIVE: &[u8] = br#"{"usageMetadata":{"responseTokenCount":5}}"#;
    const FLOOR: &[u8] = br#"{"usageMetadata":false}"#;
    const FINAL_FLOOR: &[u8] = br#"{"usageMetadata":false,"serverContent":{"turnComplete":true}}"#;
    const BARE_FLOOR_TOKENS: u64 = FLOOR.len() as u64 / 4;
    const FINAL_FLOOR_TOKENS: u64 = FINAL_FLOOR.len() as u64 / 4;
    type Step = (&'static [u8], u64, u64);
    // Each row gives every piece's expected reported/floor subtotals and the final end answer.
    let cases: &[(&[Step], (u64, u64))] = &[
        (
            &[
                (TEN, 10, 0),
                (FLOOR, 10, 0),
                (FIVE, 10, 0),
                (COMPLETE, 15, 0),
            ],
            (15, 0),
        ),
        (
            &[
                (TEN, 10, 0),
                (FIVE, 10, 0),
                (FINAL_FLOOR, 10, FINAL_FLOOR_TOKENS),
                (FIVE, 10, FINAL_FLOOR_TOKENS),
                (COMPLETE, 15, FINAL_FLOOR_TOKENS),
                (FLOOR, 15, FINAL_FLOOR_TOKENS),
                (COMPLETE, 15, FINAL_FLOOR_TOKENS + BARE_FLOOR_TOKENS),
            ],
            (15, FINAL_FLOOR_TOKENS + BARE_FLOOR_TOKENS),
        ),
        (
            &[
                (FINAL_FLOOR, 0, FINAL_FLOOR_TOKENS),
                (FIVE, 0, FINAL_FLOOR_TOKENS),
                (COMPLETE, 5, FINAL_FLOOR_TOKENS),
            ],
            (5, FINAL_FLOOR_TOKENS),
        ),
        (&[(TEN, 10, 0), (FLOOR, 10, 0)], (10, BARE_FLOOR_TOKENS)),
        (
            &[
                (COMPLETE, 0, 0),
                (FLOOR, 0, BARE_FLOOR_TOKENS),
                (b"{}", 0, BARE_FLOOR_TOKENS),
            ],
            (0, BARE_FLOOR_TOKENS),
        ),
    ];
    let harness = Harness::admit(&PLUGIN, FakeNeeds::new()).expect("admit streaming");
    let plane = harness.open_plane("settlement", SETTINGS).expect("open");
    let input = case(Door::Gemini, "/v1/realtime/gemini/rtc_a", &[], 101);
    let target = TargetIn {
        attempt: 0,
        flags: 0,
        dialect: "gemini_live",
        model: "gemini-live",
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
        let observe = |totals: &mut BTreeMap<(String, u32), u64>, out: PlaneOut<'_>| {
            if let PlaneOut::Usage {
                class,
                amount,
                source,
                scale,
            } = out
            {
                assert_eq!(scale, 0);
                assert_ne!(amount, 0);
                totals.insert((class.to_owned(), source), amount);
            }
        };
        let expected = |reported, floor| {
            let mut totals = BTreeMap::from([
                (("session".to_owned(), p::SRC_REPORTED), 1),
                (("per_session".to_owned(), p::SRC_REPORTED), 1),
                (("tool_calls".to_owned(), p::SRC_REPORTED), 1),
            ]);
            for (source, amount) in [(p::SRC_REPORTED, reported), (p::SRC_FLOOR, floor)] {
                if amount != 0 {
                    totals.insert(("text_tokens_out".to_owned(), source), amount);
                }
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
                &mut |out| observe(&mut totals, out),
            )
            .expect("accept");
        plane
            .piece(
                &mut session,
                p::FROM_UPSTREAM,
                0,
                p::P_TEXT | p::P_FIN,
                br#"{"toolCall":{"functionCalls":[{"id":"f"}]}}"#,
                &mut |out| observe(&mut totals, out),
            )
            .expect("tool");
        assert_eq!(totals, expected(0, 0));
        for &(frame, reported, floor) in steps {
            plane
                .piece(
                    &mut session,
                    p::FROM_UPSTREAM,
                    0,
                    p::P_TEXT | p::P_FIN,
                    frame,
                    &mut |out| observe(&mut totals, out),
                )
                .expect("upstream frame");
            assert_eq!(totals, expected(reported, floor), "frame {frame:?}");
        }
        // Core can receive both a transport close and the final answer. The final answer
        // must also stand alone when a pending report first settles there.
        if final_totals == (0, BARE_FLOOR_TOKENS) {
            for _ in 0..2 {
                plane
                    .piece(
                        &mut session,
                        p::FROM_UPSTREAM,
                        0,
                        p::P_END,
                        &[],
                        &mut |out| observe(&mut totals, out),
                    )
                    .expect("close");
                assert_eq!(totals, expected(final_totals.0, final_totals.1));
            }
        }
        totals.clear();
        plane
            .end(session, &mut |out| observe(&mut totals, out))
            .expect("end");
        assert_eq!(totals, expected(final_totals.0, final_totals.1));
    }
}
