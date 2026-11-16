// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! The plane's pure helpers: what its describe states in bytes, how a session is locked and dialled,
//! and how the records it reads are taken apart. The plane methods themselves (describe, open, request,
//! piece, end) run through the SDK's plane and migrate suites, which own the host
//! (`plane-streaming-plugin/tests/suites.rs`).

use super::*;
use busbar_plugin_abi::records::U32Rec;

/// The records of one answer, built the way core builds them.
fn records(build: impl FnOnce(&mut Reply) -> Result<(), Full>) -> Reply {
    let mut r = Reply::new();
    assert!(build(&mut r).is_ok(), "the records fit");
    r
}

/// A pod of words followed by its tail is the record body core reads: little-endian words, then bytes.
#[test]
fn a_pod_is_its_words_in_field_order_then_its_tail() {
    assert_eq!(
        pod_tail(&[1, 0x0102_0304], b"ab"),
        [1, 0, 0, 0, 4, 3, 2, 1, b'a', b'b']
    );
    assert!(pod_tail(&[], &[]).is_empty());
}

/// Every door dials its own socket under the member's base path: the model rides the query of the
/// OpenAI sockets, a sideband names the provider's call, Gemini carries neither.
#[test]
fn a_door_dials_its_own_socket_under_the_members_base_path() {
    assert_eq!(
        dial_target("", Door::Realtime, Some("gpt realtime"), None),
        "/v1/realtime?model=gpt+realtime"
    );
    assert_eq!(
        dial_target("/proxy/", Door::Twilio, Some("m"), None),
        "/proxy/v1/realtime?model=m"
    );
    assert_eq!(
        dial_target("", Door::Sideband, Some("m"), Some("rtc_abc")),
        "/v1/realtime?call_id=rtc_abc",
        "a sideband attaches to the call, never names a model"
    );
    assert_eq!(
        dial_target("/g", Door::Gemini, Some("m"), None),
        "/g/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent"
    );
    assert_eq!(dial_target("", Door::Realtime, None, None), "/v1/realtime");
    assert_eq!(
        dial_target("", Door::Realtime, Some(""), None),
        "/v1/realtime"
    );
}

/// A member is declined when its provider protocol is not the door's; the dialect words core may state
/// for the member (the provider's protocol or the realtime dialect it is spoken as) are accepted.
#[test]
fn a_member_is_declined_when_its_protocol_is_not_the_doors() {
    assert!(speaks(Door::Realtime, "openai"));
    assert!(speaks(Door::Realtime, crate::provider::OPENAI_REALTIME));
    assert!(speaks(Door::Twilio, ""));
    assert!(!speaks(Door::Realtime, "gemini"));
    assert!(speaks(Door::Gemini, "gemini"));
    assert!(speaks(Door::Gemini, crate::provider::GEMINI_LIVE));
    assert!(!speaks(Door::Gemini, "openai"));
    assert!(speaks(Door::Mint, "anything"));
}

/// The telephony door's carrier is physically 8 kHz µ-law both ways: the lock asserts it whatever the
/// section's session or a ticket's record says, and every door's session sits under the section's two
/// ceilings with the attempt's wire model named.
#[test]
fn a_session_locks_under_the_ceilings_and_the_telephony_carriers_format() {
    // The section names the catalog alias as its session model: only that model is renamed to the
    // attempt's wire model (`StreamsCfg::wire_session`); a session naming any other model is not.
    let mut cfg = StreamsCfg::default();
    cfg.session.model = Some("alias".to_owned());
    let mut base = cfg.session.clone();
    base.input_audio_format = Some(AudioFormat::Pcm16);
    let twilio = locked_for(Door::Twilio, &cfg, base.clone(), Some("gpt-realtime"));
    assert_eq!(twilio.input_audio_format, Some(AudioFormat::G711Ulaw));
    assert_eq!(twilio.output_audio_format, Some(AudioFormat::G711Ulaw));
    assert_eq!(twilio.model.as_deref(), Some("gpt-realtime"));
    assert_eq!(
        twilio.max_output_tokens,
        Some(MaxOutputTokens::Limit(cfg.max_output_tokens))
    );
    assert_eq!(
        twilio.context_window_tokens,
        Some(cfg.context_window_tokens)
    );
    let plain = locked_for(Door::Realtime, &cfg, base, None);
    assert_eq!(plain.input_audio_format, Some(AudioFormat::Pcm16));
    assert_eq!(
        plain.model.as_deref(),
        Some("alias"),
        "no wire model, no rename"
    );
}

