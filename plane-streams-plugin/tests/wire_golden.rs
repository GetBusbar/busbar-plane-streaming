// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! The plugin's wire, byte for byte: the golden transcript (`wire_golden.txt`) of every crossing core makes into this
//! image (describe, check, open; the conformance doors it answers itself; each door's session through `request`,
//! `upstream`, the upstream's head, messages and end, and `end`; the ticket mint through its grant, the provider's
//! answer and core's issue; the SDP call through its rendezvous; a retried and a refused attempt; a gated session; a
//! translated session; the usage, timer and ending pieces; a cancelled session; and the refusal render) was recorded
//! from the image before its port to the typed interface, and the image must answer exactly it. A changed byte fails
//! here with the transcript.

mod golden;

use busbar_plugin_sdk::fail::refused;
use busbar_plugin_sdk::plane::{
    self as wire, EntitleAns, IssuedRec, StreamKindRec, END_DRAINING, FROM_CLIENT, FROM_CORE,
    FROM_UPSTREAM, P_BODY, P_CLIENT_GONE, P_END, P_ENDING, P_ENTITLE, P_ERROR, P_EXHAUSTED, P_FIN,
    P_HEAD, P_ISSUED, P_LOW_BALANCE, P_RENDEZVOUS, P_TEXT, P_TIMER, RENDER_CATALOG, RENDER_REFUSAL,
    RQ_OUTPUT, SK_CHANNEL, SK_MEDIA,
};
use busbar_plugin_sdk::records::{tag as rtag, Reply, Writer};
use golden::{catalog, core, head, refusal, up, Open, Render, Req, Script, Step, Tgt};

const SETTINGS: &[u8] = br#"{"doors":{"realtime":"voice","gemini":"live","twilio":"voice","sdp":"voice"},"models":{"voice":{"provider":"rt","protocol":"openai_realtime"},"live":{"provider":"g","protocol":"gemini_live","upstream_model":"gemini-live"}}}"#;

const TEXT_FIN: u32 = P_TEXT | P_FIN;

/// The identity records of a verified subject.
fn alice() -> Vec<u8> {
    let mut r = Reply::new();
    r.put_text(rtag::ID_SUBJECT, "alice").expect("ID_SUBJECT");
    r.as_bytes().to_vec()
}

fn entitle(granted: u32) -> Vec<u8> {
    let mut r = Reply::new();
    r.put_pod(wire::tag::ENTITLE_ANS, &EntitleAns { check: 1, granted })
        .expect("ENTITLE_ANS");
    r.as_bytes().to_vec()
}

fn issued(status: u32, credential: &str) -> Vec<u8> {
    let mut r = Reply::new();
    r.put_pod_tail(
        wire::tag::I_ISSUED,
        &IssuedRec {
            check: 1,
            status,
            expires_at_s: 1_767_229_200,
        },
        credential.as_bytes(),
    )
    .expect("I_ISSUED");
    r.as_bytes().to_vec()
}

/// A stream head: the stream id, then its STREAM_KIND.
fn stream_head(stream: u64, kind: u32, line: u32, word: &str) -> Vec<u8> {
    let mut r = Reply::new();
    r.put_pod_tail(
        wire::tag::STREAM_KIND,
        &StreamKindRec { kind, line },
        word.as_bytes(),
    )
    .expect("STREAM_KIND");
    let mut bytes = stream.to_le_bytes().to_vec();
    bytes.extend_from_slice(r.as_bytes());
    bytes
}

/// A stream piece: the stream id, then the frame.
fn on_stream(stream: u64, frame: &[u8]) -> Vec<u8> {
    let mut bytes = stream.to_le_bytes().to_vec();
    bytes.extend_from_slice(frame);
    bytes
}

fn ending(reason: u32) -> Vec<u8> {
    let mut bytes = reason.to_le_bytes().to_vec();
    bytes.extend_from_slice(&0_u32.to_le_bytes());
    bytes
}

fn piece(from: u32, exchange: u32, flags: u32, bytes: Vec<u8>) -> Step<'static> {
    Step::Piece {
        from,
        exchange,
        flags,
        bytes,
    }
}

fn ident() -> &'static [u8] {
    use std::sync::OnceLock;
    static IDENT: OnceLock<Vec<u8>> = OnceLock::new();
    IDENT.get_or_init(alice)
}

fn req(route: u32, method: &'static str, path: &'static str, body: &'static [u8]) -> Req<'static> {
    Req {
        route,
        method,
        path,
        identity: ident(),
        body,
        ..Req::default()
    }
}

/// The attempt of a member speaking `protocol`.
fn member(protocol: &'static str, name: &'static str) -> Tgt<'static> {
    Tgt {
        protocol,
        member: name,
        upstream: "rt-upstream",
        base_path: "https://rt.example",
        ..Tgt::default()
    }
}

