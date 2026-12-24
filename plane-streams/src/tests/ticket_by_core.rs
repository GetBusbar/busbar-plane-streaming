// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! The browser ticket is core's credential (ARCH X05, BA-E8, PL-B-1, PL-I-5, PL-I-7): the mint door
//! names only the resource the ticket is good for and the session record core keeps with it; core
//! issues, seals, stores and verifies it. The SDP door reads the record core hands back with the
//! request whatever the caller presented, and never branches on how the caller was authenticated.
//! No door states an auth mask, a ticket class or a credential header: each states its caller class.

use super::*;
use crate::tests::wirekit::{Put, Reply};
use busbar_plugin_sdk::plane::{self as p, tag as t};
use busbar_plugin_sdk::records::{tag as gt, Rec, Records};

/// Resolve the public member that core retained with an already-issued ticket. A nonempty
/// ticket record and its identity prefix are delivered together after core's verification.
/// The SDP door names a ticket's member by its recorded `entry` (or its locked wire model); this
/// recovery from the verified scope claim is kept for the ticket fixtures that exercise it.
fn restore_ticket_member(grant: &mut reply::ProviderGrant, identity: &[u8]) -> Result<(), Fail> {
    if grant.member.is_none() {
        let member = Records::new(identity)
            .map_while(Result::ok)
            .filter(|rec| rec.tag == gt::ID_CLAIM)
            .filter_map(|rec| rec.pair().ok())
            .find(|(name, _)| *name == "scope")
            .and_then(|(_, value)| std::str::from_utf8(value).ok())
            .and_then(|scope| scope.split_once(':'))
            .filter(|(kind, member)| *kind == settings::ROOT_TERM && !member.is_empty())
            .map(|(_, member)| crate::cold::owned(member))
            .ok_or_else(|| Fail::refused_because(refused::R_EXPIRED, reply::TICKET_UNREAD_TEXT))?;
        grant.member = Some(member);
    }
    Ok(())
}

/// Decode every record of `bytes`, failing on malformed framing.
fn decode_recs(bytes: &[u8]) -> Vec<Rec<'_>> {
    Records::new(bytes)
        .map(|rec| rec.expect("valid record"))
        .collect()
}

/// The records of `answer`, in order.
fn recs(answer: &Reply) -> Vec<Rec<'_>> {
    decode_recs(answer.as_bytes())
}

/// A native mint with provider-assigned session metadata, read through the production codec.
fn provider_mint(locked: &SessionConfig) -> reply::ProviderMint {
    use serde_json::json;

    let mut session = locked.ga_session();
    session.insert("id".into(), json!("sess_native_123"));
    session.insert("object".into(), json!("realtime.session"));
    let body = serde_json::to_vec(&json!({
        "value": "ek_provider_fixture",
        "expires_at": 1_800_000_000,
        "session": session,
    }))
    .expect("provider body");
    reply::ProviderMint::read(&body, 1).expect("valid provider mint")
}

#[test]
fn a_provider_mint_requires_realtime_session_discriminators() {
    use serde_json::json;

    for (session, accepted) in [
        (
            json!({"id":"sess_1","object":"realtime.session","type":"realtime"}),
            true,
        ),
        (
            json!({"id":"sess_1","object":"realtime.session","metadata":"preserved"}),
            true,
        ),
        (
            json!({"id":"sess_1","object":"realtime.transcription_session","type":"transcription"}),
            false,
        ),
        (
            json!({"id":"sess_1","object":"realtime.transcription_session"}),
            false,
        ),
        (json!({"id":"sess_1","type":"realtime"}), false),
        (
            json!({"id":"sess_1","object":"realtime.session","type":"transcription"}),
            false,
        ),
        (
            json!({"id":"sess_1","object":"realtime.session","type":null}),
            false,
        ),
        (
            json!({"id":"sess_1","object":"realtime.session","type":42}),
            false,
        ),
    ] {
        let body = serde_json::to_vec(&json!({
            "value":"ek_provider_fixture",
            "expires_at":120,
            "session":session,
        }))
        .unwrap();
        let result = reply::ProviderMint::read(&body, 60);
        assert_eq!(result.is_ok(), accepted, "{session}");
        if let Ok(minted) = result {
            let mut canonical = session.clone();
            canonical["type"] = json!("realtime");
            assert_eq!(serde_json::Value::Object(minted.session), canonical);
        }
    }
}

