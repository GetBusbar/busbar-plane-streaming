// SPDX-License-Identifier: Apache-2.0
//! SDP routing retains the admitted member while each provider attempt uses its wire model.

use busbar_plane_streams::{door::Door, PLUGIN};
use busbar_plugin_abi::plane as p;
use busbar_plugin_test::{
    suites::{harness::Harness, PlaneIn},
    FakeNeeds, PlaneOut, TargetIn,
};

const SETTINGS: &[u8] = br#"{"public_url":"https://gw.example",
    "models":{"voice":{"provider":"rt"},"ticket-voice":{"provider":"rt"}},
    "session":{"model":"voice"}}"#;

fn request(record: &[u8]) -> PlaneIn<'_> {
    PlaneIn {
        route: Door::Sdp.route(),
        flags: 0,
        auth: 1,
        method: "POST",
        path: Door::Sdp.pattern(),
        query: "",
        headers: &[],
        identity: &[],
        request_id: 1,
        carrier: 0,
        work: "",
        ticket_record: record,
    }
}

#[test]
fn sdp_forward_uses_the_admitted_session_member() {
    let harness = Harness::admit(&PLUGIN, FakeNeeds::new()).expect("admit");
    let port = harness.open_plane("realtime", SETTINGS).expect("open");
    for (record, expected) in [
        (b"".as_slice(), Some("voice")),
        (
            br#"{"model":"ticket-voice"}"#.as_slice(),
            Some("ticket-voice"),
        ),
        (br#"{}"#.as_slice(), None),
    ] {
        let mut call = port
            .request(&request(record), b"v=0\r\n", &mut |_| {})
            .expect("request");
        let mut member = None;
        port.piece(
            &mut call,
            p::FROM_CORE,
            1,
            p::P_RENDEZVOUS,
            b"answer",
            &mut |out| {
                if let PlaneOut::Want(p::W_MODEL, value) = out {
                    member = Some(format!("{value:?}"));
                }
            },
        )
        .expect("answer");
        assert_eq!(member, expected.map(|model| format!("Text({model:?})")));
        port.end(call, &mut |_| {}).expect("end");
    }
}

#[test]
fn sdp_provider_attempts_use_wire_models_and_keep_the_admitted_member() {
    let harness = Harness::admit(&PLUGIN, FakeNeeds::new()).expect("admit");
    let port = harness.open_plane("realtime", SETTINGS).expect("open");
    for (record, admitted) in [
        (b"".as_slice(), "voice"),
        (br#"{"model":"ticket-voice"}"#.as_slice(), "ticket-voice"),
    ] {
        let mut call = port
            .request(&request(record), b"v=0\r\n", &mut |_| {})
            .expect("request");
        for (model, expected) in [
            ("gpt-realtime", "gpt-realtime"),
            ("gpt-realtime-other", "gpt-realtime-other"),
            ("", admitted),
        ] {
            let target = TargetIn {
                attempt: 0,
                flags: 0,
                dialect: "openai_realtime",
                model,
                base_path: "/proxy",
                upstream: "rt-upstream",
                provider: "rt",
                params: &[],
                admission: &[],
            };
            port.upstream(&mut call, &target, &mut |_| {})
                .expect("upstream");
            let mut body = Vec::new();
            port.piece(
                &mut call,
                p::FROM_CORE,
                0,
                p::P_RENDEZVOUS,
                b"offer",
                &mut |out| {
                    if let PlaneOut::UpBody(bytes) = out {
                        body.extend_from_slice(bytes);
                    }
                },
            )
            .expect("offer");
            let body = String::from_utf8(body).expect("form");
            assert!(body.contains(&format!(r#""model":"{expected}""#)), "{body}");
            let mut member = None;
            port.piece(
                &mut call,
                p::FROM_CORE,
                1,
                p::P_RENDEZVOUS,
                b"answer",
                &mut |out| {
                    if let PlaneOut::Want(p::W_MODEL, value) = out {
                        member = Some(format!("{value:?}"));
                    }
                },
            )
            .expect("answer");
            assert_eq!(member, Some(format!("Text({admitted:?})")));
        }
        port.end(call, &mut |_| {}).expect("end");
    }
}