const OAI: &str = "openai_realtime";
const GEM: &str = "gemini_live";

const MINT_ANSWER: &[u8] = br#"{"value":"ek_provider","expires_at":1767229200,"session":{"id":"sess_1","object":"realtime.session","type":"realtime"}}"#;
const OFFER: &[u8] = b"v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n";
const ANSWER: &[u8] = b"v=0\r\no=- 2 2 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n";
const SESSION_UPDATE: &[u8] = br#"{"type":"session.update","session":{"instructions":"hi"}}"#;
const RESPONSE_DONE: &[u8] = br#"{"type":"response.done","response":{"id":"r1","status":"completed","usage":{"input_tokens":10,"output_tokens":5,"total_tokens":15,"input_token_details":{"text_tokens":6,"audio_tokens":4},"output_token_details":{"text_tokens":2,"audio_tokens":3}}}}"#;
const GEMINI_SETUP: &[u8] = br#"{"setup":{"model":"models/gemini-live"}}"#;
const GEMINI_USAGE: &[u8] =
    br#"{"usageMetadata":{"promptTokenCount":8,"responseTokenCount":3,"totalTokenCount":11}}"#;
const TWILIO_START: &[u8] =
    br#"{"event":"start","streamSid":"MZ1","start":{"streamSid":"MZ1","callSid":"CA1","tracks":["inbound"],"mediaFormat":{"encoding":"audio/x-mulaw","sampleRate":8000,"channels":1}}}"#;
const TWILIO_MEDIA: &[u8] =
    br#"{"event":"media","streamSid":"MZ1","media":{"track":"inbound","chunk":"1","timestamp":"5","payload":"/////w=="}}"#;

/// A socket session on `route` through one accepted attempt, with one frame each way, a checkpoint and the end.
fn socket(
    label: &'static str,
    request: Req<'static>,
    target: Tgt<'static>,
    first: &'static [u8],
    answer: &'static [u8],
) -> Script<'static> {
    Script {
        label,
        open: Open::Request(request),
        steps: vec![
            Step::Upstream(target),
            up(P_HEAD, head(101, &[])),
            piece(FROM_CLIENT, 0, TEXT_FIN, first.to_vec()),
            piece(FROM_UPSTREAM, 0, TEXT_FIN, answer.to_vec()),
            core(P_TIMER, Vec::new()),
            piece(FROM_CLIENT, 0, P_TEXT, SESSION_UPDATE[..10].to_vec()),
            piece(FROM_CLIENT, 0, TEXT_FIN, SESSION_UPDATE[10..].to_vec()),
            core(P_ENDING, ending(END_DRAINING)),
            up(P_END, Vec::new()),
            Step::End,
        ],
    }
}