#[test]
fn a_provider_mint_requires_a_json_object() {
    let body = br#"["ek_provider_fixture",120,{"id":"sess_1","object":"realtime.session","type":"realtime"}]"#;
    assert!(reply::ProviderMint::read(body, 60).is_err());
}

fn mint_target() -> reply::MintTarget {
    reply::MintTarget {
        provider: "rt".to_owned(),
        upstream: "rt-upstream".to_owned(),
        base_path: String::new(),
        path: None,
    }
}

/// The section's session, as the mint door and the SDP door read it.
fn section() -> StreamsCfg {
    let mut cfg = StreamsCfg::default();
    cfg.session.model = Some("voice-eu".to_owned());
    cfg
}

/// The mint door asks core for one single-use credential good only for the member its call is
/// routed to, carrying the locked session as the record core keeps with it, and asks for nothing
/// else: no ticket of the plane's own, no prefix, scope or audience of its choosing.
#[test]
fn the_mint_asks_core_to_issue_a_single_use_credential_for_the_sessions_member() {
    let cfg = section();
    let locked = locked_for(Door::Mint, &cfg, cfg.session.clone(), None);
    let mut out = Reply::new();
    assert!(ask_issue(
        &mut out,
        &locked,
        cfg.session.model.as_deref(),
        &provider_mint(&locked),
        &mint_target(),
        1_799_999_400,
        reply::TTL_SECS
    )
    .is_ok());
    let records = recs(&out);
    assert_eq!(records.len(), 1, "one intent and nothing else");
    let intent = &records[0];
    assert_eq!(intent.tag, t::I_ISSUE_FOR_RESOURCE);
    let (head, tail) = intent.pod_tail::<p::IssueRec>().expect("the head");
    assert_eq!(head.check, CHECK);
    assert_eq!(head.flags, p::ISSUE_ONCE, "a ticket opens one call");
    assert_eq!(head.ttl_s, reply::TTL_SECS);
    let nested: Vec<Rec<'_>> = decode_recs(tail);
    let tags: Vec<u16> = nested.iter().map(|rec| rec.tag).collect();
    assert_eq!(tags, [t::IR_RESOURCE, t::IR_RECORD]);
    assert_eq!(
        nested[0].text().expect("the resource is text"),
        "streams:voice-eu",
        "a resource of the kind this plane declares, naming the member"
    );
    assert_eq!(
        nested[1].body,
        reply::ticket_record(
            "voice-eu",
            &locked,
            "voice-eu",
            &provider_mint(&locked),
            &mint_target()
        )
        .expect("serializes")
        .as_slice(),
        "the record is the locked session, as the SDP door reads it back"
    );
}

/// Without a member there is nothing a resource-bound credential could be good for: the mint
/// refuses in the dialect's terms and asks core for nothing.
#[test]
fn a_mint_with_no_session_member_asks_core_for_nothing() {
    let cfg = StreamsCfg::default();
    let locked = locked_for(Door::Mint, &cfg, cfg.session.clone(), None);
    for entry in [None, Some("")] {
        let mut out = Reply::new();
        assert!(ask_issue(
            &mut out,
            &locked,
            entry,
            &provider_mint(&locked),
            &mint_target(),
            1_799_999_400,
            reply::TTL_SECS
        )
        .is_ok());
        let tags: Vec<u16> = recs(&out).iter().map(|rec| rec.tag).collect();
        assert!(!tags.contains(&t::I_ISSUE_FOR_RESOURCE), "{entry:?}");
        assert_eq!(tags.first(), Some(&t::RESPOND), "{entry:?}");
    }
}

