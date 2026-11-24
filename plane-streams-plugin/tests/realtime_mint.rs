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

const SETTINGS: &[u8] = br#"{"models":{"voice":{"provider":"rt"}},"session":{"model":"voice"}}"#;
const PROVIDER_SECRET: &str = "ek_provider_only_custody_test";

fn request(door: Door, record: &[u8]) -> PlaneIn<'_> {
    PlaneIn {
        route: door.route(),
        flags: 0,
        auth: if record.is_empty() {
            p::AUTH_PRINCIPAL
        } else {
            p::AUTH_TICKET
        },
        method: "POST",
        path: door.pattern(),
        query: "",
        headers: &[],
        identity: &[],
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
    audits: Vec<(u32, String, String)>,
    record: Vec<u8>,
    ttl: u64,
    body: Vec<u8>,
    up_body: Vec<u8>,
    path: String,
    headers: Vec<(String, Vec<u8>)>,
    outbound: Option<u32>,
    status: Option<u16>,
}

impl Output {
    fn take(&mut self, out: PlaneOut<'_>) {
        match out {
            PlaneOut::Forward { .. } => self.forward = true,
            PlaneOut::Audit {
                verdict,
                action,
                resource,
            } => {
                self.audits
                    .push((verdict, action.to_owned(), resource.to_owned()));
            }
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
            PlaneOut::UpCarrier { outbound, .. } | PlaneOut::UpNew { outbound, .. } => {
                self.outbound = Some(outbound)
            }
            PlaneOut::Respond { status } => self.status = Some(status),
            _ => {}
        }
    }
}

/// Decode the provider request using its own Content-Type boundary.
fn assert_call_form(output: &Output, model: &str, offer: &str) {
    let boundary = output
        .headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
        .and_then(|(_, value)| std::str::from_utf8(value).ok())
        .and_then(|value| value.strip_prefix("multipart/form-data; boundary="))
        .filter(|boundary| !boundary.is_empty())
        .expect("multipart Content-Type with boundary");
    let form = std::str::from_utf8(&output.up_body).expect("call form UTF-8");
    let fields = form
        .strip_prefix(&format!("--{boundary}\r\n"))
        .and_then(|body| body.strip_suffix(&format!("\r\n--{boundary}--\r\n")))
        .expect("form delimited by its Content-Type boundary");
    let delimiter = format!("\r\n--{boundary}\r\n");
    let parts: Vec<_> = fields
        .split(&delimiter)
        .map(|part| part.split_once("\r\n\r\n").expect("part headers and body"))
        .collect();
    assert_eq!(parts.len(), 2);
    let body_of = |name: &str| {
        let disposition = format!("Content-Disposition: form-data; name=\"{name}\"");
        parts
            .iter()
            .find(|(headers, _)| headers.lines().any(|h| h == disposition))
            .map(|(_, body)| *body)
            .expect("named multipart field")
    };
    assert_eq!(body_of("sdp"), offer);
    let session: serde_json::Value =
        serde_json::from_str(body_of("session")).expect("session field");
    assert_eq!(session["model"], model);
}

#[test]
fn upstream_mint_preserves_native_metadata_and_seals_the_real_secret() {
    // Provider expiry is at 120 seconds. Exercise core expiry on each side of it.
    for (requested_ttl, host_expiry, public_expiry) in
        [(600, 110, 110), (600, 130, 120), (60, 60, 60)]
    {
        assert_upstream_mint(requested_ttl, host_expiry, public_expiry);
    }
}