#[test]
fn the_wire_is_the_recorded_golden() {
    let scripts = vec![
        // The conformance doors (testing/conformance/cases.toml): no session of theirs is open.
        Script {
            label: "conf.gemini-404",
            open: Open::Request(req(4, "GET", "/v1/realtime/gemini/rtc_a", b"")),
            steps: vec![Step::End],
        },
        Script {
            label: "conf.sideband-404",
            open: Open::Request(req(3, "GET", "/v1/realtime/sideband/rtc_unknown", b"")),
            steps: vec![Step::End],
        },
        Script {
            label: "unknown-route",
            open: Open::Request(req(99, "GET", "/nowhere", b"")),
            steps: vec![Step::End],
        },
        Script {
            label: "sideband-badpath",
            open: Open::Request(req(3, "GET", "/v1/realtime/sideband/", b"")),
            steps: vec![],
        },
        // The mint: anonymous, then a verified caller through the grant, the provider and core's issue.
        Script {
            label: "mint.anonymous",
            open: Open::Request(Req {
                identity: &[],
                ..req(1, "POST", "/v1/realtime/client_secrets", b"{}")
            }),
            steps: vec![],
        },
        Script {
            label: "mint.unreadable",
            open: Open::Request(req(1, "POST", "/v1/realtime/client_secrets", b"[1]")),
            steps: vec![],
        },
        Script {
            label: "mint.issued",
            open: Open::Request(req(1, "POST", "/v1/realtime/client_secrets", b"{}")),
            steps: vec![
                core(P_ENTITLE, entitle(1)),
                Step::Upstream(member(OAI, "voice")),
                up(P_HEAD, head(200, &[("content-type", "application/json")])),
                up(P_BODY, MINT_ANSWER.to_vec()),
                up(P_END, Vec::new()),
                core(P_ISSUED, issued(0, "ek_core_sealed")),
                Step::End,
            ],
        },
        Script {
            label: "mint.refused-by-core",
            open: Open::Request(req(1, "POST", "/v1/realtime/client_secrets", b"{}")),
            steps: vec![
                core(P_ENTITLE, entitle(1)),
                Step::Upstream(member(OAI, "voice")),
                up(P_HEAD, head(200, &[])),
                up(P_BODY, MINT_ANSWER.to_vec()),
                up(P_END, Vec::new()),
                core(P_ISSUED, issued(1, "")),
                Step::End,
            ],
        },
        Script {
            label: "mint.not-granted",
            open: Open::Request(req(1, "POST", "/v1/realtime/client_secrets", b"{}")),
            steps: vec![core(P_ENTITLE, entitle(0)), Step::End],
        },
        Script {
            label: "mint.provider-refused",
            open: Open::Request(req(1, "POST", "/v1/realtime/client_secrets", b"{}")),
            steps: vec![
                core(P_ENTITLE, entitle(1)),
                Step::Upstream(member(OAI, "voice")),
                up(P_HEAD, head(500, &[])),
                up(P_END, Vec::new()),
                core(
                    P_EXHAUSTED,
                    refusal(502, refused::R_NO_ROUTE, "every member failed"),
                ),
                Step::End,
            ],
        },
        Script {
            label: "mint.unusable-answer",
            open: Open::Request(req(1, "POST", "/v1/realtime/client_secrets", b"{}")),
            steps: vec![
                core(P_ENTITLE, entitle(1)),
                Step::Upstream(member(OAI, "voice")),
                up(P_HEAD, head(200, &[])),
                up(P_BODY, b"not json".to_vec()),
                up(P_END, Vec::new()),
                Step::Upstream(Tgt {
                    attempt: 1,
                    ..member(OAI, "voice")
                }),
                core(
                    P_EXHAUSTED,
                    refusal(502, refused::R_NO_ROUTE, "every member failed"),
                ),
                Step::End,
            ],
        },
        Script {
            label: "mint.mismatch",
            open: Open::Request(req(1, "POST", "/v1/realtime/client_secrets", b"{}")),
            steps: vec![
                core(P_ENTITLE, entitle(1)),
                Step::Upstream(member(OAI, "other")),
                Step::Upstream(member(GEM, "voice")),
                Step::End,
            ],
        },
        // The SDP door: grant, the browser's offer accepted, the dialled leg, the provider's call, the media.
        Script {
            label: "sdp.call",
            open: Open::Request(req(2, "POST", "/v1/realtime/calls", OFFER)),
            steps: vec![
                core(P_ENTITLE, entitle(1)),
                piece(FROM_CORE, 1, P_RENDEZVOUS, ANSWER.to_vec()),
                core(P_TIMER, Vec::new()),
                Step::Upstream(member(OAI, "voice")),
                piece(FROM_CORE, 0, P_RENDEZVOUS, OFFER.to_vec()),
                piece(
                    FROM_UPSTREAM,
                    1,
                    P_HEAD,
                    head(201, &[("location", "/v1/realtime/calls/rtc_prov")]),
                ),
                piece(FROM_UPSTREAM, 1, P_BODY, ANSWER.to_vec()),
                piece(FROM_UPSTREAM, 1, P_END, Vec::new()),
                piece(
                    FROM_CLIENT,
                    1,
                    P_HEAD,
                    stream_head(4, SK_CHANNEL, 0, "oai-events"),
                ),
                piece(
                    FROM_UPSTREAM,
                    0,
                    P_HEAD,
                    stream_head(9, SK_CHANNEL, 0, "oai-events"),
                ),
                piece(FROM_CLIENT, 1, P_HEAD, stream_head(5, SK_MEDIA, 1, "audio")),
                piece(
                    FROM_UPSTREAM,
                    0,
                    P_HEAD,
                    stream_head(10, SK_MEDIA, 1, "audio"),
                ),
                piece(FROM_CLIENT, 1, TEXT_FIN, on_stream(4, SESSION_UPDATE)),
                piece(
                    FROM_CLIENT,
                    1,
                    wire::P_BINARY | P_FIN,
                    on_stream(5, b"media-frame"),
                ),
                piece(FROM_UPSTREAM, 0, TEXT_FIN, on_stream(9, RESPONSE_DONE)),
                core(P_TIMER, Vec::new()),
                core(P_LOW_BALANCE, Vec::new()),
                core(P_ENDING, ending(END_DRAINING)),
                Step::End,
            ],
        },
        Script {
            label: "sdp.not-granted",
            open: Open::Request(req(2, "POST", "/v1/realtime/calls", OFFER)),
            steps: vec![core(P_ENTITLE, entitle(0)), Step::End],
        },
        Script {
            label: "sdp.left-before-grant",
            open: Open::Request(req(2, "POST", "/v1/realtime/calls", OFFER)),
            steps: vec![core(P_CLIENT_GONE, Vec::new()), Step::End],
        },
        Script {
            label: "sdp.provider-fails",
            open: Open::Request(req(2, "POST", "/v1/realtime/calls", OFFER)),
            steps: vec![
                core(P_ENTITLE, entitle(1)),
                piece(FROM_CORE, 1, P_RENDEZVOUS, ANSWER.to_vec()),
                core(P_TIMER, Vec::new()),
                Step::Upstream(member(OAI, "voice")),
                piece(FROM_CORE, 0, P_RENDEZVOUS, OFFER.to_vec()),
                piece(FROM_UPSTREAM, 1, P_HEAD, head(500, &[])),
                piece(FROM_UPSTREAM, 1, P_END, Vec::new()),
                Step::End,
            ],
        },
        Script {
            label: "sdp.gated",
            open: Open::Request(Req {
                flags: RQ_OUTPUT,
                ..req(2, "POST", "/v1/realtime/calls", OFFER)
            }),
            steps: vec![],
        },
        // The socket doors, each accepted, with frames both ways, a checkpoint and a draining end.
        socket(
            "realtime",
            req(6, "GET", "/v1/realtime", b""),
            member(OAI, "voice"),
            SESSION_UPDATE,
            RESPONSE_DONE,
        ),
        socket(
            "gemini",
            req(4, "GET", "/v1/realtime/gemini/rtc_a", b""),
            member(GEM, "gemini-live"),
            GEMINI_SETUP,
            GEMINI_USAGE,
        ),
        socket(
            "twilio",
            req(5, "GET", "/twilio/rtc_a", b""),
            member(OAI, "voice"),
            TWILIO_START,
            RESPONSE_DONE,
        ),
        Script {
            label: "twilio.media",
            open: Open::Request(req(5, "GET", "/twilio/rtc_b", b"")),
            steps: vec![
                Step::Upstream(member(OAI, "voice")),
                up(P_HEAD, head(101, &[])),
                piece(FROM_CLIENT, 0, TEXT_FIN, TWILIO_START.to_vec()),
                piece(FROM_CLIENT, 0, TEXT_FIN, TWILIO_MEDIA.to_vec()),
                piece(FROM_UPSTREAM, 0, TEXT_FIN, RESPONSE_DONE.to_vec()),
                piece(
                    FROM_CLIENT,
                    0,
                    TEXT_FIN,
                    br#"{"event":"stop","streamSid":"MZ1"}"#.to_vec(),
                ),
                piece(FROM_CLIENT, 0, P_END, Vec::new()),
                Step::End,
            ],
        },
        // A realtime caller on a Gemini member: translated through the bridge.
        Script {
            label: "translated",
            open: Open::Request(Req {
                query: "model=live",
                ..req(6, "GET", "/v1/realtime", b"")
            }),
            steps: vec![
                Step::Upstream(member(GEM, "gemini-live")),
                up(P_HEAD, head(101, &[])),
                piece(FROM_CLIENT, 0, TEXT_FIN, SESSION_UPDATE.to_vec()),
                piece(
                    FROM_UPSTREAM,
                    0,
                    TEXT_FIN,
                    br#"{"setupComplete":{}}"#.to_vec(),
                ),
                piece(FROM_UPSTREAM, 0, TEXT_FIN, GEMINI_USAGE.to_vec()),
                core(P_TIMER, Vec::new()),
                up(P_END, Vec::new()),
                Step::End,
            ],
        },
        // The far end's refusals: a credential refused then a second member; every member refused.
        Script {
            label: "retry",
            open: Open::Request(req(6, "GET", "/v1/realtime", b"")),
            steps: vec![
                Step::Upstream(member(OAI, "voice")),
                up(P_HEAD, head(401, &[])),
                up(P_END, Vec::new()),
                Step::Upstream(Tgt {
                    attempt: 1,
                    ..member(OAI, "voice")
                }),
                up(P_HEAD, head(429, &[])),
                Step::Upstream(Tgt {
                    attempt: 2,
                    ..member(OAI, "voice")
                }),
                up(P_HEAD, head(503, &[])),
                Step::Upstream(Tgt {
                    attempt: 3,
                    ..member(OAI, "voice")
                }),
                up(P_HEAD, head(402, &[])),
                Step::Upstream(Tgt {
                    attempt: 4,
                    ..member(OAI, "voice")
                }),
                up(P_HEAD, head(404, &[])),
                core(
                    P_EXHAUSTED,
                    refusal(503, refused::R_NO_ROUTE, "every member failed"),
                ),
                Step::End,
            ],
        },
        // The far end fails after the client has its upgrade.
        Script {
            label: "cut",
            open: Open::Request(req(6, "GET", "/v1/realtime", b"")),
            steps: vec![
                Step::Upstream(member(OAI, "voice")),
                up(P_HEAD, head(101, &[])),
                piece(FROM_CLIENT, 0, TEXT_FIN, SESSION_UPDATE.to_vec()),
                up(P_ERROR, refusal(502, refused::R_NO_ROUTE, "reset")),
                Step::End,
            ],
        },
        Script {
            label: "client-gone",
            open: Open::Request(req(6, "GET", "/v1/realtime", b"")),
            steps: vec![
                Step::Upstream(member(OAI, "voice")),
                up(P_HEAD, head(101, &[])),
                core(P_CLIENT_GONE, Vec::new()),
                Step::End,
            ],
        },
        // The declines: a member of another protocol, a gated session on a far end that cannot be screened.
        Script {
            label: "mismatch",
            open: Open::Request(req(6, "GET", "/v1/realtime", b"")),
            steps: vec![
                Step::Upstream(member(GEM, "voice")),
                Step::Upstream(member(OAI, "other")),
            ],
        },
        Script {
            label: "gated",
            open: Open::Request(Req {
                flags: RQ_OUTPUT,
                ..req(6, "GET", "/v1/realtime", b"")
            }),
            steps: vec![
                Step::Upstream(member(OAI, "voice")),
                up(P_HEAD, head(101, &[])),
                piece(FROM_CLIENT, 0, TEXT_FIN, SESSION_UPDATE.to_vec()),
                piece(
                    FROM_UPSTREAM,
                    0,
                    TEXT_FIN,
                    br#"{"type":"response.output_audio_transcript.delta","delta":"hello"}"#
                        .to_vec(),
                ),
                piece(FROM_UPSTREAM, 0, TEXT_FIN, RESPONSE_DONE.to_vec()),
                core(P_TIMER, Vec::new()),
                Step::End,
            ],
        },
        Script {
            label: "gated-translated",
            open: Open::Request(Req {
                flags: RQ_OUTPUT,
                query: "model=live",
                ..req(6, "GET", "/v1/realtime", b"")
            }),
            steps: vec![Step::Upstream(member(GEM, "gemini-live"))],
        },
        // A session core cancels (no `end`).
        Script {
            label: "cancelled",
            open: Open::Request(req(6, "GET", "/v1/realtime", b"")),
            steps: vec![
                Step::Upstream(member(OAI, "voice")),
                up(P_HEAD, head(101, &[])),
            ],
        },
    ];
    let renders = vec![
        Render {
            label: "refusal.realtime",
            req: req(6, "GET", "/v1/realtime", b""),
            what: RENDER_REFUSAL,
            arg: refusal(401, refused::R_AUTH_REQUIRED, "a credential is required"),
        },
        Render {
            label: "refusal.mint",
            req: req(1, "POST", "/v1/realtime/client_secrets", b""),
            what: RENDER_REFUSAL,
            arg: refusal(402, refused::R_BUDGET, "over budget"),
        },
        Render {
            label: "refusal.unknown-door",
            req: req(99, "GET", "/nowhere", b""),
            what: RENDER_REFUSAL,
            arg: refusal(429, refused::R_RATE_LIMITED, "slow down"),
        },
        Render {
            label: "refusal.unread",
            req: req(2, "POST", "/v1/realtime/calls", b""),
            what: RENDER_REFUSAL,
            arg: Vec::new(),
        },
        Render {
            label: "catalog.unsupported",
            req: req(6, "GET", "/v1/models", b""),
            what: RENDER_CATALOG,
            arg: catalog(&["voice"]),
        },
    ];
    let wire = golden::plane(&busbar_plane_streams::PLUGIN, SETTINGS, &scripts, &renders);
    assert!(
        wire == std::hint::black_box(include_str!("wire_golden.txt")),
        "the wire moved; this image answers:\n<<<GOLDEN\n{wire}GOLDEN>>>"
    );
}

