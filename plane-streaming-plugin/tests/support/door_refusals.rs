// SPDX-License-Identifier: Apache-2.0
//! Malformed metadata over the actual streaming plane door; no substitute plane implementation.
//! Each malformed door is a mutant of the real one (`busbar_plugin_test::Mutant`,
//! SDK-SAFE-TEST-HOST 3.4) or a changed Statement, offered to the facade's host, which admits it
//! through the loader's own admission (`LinkedRow::of_raw`, whose error is the pack's
//! `rendering_of_raw` refusal, then `load_linked`; `load_dropped_bytes` for the cdylib). Nothing is
//! forged by hand.
use super::*;
use busbar_contract::abi::mechanism::door::Door;
use busbar_contract::abi::mechanism::{rendering, KindCode};
use busbar_plugin_test::{
    rendering_of, Auth, ConnTable, Export, Hook, Host, Image, LoadError, Mutant, Plane, Refused,
    Secret, StoreV4 as Store, Transport,
};

/// The instance every image is opened as.
const INSTANCE: &str = "streaming-conformance";

/// The actual product's door, as a raw door function: the loader's row for a Statement the door
/// does not state (no facade row states a linked door with another Statement yet).
extern "C" fn real() -> *const Door {
    busbar_plane_streaming::door()
}

/// A host over core's real dispatcher.
fn host() -> Host {
    Host::new(busbar_contract::services::test_caller_binding())
}

/// The actual door's Statement, rendered (`actual_cdylib_and_linked_streaming_statements_match`
/// proves the dropped library states the same bytes).
fn stated() -> Vec<u8> {
    rendering_of(busbar_plane_streaming::door).expect("the actual door states itself")
}

/// Why `$host` refused to load `$img` (an image of any kind).
macro_rules! refused {
    ($host:expr, $img:expr) => {
        match $host.open($img, INSTANCE, b"{}").err() {
            Some(Refused::Load(e)) => e,
            other => panic!("not refused at load: {other:?}"),
        }
    };
}

#[test]
fn incompatible_metadata_is_refused_before_any_plane_slot_runs() {
    let lib = cdylib();
    let stated = stated();
    let h = host();
    drop(
        h.open(
            Image::<Plane>::linked(busbar_plane_streaming::door),
            INSTANCE,
            b"{}",
        )
        .expect("the honest linked door loads"),
    );
    drop(
        h.open(
            Image::<Plane>::cdylib_stated(&lib, &stated),
            INSTANCE,
            b"{}",
        )
        .expect("the honest dropped door loads"),
    );
    let original = busbar_plane_streaming::door().parts();
    let kind = KindCode::Plane;
    let abi = kind.abi_version();
    assert_eq!(original.kind_abi, abi);
    for version in [abi + 1, abi.wrapping_sub(1)] {
        let expected = LoadError::KindAbi {
            kind,
            door: version,
            host: abi,
        };
        let error = refused!(
            h,
            Image::<Plane>::mutant(Mutant::of(busbar_plane_streaming::door).kind_abi(version))
        );
        assert_eq!(error, expected);
        assert!(error.to_string().contains("rebuild"));
        let mut manifest = stated.clone();
        let at = rendering::RENDERING_MAGIC.len() + 8;
        manifest[at..at + 4].copy_from_slice(&version.to_le_bytes());
        assert_eq!(
            refused!(h, Image::<Plane>::cdylib_stated(&lib, &manifest)),
            LoadError::ManifestKindAbi {
                stated: version,
                host: abi
            }
        );
    }
    let layout = kind.layout_fingerprint();
    assert_eq!(original.layout, layout);
    for fingerprint in [layout ^ 1, 0] {
        let error = refused!(
            h,
            Image::<Plane>::mutant(Mutant::of(busbar_plane_streaming::door).layout(fingerprint))
        );
        let LoadError::KindLayout {
            kind: said,
            stated: written,
            host: read,
            ..
        } = &error
        else {
            panic!("{error:?}")
        };
        assert_eq!((*said, *written, *read), (kind, fingerprint, layout));
        assert!(error
            .to_string()
            .contains("rebuild against this busbar-contract"));
        // The same door offered with the actual door's honest Statement is refused alike.
        assert_eq!(
            refused!(
                h,
                Image::<Plane>::mutant_as(
                    Mutant::of(busbar_plane_streaming::door).layout(fingerprint),
                    busbar_plane_streaming::door,
                )
            ),
            error
        );
    }
    // The plane-specific answer layout is independently checked by linked admission and pack.
    let host_layout = busbar_contract::abi::plane::ANSWER_LAYOUT;
    let stated_layout = host_layout - 1;
    let error = refused!(
        h,
        Image::<Plane>::mutant(
            Mutant::of(busbar_plane_streaming::door).answer_layout(stated_layout)
        )
    );
    let LoadError::PlaneLayout {
        stated: said,
        host: read,
        ..
    } = &error
    else {
        panic!("{error:?}")
    };
    assert_eq!((*said, *read), (stated_layout, host_layout));
    assert!(error
        .to_string()
        .contains("rebuild against this busbar-contract"));
    // A Statement that says the same of another version: one byte of the stated version changed,
    // wherever it is the version that changes.
    const VERSION: &str = "0.0.0-conformance-restated";
    let version = rendering::read(&stated)
        .expect("a readable Statement")
        .version;
    assert!(!version.is_empty(), "the door states a version");
    let lying = stated
        .windows(version.len())
        .enumerate()
        .filter(|(_, w)| *w == version.as_bytes())
        .find_map(|(at, _)| {
            let mut changed = stated.clone();
            let last = at + version.len() - 1;
            changed[last] = if changed[last] == b'x' { b'y' } else { b'x' };
            rendering::read(&changed)
                .is_ok_and(|r| r.version != version)
                .then_some(changed)
        })
        .expect("the version is in the rendering");
    rendering::read(&lying).unwrap();
    assert_ne!(lying, stated);
    // The actual linked door offered with a Statement it does not state: on the loader's own row.
    let d = Arc::new(Dispatcher::new(
        DispatchConfig::default(),
        busbar_contract::services::test_caller_binding(),
    ));
    let row = LinkedRow {
        statement: lying.clone(),
        door: real,
    };
    assert_eq!(
        load_linked::<Plane>(&row, bind(&d)).err(),
        Some(LoadError::StatementMismatch)
    );
    assert_eq!(
        refused!(h, Image::<Plane>::cdylib_stated(&lib, &lying)),
        LoadError::StatementMismatch
    );
    assert_eq!(
        refused!(
            h,
            Image::<Plane>::mutant_as(
                Mutant::of(busbar_plane_streaming::door).version(VERSION),
                busbar_plane_streaming::door,
            )
        ),
        LoadError::StatementMismatch
    );
}