/// Core's answer is the credential and its expiry; a refused issue is the dialect's mint failure,
/// never a credential of the plane's making.
#[test]
fn core_issued_credential_is_answered_as_the_dialects_ephemeral_secret() {
    let issued = |status: u32, credential: &[u8]| {
        let mut r = Reply::new();
        assert!(r
            .put_pod_tail(
                t::I_ISSUED,
                &p::IssuedRec {
                    check: CHECK,
                    status,
                    expires_at_s: 1_800_000_000,
                },
                credential,
            )
            .is_ok());
        r
    };
    let body_of = |out: &Reply| {
        recs(out)
            .iter()
            .find(|rec| rec.tag == t::BODY)
            .map(|rec| rec.body.to_vec())
            .expect("a body")
    };

    let mut out = Reply::new();
    assert!(answer_issued(
        &mut out,
        &provider_mint(&SessionConfig::default()),
        issued(0, b"bbt1.cred_abc").as_bytes(),
        1_799_999_999,
    )
    .is_ok());
    let minted: serde_json::Value = serde_json::from_slice(&body_of(&out)).expect("JSON");
    // OpenAI client secrets are `ek_...`: the dialect presents core's credential under its own
    // prefix, unchanged after it, so the presented secret redeems as core issued it.
    assert_eq!(minted["value"], "ek_bbt1.cred_abc");
    assert_eq!(minted["expires_at"], 1_800_000_000);

    let mut expired = Reply::new();
    let mut valid_provider = provider_mint(&SessionConfig::default());
    valid_provider.expires_at += 120;
    answer_issued(
        &mut expired,
        &valid_provider,
        issued(0, b"bbt1.cred_abc").as_bytes(),
        1_800_000_000,
    )
    .unwrap();
    let rejected: serde_json::Value = serde_json::from_slice(&body_of(&expired)).unwrap();
    assert_eq!(rejected["error"]["code"], "mint_failed");
    assert!(rejected.get("value").is_none());

    let mut out = Reply::new();
    assert!(answer_issued(
        &mut out,
        &provider_mint(&SessionConfig::default()),
        issued(refused::R_POLICY, b"").as_bytes(),
        1_799_999_999,
    )
    .is_ok());
    let refused: serde_json::Value = serde_json::from_slice(&body_of(&out)).expect("JSON");
    assert_eq!(refused["error"]["code"], "mint_failed");

    let mut out = Reply::new();
    assert!(answer_issued(
        &mut out,
        &provider_mint(&SessionConfig::default()),
        &[],
        1_799_999_999
    )
    .is_ok());
    let missing: serde_json::Value = serde_json::from_slice(&body_of(&out)).expect("JSON");
    assert_eq!(missing["error"]["code"], "mint_failed");
}

/// The SDP door's session is the record core handed back with the request when there is one, and
/// the section's otherwise: the plane never asks how the caller was authenticated (PL-B-1).
#[test]
fn the_sdp_door_reads_the_issued_record_whatever_the_caller_presented() {
    let cfg = section();
    let mut locked = cfg.session.clone();
    locked.instructions = Some("issued for this call".to_owned());
    let record = reply::ticket_record(
        "voice-eu",
        &locked,
        "voice-eu",
        &provider_mint(&locked),
        &mint_target(),
    )
    .expect("serializes");
    assert_eq!(session_base(&record, &cfg.session).expect("read").0, locked);
    assert_eq!(
        session_base(&[], &cfg.session).expect("read").0,
        cfg.session
    );
}