/// The LEDGER_UNREAD reasons the loaded image wrote across every crossing of the script `label`.
fn unread_reasons(wire: &str, label: &str) -> Vec<u8> {
    let prefix = format!("{label}.");
    let mut reasons = Vec::new();
    for line in wire.lines().filter(|line| line.starts_with(&prefix)) {
        let hex = line.rsplit(' ').next().unwrap_or_default();
        let bytes: Vec<u8> = (0..hex.len() / 2)
            .map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).expect("hex"))
            .collect();
        reasons.extend(
            busbar_plugin_sdk::records::Records::new(&bytes)
                .filter_map(Result::ok)
                .filter(|rec| rec.tag == rtag::LEDGER_UNREAD)
                .map(|rec| rec.body.first().copied().unwrap_or_default()),
        );
    }
    reasons
}

#[test]
fn an_unread_session_states_one_ledger_unread_with_its_reason() {
    use busbar_plugin_sdk::records::ledger::{LU_TRUNCATED, LU_UNREADABLE};
    let scripts = vec![
        socket(
            "unreadable",
            req(4, "GET", "/v1/realtime/gemini/rtc_a", b""),
            member(GEM, "gemini-live"),
            GEMINI_SETUP,
            br#"{"usageMetadata":"n/a"}"#,
        ),
        socket(
            "truncated",
            req(4, "GET", "/v1/realtime/gemini/rtc_a", b""),
            member(GEM, "gemini-live"),
            GEMINI_SETUP,
            br#"{"serverContent":{"turnComplete":true}}"#,
        ),
        socket(
            "read",
            req(4, "GET", "/v1/realtime/gemini/rtc_a", b""),
            member(GEM, "gemini-live"),
            GEMINI_SETUP,
            GEMINI_USAGE,
        ),
    ];
    let wire = golden::plane(&busbar_plane_streams::PLUGIN, SETTINGS, &scripts, &[]);
    assert_eq!(
        unread_reasons(&wire, "unreadable"),
        [LU_UNREADABLE],
        "{wire}"
    );
    assert_eq!(unread_reasons(&wire, "truncated"), [LU_TRUNCATED], "{wire}");
    assert!(unread_reasons(&wire, "read").is_empty(), "{wire}");
}

