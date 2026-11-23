// SPDX-License-Identifier: Apache-2.0
//! D9105: provider mint, sealed record custody and fail-closed redemption.

use busbar_plane_streams::{door::Door, PLUGIN};
use busbar_plugin_abi::{
    fail::refused,
    plane::{self as p, tag as t},
    records::{tag as gt, Reply, U32Rec, Writer},
};
use busbar_plugin_test::{
    suites::{harness::Harness, PlaneIn},
    FakeNeeds, PlaneOut, PortError, TargetIn,
};

const SETTINGS: &[u8] = br#"{"models":{"voice":{"provider":"rt","upstream_model":"gpt-realtime"},"base":{"provider":"rt"}},"doors":{"sdp":"base"}}"#;
const PROVIDER_SECRET: &str = "ek_provider_only_custody_test";

/// The verified subject core admits a mint's caller as: one `ID_SUBJECT` record (`alice`). A mint
/// is refused to the anonymous principal before anything is asked or dialled.
const SUBJECT: &[u8] = &[
    0x50, 0, 0, 0, 5, 0, 0, 0, b'a', b'l', b'i', b'c', b'e', 0, 0, 0,
];

fn request(door: Door, record: &[u8]) -> PlaneIn<'_> {
    PlaneIn {
        route: door.route(),
        flags: 0,
        // Every caller is a credential holder; a ticket core issued is known by its record alone
        // (the retired AUTH_TICKET class is never stated, so the plane cannot lean on it).
        auth: p::CALLER_HOLDER,
        method: if door.methods() == busbar_plane_streams::door::POST {
            "POST"
        } else {
            "GET"
        },
        path: door.pattern(),
        query: "",
        headers: &[],
        identity: SUBJECT,
        request_id: 1,
        carrier: 0,
        work: "",
        ticket_record: record,
    }
}

fn target() -> TargetIn<'static> {
    TargetIn {
        attempt: 0,
        flags: 0,
        dialect: "openai_realtime",
        model: "gpt-realtime",
        base_path: "/proxy",
        upstream: "rt-upstream",
        provider: "rt",
        params: &[],
        admission: &[],
    }
}

fn entitled(granted: u32) -> Reply {
    let mut reply = Reply::new();
    reply
        .put_pod(t::ENTITLE_ANS, &p::EntitleAns { check: 1, granted })
        .expect("entitle");
    reply
}

#[derive(Default)]
struct Output {
    forward: bool,
    issues: usize,
    record: Vec<u8>,
    ttl: u64,
    body: Vec<u8>,
    up_body: Vec<u8>,
    path: String,
    headers: Vec<(String, Vec<u8>)>,
    outbound: Option<u32>,
    /// Every carrier an opened upstream exchange stated, in order.
    carriers: Vec<u32>,
    /// Every T_PROTOCOL word stated, in order.
    protocols: Vec<String>,
    status: Option<u16>,
}

/// The carrier numbers 1.6.0 retires (E01 phase 2): HTTP 1, GRPC 2, WEBSOCKET 3. A plane names a
/// protocol by its T_PROTOCOL word on CARRIER_DEFAULT instead.
const RETIRED_CARRIERS: [u32; 3] = [1, 2, 3];

impl Output {
    fn take(&mut self, out: PlaneOut<'_>) {
        match out {
            PlaneOut::Forward { .. } => self.forward = true,
            PlaneOut::IssueForResource {
                flags,
                resource,
                record,
                ttl_s,
                ..
            } => {
                assert_eq!(flags, p::ISSUE_ONCE);
                assert_eq!(resource, "streams:voice");
                self.issues += 1;
                self.record = record.expect("sealed record").to_vec();
                self.ttl = ttl_s;
            }
            PlaneOut::Body(b) => self.body.extend_from_slice(b),
            PlaneOut::UpBody(b) => self.up_body.extend_from_slice(b),
            PlaneOut::UpPath(path) => self.path = path.to_owned(),
            PlaneOut::Header(name, value) => self.headers.push((name.to_owned(), value.to_vec())),
            PlaneOut::UpCarrier { carrier, outbound }
            | PlaneOut::UpNew {
                carrier, outbound, ..
            } => {
                assert!(
                    !RETIRED_CARRIERS.contains(&carrier),
                    "an upstream exchange states retired carrier {carrier}"
                );
                self.carriers.push(carrier);
                self.outbound = Some(outbound)
            }
            PlaneOut::UpProtocol(word) => self.protocols.push(word.to_owned()),
            PlaneOut::Respond { status } => self.status = Some(status),
            _ => {}
        }
    }
}

