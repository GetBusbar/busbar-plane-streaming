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

use busbar_plane_streaming::door::Door;
use busbar_plane_streaming::PLUGIN;
use busbar_plugin_abi::records::core_cfg::ROUTE_MEDIA;
use busbar_plugin_abi::types::{Bytes, Pair, Str};
use busbar_plugin_test::suites::{self, MigrateExpect, PlaneCase, PlaneIn};
use busbar_plugin_test::FakeNeeds;

/// The operator's settings: core's `public_url` is written at `/public_url` before `check` and `open`.
const SETTINGS: &[u8] = br#"{"public_url":"https://gw.example","session":{"model":"realtime"}}"#;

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
            method: if door.methods() == busbar_plane_streaming::door::POST {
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
        br#"{"streams":{"session":{"model":"realtime"},"media":{"listen":"203.0.113.5:4000"}},
            "models":{"realtime":{"provider":"openai"}},"providers":{"openai":{}}}"#,
        FakeNeeds::new(),
        MigrateExpect::Settled {
            config: Some(br#"{"session":{"model":"realtime"}}"#),
            core_cfg: &[(ROUTE_MEDIA, "2", br#"{"listen":"203.0.113.5:4000"}"#)],
        },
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