/// One crossing: its status and its answer's records (tag, body).
type Crossing = (i64, Vec<(u16, Vec<u8>)>);

/// Every crossing of the script `label`, in order.
fn answers(wire: &str, label: &str) -> Vec<Crossing> {
    let prefix = format!("{label}.");
    wire.lines()
        .filter(|line| line.starts_with(&prefix))
        .map(|line| {
            let mut words = line.splitn(3, ' ').skip(1);
            let status = words.next().expect("a status").parse().expect("a number");
            let hex = words.next().unwrap_or_default();
            let bytes: Vec<u8> = (0..hex.len() / 2)
                .map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).expect("hex"))
                .collect();
            let records = busbar_plugin_sdk::records::Records::new(&bytes)
                .map(|rec| rec.expect("a record"))
                .map(|rec| (rec.tag, rec.body.to_vec()))
                .collect();
            (status, records)
        })
        .collect()
}

/// One session of the image under `settings`: its crossings, and what it logged.
fn one(settings: &[u8], script: Script<'_>) -> (Vec<Crossing>, Vec<String>) {
    let label = script.label;
    let _ = golden::logged();
    let wire = golden::plane(&busbar_plane_streams::PLUGIN, settings, &[script], &[]);
    let lines = golden::logged()
        .into_iter()
        .map(|(_, number, text)| format!("{number} {text}"))
        .collect();
    (answers(&wire, label), lines)
}