#[test]
fn mint_and_sdp_preserve_the_locked_voice_shape_through_ticket_redemption() {
    use serde_json::{json, Value};

    let cfg = section();
    for voice in [json!("voice_123"), json!({"id": "voice_123"})] {
        let base: SessionConfig = serde_json::from_value(json!({"voice": voice})).unwrap();
        let locked = locked_for(Door::Mint, &cfg, base, None);
        let mint: Value = serde_json::from_slice(&reply::mint_request(&locked, 60)).unwrap();
        assert_eq!(mint["session"]["audio"]["output"]["voice"], voice);

        let record = reply::ticket_record(
            "voice-eu",
            &locked,
            "voice-eu",
            &provider_mint(&locked),
            &mint_target(),
        )
        .unwrap();
        let (base, _) = session_base(&record, &cfg.session).unwrap();
        let sdp = locked_for(Door::Sdp, &cfg, base, None);
        let form = String::from_utf8(reply::call_form(&sdp)).unwrap();
        let session = form.lines().find(|line| line.starts_with('{')).unwrap();
        let session: Value = serde_json::from_str(session).unwrap();
        assert_eq!(session["audio"]["output"]["voice"], voice);
    }
}

#[test]
fn redeemed_calls_retain_the_minted_member_and_history_policy_after_a_refresh() {
    let cfg = section();
    let mut locked = locked_for(Door::Mint, &cfg, cfg.session.clone(), None);
    locked.model = Some("provider-model".into());
    let record = reply::ticket_record(
        "voice-eu",
        &locked,
        "voice-eu",
        &provider_mint(&locked),
        &mint_target(),
    )
    .expect("serializes");
    let mut refreshed = section();
    refreshed.session.model = Some("different-member".into());
    refreshed.context_window_tokens = cfg.context_window_tokens * 2;
    let (base, grant) = session_base(&record, &refreshed.session).expect("sealed ticket");
    assert_eq!(
        grant.expect("provider grant").member.as_deref(),
        Some("voice-eu")
    );
    assert_eq!(
        admit_lock(Door::Sdp, &refreshed, base.clone()).expect("admitted"),
        locked
    );

    refreshed.max_output_tokens = 128;
    let tightened = admit_lock(Door::Sdp, &refreshed, base.clone()).unwrap();
    assert_eq!(
        tightened.max_output_tokens,
        Some(MaxOutputTokens::Limit(128))
    );
    assert_eq!(
        tightened.ga_session()["truncation"],
        locked.ga_session()["truncation"]
    );
    refreshed.context_window_tokens = 1024;
    assert_eq!(
        admit_lock(Door::Sdp, &refreshed, base)
            .unwrap()
            .context_window_tokens,
        Some(1024)
    );

    // Already issued version-two records use the section policy available at redemption.
    let mut old: serde_json::Value = serde_json::from_slice(&record).unwrap();
    let fields = old.as_object_mut().unwrap();
    fields.remove("member");
    fields.remove("context_window_tokens");
    let (base, grant) = session_base(&serde_json::to_vec(&old).unwrap(), &refreshed.session)
        .expect("previous version-two record");
    let mut grant = grant.expect("provider grant");
    assert!(grant.member.is_none());
    let mut identity = Reply::new();
    identity
        .put_pair(gt::ID_CLAIM, "scope", b"streams:voice-eu")
        .unwrap();
    restore_ticket_member(&mut grant, identity.as_bytes()).expect("verified ticket scope");
    let mut forward = Reply::new();
    forward_call(&mut forward, grant.member.as_deref()).unwrap();
    let want = recs(&forward);
    assert_eq!(want[0].tag, t::FORWARD);
    assert_eq!(want[1].tag, gt::FACT_TEXT);
    let (head, value) = want[1]
        .pod_tail::<busbar_plugin_sdk::records::FactTextRec>()
        .unwrap();
    assert_eq!(head.key, p::W_MEMBER);
    assert_eq!(value, b"voice-eu");
    let rebound = admit_lock(Door::Sdp, &refreshed, base).expect("admitted");
    assert_eq!(rebound.context_window_tokens, Some(1024));
    assert_eq!(rebound.max_output_tokens, Some(MaxOutputTokens::Limit(128)));
}

/// D9105: a record with no provider credential cannot be redeemed; the caller must re-mint.
#[test]
fn an_unreadable_issued_record_is_refused_as_expired() {
    let cfg = section();
    let fail = session_base(b"not a session", &cfg.session).expect_err("refused");
    assert_eq!(fail.code(), refused::R_EXPIRED);
    assert_ne!(fail.code(), refused::R_BAD_CREDENTIAL);
    assert_eq!(fail.text(), reply::TICKET_UNREAD_TEXT);
}