/// An output cap the session states below the section's ceiling stays; one above is cut to it.
#[test]
fn the_sessions_own_output_cap_is_kept_only_below_the_ceiling() {
    let cfg = StreamsCfg::default();
    let mut low = cfg.session.clone();
    low.max_output_tokens = Some(MaxOutputTokens::Limit(100));
    assert_eq!(
        with_ceilings(low, &cfg).max_output_tokens,
        Some(MaxOutputTokens::Limit(100))
    );
    let mut high = cfg.session.clone();
    high.max_output_tokens = Some(MaxOutputTokens::Limit(cfg.max_output_tokens + 1));
    assert_eq!(
        with_ceilings(high, &cfg).max_output_tokens,
        Some(MaxOutputTokens::Limit(cfg.max_output_tokens))
    );
}

/// A rendezvous or RTC exchange's bytes start with the stream id (a `U64Rec`).
#[test]
fn a_rendezvous_piece_leads_with_its_stream_id() {
    let mut bytes = 7u64.to_le_bytes().to_vec();
    bytes.extend_from_slice(b"{}");
    assert_eq!(split_stream(&bytes), Some((7, &b"{}"[..])));
    assert_eq!(split_stream(&bytes[..7]), None);
    assert_eq!(split_stream(&bytes[..8]), Some((7, &b""[..])));
}

/// A FROM_UPSTREAM head is its status and the field the call is named in; any other field is not read.
#[test]
fn an_upstream_head_names_its_status_and_location() {
    let head = records(|r| {
        r.put_pod(gt::H_STATUS, &U32Rec { value: 201, _r: 0 })?;
        r.put_pair(gt::PAIR, "content-type", b"application/sdp")?;
        r.put_pair(gt::PAIR, "Location", b"/v1/realtime/calls/rtc_abc")
    });
    assert_eq!(
        read_head(head.as_bytes()),
        (201, Some("/v1/realtime/calls/rtc_abc".to_owned()))
    );
    assert_eq!(read_head(&[]), (0, None));
    assert!(accepted_status(101) && accepted_status(201));
    assert!(!accepted_status(0) && !accepted_status(404) && !accepted_status(502));
}

/// The verified subject is the identity's `ID_SUBJECT`, and a request with no identity has none.
#[test]
fn the_subject_is_the_identitys_first_subject() {
    let identity = records(|r| {
        r.put_text(gt::ID_GROUP, "staff")?;
        r.put_text(gt::ID_SUBJECT, "alice")?;
        r.put_text(gt::ID_SUBJECT, "mallory")
    });
    assert_eq!(subject_of(Bytes::new(identity.as_bytes())), "alice");
    assert_eq!(subject_of(Bytes::EMPTY), "");
}

/// Records are found by tag, with the pod and its tail taken apart.
#[test]
fn a_record_is_found_by_tag_with_its_tail() {
    let answer = records(|r| {
        r.put_pod_tail(
            t::MINTED,
            &p::MintedRec {
                check: 1,
                status: 0,
                expires_at_s: 99,
            },
            b"ek_ticket",
        )
    });
    let (minted, tail) = first::<p::MintedRec>(answer.as_bytes(), t::MINTED).expect("found");
    assert_eq!(
        (minted.check, minted.status, minted.expires_at_s),
        (1, 0, 99)
    );
    assert_eq!(tail, b"ek_ticket");
    assert!(first::<p::MintedRec>(answer.as_bytes(), t::SIGNED).is_none());
}