fn tags(crossing: &Crossing) -> Vec<u16> {
    crossing.1.iter().map(|(tag, _)| *tag).collect()
}

/// A provider that refuses the mint minted nothing: its refusal is that attempt's, and another
/// member can still serve the caller.
#[test]
fn a_refused_mint_is_retried_on_the_next_member() {
    let (answers, _) = one(
        SETTINGS,
        Script {
            label: "refused-mint",
            open: Open::Request(req(1, "POST", "/v1/realtime/client_secrets", b"{}")),
            steps: vec![
                core(P_ENTITLE, entitle(1)),
                Step::Upstream(member(OAI, "voice")),
                up(P_HEAD, head(429, &[])),
                up(P_END, Vec::new()),
                Step::Upstream(Tgt {
                    attempt: 1,
                    ..member(OAI, "voice")
                }),
                up(P_HEAD, head(200, &[])),
                up(P_BODY, MINT_ANSWER.to_vec()),
                up(P_END, Vec::new()),
                Step::End,
            ],
        },
    );
    assert_eq!(tags(&answers[4]), [wire::tag::ATTEMPT], "{answers:?}");
    assert_eq!(answers[5].0, 0, "{answers:?}");
    assert!(
        tags(&answers[8]).contains(&wire::tag::I_ISSUE_FOR_RESOURCE),
        "{answers:?}"
    );
}