#[test]
fn upstream_mint_preserves_native_metadata_and_seals_the_real_secret() {
    let harness = Harness::admit(&PLUGIN, FakeNeeds::new()).expect("admit");
    let port = harness.open_plane("realtime", SETTINGS).expect("open");
    let mut output = Output::default();
    let mut session = port
        .request(
            &request(Door::Mint, &[]),
            br#"{"session":{"model":"gpt-realtime"}}"#,
            &mut |o| output.take(o),
        )
        .expect("request");
    assert!(!output.forward);
    assert_eq!(output.issues, 0);
    port.piece(
        &mut session,
        p::FROM_CORE,
        0,
        p::P_ENTITLE,
        entitled(1).as_bytes(),
        &mut |o| output.take(o),
    )
    .expect("grant");
    assert!(
        output.forward,
        "a grant must mint at the actual provider before local issuance"
    );
    assert_eq!(output.issues, 0);
    port.upstream(&mut session, &target(), &mut |o| output.take(o))
        .expect("upstream");
    assert_eq!(output.path, "/proxy/v1/realtime/client_secrets");
    assert_eq!(output.outbound, Some(p::OUTBOUND_DEFAULT));
    // An HTTP request far end names no protocol: CARRIER_DEFAULT rides the member URL's carrier.
    assert_eq!(output.carriers, [p::CARRIER_DEFAULT]);
    assert!(output.protocols.is_empty(), "{:?}", output.protocols);
    let sent: serde_json::Value = serde_json::from_slice(&output.up_body).expect("mint request");
    assert_eq!(sent["session"]["model"], "gpt-realtime");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_secs();
    let expires = now + 120;
    let native = serde_json::json!({"id":"sess_native_123", "object":"realtime.session",
        "type":"realtime", "model":"gpt-realtime", "instructions":"provider defaults",
        "audio":{"output":{"voice":"marin"}}});
    let upstream = serde_json::to_vec(&serde_json::json!({"value":PROVIDER_SECRET,
        "expires_at":expires, "session":native}))
    .expect("provider body");
    let mut head = Reply::new();
    head.put_pod(gt::H_STATUS, &U32Rec { value: 200, _r: 0 })
        .expect("head");
    port.piece(
        &mut session,
        p::FROM_UPSTREAM,
        0,
        p::P_HEAD,
        head.as_bytes(),
        &mut |o| output.take(o),
    )
    .expect("head");
    for chunk in upstream.chunks(17) {
        port.piece(
            &mut session,
            p::FROM_UPSTREAM,
            0,
            p::P_BODY,
            chunk,
            &mut |o| output.take(o),
        )
        .expect("body");
    }
    assert_eq!(
        output.issues, 0,
        "no record before the whole provider answer"
    );
    port.piece(&mut session, p::FROM_UPSTREAM, 0, p::P_END, &[], &mut |o| {
        output.take(o)
    })
    .expect("end");
    assert_eq!(output.issues, 1);
    assert!(output.ttl > 0 && output.ttl <= 120);
    assert!(
        output.body.is_empty(),
        "provider secret must not be forwarded"
    );
    let record: serde_json::Value = serde_json::from_slice(&output.record).expect("record");
    assert_eq!(record["version"], 2);
    assert_eq!(record["entry"], "voice");
    assert_eq!(record["provider_secret"], PROVIDER_SECRET);
    assert_eq!(record["expires_at"], expires);
    let mut issued = Reply::new();
    issued
        .put_pod_tail(
            t::I_ISSUED,
            &p::IssuedRec {
                check: 1,
                status: 0,
                expires_at_s: expires - 10,
            },
            b"bbt1.local",
        )
        .expect("issued");
    port.piece(
        &mut session,
        p::FROM_CORE,
        0,
        p::P_ISSUED,
        issued.as_bytes(),
        &mut |o| output.take(o),
    )
    .expect("local issue");
    let answer: serde_json::Value = serde_json::from_slice(&output.body).expect("answer");
    assert_eq!(answer["session"], native);
    assert_eq!(answer["value"], "ek_bbt1.local");
    assert_eq!(answer["expires_at"], expires - 10);
    assert!(!String::from_utf8_lossy(&output.body).contains(PROVIDER_SECRET));
    assert!(!format!("{:?}", harness.logs()).contains(PROVIDER_SECRET));
    port.end(session, &mut |_| {}).expect("end mint");

    // The SDK posts to /calls without a model. A different default on the redeeming
    // replica must not change the sealed route.
    let port = harness.open_plane("redeem", br#"{"models":{"voice":{"provider":"rt","upstream_model":"gpt-realtime"},"other":{"provider":"rt"}},"doors":{"sdp":"other"}}"#).expect("open redeeming instance");
    let mut identity = Reply::new();
    identity.put_text(gt::ID_SUBJECT, "alice").unwrap();
    let mut ticket_req = request(Door::Sdp, &output.record);
    ticket_req.identity = identity.as_bytes();
    let mut walked = None;
    let mut call = port
        .request(&ticket_req, b"v=0\r\n", &mut |_| {})
        .expect("record round-trip");
    port.piece(
        &mut call,
        p::FROM_CORE,
        1,
        p::P_RENDEZVOUS,
        b"local answer",
        &mut |out| {
            if let PlaneOut::Want(p::W_MODEL, value) = out {
                walked = Some(format!("{value:?}"));
            }
        },
    )
    .expect("client leg");
    assert_eq!(walked.as_deref(), Some(r#"Text("voice")"#));
    let mut rtc_leg = Output::default();
    port.upstream(&mut call, &target(), &mut |o| rtc_leg.take(o))
        .expect("same provider");
    // The RTC leg rides the datagram carrier (number 4, kept), naming no protocol.
    assert_eq!(rtc_leg.carriers, [p::CARRIER_DATAGRAM]);
    assert!(rtc_leg.protocols.is_empty(), "{:?}", rtc_leg.protocols);
    let mut redemption = Output::default();
    port.piece(
        &mut call,
        p::FROM_CORE,
        0,
        p::P_RENDEZVOUS,
        b"local offer",
        &mut |o| redemption.take(o),
    )
    .expect("provider leg");
    assert_eq!(redemption.outbound, Some(p::OUTBOUND_NONE));
    // The provider call is an HTTP request: CARRIER_DEFAULT, no protocol word.
    assert_eq!(redemption.carriers, [p::CARRIER_DEFAULT]);
    assert!(
        redemption.protocols.is_empty(),
        "{:?}",
        redemption.protocols
    );
    assert_eq!(
        redemption
            .headers
            .iter()
            .find(|(n, _)| n == "authorization")
            .map(|(_, v)| v.as_slice()),
        Some(format!("Bearer {PROVIDER_SECRET}").as_bytes())
    );
    assert!(redemption.body.is_empty());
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
    .expect("provider call");
    let mut location = None;
    port.piece(
        &mut call,
        p::FROM_UPSTREAM,
        1,
        p::P_BODY | p::P_END,
        b"v=0",
        &mut |o| {
            if let PlaneOut::Header("location", value) = o {
                location = Some(std::str::from_utf8(value).unwrap().to_owned());
            }
        },
    )
    .expect("SDP answer");
    let location = location.expect("call location");
    let id = location.rsplit('/').next().unwrap();
    let path = format!("/v1/realtime/sideband/{id}");
    let mut attach = request(Door::Sideband, &[]);
    attach.path = &path;
    attach.identity = identity.as_bytes();
    let mut walked = None;
    let mut sideband = port
        .request(&attach, b"", &mut |o| {
            if let PlaneOut::Want(p::W_MODEL, value) = o {
                walked = Some(format!("{value:?}"));
            }
        })
        .expect("sideband attaches to its owner");
    assert_eq!(walked.as_deref(), Some(r#"Text("voice")"#));
    let mut socket = Output::default();
    port.upstream(&mut sideband, &target(), &mut |o| socket.take(o))
        .expect("sideband provider");
    let sideband_path = socket.path.clone();
    // A socket far end: CARRIER_DEFAULT and the protocol word core's transports are named by.
    assert_eq!(socket.carriers, [p::CARRIER_DEFAULT]);
    assert_eq!(socket.protocols, ["websocket"]);
    assert_eq!(sideband_path, "/proxy/v1/realtime?call_id=rtc_provider");
    port.end(sideband, &mut |_| {}).expect("end sideband");
    port.end(call, &mut |_| {}).expect("end call");

    let mut changed = target();
    changed.model = "different-wire-model";
    let mut call = port
        .request(&request(Door::Sdp, &output.record), b"v=0", &mut |_| {})
        .expect("sealed record");
    assert!(
        matches!(port.upstream(&mut call, &changed, &mut |_| {}), Err(PortError::Refused { code, .. }) if code == refused::R_EXPIRED)
    );
    port.end(call, &mut |_| {}).expect("end changed model");

    let mut wrong = target();
    wrong.provider = "another-provider";
    let mut call = port
        .request(&request(Door::Sdp, &output.record), b"v=0\r\n", &mut |_| {})
        .expect("sealed record");
    let result = port.upstream(&mut call, &wrong, &mut |_| {});
    assert!(matches!(result, Err(PortError::Refused { code, .. }) if code == refused::R_EXPIRED));
    port.end(call, &mut |_| {}).expect("end mismatched call");
}

#[test]
fn old_or_unknown_ticket_record_formats_fail_closed() {
    let harness = Harness::admit(&PLUGIN, FakeNeeds::new()).expect("admit");
    let port = harness.open_plane("realtime", SETTINGS).expect("open");
    for record in [
        br#"{"model":"voice"}"#.as_slice(),
        br#"{"version":1,"locked":{"model":"voice"}}"#,
        br#"{"version":99,"locked":{"model":"voice"}}"#,
    ] {
        let result = port.request(&request(Door::Sdp, record), b"v=0\r\n", &mut |_| {});
        assert!(
            matches!(result, Err(PortError::Refused { code, .. }) if code == refused::R_EXPIRED)
        );
    }
}

#[test]
fn denied_grants_and_failed_provider_mints_issue_no_ticket() {
    let harness = Harness::admit(&PLUGIN, FakeNeeds::new()).expect("admit");
    let port = harness.open_plane("realtime", SETTINGS).expect("open");
    for granted in [0, 1] {
        let mut output = Output::default();
        let mut session = port
            .request(
                &request(Door::Mint, &[]),
                br#"{"session":{"model":"voice"}}"#,
                &mut |o| output.take(o),
            )
            .expect("request");
        port.piece(
            &mut session,
            p::FROM_CORE,
            0,
            p::P_ENTITLE,
            entitled(granted).as_bytes(),
            &mut |o| output.take(o),
        )
        .expect("grant");
        assert_eq!(output.forward, granted == 1);
        assert_eq!(output.issues, 0);
        if granted == 1 {
            port.upstream(&mut session, &target(), &mut |o| output.take(o))
                .expect("upstream");
            let mut head = Reply::new();
            head.put_pod(gt::H_STATUS, &U32Rec { value: 401, _r: 0 })
                .expect("head");
            port.piece(
                &mut session,
                p::FROM_UPSTREAM,
                0,
                p::P_HEAD,
                head.as_bytes(),
                &mut |o| output.take(o),
            )
            .expect("head");
            port.piece(
                &mut session,
                p::FROM_UPSTREAM,
                0,
                p::P_BODY | p::P_END,
                PROVIDER_SECRET.as_bytes(),
                &mut |o| output.take(o),
            )
            .expect("rejection");
            assert_eq!(output.status, Some(502));
        } else {
            assert_eq!(output.status, Some(403));
        }
        assert_eq!(output.issues, 0);
        assert!(!String::from_utf8_lossy(&output.body).contains(PROVIDER_SECRET));
        port.end(session, &mut |_| {}).expect("end");
    }
}

#[test]
fn door_selection_never_substitutes_a_default_for_an_explicit_name() {
    let harness = Harness::admit(&PLUGIN, FakeNeeds::new()).expect("admit");
    let port = harness.open_plane("selection", br#"{"models":{"first":{"provider":"rt"},"second":{"provider":"rt","upstream_model":"vendor"}},
        "doors":{"realtime":"first","sdp":"first"}}"#).expect("open");
    for (query, expected) in [
        ("", "first"),
        ("model=second", "second"),
        ("model=vendor", "second"),
    ] {
        let mut req = request(Door::Realtime, &[]);
        req.query = query;
        let mut walked = None;
        let session = port
            .request(&req, b"", &mut |out| {
                if let PlaneOut::Want(p::W_MODEL, name) = out {
                    walked = Some(format!("{name:?}"));
                }
            })
            .expect("realtime request");
        assert_eq!(walked, Some(format!("Text({expected:?})")));
        port.end(session, &mut |_| {}).expect("end");
    }
    for (door, query, code) in [
        (Door::Realtime, "model=absent", refused::R_INVALID),
        (Door::Sdp, "model=", refused::R_INVALID),
        (Door::Gemini, "", refused::R_NOT_FOUND),
        (Door::Twilio, "", refused::R_NOT_FOUND),
    ] {
        let mut req = request(door, &[]);
        req.query = query;
        let result = port.request(&req, b"", &mut |_| panic!("refusal emitted an intent"));
        assert!(matches!(result, Err(PortError::Refused {code: actual,..}) if actual == code));
    }
    for body in [
        br#"{"session":{"model":"absent"}}"#.as_slice(),
        br#"{"session":{"model":null}}"#,
        br#"{"session":{"model":"second","instructions":"different"}}"#,
    ] {
        let result = port.request(&request(Door::Mint, &[]), body, &mut |_| {
            panic!("invalid mint emitted an intent")
        });
        assert!(matches!(
            result,
            Err(PortError::Refused {
                code: refused::R_INVALID,
                ..
            })
        ));
    }
    for (body, entry) in [
        (b"{}".as_slice(), "first"),
        (br#"{"session":{"model":"vendor"}}"#, "second"),
    ] {
        let mut asked = None;
        let mut session = port
            .request(&request(Door::Mint, &[]), body, &mut |o| {
                if let PlaneOut::Entitle { grant, .. } = o {
                    asked = Some(grant.to_string());
                }
            })
            .expect("grant requested");
        assert_eq!(asked, Some(format!("streams:{entry}")));
        let mut denied = Output::default();
        port.piece(
            &mut session,
            p::FROM_CORE,
            0,
            p::P_ENTITLE,
            entitled(0).as_bytes(),
            &mut |o| denied.take(o),
        )
        .expect("denied");
        assert_eq!(denied.status, Some(403));
        assert!(!denied.forward && denied.issues == 0);
        port.end(session, &mut |_| {}).expect("end");
    }
}

#[test]
fn key_authenticated_sdp_checks_the_selected_entry_before_accepting_media() {
    let h = Harness::admit(&PLUGIN, FakeNeeds::new()).expect("admit");
    let p = h.open_plane("sdp", br#"{"doors":{"sdp":"base"},"models":{"base":{"provider":"rt"},"alternate":{"provider":"rt","upstream_model":"vendor"}}}"#).expect("open");
    for (query, expected) in [("", "base"), ("model=vendor", "alternate")] {
        let mut req = request(Door::Sdp, &[]);
        req.query = query;
        let mut session = p
            .request(&req, b"v=0", &mut |out| match out {
                PlaneOut::Entitle { grant, .. } => assert_eq!(grant, format!("streams:{expected}")),
                _ => panic!("SDP media opened before entitlement"),
            })
            .expect("entitle");
        let mut denied = Output::default();
        p.piece(
            &mut session,
            p::FROM_CORE,
            0,
            p::P_ENTITLE,
            entitled(0).as_bytes(),
            &mut |o| denied.take(o),
        )
        .expect("deny");
        assert_eq!(denied.status, Some(403));
        assert!(!denied.forward);
        p.end(session, &mut |_| {}).expect("end");
    }
}

/// PM ruling plane-pin-streaming-anon-mint (a): a client secret core would refuse to issue is refused
/// before anything dials the provider. The anonymous principal (and a request with no subject) is
/// refused at the request itself: no grant is asked, no FORWARD is stated, nothing is minted.
#[test]
fn an_anonymous_mint_is_refused_before_any_grant_or_dial() {
    let harness = Harness::admit(&PLUGIN, FakeNeeds::new()).expect("admit");
    let port = harness.open_plane("realtime", SETTINGS).expect("open");
    let mut anonymous = Reply::new();
    anonymous.put_text(gt::ID_SUBJECT, "anonymous").unwrap();
    for identity in [anonymous.as_bytes(), &[][..]] {
        let mut req = request(Door::Mint, &[]);
        req.identity = identity;
        let mut output = Output::default();
        let mut asked = false;
        let result = port.request(&req, br#"{"session":{"model":"voice"}}"#, &mut |o| {
            if matches!(o, PlaneOut::Entitle { .. }) {
                asked = true;
            }
            output.take(o);
        });
        assert!(
            matches!(result, Err(PortError::Refused { code, .. }) if code == refused::R_POLICY),
            "an anonymous mint is refused by policy"
        );
        assert!(!asked, "no grant is asked for an anonymous mint");
        assert!(!output.forward, "nothing is dialled for an anonymous mint");
        assert_eq!(output.issues, 0, "nothing is issued for an anonymous mint");
    }
}