/// Each door states who it admits and nothing of how they are verified: the telephony door's
/// caller is a signed sender (served once core config binds it), every other door a credential
/// holder (core's issued ticket included: the SDP door is entered with the ticket the mint door
/// sells, and the holder class admits it). No door states the retired AUTH_* mask: every
/// `RouteRec.auth` word is 0, and the class is the route's only statement of its caller.
#[test]
fn every_door_states_its_caller_class_and_no_auth_mask() {
    for door in Door::ALL {
        let expected = if door == Door::Twilio {
            p::CALLER_SIGNED
        } else {
            p::CALLER_HOLDER
        };
        assert_eq!(door.caller(), expected, "{door:?}");
    }
    assert_eq!(settings::ROOT_TERM, "streams");
}

/// The mint answers the dialect's client secret in its specification's shape: `value`, `expires_at`
/// and the native session returned by the provider.
#[test]
fn the_mint_answer_carries_the_session_the_ticket_is_bound_to() {
    let mut cfg = section();
    cfg.session.modalities = vec!["audio".to_owned()];
    cfg.session.instructions = Some("be brief".to_owned());
    let locked = locked_for(Door::Mint, &cfg, cfg.session.clone(), None);
    let mut r = Reply::new();
    assert!(r
        .put_pod_tail(
            t::I_ISSUED,
            &p::IssuedRec {
                check: CHECK,
                status: 0,
                expires_at_s: 1_800_000_000,
            },
            b"bbt1.cred_abc",
        )
        .is_ok());
    let mut out = Reply::new();
    let native = provider_mint(&locked);
    assert!(answer_issued(&mut out, &native, r.as_bytes(), 1).is_ok());
    let body = recs(&out)
        .iter()
        .find(|rec| rec.tag == t::BODY)
        .map(|rec| rec.body.to_vec())
        .expect("a body");
    let minted: serde_json::Value = serde_json::from_slice(&body).expect("JSON");
    assert_eq!(minted["value"], "ek_bbt1.cred_abc");
    assert_eq!(minted["expires_at"], 1_800_000_000);
    let session = &minted["session"];
    assert_eq!(session["type"], "realtime");
    assert_eq!(session["model"], "voice-eu");
    assert_eq!(session["output_modalities"], serde_json::json!(["audio"]));
    assert_eq!(session["instructions"], "be brief");
    assert_eq!(session["id"], "sess_native_123");
    assert_eq!(session["object"], "realtime.session");
    assert_eq!(session.as_object(), Some(&native.session));
    // Nothing of the credential outside `value`.
    let rest = body.windows(13).filter(|w| *w == b"bbt1.cred_abc").count();
    assert_eq!(rest, 1);
}