fn assert_upstream_mint(requested_ttl: u64, host_expiry: u64, public_expiry: u64) {
    let harness = Harness::admit(&PLUGIN, FakeNeeds::new()).expect("admit");
    let port = harness.open_plane("realtime", SETTINGS).expect("open");
    let mut output = Output::default();
    let body = serde_json::to_vec(&serde_json::json!({"expires_after":{"seconds":requested_ttl}}))
        .unwrap();
    let mut session = port
        .request(&request(Door::Mint, &[]), &body, &mut |o| output.take(o))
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
    let mut first = target();
    first.model = "gpt-realtime-first";
    first.provider = "rt-first";
    first.upstream = "rt-first-upstream";
    first.base_path = "/first";
    port.upstream(&mut session, &first, &mut |o| output.take(o))
        .expect("first attempt");
    let sent: serde_json::Value = serde_json::from_slice(&output.up_body).expect("mint request");
    assert_eq!(sent["session"]["model"], "gpt-realtime-first");
    output.up_body.clear();

    let mut second = target();
    second.attempt = 1;
    port.upstream(&mut session, &second, &mut |o| output.take(o))
        .expect("second attempt");
    assert_eq!(output.path, "/proxy/v1/realtime/client_secrets");
    assert_eq!(output.outbound, Some(p::OUTBOUND_DEFAULT));
    let sent: serde_json::Value = serde_json::from_slice(&output.up_body).expect("mint request");
    assert_eq!(sent["session"]["model"], "gpt-realtime");
    assert_eq!(sent["expires_after"]["seconds"], requested_ttl);
    assert_eq!(sent["expires_after"]["anchor"], "created_at");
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
    head.put_pod(gt::H_STATUS, &U32Rec { value: 200 })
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
    if requested_ttl == 60 {
        assert_eq!(output.ttl, requested_ttl);
    }
    assert!(
        output.body.is_empty(),
        "provider secret must not be forwarded"
    );
    let mut record: serde_json::Value = serde_json::from_slice(&output.record).expect("record");
    assert_eq!(record["version"], 2);
    assert_eq!(record["locked"]["model"], "gpt-realtime");
    assert_eq!(
        record["target"],
        serde_json::json!({"provider": "rt", "upstream": "rt-upstream", "base_path": "/proxy"})
    );
    assert_eq!(record["provider_secret"], PROVIDER_SECRET);
    assert_eq!(record["expires_at"], expires);
    let mut issued = Reply::new();
    issued
        .put_pod_tail(
            t::I_ISSUED,
            &p::IssuedRec {
                check: 1,
                status: 0,
                expires_at_s: now + host_expiry,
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
    assert_eq!(answer["expires_at"], now + public_expiry);
    assert!(!String::from_utf8_lossy(&output.body).contains(PROVIDER_SECRET));
    assert!(!format!("{:?}", harness.logs()).contains(PROVIDER_SECRET));
    port.end(session, &mut |_| {}).expect("end mint");

    let mut accepts = 0;
    let mut call = port
        .request(
            &request(Door::Sdp, &output.record),
            b"v=0\r\n",
            &mut |out| match out {
                PlaneOut::Rendezvous {
                    flags: p::RV_ACCEPT,
                    ..
                } => accepts += 1,
                _ => panic!("the redeemed ticket already binds the member"),
            },
        )
        .expect("record round-trip");
    assert_eq!(accepts, 1);
    port.piece(
        &mut call,
        p::FROM_CORE,
        1,
        p::P_RENDEZVOUS,
        b"local answer",
        &mut |_| {},
    )
    .expect("client leg");
    let mut same_provider = target();
    same_provider.model = "gpt-realtime-other";
    port.upstream(&mut call, &same_provider, &mut |_| {})
        .expect("same provider");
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
    assert_eq!(
        redemption
            .headers
            .iter()
            .find(|(n, _)| n == "authorization")
            .map(|(_, v)| v.as_slice()),
        Some(format!("Bearer {PROVIDER_SECRET}").as_bytes())
    );
    assert_call_form(&redemption, "gpt-realtime", "local offer");
    assert!(redemption.body.is_empty());
    port.end(call, &mut |_| {}).expect("end call");

    let mut expired = record.clone();
    expired["expires_at"] = 0.into();
    let expired = serde_json::to_vec(&expired).unwrap();
    let result = port.request(&request(Door::Sdp, &expired), b"v=0\r\n", &mut |_| {});
    assert!(matches!(result, Err(PortError::Refused { code, .. }) if code == refused::R_EXPIRED));

    // The unmodified record redeemed above. Change only its version.
    record["version"] = 99.into();
    let unknown = serde_json::to_vec(&record).expect("unknown version record");
    let result = port.request(&request(Door::Sdp, &unknown), b"v=0\r\n", &mut |_| {});
    assert!(matches!(result, Err(PortError::Refused { code, .. }) if code == refused::R_EXPIRED));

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
fn direct_sdp_calls_use_each_attempts_wire_model() {
    let harness = Harness::admit(&PLUGIN, FakeNeeds::new()).expect("admit");
    let port = harness.open_plane("realtime", SETTINGS).expect("open");
    let mut call = port
        .request(&request(Door::Sdp, &[]), b"v=0\r\n", &mut |_| {})
        .expect("request");
    port.piece(
        &mut call,
        p::FROM_CORE,
        0,
        p::P_ENTITLE,
        entitled(1).as_bytes(),
        &mut |_| {},
    )
    .unwrap();
    port.piece(
        &mut call,
        p::FROM_CORE,
        1,
        p::P_RENDEZVOUS,
        b"local answer",
        &mut |_| {},
    )
    .expect("client leg");

    for (model, expected) in [
        ("gpt-realtime", "gpt-realtime"),
        ("gpt-realtime-other", "gpt-realtime-other"),
        ("", "voice"),
    ] {
        let mut next = target();
        next.model = model;
        port.upstream(&mut call, &next, &mut |_| {})
            .expect("upstream");
        let mut output = Output::default();
        port.piece(
            &mut call,
            p::FROM_CORE,
            0,
            p::P_RENDEZVOUS,
            b"local offer",
            &mut |o| output.take(o),
        )
        .expect("provider leg");
        assert_call_form(&output, expected, "local offer");

        let mut head = Reply::new();
        head.put_pod(gt::H_STATUS, &U32Rec { value: 200, _r: 0 })
            .unwrap();
        port.piece(
            &mut call,
            p::FROM_UPSTREAM,
            1,
            p::P_HEAD,
            head.as_bytes(),
            &mut |_| {},
        )
        .unwrap();
        let answer = if model.is_empty() {
            "final SDP answer"
        } else {
            "partial answer from an earlier attempt"
        };
        port.piece(
            &mut call,
            p::FROM_UPSTREAM,
            1,
            p::P_BODY,
            answer.as_bytes(),
            &mut |_| {},
        )
        .unwrap();
        if model.is_empty() {
            let mut remote = None;
            port.piece(&mut call, p::FROM_UPSTREAM, 1, p::P_END, &[], &mut |out| {
                if let PlaneOut::Rendezvous {
                    flags: p::RV_REMOTE,
                    description,
                    ..
                } = out
                {
                    remote = Some(description.to_owned());
                }
            })
            .unwrap();
            assert_eq!(remote.as_deref(), Some(answer));
        }
    }
    port.end(call, &mut |_| {}).expect("end call");
}

#[test]
fn sdp_refuses_unsupported_vad_recovered_from_a_ticket_before_rendezvous() {
    let harness = Harness::admit(&PLUGIN, FakeNeeds::new()).expect("admit");
    let port = harness.open_plane("realtime", SETTINGS).expect("open");
    let record = serde_json::to_vec(&serde_json::json!({
        "version": 2,
        "locked": {"turn_detection": {"type": "server_vad", "idle_timeout_ms": 4999}},
        "provider_secret": PROVIDER_SECRET,
        "expires_at": u64::MAX,
        "target": {"provider": "rt", "upstream": "rt-upstream", "base_path": "/proxy"}
    }))
    .expect("serialize ticket fixture");
    let mut intents = 0;
    match port.request(&request(Door::Sdp, &record), b"v=0\r\n", &mut |_| {
        intents += 1
    }) {
        Err(PortError::Refused { code, text, .. }) => {
            assert_eq!(code, refused::R_CONFIG);
            assert!(text.contains("streams.session.turn_detection.idle_timeout_ms"));
        }
        _ => panic!("SDP must refuse the unsupported timeout from the recovered lock"),
    }
    assert_eq!(intents, 0);
}

#[test]
fn old_ticket_record_formats_fail_closed() {
    let harness = Harness::admit(&PLUGIN, FakeNeeds::new()).expect("admit");
    let port = harness.open_plane("realtime", SETTINGS).expect("open");
    for record in [
        br#"{"model":"voice"}"#.as_slice(),
        br#"{"version":1,"locked":{"model":"voice"}}"#,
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
            .request(&request(Door::Mint, &[]), b"{}", &mut |o| output.take(o))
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
            head.put_pod(gt::H_STATUS, &U32Rec { value: 401 })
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
            assert_eq!(
                output.audits,
                [(
                    p::AUDIT_REJECTED,
                    "realtime_ticket.mint".to_owned(),
                    "streams:voice".to_owned()
                )]
            );
        }
        assert_eq!(output.issues, 0);
        assert!(!String::from_utf8_lossy(&output.body).contains(PROVIDER_SECRET));
        port.end(session, &mut |_| {}).expect("end");
    }
}

#[test]
fn granted_mint_validates_the_requested_session_before_forwarding() {
    let harness = Harness::admit(&PLUGIN, FakeNeeds::new()).expect("admit");
    let port = harness.open_plane("realtime", SETTINGS).expect("open");
    let mut output = Output::default();
    let mut session = port
        .request(
            &request(Door::Mint, &[]),
            br#"{"session":{"model":"different-member"}}"#,
            &mut |o| output.take(o),
        )
        .expect("open pending grant");
    assert!(output.status.is_none());
    port.piece(
        &mut session,
        p::FROM_CORE,
        0,
        p::P_ENTITLE,
        entitled(1).as_bytes(),
        &mut |o| output.take(o),
    )
    .expect("handle authorized request");
    assert_eq!(output.status, Some(400));
    assert!(!output.forward);
    assert_eq!(output.issues, 0);
    port.end(session, &mut |_| {}).expect("end");
}

#[test]
fn malformed_success_marks_the_member_failed_without_minting_again() {
    let harness = Harness::admit(&PLUGIN, FakeNeeds::new()).unwrap();
    let port = harness.open_plane("realtime", SETTINGS).unwrap();
    for complete in [true, false] {
        let mut session = port
            .request(&request(Door::Mint, &[]), b"{}", &mut |_| {})
            .unwrap();
        port.piece(
            &mut session,
            p::FROM_CORE,
            0,
            p::P_ENTITLE,
            entitled(1).as_bytes(),
            &mut |_| {},
        )
        .unwrap();
        port.upstream(&mut session, &target(), &mut |_| {}).unwrap();
        let mut head = Reply::new();
        head.put_pod(gt::H_STATUS, &U32Rec { value: 200, _r: 0 })
            .unwrap();
        port.piece(
            &mut session,
            p::FROM_UPSTREAM,
            0,
            p::P_HEAD,
            head.as_bytes(),
            &mut |_| {},
        )
        .unwrap();
        if complete {
            let mut failed = 0;
            port.piece(
                &mut session,
                p::FROM_UPSTREAM,
                0,
                p::P_BODY | p::P_END,
                b"{}",
                &mut |out| {
                    assert!(matches!(
                        out,
                        PlaneOut::Attempt {
                            verdict: p::ATT_RETRY,
                            class: p::FC_PROTOCOL,
                            ..
                        }
                    ));
                    failed += 1;
                },
            )
            .unwrap();
            assert_eq!(failed, 1);
        }
        let mut declined = 0;
        port.upstream(&mut session, &target(), &mut |out| {
            assert!(matches!(
                out,
                PlaneOut::Attempt {
                    verdict: p::ATT_DECLINE,
                    ..
                }
            ));
            declined += 1;
        })
        .unwrap();
        assert_eq!(declined, 1);
        let mut answer = Output::default();
        port.piece(
            &mut session,
            p::FROM_CORE,
            0,
            p::P_EXHAUSTED,
            &[],
            &mut |out| answer.take(out),
        )
        .unwrap();
        assert_eq!(answer.status, Some(502));
        assert_eq!(answer.issues, 0);
    }
}
