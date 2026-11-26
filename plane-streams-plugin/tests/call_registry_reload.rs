// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! The SDK host publishes its deployment once per process. Keep this fixture in its own binary.

use busbar_plane_streams::{calls::MAX_CALLS_PER_SUBJECT, door::Door, PLUGIN};
use busbar_plugin_abi::fail::refused::R_RATE_LIMITED;
use busbar_plugin_abi::records::{tag, Reply, Writer};
use busbar_plugin_test::fake_needs::{RecordError, RecordStep};
use busbar_plugin_test::suites::{harness::Harness, PlaneIn};
use busbar_plugin_test::{FakeNeeds, PortError};

/// The SDP door must name its stream model (per-door selection, f7828df): an empty section has none.
const SDP: &[u8] = br#"{"models":{"realtime":{"provider":"rt"}},"doors":{"sdp":"realtime"}}"#;

#[test]
fn overlapping_plane_opens_share_only_their_own_call_capacity() {
    let host = Harness::admit(&PLUGIN, FakeNeeds::new()).unwrap();
    drop(host.open_plane("before-deployment", SDP).unwrap());
    host.set_deployment(*b"streaming-test01");
    host.check("voice", SDP).unwrap();
    assert!(host.needs().record_calls().is_empty());

    let old = host.open_plane("voice", SDP).unwrap();
    let markers = host.records();
    assert_eq!(markers.len(), 1);
    let marker = &markers[0];
    assert_eq!(marker.instance, "voice");
    assert_eq!(marker.value.len(), 32);
    let refreshed = host
        .open_plane("voice", br#"{"models":{"realtime":{"provider":"rt"}},"doors":{"sdp":"realtime"},"session":{"instructions":"new settings"}}"#)
        .unwrap();
    assert_eq!(host.records(), markers);
    let observed: Vec<_> = host
        .needs()
        .record_calls()
        .into_iter()
        .map(|call| call.op)
        .collect();
    assert_eq!(observed, ["get", "claim", "get"]);

    let mut identity = Reply::new();
    identity.put_text(tag::ID_SUBJECT, "owner").unwrap();
    let req = PlaneIn {
        route: Door::Sdp.route(),
        method: "POST",
        path: "/v1/realtime/calls",
        flags: 0,
        auth: 1,
        query: "",
        headers: &[],
        identity: identity.as_bytes(),
        request_id: 1,
        carrier: 0,
        work: "",
        ticket_record: &[],
    };
    let mut held = Vec::new();
    for _ in 0..MAX_CALLS_PER_SUBJECT {
        held.push(old.request(&req, b"v=0\r\n", &mut |_| {}).unwrap());
    }
    assert!(matches!(
        refreshed.request(&req, b"v=0\r\n", &mut |_| {}),
        Err(PortError::Refused {
            code: R_RATE_LIMITED,
            ..
        })
    ));

    let other = host.open_plane("other-voice", SDP).unwrap();
    let other_call = other.request(&req, b"v=0\r\n", &mut |_| {}).unwrap();
    other.end(other_call, &mut |_| {}).unwrap();

    host.needs()
        .script_record(RecordStep::Error(RecordError::Unavailable));
    let isolated = host.open_plane("voice", SDP).unwrap();
    let independent = isolated.request(&req, b"v=0\r\n", &mut |_| {}).unwrap();
    isolated.end(independent, &mut |_| {}).unwrap();

    host.needs()
        .seed_record(&marker.plugin, "voice", &marker.key, b"incomplete");
    let malformed = host.open_plane("voice", SDP).unwrap();
    let independent = malformed.request(&req, b"v=0\r\n", &mut |_| {}).unwrap();
    malformed.end(independent, &mut |_| {}).unwrap();
    assert!(host
        .records()
        .iter()
        .any(|r| r.instance == "voice" && r.value == b"incomplete"));

    old.end(held.pop().unwrap(), &mut |_| {}).unwrap();
    let new_call = refreshed.request(&req, b"v=0\r\n", &mut |_| {}).unwrap();
    refreshed.end(new_call, &mut |_| {}).unwrap();
    for call in held {
        old.end(call, &mut |_| {}).unwrap();
    }
}