/// A mint the provider accepted and then cut short marks that member failed: the credential may
/// exist, so no other member is asked for one.
#[test]
fn a_mint_cut_short_marks_its_member_failed_and_is_not_replayed() {
    let (answers, _) = one(
        SETTINGS,
        Script {
            label: "cut-mint",
            open: Open::Request(req(1, "POST", "/v1/realtime/client_secrets", b"{}")),
            steps: vec![
                core(P_ENTITLE, entitle(1)),
                Step::Upstream(member(OAI, "voice")),
                up(P_HEAD, head(200, &[])),
                up(P_BODY, MINT_ANSWER[..20].to_vec()),
                up(P_ERROR, refusal(502, refused::R_NO_ROUTE, "reset")),
                Step::Upstream(Tgt {
                    attempt: 1,
                    ..member(OAI, "voice")
                }),
                core(
                    P_EXHAUSTED,
                    refusal(502, refused::R_NO_ROUTE, "every member failed"),
                ),
                Step::End,
            ],
        },
    );
    assert_eq!(tags(&answers[5]), [wire::tag::ATTEMPT], "{answers:?}");
    assert_eq!(tags(&answers[6]), [wire::tag::ATTEMPT], "{answers:?}");
    let body = answers[7]
        .1
        .iter()
        .find(|(tag, _)| *tag == wire::tag::BODY)
        .map(|(_, body)| String::from_utf8_lossy(body).into_owned())
        .expect("the caller is answered");
    assert!(body.contains("interrupted"), "{body}");
}

/// The browser has its answer before the provider refuses the call, so only the log can say why the
/// call ended.
#[test]
fn a_provider_that_refuses_the_call_is_logged_with_its_status() {
    let (_, lines) = one(
        SETTINGS,
        Script {
            label: "refused-call",
            open: Open::Request(req(2, "POST", "/v1/realtime/calls", OFFER)),
            steps: vec![
                core(P_ENTITLE, entitle(1)),
                piece(FROM_CORE, 1, P_RENDEZVOUS, ANSWER.to_vec()),
                core(P_TIMER, Vec::new()),
                Step::Upstream(member(OAI, "voice")),
                piece(FROM_CORE, 0, P_RENDEZVOUS, OFFER.to_vec()),
                piece(FROM_UPSTREAM, 1, P_HEAD, head(401, &[])),
                piece(FROM_UPSTREAM, 1, P_END, Vec::new()),
                Step::End,
            ],
        },
    );
    assert!(lines.iter().any(|line| line.contains("401")), "{lines:?}");
}

/// A cut is said once, however many frames it writes: here an open response's own ending goes ahead
/// of the session's.
#[test]
fn a_cut_that_writes_several_frames_is_logged_once() {
    let (answers, lines) = one(
        SETTINGS,
        Script {
            label: "cut-response",
            open: Open::Request(Req {
                query: "model=live",
                ..req(6, "GET", "/v1/realtime", b"")
            }),
            steps: vec![
                Step::Upstream(member(GEM, "gemini-live")),
                up(P_HEAD, head(101, &[])),
                piece(FROM_CLIENT, 0, TEXT_FIN, SESSION_UPDATE.to_vec()),
                piece(
                    FROM_UPSTREAM,
                    0,
                    TEXT_FIN,
                    br#"{"setupComplete":{}}"#.to_vec(),
                ),
                piece(
                    FROM_UPSTREAM,
                    0,
                    TEXT_FIN,
                    br#"{"serverContent":{"modelTurn":{"parts":[{"text":"hi"}]}}}"#.to_vec(),
                ),
                core(P_ENDING, ending(END_DRAINING)),
                Step::End,
            ],
        },
    );
    let written = tags(&answers[6])
        .into_iter()
        .filter(|tag| *tag == wire::tag::MSG)
        .count();
    assert!(written > 1, "{answers:?}");
    let cuts = lines.iter().filter(|line| line.starts_with("7113 "));
    assert_eq!(cuts.count(), 1, "{lines:?}");
}

/// The lock is judged by the member the session reaches, not by the door: an OpenAI Realtime member
/// behind the Gemini door takes a tool choice no Live member does.
#[test]
fn the_gemini_door_admits_a_lock_its_realtime_member_takes() {
    const BAG: &[u8] = br#"{"doors":{"gemini":"voice"},"models":{"voice":{"provider":"rt","protocol":"openai_realtime"}},"session":{"tool_choice":"required","output_audio_format":"g711_ulaw"}}"#;
    let (answers, _) = one(
        BAG,
        Script {
            label: "bridged-lock",
            open: Open::Request(req(4, "GET", "/v1/realtime/gemini/rtc_a", b"")),
            steps: vec![
                Step::Upstream(member(OAI, "voice")),
                up(P_HEAD, head(101, &[])),
                Step::End,
            ],
        },
    );
    assert_eq!(answers.len(), 4, "{answers:?}");
    assert!(
        answers.iter().all(|(status, _)| *status == 0),
        "{answers:?}"
    );
}