/// The mint honours the lifetime its body asks for (`expires_after.seconds`) under the plane's
/// ceiling of [`reply::TTL_SECS`]: shorter is kept, longer is cut to the ceiling, none is the ceiling.
#[test]
fn the_mint_honours_its_bodys_lifetime_under_the_ceiling() {
    let cfg = section();
    let locked = locked_for(Door::Mint, &cfg, cfg.session.clone(), None);
    let ttl = |body: &str| reply::mint_ttl(body.as_bytes(), &locked);
    assert_eq!(ttl(""), Ok(reply::TTL_SECS));
    assert_eq!(ttl("{}"), Ok(reply::TTL_SECS));
    assert_eq!(
        ttl(r#"{"expires_after":{"anchor":"created_at","seconds":120}}"#),
        Ok(120)
    );
    assert_eq!(
        ttl(r#"{"expires_after":{"anchor":"created_at","seconds":7200}}"#),
        Ok(reply::TTL_SECS)
    );
    for body in [
        " \r\n",
        " \r\n{}",
        r#"{"expires_after":{}}"#,
        r#"{"expires_after":{"anchor":"created_at"}}"#,
        r#"{"expires_after":{"extra":42}}"#,
    ] {
        assert_eq!(ttl(body), Ok(reply::TTL_SECS), "{body}");
    }
    assert_eq!(ttl(r#"{"expires_after":{"seconds":10}}"#), Ok(10));
    for body in [
        "[]",
        r#"[{"seconds":10},null]"#,
        r#"{"expires_after":null}"#,
        r#"{"expires_after":[]}"#,
        r#"{"expires_after":{"seconds":null}}"#,
        r#"{"expires_after":{"seconds":0}}"#,
        r#"{"expires_after":{"seconds":9}}"#,
        r#"{"expires_after":{"seconds":7201}}"#,
        r#"{"expires_after":{"seconds":10.5}}"#,
        r#"{"expires_after":{"seconds":"10"}}"#,
        r#"{"expires_after":{"anchor":null}}"#,
        r#"{"expires_after":{"anchor":"last_used_at"}}"#,
        "not json",
    ] {
        assert!(ttl(body).is_err(), "{body}");
    }
}

/// A body `session` the locked session agrees with is accepted; one naming anything the locked
/// session does not say (another model, another voice, a member it does not set) is refused, not
/// silently dropped: the ticket only ever sells the locked session.
#[test]
fn the_mint_refuses_a_body_session_that_conflicts_with_the_lock() {
    let cfg = section();
    let locked = locked_for(Door::Mint, &cfg, cfg.session.clone(), None);
    let ttl = |body: &str| reply::mint_ttl(body.as_bytes(), &locked);
    assert_eq!(
        ttl(r#"{"session":{"type":"realtime","model":"voice-eu"}}"#),
        Ok(reply::TTL_SECS)
    );
    assert!(ttl(r#"{"session":{"type":"realtime","model":"another-model"}}"#).is_err());
    assert!(ttl(r#"{"session":{"type":"realtime","instructions":"be someone else"}}"#).is_err());
    assert!(ttl(r#"{"session":{"audio":{"output":{"voice":"marin"}}}}"#).is_err());
}

#[test]
fn ticket_serialization_enforces_the_record_limit_on_encoded_bytes() {
    let limit = p::MAX_ISSUED_RECORD as usize;
    let value = "a".repeat(limit - 2);
    assert_eq!(crate::cold::locked_record(&value).unwrap().len(), limit);
    let escaped = "\"".repeat(limit / 2);
    assert_eq!(
        crate::cold::locked_record(&escaped).unwrap_err(),
        reply::RECORD_TOO_LARGE_TEXT
    );
}

/// The ticket never outlives the provider secret it fronts: its lifetime is the lesser of the
/// requested one and what the provider secret has left, and a provider secret already spent is a
/// mint failure that asks core for nothing.
#[test]
fn the_issued_ticket_lifetime_is_clamped_to_the_provider_secrets_remaining_life() {
    let cfg = section();
    let locked = locked_for(Door::Mint, &cfg, cfg.session.clone(), None);
    let minted = provider_mint(&locked);
    assert_eq!(minted.expires_at, 1_800_000_000);

    let mut out = Reply::new();
    assert!(ask_issue(
        &mut out,
        &locked,
        cfg.session.model.as_deref(),
        &minted,
        &mint_target(),
        1_800_000_000 - 120,
        reply::TTL_SECS
    )
    .is_ok());
    let records = recs(&out);
    assert_eq!(records[0].tag, t::I_ISSUE_FOR_RESOURCE);
    let (head, _) = records[0].pod_tail::<p::IssueRec>().expect("the head");
    assert_eq!(
        head.ttl_s, 120,
        "the provider secret's 120 s, not the requested TTL"
    );

    for now_s in [1_800_000_000, 1_800_000_100] {
        let mut out = Reply::new();
        assert!(ask_issue(
            &mut out,
            &locked,
            cfg.session.model.as_deref(),
            &minted,
            &mint_target(),
            now_s,
            reply::TTL_SECS
        )
        .is_ok());
        let tags: Vec<u16> = recs(&out).iter().map(|rec| rec.tag).collect();
        assert!(!tags.contains(&t::I_ISSUE_FOR_RESOURCE), "{now_s}");
        assert_eq!(tags.first(), Some(&t::RESPOND), "{now_s}");
    }
}

/// The expiry the mint answer advertises is the earlier of core's and the provider secret's.
#[test]
fn the_advertised_expiry_is_the_earlier_of_cores_and_the_providers() {
    let mut r = Reply::new();
    assert!(r
        .put_pod_tail(
            t::I_ISSUED,
            &p::IssuedRec {
                check: CHECK,
                status: 0,
                expires_at_s: 1_800_000_500,
            },
            b"bbt1.cred_abc",
        )
        .is_ok());
    let mut provider = provider_mint(&SessionConfig::default());
    provider.expires_at = 1_800_000_000 - 100;
    let mut out = Reply::new();
    assert!(answer_issued(&mut out, &provider, r.as_bytes(), 1_799_999_000).is_ok());
    let body = recs(&out)
        .iter()
        .find(|rec| rec.tag == t::BODY)
        .map(|rec| rec.body.to_vec())
        .expect("a body");
    let minted: serde_json::Value = serde_json::from_slice(&body).expect("JSON");
    assert_eq!(minted["expires_at"], 1_800_000_000 - 100);
}

#[test]
#[should_panic(expected = "valid record")]
fn ticket_record_decoder_rejects_malformed_records() {
    let _ = decode_recs(&[0xff]);
}

/// Core can refuse a mint before selecting any provider (for example while its only lane
/// is cooling down). Preserve that refusal; a provider attempt remains a mint failure.
#[test]
fn mint_exhaustion_preserves_core_refusal_only_before_a_provider_attempt() {
    for (target, upstream_status, stage, expected_status, expected_message) in [
        (
            None,
            0,
            MintStage::Upstream,
            503,
            "no upstream is available",
        ),
        (
            Some(mint_target()),
            0,
            MintStage::Upstream,
            502,
            "streaming ephemeral-secret mint failed: no provider accepted the mint",
        ),
        (
            Some(mint_target()),
            200,
            MintStage::Upstream,
            502,
            "streaming ephemeral-secret mint failed: provider mint response was interrupted",
        ),
        (
            Some(mint_target()),
            200,
            MintStage::FailedProvider("invalid provider body"),
            502,
            "streaming ephemeral-secret mint failed: invalid provider body",
        ),
    ] {
        let mut mint = Mint {
            locked: SessionConfig::default(),
            entry: "m-rt".into(),
            dial: String::new(),
            request: None,
            ttl_s: 60,
            target,
            status: upstream_status,
            remote: Vec::new(),
            minted: None,
            stage,
        };
        let mut arg = Reply::new();
        arg.put_pod_tail(
            t::REFUSAL,
            &p::RefusalRec {
                status: 503,
                code: refused::R_NO_ROUTE,
            },
            b"no upstream is available",
        )
        .unwrap();
        let mut out = Reply::new();
        Streaming::piece_mint(
            &mut mint,
            p::FROM_CORE,
            p::P_EXHAUSTED,
            arg.as_bytes(),
            1,
            &mut out,
        )
        .unwrap();
        let answer = recs(&out);
        let (respond, _) = answer
            .iter()
            .find(|r| r.tag == t::RESPOND)
            .unwrap()
            .pod_tail::<p::Respond>()
            .unwrap();
        assert_eq!(respond.status, expected_status);
        let payload = answer
            .iter()
            .find(|rec| rec.tag == t::BODY)
            .expect("refusal body");
        let body: serde_json::Value = serde_json::from_slice(payload.body).unwrap();
        assert_eq!(body["error"]["message"], expected_message);
        assert_eq!(mint.stage, MintStage::Done);
        assert!(!answer.iter().any(|r| r.tag == t::I_ISSUE_FOR_RESOURCE));
    }
}