/// Cumulative units are reported by class name, the floor only on the output text class.
#[test]
fn the_billable_classes_are_the_declared_ones() {
    for class in CLASSES {
        assert!(
            USAGE_CLASSES.iter().any(|(declared, _)| *declared == class),
            "{class}"
        );
    }
    assert!(USAGE_CLASSES
        .iter()
        .any(|(declared, _)| *declared == PER_SESSION));
    assert_eq!(
        CLASSES[TEXT_TOKENS_OUT as usize],
        meta::CLASS_TEXT_TOKENS_OUT
    );
}

/// Every dialect with a typed outbound presentation is a declared dialect, and the Gemini ones carry
/// their key in `x-goog-api-key` where the OpenAI ones use the bearer.
#[test]
fn every_dialect_auth_row_names_a_declared_dialect() {
    for (dialect, key_header) in DIALECT_AUTH {
        assert!(DIALECTS.contains(&dialect), "{dialect}");
        assert_eq!(
            key_header.is_some(),
            dialect.starts_with("gemini"),
            "{dialect}"
        );
    }
}

/// The refusals a client is answered with are in the realtime dialects' vendor terms.
#[test]
fn a_core_refusal_is_rendered_in_the_vendors_terms() {
    let auth = reply::refusal_render(401, refused::R_BAD_CREDENTIAL, "bad key");
    let auth: serde_json::Value = serde_json::from_slice(&auth).unwrap();
    assert_eq!(auth["error"]["message"], reply::AUTH_FAILURE_MESSAGE);
    assert_eq!(auth["error"]["code"], reply::AUTH_FAILURE_CODE);
    assert_eq!(auth["error"]["type"], "authentication_error");
    let budget = reply::refusal_render(429, refused::R_BUDGET, "spent");
    let budget: serde_json::Value = serde_json::from_slice(&budget).unwrap();
    assert_eq!(budget["error"]["type"], reply::QUOTA_EXHAUSTED_TYPE);
    let other = reply::refusal_render(403, refused::R_POLICY, "no");
    let other: serde_json::Value = serde_json::from_slice(&other).unwrap();
    assert_eq!(other["error"]["message"], "no");
    assert_eq!(other["error"]["type"], "permission_error");
    assert_eq!(other["error"]["param"], serde_json::Value::Null);
}

/// The mint's answer is the ticket and its expiry, members in name order.
#[test]
fn the_mint_answers_expiry_then_value() {
    assert_eq!(
        reply::minted_body("ek_abc", 1_800_000_000),
        br#"{"expires_at":1800000000,"value":"ek_abc"}"#
    );
}

/// Busbar's own call id is the prefix and the host's random bytes in hex, and a `Location` names it back.
#[test]
fn a_call_id_round_trips_through_its_location() {
    let id = reply::call_id(&[0x5a; 16]);
    assert_eq!(id, "rtc_5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a");
    let location = reply::call_location(&id);
    assert_eq!(
        location,
        "/v1/realtime/calls/rtc_5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a"
    );
    assert_eq!(reply::call_id_of(&location).as_deref(), Some(id.as_str()));
    assert_eq!(
        reply::call_id_of("https://api.example/v1/realtime/calls/rtc_x?y=1#z").as_deref(),
        Some("rtc_x")
    );
    assert_eq!(reply::call_id_of("/v1/realtime/calls/not_a_call"), None);
    assert_eq!(reply::call_id_of("/v1/realtime/calls/rtc_"), None);
}

/// The upstream call's form carries the locked session, and ends where busbar's description begins.
#[test]
fn the_call_form_carries_the_locked_session_up_to_the_description() {
    let form = String::from_utf8(reply::call_form(&StreamsCfg::default().session)).unwrap();
    assert!(form.starts_with("--busbar-call-form\r\n"));
    assert!(form.contains("name=\"session\""));
    assert!(
        form.ends_with("Content-Type: application/sdp\r\n\r\n"),
        "{form}"
    );
}
