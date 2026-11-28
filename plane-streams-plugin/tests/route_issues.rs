// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! THE ROUTES WHOSE UNITS ISSUE (SECURITY + money, ABI wave 2, RETRO-ISSUE-GATE G2): a plane states
//! `D_ROUTE_ISSUES` for each route whose units ask core to issue a credential, so core judges the caller and
//! reserves the ticket-quota place before money and before any dial, and refuses an issue on any other route.
//! This plane issues on the mint door alone. Read from the describe the loader admitted, the bytes core sees.

use busbar_plane_streams::door::Door;
use busbar_plugin_sdk::plane::tag;
use busbar_plugin_test::fake_needs::FakeNeeds;
use busbar_plugin_test::suites::harness::Harness;

fn stated() -> Vec<(u32, u32)> {
    let harness =
        Harness::admit(&busbar_plane_streams::PLUGIN, FakeNeeds::new()).expect("admitted");
    harness
        .registry()
        .described(harness.identity())
        .expect("the admitted image has a describe")
        .items
        .into_iter()
        .filter(|(t, _)| *t == tag::D_ROUTE_ISSUES)
        .map(|(_, body)| {
            assert_eq!(body.len(), 8, "a D_ROUTE_ISSUES body is one U32Rec");
            let word = |at: usize| u32::from_le_bytes(body[at..at + 4].try_into().unwrap());
            (word(0), word(4))
        })
        .collect()
}

#[test]
fn the_mint_door_alone_states_that_its_units_issue() {
    assert_eq!(stated(), [(Door::Mint.route(), 0)]);
    let issuing: Vec<Door> = Door::ALL.into_iter().filter(|d| d.issues()).collect();
    assert_eq!(issuing, [Door::Mint]);
}

#[test]
fn the_issuing_door_is_a_data_route_of_credential_holders() {
    assert_eq!(Door::Mint.flags(), 0, "a data route: no ROUTE_* class bit");
    assert_eq!(Door::Mint.caller(), busbar_plugin_sdk::plane::CALLER_HOLDER);
}