/// A custom voice is an object on the provider's wire, never a bare name.
#[test]
fn a_configured_custom_voice_reaches_the_provider_as_an_object() {
    const BAG: &[u8] = br#"{"models":{"voice":{"provider":"rt","protocol":"openai_realtime"}},"session":{"model":"voice","voice":{"id":"voice_operator"}}}"#;
    let (answers, _) = one(
        BAG,
        Script {
            label: "custom-voice",
            open: Open::Request(req(6, "GET", "/v1/realtime", b"")),
            steps: vec![
                Step::Upstream(member(OAI, "voice")),
                up(P_HEAD, head(101, &[])),
                piece(
                    FROM_CLIENT,
                    0,
                    TEXT_FIN,
                    br#"{"type":"response.create"}"#.to_vec(),
                ),
                Step::End,
            ],
        },
    );
    let sent: String = answers[3]
        .1
        .iter()
        .map(|(_, body)| String::from_utf8_lossy(body).into_owned())
        .collect();
    assert!(
        sent.contains(r#""voice":{"id":"voice_operator"}"#),
        "{sent}"
    );
}

const TICKET_SETTINGS: &[u8] = br#"{"doors":{"sdp":"voice"},"models":{"voice":{"provider":"rt","protocol":"openai_realtime","upstream_model":"gpt-rt"}}}"#;

/// The record the mint asks core to keep with its ticket.
fn issued_record() -> serde_json::Value {
    let (answers, _) = one(
        TICKET_SETTINGS,
        Script {
            label: "ticket",
            open: Open::Request(req(1, "POST", "/v1/realtime/client_secrets", b"{}")),
            steps: vec![
                core(P_ENTITLE, entitle(1)),
                Step::Upstream(member(OAI, "gpt-rt")),
                up(P_HEAD, head(200, &[])),
                up(P_BODY, MINT_ANSWER.to_vec()),
                up(P_END, Vec::new()),
            ],
        },
    );
    let (_, intent) = answers[5]
        .1
        .iter()
        .find(|(tag, _)| *tag == wire::tag::I_ISSUE_FOR_RESOURCE)
        .expect("the mint asks core to issue");
    let start = intent
        .windows(10)
        .position(|bytes| bytes == br#"{"version""#)
        .expect("the record is JSON");
    serde_json::Deserializer::from_slice(&intent[start..])
        .into_iter()
        .next()
        .expect("one record")
        .expect("the record reads")
}

/// The SDP door's crossings for a browser presenting the ticket whose record is `record`.
fn redeemed(record: &serde_json::Value) -> Vec<Crossing> {
    let record = serde_json::to_vec(record).expect("JSON");
    one(
        TICKET_SETTINGS,
        Script {
            label: "redeem",
            open: Open::Request(Req {
                ticket_record: &record,
                ..req(2, "POST", "/v1/realtime/calls", OFFER)
            }),
            steps: vec![
                piece(FROM_CORE, 1, P_RENDEZVOUS, ANSWER.to_vec()),
                core(P_TIMER, Vec::new()),
                Step::Upstream(member(OAI, "gpt-rt")),
                Step::End,
            ],
        },
    )
    .0
}

/// A ticket opens a call for the member it was minted for, named by its catalog entry; an earlier
/// ticket, whose record names none, for the one its wire model resolves to.
#[test]
fn a_ticket_redeems_for_the_member_it_was_minted_for() {
    let named = issued_record();
    assert_eq!(named["entry"], "voice");
    let mut earlier = named.clone();
    earlier.as_object_mut().expect("an object").remove("entry");
    for record in [named, earlier] {
        let answers = redeemed(&record);
        assert_eq!(answers.len(), 5, "{answers:?}");
        assert!(
            answers.iter().all(|(status, _)| *status == 0),
            "{answers:?}"
        );
        // After the session record: the offer is accepted, then the walk's member is stated.
        assert_eq!(
            tags(&answers[0])[1..],
            [wire::tag::RENDEZVOUS, rtag::FACT_TEXT],
            "{answers:?}"
        );
        for walk in [&answers[0], &answers[2]] {
            let (_, want) = walk.1.last().expect("the walk's member");
            assert!(want.windows(5).any(|word| word == b"voice"), "{want:?}");
        }
    }
}

/// A ticket whose provider credential has expired, or whose entry is only another name for a member,
/// opens nothing.
#[test]
fn an_expired_or_aliased_ticket_is_refused_at_the_door() {
    let record = issued_record();
    let mut expired = record.clone();
    expired["expires_at"] = serde_json::json!(1_767_225_600_u64);
    let mut aliased = record;
    aliased["entry"] = serde_json::json!("gpt-rt");
    for record in [expired, aliased] {
        let answers = redeemed(&record);
        assert_eq!(answers.len(), 1, "no session opens: {answers:?}");
        assert_eq!(answers[0].0, 1, "{answers:?}");
        let said = String::from_utf8_lossy(&answers[0].1[0].1).into_owned();
        assert!(said.contains("ticket"), "{said}");
    }
}
