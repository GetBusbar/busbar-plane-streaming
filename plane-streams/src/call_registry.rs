// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! Share live SDP calls across overlapping opens of one configured instance in this image.

use std::future::Future;
use std::sync::{Arc, LazyLock, Mutex, Weak};

use busbar_plugin_sdk::host::{level, HostExt};
use busbar_plugin_sdk::typed::{Ctx, Record, RecordOut};
use foldhash::HashMap;

use crate::calls::Calls;

const MARKER_KEY: &[u8] = b"sdp/call-registry/v1";
type Marker = [u8; 32];
type Registries = HashMap<([u8; 16], Marker), Weak<Mutex<Calls>>>;

/// The host scopes records to the verified plugin and configured instance name. Only a real
/// open reaches this code. A host without persistent records can still serve every door.
pub(crate) async fn open(cx: Ctx<'static>) -> Arc<Mutex<Calls>> {
    let host = cx.services();
    if let Some(deployment) = host.deployment_id() {
        if let Some(marker) = namespace_marker(cx, host).await {
            return shared(deployment.0, marker);
        }
        host.log(level::WARN, "The configured instance's call registry is unavailable. This generation will track its own calls.");
    }
    Arc::default()
}

async fn namespace_marker(cx: Ctx<'static>, host: &impl HostExt) -> Option<Marker> {
    if let Some(marker) = read_marker(cx).await.ok()? {
        return Some(marker);
    }
    let candidate = host.random::<32>().ok().filter(|m| *m != [0; 32])?;
    let outcome = cx
        .need(Record::Claim {
            key: MARKER_KEY,
            value: &candidate,
            ttl_s: 0,
        })
        .await
        .ok()?;
    claimed_marker(outcome, candidate, read_marker(cx)).await
}

async fn claimed_marker(
    outcome: RecordOut,
    candidate: Marker,
    reread: impl Future<Output = Result<Option<Marker>, ()>>,
) -> Option<Marker> {
    match outcome {
        RecordOut::Won(true) => Some(candidate),
        // Another open claimed this namespace first. Its marker establishes the shared identity.
        RecordOut::Won(false) => reread.await.ok().flatten(),
        _ => None,
    }
}

async fn read_marker(cx: Ctx<'static>) -> Result<Option<Marker>, ()> {
    let RecordOut::Value(value) = cx
        .need(Record::Get { key: MARKER_KEY })
        .await
        .map_err(|_| ())?
    else {
        return Err(());
    };
    value
        .map(|bytes| {
            let marker: Marker = bytes.try_into().map_err(|_| ())?;
            (marker != [0; 32]).then_some(marker).ok_or(())
        })
        .transpose()
}

fn shared(deployment: [u8; 16], marker: Marker) -> Arc<Mutex<Calls>> {
    static REGISTRIES: LazyLock<Mutex<Registries>> = LazyLock::new(Mutex::default);
    let mut registries = REGISTRIES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    registries.retain(|_, weak| weak.strong_count() != 0);
    let key = (deployment, marker);
    if let Some(calls) = registries.get(&key).and_then(Weak::upgrade) {
        return calls;
    }
    let calls = Arc::default();
    registries.insert(key, Arc::downgrade(&calls));
    calls
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refreshed_sideband_keeps_the_existing_calls_owner_lock_and_negotiated_format() {
        use crate::calls::{Attachment, CallInputFormat};
        use crate::codec::ir::{config::SessionConfig, media::AudioFormat};
        use crate::reply::MintTarget;

        let original = shared([4; 16], [5; 32]);
        let format = Arc::new(CallInputFormat::default());
        let locked = SessionConfig {
            model: Some("original-wire-model".into()),
            ..Default::default()
        };
        {
            let mut calls = original.lock().unwrap();
            assert!(calls.record("rtc_active", "owner", 0));
            assert!(calls.named(
                "rtc_active",
                Attachment {
                    call_id: "provider-id".into(),
                    origin: MintTarget {
                        provider: "rt".into(),
                        upstream: "original-upstream".into(),
                        base_path: "/v1".into(),
                        path: None,
                    },
                    member: Some("original-member".into()),
                    negotiated_input: Some(Arc::clone(&format)),
                    locked,
                },
                0
            ));
        }
        let refreshed = shared([4; 16], [5; 32]);
        let mut calls = refreshed.lock().unwrap();
        assert!(calls.attach("rtc_active", "different-owner", 1).is_none());
        let attached = calls.attach("rtc_active", "owner", 1).unwrap();
        assert_eq!(attached.call_id, "provider-id");
        assert_eq!(attached.origin.upstream, "original-upstream");
        assert_eq!(attached.member.as_deref(), Some("original-member"));
        assert_eq!(
            attached.locked.model.as_deref(),
            Some("original-wire-model")
        );
        format.observe(AudioFormat::G711Alaw);
        assert_eq!(
            attached.negotiated_input.as_ref().unwrap().current(),
            AudioFormat::G711Alaw
        );
    }

    #[test]
    fn losing_the_first_claim_joins_the_winning_registry() {
        use std::task::{Context, Poll, Waker};

        let deployment = [7; 16];
        let winner = [8; 32];
        let existing = shared(deployment, winner);
        let losing = claimed_marker(
            RecordOut::Won(false),
            [9; 32],
            std::future::ready(Ok(Some(winner))),
        );
        let Poll::Ready(Some(marker)) = std::pin::pin!(losing)
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
        else {
            panic!("a lost claim must use the winner's stored marker");
        };
        assert!(Arc::ptr_eq(&existing, &shared(deployment, marker)));
    }

    #[test]
    fn registry_identity_requires_both_parts_and_keeps_no_call_alive() {
        let first = shared([1; 16], [2; 32]);
        let again = shared([1; 16], [2; 32]);
        assert!(Arc::ptr_eq(&first, &again));
        assert!(!Arc::ptr_eq(&first, &shared([3; 16], [2; 32])));
        assert!(!Arc::ptr_eq(&first, &shared([1; 16], [3; 32])));

        let old = Arc::downgrade(&first);
        drop((first, again));
        assert!(old.upgrade().is_none());
        let replacement = shared([1; 16], [2; 32]);
        assert!(!Weak::ptr_eq(&old, &Arc::downgrade(&replacement)));
    }
}
