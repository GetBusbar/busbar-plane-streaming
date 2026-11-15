// SPDX-License-Identifier: Apache-2.0
//! A minimal failing READY around the actual streaming door: a mutant of the real door whose
//! READY answers FAILED (`busbar_plugin_test::Mutant::failing_ready`); the product's own table is
//! retained. The facade's host opens it (OPEN, then READY), as a boot does.
use busbar_contract::abi::mechanism::rendering;
use busbar_plugin_test::{rendering_of, Host, Image, Mutant, Plane, Refused};

#[test]
fn a_failed_ready_refuses_the_actual_streaming_boot_once() {
    let name = rendering::read(
        &rendering_of(busbar_plane_streaming::door).expect("the actual door states itself"),
    )
    .expect("the Statement reads back")
    .name;
    let before = Mutant::failed_readies();
    // OPEN answers READY (otherwise the host refuses `Refused::Open`); READY then fails.
    let error = Host::new(busbar_contract::services::test_caller_binding())
        .open(
            Image::<Plane>::mutant(
                Mutant::of(busbar_plane_streaming::door)
                    .failing_ready("streaming discovery refused"),
            ),
            "streaming-conformance",
            br#"{"session":{"model":"m-cap"}}"#,
        )
        .err();
    assert_eq!(
        error,
        Some(Refused::Ready(format!(
            "plugin '{name}' ready failed: streaming discovery refused"
        )))
    );
    assert_eq!(
        Mutant::failed_readies() - before,
        1,
        "one READY, never retried"
    );
}