/// The door, asked for as kind `$k` (code `$want`), is refused as the plane it states, linked and
/// dropped in. The linked row is the door with its own Statement (`LinkedRow::of`): an unchanged
/// mutant stating what the door states, since the facade's `Image::linked` is kind-checked
/// (`WrongKind`) before admission is asked, and this case asserts admission's `ManifestKind`.
macro_rules! wrong {
    ($k:ty, $want:expr) => {{
        let lib = cdylib();
        let stated = stated();
        let h = host();
        let want = LoadError::ManifestKind {
            stated: KindCode::Plane,
            want: $want,
        };
        assert_eq!(
            refused!(
                h,
                Image::<$k>::mutant_as(
                    Mutant::of(busbar_plane_streaming::door),
                    busbar_plane_streaming::door,
                )
            ),
            want
        );
        assert_eq!(refused!(h, Image::<$k>::cdylib_stated(&lib, &stated)), want);
    }};
}

#[test]
fn every_other_kind_refuses_the_actual_streaming_plane_in_both_deliveries() {
    wrong!(Auth, KindCode::Auth);
    wrong!(Export, KindCode::Export);
    wrong!(Hook, KindCode::Hook);
    wrong!(Store, KindCode::Store);
    wrong!(Secret, KindCode::Secret);
    wrong!(Transport, KindCode::Transport);
}

#[test]
fn networked_plane_requires_a_connection_table_and_can_be_probed() {
    let lib = cdylib();
    let stated = stated();
    let facts = rendering::read(&stated).unwrap();
    let expected = LoadError::NoConnectionTable {
        plugin: facts.name.clone(),
        needs: facts.needs.len(),
    };
    let h = host().conns(ConnTable::NoNeeds);
    let error = refused!(h, Image::<Plane>::linked(busbar_plane_streaming::door));
    assert_eq!(error, expected);
    assert!(error
        .to_string()
        .contains(&format!("plugin '{}'", facts.name)));
    assert_eq!(
        refused!(h, Image::<Plane>::cdylib_stated(&lib, &stated)),
        expected
    );
    drop(
        host()
            .conns(ConnTable::Probe)
            .open(
                Image::<Plane>::linked(busbar_plane_streaming::door),
                INSTANCE,
                b"{}",
            )
            .expect("metadata probe needs no network"),
    );
}
