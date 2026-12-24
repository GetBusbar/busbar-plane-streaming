// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! The plane's pure helpers: what its describe states in bytes, how a session is locked and dialled,
//! and how the records it reads are taken apart. The plane methods themselves (describe, open, request,
//! piece, end) run through the SDK's plane and migrate suites, which own the host
//! (`plane-streams-plugin/tests/suites.rs`).

use super::*;
use crate::session_unit::TEXT_TOKENS_OUT;
use crate::tests::wirekit::{Block, Put, Reply};
use busbar_plugin_sdk::plane::{self as p, tag as t};
use busbar_plugin_sdk::records::{tag as gt, Records, U32Rec};

/// The records of one answer, built the way core builds them.
fn records(build: impl FnOnce(&mut Reply) -> Result<(), Full>) -> Reply {
    let mut r = Reply::new();
    assert!(build(&mut r).is_ok(), "the records fit");
    r
}

/// One answer states its screened facts once (the frozen ABI: at most one OUTPUT per answer). A
/// bridged far frame the bridge renders as two caller frames (a cancelled response's interruption,
/// then its turn's end) sends both, and one OUTPUT after them.
#[test]
fn a_bridged_piece_rendered_as_two_frames_states_one_output() {
    let cfg = StreamsCfg::default();
    let mut live = accepted_live(Door::Gemini);
    live.far = Door::Realtime;
    live.unit = Some(Unit::for_provider(
        Door::Gemini,
        Door::Realtime,
        live.locked.clone(),
        cfg.bridge,
    ));
    live.output = Some(Box::new(SocketOutput::new(Door::Gemini)));
    let Some(Unit::Translated(bridge)) = live.unit.as_mut() else {
        unreachable!("the Live door on a Realtime member is bridged")
    };
    let mut plan = crate::session_unit::Plan::default();
    assert!(!bridge.caller_piece_into(br#"{"setup":{"model":"models/realtime"}}"#, &mut plan));
    let mut out = Reply::new();
    for far in [
        &br#"{"type":"session.updated","event_id":"e_up","session":{"type":"realtime"}}"#[..],
        br#"{"type":"response.created","event_id":"e_cr","response":{"id":"r1","object":"realtime.response","status":"in_progress","output":[]}}"#,
    ] {
        let _ = Streaming::screen_piece(&mut live, p::P_TEXT | p::P_FIN, far, &mut out);
    }
    let mut out = Reply::new();
    let cancelled = br#"{"type":"response.done","event_id":"e_done","response":{"id":"r1","object":"realtime.response","status":"cancelled","output":[],"usage":{"total_tokens":30,"input_tokens":20,"output_tokens":10,"input_token_details":{"text_tokens":5,"audio_tokens":15},"output_token_details":{"text_tokens":4,"audio_tokens":6}}}}"#;
    let screened = Streaming::screen_piece(&mut live, p::P_TEXT | p::P_FIN, cancelled, &mut out);
    assert!(
        matches!(screened, Ok(true)),
        "the cancelled response is screened"
    );
    let tags: Vec<_> = Records::new(out.as_bytes())
        .map(|record| record.expect("the answer's records read").tag)
        .collect();
    let frames = tags.iter().filter(|&&tag| tag == t::MSG).count();
    let outputs = tags.iter().filter(|&&tag| tag == t::OUTPUT).count();
    assert!(
        frames >= 2,
        "the interruption and the turn's end are both sent: {tags:?}"
    );
    assert_eq!(outputs, 1, "the answer states its facts once: {tags:?}");
}

#[test]
fn oversized_gated_provider_frame_still_meters_usage() {
    let mut live = accepted_live(Door::Realtime);
    live.output = Some(Box::new(SocketOutput::new(Door::Realtime)));

    let padding = "x".repeat(crate::dialect::output::LIMIT + 1024);
    let oversized = format!(
        r#"{{"type":"response.done","event_id":"e_big","response":{{"id":"r1","object":"realtime.response","status":"completed","output":[{{"id":"i1","object":"realtime.item","type":"message","status":"completed","role":"assistant","content":[{{"type":"text","text":"{padding}"}}]}}],"usage":{{"total_tokens":30,"input_tokens":20,"output_tokens":10,"input_token_details":{{"text_tokens":20}},"output_token_details":{{"text_tokens":10}}}}}}}}"#
    );
    assert!(oversized.len() > crate::dialect::output::LIMIT);

    let mut out = Reply::new();
    let screened = Streaming::screen_piece(
        &mut live,
        p::P_TEXT | p::P_FIN,
        oversized.as_bytes(),
        &mut out,
    );
    assert!(
        matches!(screened, Ok(false)),
        "oversized provider frame must still be rejected by the output gate"
    );
    let units = each!(live.unit.as_ref().expect("unit"), |u| u.units());
    assert_eq!(
        units.totals[2], 20,
        "oversized gated frame must still meter reported input text tokens"
    );
    assert_eq!(
        units.totals[TEXT_TOKENS_OUT as usize], 10,
        "oversized gated frame must still meter reported output text tokens"
    );
}

#[test]
fn control_response_pieces_share_one_bound() {
    let mut body = Vec::new();
    assert!(append_bounded(&mut body, b"ab", 4));
    assert!(append_bounded(&mut body, b"cd", 4));
    assert!(append_bounded(&mut body, b"", 4));
    assert!(!append_bounded(&mut body, b"e", 4));
    assert_eq!(body, b"abcd");
}

#[test]
fn unfinished_data_channels_are_independent_and_released_at_fin() {
    let mut parts = MessageParts::default();
    for (stream, start) in [(2, b"a"), (5, b"b")] {
        assert!(parts.receive(stream, p::P_TEXT, start).unwrap().is_none());
    }
    let complete = p::P_TEXT | p::P_FIN;
    assert!(matches!(
        parts.receive(7, complete, b"whole").unwrap(),
        Some(Cow::Borrowed(_))
    ));
    assert_eq!(
        parts.receive(5, complete, b"2").unwrap().as_deref(),
        Some(b"b2".as_slice())
    );
    assert_eq!(
        parts.receive(2, complete, b"1").unwrap().as_deref(),
        Some(b"a1".as_slice())
    );
    assert!(!parts.pending());
}

#[test]
fn ordinary_fragment_buffers_are_reused_without_retaining_oversized_frames() {
    let mut parts = MessageParts::default();
    let fin = p::P_TEXT | p::P_FIN;
    assert!(parts.receive(0, p::P_TEXT, b"prefix").unwrap().is_none());
    let frame = parts.receive(0, fin, b"end").unwrap().unwrap();
    let address = frame.as_ptr();
    parts.recycle(frame);
    assert!(parts.receive(1, p::P_TEXT, b"next").unwrap().is_none());
    let next = parts.receive(1, fin, b"end").unwrap().unwrap();
    assert_eq!(next.as_ref(), b"nextend");
    assert_eq!(next.as_ptr(), address);
    parts.recycle(next);
    let large = vec![0; RETAINED_FRAGMENT_BYTES + 1];
    assert!(parts.receive(0, p::P_TEXT, &large).unwrap().is_none());
    let frame = parts.receive(0, fin, b"").unwrap().unwrap();
    parts.recycle(frame);
    assert_eq!(parts.spare.capacity(), 0);
}

/// Gemini Live sends its JSON in binary messages: one that is UTF-8 text is read as any other, whole
/// or in fragments, and one that is not is dropped alone.
#[test]
fn binary_messages_are_read_when_they_are_text() {
    let mut parts = MessageParts::default();
    let whole = p::P_BINARY | p::P_FIN;
    assert_eq!(
        parts.receive(0, whole, b"{\"a\":1}").unwrap().as_deref(),
        Some(&b"{\"a\":1}"[..])
    );
    assert!(parts
        .receive(0, whole, b"{\"a\":\"\xff\"}")
        .unwrap()
        .is_none());
    // A character split across two fragments is whole once they are joined.
    assert!(parts.receive(0, p::P_BINARY, b"\xc3").unwrap().is_none());
    assert_eq!(
        parts.receive(0, whole, b"\xa9").unwrap().as_deref(),
        Some("é".as_bytes())
    );
    assert!(parts.receive(0, p::P_BINARY, b"\xc3").unwrap().is_none());
    assert!(parts.receive(0, whole, b"\x28").unwrap().is_none());
    assert!(!parts.pending());
}

#[test]
fn a_replacement_provider_cannot_complete_the_previous_providers_message() {
    let mut messages = DuplexMessages::default();
    assert!(messages
        .caller
        .receive(0, p::P_TEXT, b"left")
        .unwrap()
        .is_none());
    assert!(messages
        .provider
        .receive(0, p::P_BINARY, b"old")
        .unwrap()
        .is_none());
    messages.replace_provider();
    let next = messages
        .provider
        .receive(0, p::P_TEXT | p::P_FIN, b"new")
        .unwrap();
    assert!(matches!(next, Some(Cow::Borrowed(bytes)) if bytes == b"new"));
    let pending = messages
        .caller
        .receive(0, p::P_TEXT | p::P_FIN, b"right")
        .unwrap();
    assert_eq!(pending.as_deref(), Some(b"leftright".as_slice()));
}

#[test]
fn unfinished_empty_rtc_messages_have_a_stream_limit() {
    let mut parts = MessageParts::default();
    for stream in 0..PARTIAL_STREAMS as u64 {
        assert!(parts.receive(stream, p::P_TEXT, b"").unwrap().is_none());
    }
    let error = parts
        .receive(PARTIAL_STREAMS as u64, p::P_TEXT, b"")
        .unwrap_err();
    assert_eq!(error.code(), busbar_plugin_sdk::fail::failed::F_LIMIT);
}

#[test]
fn a_failed_rendezvous_write_releases_the_call_reservation() {
    use busbar_plugin_sdk::{fail::failed, records::Fixed};

    let calls = std::sync::Arc::new(Mutex::new(Calls::default()));
    let mut out = Block(Fixed::new(&mut []));
    let result = Streaming::accept_call(
        &calls,
        "rtc_test".into(),
        "alice",
        0,
        ("realtime", StreamsCfg::default().session, None),
        b"",
        &mut out,
    );
    assert_eq!(result.expect_err("output is full").code(), failed::F_LIMIT);
    assert!(lock(&calls).is_empty());
}

#[test]
fn the_accept_answer_states_its_walk_member_right_after_the_rendezvous() {
    use busbar_plugin_sdk::records::FactTextRec;

    let calls = std::sync::Arc::new(Mutex::new(Calls::default()));
    let mut accepted = Reply::new();
    let session = Streaming::accept_call(
        &calls,
        "rtc_walk".into(),
        "alice",
        0,
        ("voice-eu", StreamsCfg::default().session, None),
        b"v=0",
        &mut accepted,
    )
    .expect("the call is accepted");
    let recs: Vec<_> = Records::new(accepted.as_bytes())
        .collect::<Result<_, _>>()
        .expect("the answer's records read");
    assert_eq!(recs.len(), 2, "the accept and its one want, nothing else");
    assert_eq!(recs[0].tag, t::RENDEZVOUS);
    let (rv, offer) = recs[0].pod_tail::<p::RendezvousRec>().unwrap();
    assert_eq!(rv.flags, p::RV_ACCEPT);
    assert_eq!(rv.exchange, CLIENT_EXCHANGE);
    assert_eq!(offer, b"v=0");
    assert_eq!(recs[1].tag, gt::FACT_TEXT);
    let (want, member) = recs[1].pod_tail::<FactTextRec>().unwrap();
    assert_eq!(want.key, p::W_MEMBER);
    assert_eq!(member, b"voice-eu");

    let State::Call(call) = &session.state else {
        panic!("an accepted SDP call is a Call session");
    };
    let mut forward = Reply::new();
    forward_call(&mut forward, call.member()).unwrap();
    let restated: Vec<_> = Records::new(forward.as_bytes())
        .collect::<Result<_, _>>()
        .expect("the forward's records read");
    assert_eq!(restated.len(), 2, "the FORWARD and the same one want");
    assert_eq!(restated[0].tag, t::FORWARD);
    assert_eq!(restated[1].tag, recs[1].tag);
    assert_eq!(
        restated[1].body, recs[1].body,
        "the same walk: W_MEMBER = the entry"
    );
}

#[test]
fn a_rejected_duplicate_keeps_the_existing_call_reservation() {
    let calls = std::sync::Arc::new(Mutex::new(Calls::default()));
    let mut accepted = Reply::new();
    let owner = Streaming::accept_call(
        &calls,
        "rtc_test".into(),
        "alice",
        0,
        ("realtime", StreamsCfg::default().session, None),
        b"",
        &mut accepted,
    )
    .expect("first call is accepted");
    let mut duplicate = Reply::new();
    let result = Streaming::accept_call(
        &calls,
        "rtc_test".into(),
        "alice",
        1,
        ("realtime", StreamsCfg::default().session, None),
        b"",
        &mut duplicate,
    );
    assert_eq!(
        result.expect_err("duplicate ID").code(),
        refused::R_RATE_LIMITED
    );
    assert!(duplicate.as_bytes().is_empty());
    assert!(lock(&calls).holds("rtc_test"));
    drop(owner);
    assert!(lock(&calls).is_empty());
}

/// The plane states its session ceiling as OpenAI Realtime's specification states the longest
/// session (60 minutes): one whole-seconds `U64Rec`, the item the engine bounds every upgraded
/// session by.
#[test]
fn the_plane_states_the_providers_session_ceiling() {
    assert_eq!(crate::config::SESSION_CEILING_SECS, 3600);
    assert_eq!(t::D_SESSION_CEILING_S, 0x019C);
}

/// Every door dials its own socket under the member's base path: the model rides the query of the
/// OpenAI sockets, a sideband names the provider's call, Gemini carries neither.
#[test]
fn a_door_dials_its_own_socket_under_the_members_base_path() {
    assert_eq!(
        dial_target("", None, Door::Realtime, Some("gpt realtime"), None),
        "/v1/realtime?model=gpt+realtime"
    );
    assert_eq!(
        dial_target("/proxy/", None, Door::Twilio, Some("m"), None),
        "/proxy/v1/realtime?model=m"
    );
    assert_eq!(
        dial_target("", None, Door::Sideband, Some("m"), Some("rtc_abc")),
        "/v1/realtime?call_id=rtc_abc",
        "a sideband attaches to the call, never names a model"
    );
    assert_eq!(
        dial_target("/g", None, Door::Gemini, Some("m"), None),
        "/g/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent"
    );
    assert_eq!(
        dial_target("", None, Door::Realtime, None, None),
        "/v1/realtime"
    );
    assert_eq!(
        dial_target("", None, Door::Realtime, Some(""), None),
        "/v1/realtime"
    );
}

#[test]
fn fixed_paths_preserve_provider_query_and_use_the_approved_socket_binding() {
    assert_eq!(
        provider_path("", Some("/custom path/ä:%2f?key=a b&f=#&bare=%"), "unused"),
        "/custom%20path/%C3%A4:%2f?key=a%20b&f=%23&bare=%25"
    );
    for raw in ["/native?", "/native?a&&b%2Fc&", "/native?&"] {
        assert_eq!(dial_target("", Some(raw), Door::Realtime, None, None), raw);
    }
    assert_eq!(
        dial_target("", Some("/native?"), Door::Sideband, None, Some("id")),
        "/native?call_id=id"
    );
    assert_eq!(
        dial_target("", Some("/native?a&&"), Door::Sideband, None, Some("id")),
        "/native?a&&&call_id=id"
    );
    const FIXED: &str = "/native?version=vendor%2Fv1&model=static&call_id=static&tag=a+b";
    let fixed = Some(FIXED);
    assert_eq!(
        dial_target("/unused", fixed, Door::Sideband, None, Some("current call")),
        "/native?version=vendor%2Fv1&tag=a+b&call_id=current+call"
    );
    assert_eq!(
        dial_target("/unused", fixed, Door::Realtime, Some("selected"), None),
        "/native?version=vendor%2Fv1&tag=a+b&model=selected"
    );
    assert_eq!(provider_path("/unused", fixed, Door::Mint.pattern()), FIXED);
    assert_eq!(
        provider_path("/unused", fixed, crate::door::CALLS_PATH),
        FIXED
    );
    assert_eq!(
        dial_target("/unused", fixed, Door::Gemini, None, None),
        FIXED
    );
}

/// A member is declined when its provider protocol is not the door's realtime dialect; the model
/// plane's words are not this plane's and are declined on every door that dials.
#[test]
fn a_member_is_declined_when_its_protocol_is_not_the_doors() {
    assert!(require_protocol(Door::Realtime, crate::provider::OPENAI_REALTIME).is_ok());
    assert!(require_protocol(Door::Twilio, "").is_err());
    assert!(require_protocol(Door::Realtime, crate::provider::GEMINI_LIVE).is_ok());
    assert!(require_protocol(Door::Gemini, crate::provider::GEMINI_LIVE).is_ok());
    assert!(require_protocol(Door::Gemini, crate::provider::OPENAI_REALTIME).is_ok());
    for word in ["openai", "gemini"] {
        assert!(require_protocol(Door::Realtime, word).is_err(), "{word}");
        assert!(require_protocol(Door::Gemini, word).is_err(), "{word}");
    }
    assert!(require_protocol(Door::Mint, "anything").is_err());
    assert!(require_protocol(Door::Mint, crate::provider::OPENAI_REALTIME).is_ok());
}

#[test]
fn native_formats_are_validated_for_the_selected_door() {
    let defaults = StreamsCfg::default();
    assert!(admit_lock(Door::Gemini, &defaults, defaults.session.clone()).is_ok());
    for format in [
        AudioFormat::Pcm16,
        AudioFormat::G711Ulaw,
        AudioFormat::G711Alaw,
    ] {
        for (input, output) in [(Some(format), None), (None, Some(format))] {
            let mut cfg = StreamsCfg::default();
            cfg.session.input_audio_format = input;
            cfg.session.output_audio_format = output;
            assert!(admit_lock(Door::Realtime, &cfg, cfg.session.clone()).is_ok());
            assert_eq!(
                admit_lock(Door::Gemini, &cfg, cfg.session.clone()).is_ok(),
                output.is_none() && format == AudioFormat::Pcm16,
                "input={input:?}, output={output:?}"
            );
        }
    }
}

/// The telephony door's carrier is physically 8 kHz µ-law both ways: the lock asserts it whatever the
/// section's session or a ticket's record says, and every door's session sits under the section's two
/// ceilings with the attempt's wire model named.
#[test]
fn a_session_locks_under_the_ceilings_and_the_telephony_carriers_format() {
    // The selected entry uses the upstream model on the provider wire.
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

/// The telephony carrier's 8 kHz µ-law is the carrier's own: on a Gemini Live member the carrier
/// bridge converts it to and from the member's PCM (`TwilioBridge`'s uplink and downlink), so the
/// lock projected onto that member is dialled, not refused as a format Live cannot carry, and it
/// keeps the carrier's format for metering the carrier's source bytes (xdialect
/// twilio_media_streams->gemini_live: "the gemini_live far end was never dialled", 502).
#[test]
fn the_telephony_lock_projects_onto_a_live_member() {
    let cfg = StreamsCfg::default();
    let far = crate::dialect::far_door(Door::Twilio, crate::provider::GEMINI_LIVE);
    assert_eq!(far, Door::Gemini);
    let mut lock = locked_for(
        Door::Twilio,
        &cfg,
        cfg.session.clone(),
        Some("gemini-live-test"),
    );
    assert!(
        crate::dialect::project_lock(&mut lock, Door::Twilio, far).is_ok(),
        "the carrier's lock dials a Live member"
    );
    assert_eq!(lock.input_audio_format, Some(AudioFormat::G711Ulaw));
    assert_eq!(lock.output_audio_format, Some(AudioFormat::G711Ulaw));
}

/// The telephony carrier speaks only media, mark and clear: it can never answer a tool call, so the
/// lock it sends the far end names no tool (the call's turn would wait on an answer that never
/// comes), while every other door keeps the section's tools.
#[test]
fn the_telephony_lock_names_no_tool_the_carrier_cannot_answer() {
    let mut cfg = StreamsCfg::default();
    cfg.session.tools = vec![crate::codec::ir::config::RawJson::from_value(
        &serde_json::json!({ "type": "function", "name": "lookup" }),
    )];
    cfg.session.tool_choice = Some(crate::codec::ir::config::RawJson::from_value(
        &serde_json::json!("required"),
    ));
    let twilio = locked_for(Door::Twilio, &cfg, cfg.session.clone(), None);
    assert!(twilio.tools.is_empty(), "{:?}", twilio.tools);
    assert_eq!(twilio.tool_choice, None);
    let plain = locked_for(Door::Realtime, &cfg, cfg.session.clone(), None);
    assert_eq!(plain.tools, cfg.session.tools);
    assert_eq!(plain.tool_choice, cfg.session.tool_choice);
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

/// A rendezvous stream's head is read by the core-written STREAM_KIND alone: the first record after
/// the stream id. The transport's own pairs after it are not read, and a head whose first record is
/// anything else (a transport pair naming itself a channel included) states no kind.
#[test]
fn a_stream_head_states_its_kind_by_the_core_written_record_alone() {
    let head = |stream: u64, build: &dyn Fn(&mut Reply) -> Result<(), Full>| {
        [stream.to_le_bytes().as_slice(), records(build).as_bytes()].concat()
    };
    let kind = |kind: u32, word: &'static str| {
        move |r: &mut Reply| {
            r.put_pod_tail(
                t::STREAM_KIND,
                &p::StreamKindRec { kind, line: 1 },
                word.as_bytes(),
            )
        }
    };
    let channel = head(5, &|r| {
        kind(p::SK_CHANNEL, "oai-events")(r)?;
        r.put_pair(gt::PAIR, "kind", b"media")
    });
    assert_eq!(stream_kind(&channel), Some((5, p::SK_CHANNEL, 1)));
    let media = head(2, &|r| {
        kind(p::SK_MEDIA, "audio")(r)?;
        r.put_pair(gt::PAIR, "label", b"oai-events")
    });
    assert_eq!(stream_kind(&media), Some((2, p::SK_MEDIA, 1)));
    let pairs_first = head(3, &|r| {
        r.put_pair(gt::PAIR, "label", b"oai-events")?;
        kind(p::SK_CHANNEL, "oai-events")(r)
    });
    assert_eq!(stream_kind(&pairs_first), None);
    assert_eq!(stream_kind(&head(4, &|_| Ok(()))), None);
    assert_eq!(stream_kind(&channel[..7]), None);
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
        (201, Some("/v1/realtime/calls/rtc_abc"))
    );
    assert_eq!(read_head(&[]), (0, None));
    assert!(upgrade_accepted(101));
    assert!(!upgrade_accepted(200));
    assert!(sdp_accepted(200) && sdp_accepted(201));
    for status in [0, 100, 102, 199, 300, 404, 502] {
        assert!(
            !upgrade_accepted(status) && !sdp_accepted(status),
            "{status}"
        );
    }
    assert!(!sdp_accepted(101));
}

#[test]
fn sdp_descriptions_require_nonempty_utf8_without_rewriting() {
    assert_eq!(description(b"v=0\r\n"), Some("v=0\r\n"));
    for invalid in [b"".as_slice(), b" \r\n", b"v=\xff"] {
        assert_eq!(description(invalid), None);
    }
}

/// The verified subject is the identity's `ID_SUBJECT`, and a request with no identity has none.
#[test]
fn the_subject_is_the_identitys_first_subject() {
    let identity = records(|r| {
        r.put_text(gt::ID_GROUP, "staff")?;
        r.put_text(gt::ID_SUBJECT, "alice")?;
        r.put_text(gt::ID_SUBJECT, "mallory")
    });
    assert_eq!(subject_of(identity.as_bytes()), "alice");
    assert_eq!(subject_of(&[]), "");
}

/// The `LEDGER` rows of an answer, as (thing, total_micros), in the order stated. No retired USAGE (0x0118) or
/// LEDGER_UNREAD (0x0202) is ever stated.
fn ledger_rows(r: &Reply) -> Vec<(String, u64)> {
    let recs: Vec<_> = Records::new(r.as_bytes()).filter_map(Result::ok).collect();
    assert!(
        !recs
            .iter()
            .any(|rec| rec.tag == 0x0118 || rec.tag == 0x0202),
        "no retired plane money record"
    );
    recs.iter()
        .filter(|rec| rec.tag == crate::ledger::LEDGER)
        .filter_map(|rec| crate::ledger::row(rec.body))
        .map(|(thing, total)| (thing.to_owned(), total))
        .collect()
}

#[test]
fn usage_states_each_total_that_moved() {
    const M: u64 = crate::ledger::MICROS;
    let mut told = Told::default();
    let mut out = Reply::new();
    assert!(usage(&mut out, &mut told, Told::default()).is_ok());
    assert!(
        ledger_rows(&out).is_empty(),
        "nothing counted, nothing stated"
    );

    let mut units = CumulativeUnits::default();
    units.totals[0] = 7;
    let first = Told {
        units,
        accepted: true,
        session_ms: 0,
    };
    let mut out = Reply::new();
    assert!(usage(&mut out, &mut told, first).is_ok());
    assert_eq!(
        ledger_rows(&out),
        [(CLASSES[0].to_owned(), 7 * M), (PER_SESSION.to_owned(), M)],
        "the class that moved and the fee unit"
    );
    let mut out = Reply::new();
    assert!(usage(&mut out, &mut told, first).is_ok());
    assert!(ledger_rows(&out).is_empty(), "the same totals say nothing");

    units.totals[TEXT_TOKENS_OUT as usize] = 3;
    let mut out = Reply::new();
    assert!(usage(&mut out, &mut told, Told { units, ..first }).is_ok());
    assert_eq!(
        ledger_rows(&out),
        [(meta::CLASS_TEXT_TOKENS_OUT.to_owned(), 3 * M)],
        "only the class that moved, as its running total"
    );
    units.totals[TEXT_TOKENS_OUT as usize] += 2;
    let mut out = Reply::new();
    assert!(usage(
        &mut out,
        &mut told,
        Told {
            units,
            session_ms: 1_500,
            ..first
        }
    )
    .is_ok());
    assert_eq!(
        ledger_rows(&out),
        [
            (meta::CLASS_TEXT_TOKENS_OUT.to_owned(), 5 * M),
            (SESSION_MS.to_owned(), 1_500 * M)
        ],
        "the totals, not what they grew by; the fee is not stated again"
    );
}

#[test]
fn an_unread_mark_is_one_ledger_unread_record_with_its_reason() {
    use busbar_plugin_sdk::records::tag::LEDGER_UNREAD;
    fn reasons(r: &Reply) -> Vec<Vec<u8>> {
        Records::new(r.as_bytes())
            .filter_map(Result::ok)
            .filter(|rec| rec.tag == LEDGER_UNREAD)
            .map(|rec| rec.body.to_vec())
            .collect()
    }
    for (reason, wire) in [
        (
            crate::codec::ir::codec::UNREAD_DECODE,
            crate::ledger::LU_UNREADABLE,
        ),
        (
            crate::codec::ir::codec::UNREAD_TRUNCATED,
            crate::ledger::LU_TRUNCATED,
        ),
    ] {
        let mut told = Told::default();
        let mut units = CumulativeUnits::default();
        units.unread = Some(crate::session_unit::UsageUnread {
            reason,
            dialect: crate::provider::GEMINI_LIVE,
        });
        let marked = Told {
            units,
            ..Told::default()
        };
        let mut out = Reply::new();
        assert!(usage(&mut out, &mut told, marked).is_ok());
        assert_eq!(reasons(&out), [vec![wire]], "{reason}");
        let mut out = Reply::new();
        assert!(usage(&mut out, &mut told, marked).is_ok());
        assert!(
            reasons(&out).is_empty(),
            "{reason}: the same mark is not restated"
        );
        units.totals[0] = 3;
        let mut out = Reply::new();
        assert!(usage(&mut out, &mut told, Told { units, ..marked }).is_ok());
        assert!(reasons(&out).is_empty(), "{reason}: once per session");
        assert_eq!(
            ledger_rows(&out),
            [(CLASSES[0].to_owned(), 3 * crate::ledger::MICROS)]
        );
    }
}

/// A total that reads lower is a correction: it is stated as the lower total (core bills the latest row),
/// never skipped and never a negative.
#[test]
fn a_lower_total_is_stated_as_it_is() {
    const M: u64 = crate::ledger::MICROS;
    let mut units = CumulativeUnits::default();
    units.totals[0] = 7;
    let mut told = Told {
        units,
        ..Told::default()
    };
    units.totals[0] = 5;
    let mut out = Reply::new();
    let now = Told { units, ..told };
    assert!(usage(&mut out, &mut told, now).is_ok());
    assert_eq!(ledger_rows(&out), [(CLASSES[0].to_owned(), 5 * M)]);
    units.totals[0] = 0;
    let mut out = Reply::new();
    let now = Told { units, ..told };
    assert!(usage(&mut out, &mut told, now).is_ok());
    assert_eq!(
        ledger_rows(&out),
        [(CLASSES[0].to_owned(), 0)],
        "a total taken back to zero is a zero row"
    );
}

/// An answer that fills partway leaves `told` where it was, so the next answer states again what it must:
/// restating a total is harmless, and the latest row per thing over both answers is the true total.
#[test]
fn a_partly_filled_answer_is_completed_by_the_next() {
    use busbar_plugin_sdk::records::Fixed;
    const M: u64 = crate::ledger::MICROS;
    let mut units = CumulativeUnits::default();
    units.totals[0] = 7;
    units.totals[TEXT_TOKENS_OUT as usize] = 3;
    let now = Told {
        units,
        accepted: true,
        session_ms: 40,
    };
    // Room for exactly one row: the first class's.
    let mut one = Reply::new();
    one.put_ledger(CLASSES[0], 7 * M).expect("room");
    let mut room = vec![0u8; one.as_bytes().len()];
    let mut told = Told::default();
    let mut partial = Block(Fixed::new(&mut room));
    assert!(
        usage(&mut partial, &mut told, now).is_err(),
        "the answer fills"
    );
    assert_eq!(told, Told::default(), "nothing is claimed as told");
    let taken = partial.0.len();
    let mut kept = Reply::new();
    for rec in Records::new(&room[..taken]).filter_map(Result::ok) {
        kept.put(rec.tag, rec.body).expect("room");
    }
    let mut next = Reply::new();
    assert!(usage(&mut next, &mut told, now).is_ok());
    let mut latest = std::collections::BTreeMap::new();
    for (thing, total) in ledger_rows(&kept).into_iter().chain(ledger_rows(&next)) {
        latest.insert(thing, total);
    }
    assert_eq!(latest[CLASSES[0]], 7 * M, "{latest:?}");
    assert_eq!(latest[meta::CLASS_TEXT_TOKENS_OUT], 3 * M, "{latest:?}");
    assert_eq!(latest[PER_SESSION], M, "{latest:?}");
    assert_eq!(latest[SESSION_MS], 40 * M, "{latest:?}");
}

/// A session's last word (`end`) states only totals that moved since core was last told: a fee already
/// stated is not stated again.
#[test]
fn the_final_answer_states_nothing_already_told() {
    let mut live = accepted_live(Door::Realtime);
    let mut out = Reply::new();
    assert!(Streaming::live_usage(&mut live, &mut out).is_ok());
    assert_eq!(
        ledger_rows(&out),
        vec![(PER_SESSION.to_owned(), crate::ledger::MICROS)]
    );
    let mut last = Reply::new();
    assert!(Streaming::live_final_usage(&mut live, 0, &mut last).is_ok());
    assert!(
        !ledger_rows(&last)
            .iter()
            .any(|(thing, _)| thing == PER_SESSION),
        "the fee is not stated twice: {:?}",
        ledger_rows(&last)
    );
}

#[test]
fn the_plane_describes_its_ledger_things_and_the_tokens_sum() {
    use busbar_plugin_sdk::host::{Host, HostFns};
    use busbar_plugin_sdk::plugin::__rt::{host::OutLease, image::Admitted};
    use busbar_plugin_sdk::types::Status;

    static HOST: Host = Host::new(
        0,
        HostFns {
            now: None,
            mono: None,
            random: None,
            crypto: None,
            log: None,
            log_level: None,
            grow: None,
            deployment: None,
            service: None,
        },
    );
    let image = Admitted::linked(&crate::PLUGIN).expect("linked plane");
    let mut lease = OutLease::new(vec![0; 1 << 16], 1 << 16).expect("answer storage");
    assert_eq!(image.describe(&HOST, &mut lease), Status::OK);
    let (things, sums, retired) = lease.with_answer(|bytes| {
        let recs: Vec<_> = Records::new(bytes).map(|r| r.expect("framed")).collect();
        let things: Vec<String> = recs
            .iter()
            .filter(|r| r.tag == crate::ledger::D_LEDGER)
            .map(|r| {
                crate::ledger::decl(r.body)
                    .expect("a D_LEDGER body")
                    .to_owned()
            })
            .collect();
        let sums = recs
            .iter()
            .filter(|r| r.tag == crate::ledger::D_LEDGER_SUM)
            .count();
        let retired = recs
            .iter()
            .filter(|r| r.tag == 0x0183 || r.tag == 0x01C8)
            .count();
        (things, sums, retired)
    });
    let names: Vec<&str> = things.iter().map(String::as_str).collect();
    assert_eq!(
        names,
        [
            "audio_tokens_in",
            "audio_tokens_out",
            "text_tokens_in",
            "text_tokens_out",
            "audio_seconds_in",
            "tool_calls",
            "image_tokens_in",
            "video_tokens_in",
            "per_session",
            "session_ms",
            "tool_use_prompt_tokens",
            "unitemized_tokens",
        ]
    );
    assert_eq!((sums, retired), (1, 0));
}

/// A socket door's session whose far end accepted it and whose client has its 101, as `upstream`
/// opens it for the attempt (a sideband attached to busbar's call `rtc_abc`).
fn accepted_live(door: Door) -> Live {
    let cfg = StreamsCfg::default();
    let locked = locked_for(door, &cfg, cfg.session.clone(), None);
    Live {
        output: None,
        configure_at: None,
        ceiling_at: None,
        provider_end_at: None,
        entry: "realtime".to_owned(),
        dial: String::new(),
        drops: crate::ir::seam::Drops::default(),
        far: door,
        messages: DuplexMessages::default(),
        door,
        unit: Some(Unit::open(door, locked.clone())),
        locked,
        attach: None,
        accepted: true,
        committed: true,
        refused_attempt: false,
        ended: false,
        told: Told::default(),
        clock: SessionClock::default(),
        checkpoint_at: None,
    }
}

/// Every `LEDGER` row of an answer, as (thing, whole units), in the order stated.
fn usage_stated(r: &Reply) -> Vec<(String, u64)> {
    ledger_rows(r)
        .into_iter()
        .map(|(thing, micros)| (thing, micros / crate::ledger::MICROS))
        .collect()
}

#[test]
fn an_accepted_sideband_bills_no_second_session_fee_but_its_own_audio() {
    let mut plain = accepted_live(Door::Realtime);
    let mut out = Reply::new();
    assert!(Streaming::live_usage(&mut plain, &mut out).is_ok());
    assert_eq!(
        usage_stated(&out),
        vec![(PER_SESSION.to_owned(), 1)],
        "an accepted session pays its one fee"
    );

    let mut sideband = accepted_live(Door::Sideband);
    let mut out = Reply::new();
    assert!(Streaming::live_usage(&mut sideband, &mut out).is_ok());
    assert_eq!(
        usage_stated(&out),
        Vec::<(String, u64)>::new(),
        "the call it attaches to already paid the session fee"
    );

    let Some(Unit::Realtime(unit)) = sideband.unit.as_mut() else {
        unreachable!("the sideband speaks OpenAI Realtime")
    };
    // Two seconds of 24 kHz PCM16 uplink (48 bytes a millisecond), then the provider's mirror of
    // the call's usage report.
    let pcm = crate::media::base64_encode(&vec![0u8; 96_000]);
    let append = serde_json::json!({"type":"input_audio_buffer.append","audio":pcm});
    let _ = unit.from_caller(&serde_json::to_vec(&append).expect("json"));
    let mirrored = serde_json::json!({"type":"response.done","response":{"usage":{
        "input_token_details":{"audio_tokens":10,"text_tokens":3},
        "output_token_details":{"audio_tokens":20,"text_tokens":4}}}});
    let _ = unit.from_far_end(&serde_json::to_vec(&mirrored).expect("json"));
    let _ = unit.end();
    let mut out = Reply::new();
    assert!(Streaming::live_usage(&mut sideband, &mut out).is_ok());
    assert_eq!(
        usage_stated(&out),
        vec![(meta::CLASS_AUDIO_SECONDS_IN.to_owned(), 2)],
        "its own injected audio, and no second session fee"
    );
}

/// MONEY (STREAMS-P2-MODEL-SELECTION): a Live caller bridged to a Realtime member is dialled before
/// its `setup` names a model, so the session fee is owed only once that setup reached the member.
/// A session closed before then (a refused setup, or the bridge's own `goAway` close) pays no fee;
/// one the plane forwards pays the fee once.
#[test]
fn a_bridged_live_caller_pays_the_session_fee_only_once_its_setup_is_sent() {
    let cfg = StreamsCfg::default();
    let bridged = || {
        let mut live = accepted_live(Door::Gemini);
        live.far = Door::Realtime;
        live.unit = Some(Unit::for_provider(
            Door::Gemini,
            Door::Realtime,
            live.locked.clone(),
            cfg.bridge,
        ));
        live
    };

    let mut refused = bridged();
    let mut out = Reply::new();
    assert!(Streaming::live_usage(&mut refused, &mut out).is_ok());
    assert!(usage_stated(&out).is_empty(), "no setup sent, no fee");
    let Some(Unit::Translated(bridge)) = refused.unit.as_mut() else {
        unreachable!("the Live door on a Realtime member is bridged")
    };
    let mut plan = crate::session_unit::Plan::default();
    bridge.close_with_reason_into("invalid_model", 0, &mut plan);
    assert!(plan.to_far_end.is_empty(), "nothing reaches the member");
    assert_eq!(plan.to_caller.len(), 1);
    assert_eq!(&plan.to_caller[0][..], br#"{"goAway":{"timeLeft":"0s"}}"#);
    let mut out = Reply::new();
    assert!(Streaming::live_usage(&mut refused, &mut out).is_ok());
    assert!(usage_stated(&out).is_empty(), "a refused setup pays no fee");

    let mut served = bridged();
    let Some(Unit::Translated(bridge)) = served.unit.as_mut() else {
        unreachable!("the Live door on a Realtime member is bridged")
    };
    let mut plan = crate::session_unit::Plan::default();
    assert!(!bridge.caller_piece_into(br#"{"setup":{"model":"models/realtime"}}"#, &mut plan));
    assert_eq!(
        plan.to_far_end.len(),
        1,
        "the setup became one session.update"
    );
    let mut out = Reply::new();
    assert!(Streaming::live_usage(&mut served, &mut out).is_ok());
    assert_eq!(usage_stated(&out), vec![(PER_SESSION.to_owned(), 1)]);
}

/// Cumulative units are stated by class name, every class a declared ledger thing.
#[test]
fn the_billable_classes_are_the_declared_ones() {
    for class in CLASSES {
        assert!(LEDGER_THINGS.contains(&class), "{class}");
    }
    assert!(LEDGER_THINGS.contains(&PER_SESSION));
    for class in ["tool_use_prompt_tokens", "unitemized_tokens"] {
        assert!(CLASSES.contains(&class), "{class} is a turn class");
        assert!(
            LEDGER_THINGS.contains(&class),
            "{class} is a declared thing"
        );
    }
    assert_eq!(
        CLASSES[TEXT_TOKENS_OUT as usize],
        meta::CLASS_TEXT_TOKENS_OUT
    );
    for thing in LEDGER_THINGS {
        assert!(crate::ledger::valid_thing(thing), "{thing}");
    }
}

#[test]
fn the_tokens_sum_is_the_token_classes() {
    use busbar_plugin_sdk::unit_sum;
    assert_eq!(crate::ledger::D_LEDGER_SUM, 0x0051);
    let declared = |thing: &str| LEDGER_THINGS.contains(&thing);
    let body = tokens_sum_item();
    let sum = unit_sum::read(&body, &declared).expect("a loadable sum");
    assert_eq!(sum.name, "tokens");
    let members = sum
        .classes
        .collect::<Result<Vec<_>, _>>()
        .expect("judged members");
    assert_eq!(
        members,
        [
            "audio_tokens_in",
            "audio_tokens_out",
            "text_tokens_in",
            "text_tokens_out",
            "image_tokens_in",
            "video_tokens_in",
        ]
    );
    let token_classes: Vec<&str> = LEDGER_THINGS
        .into_iter()
        .filter(|thing| {
            thing.contains("tokens")
                && !["tool_use_prompt_tokens", "unitemized_tokens"].contains(thing)
        })
        .collect();
    assert_eq!(
        members, token_classes,
        "the sum is every token class, no other"
    );
    assert!(!members.contains(&meta::CLASS_AUDIO_SECONDS_IN));
    assert!(!members.contains(&meta::CLASS_TOOL_CALLS));
    assert!(!members.contains(&PER_SESSION));
}

#[test]
fn every_protocol_auth_row_names_a_declared_protocol_word() {
    for (word, _, _) in PROTOCOL_AUTH {
        assert!(DIALECTS.contains(&word), "{word}");
    }
    assert_eq!(
        PROTOCOL_AUTH,
        [
            (
                "openai_realtime",
                "bearer",
                r#"{"own":{},"passthrough":{},"families":[],"protocol":"openai_realtime"}"#,
            ),
            (
                "gemini_live",
                "api-key",
                r#"{"header":"x-goog-api-key","own":{},"passthrough":{},"families":[],"protocol":"gemini_live"}"#,
            ),
        ]
    );
    for (word, _, bound) in PROTOCOL_AUTH {
        let json: serde_json::Value = serde_json::from_str(bound).expect("settings JSON");
        assert!(json.is_object(), "{word}");
        assert_eq!(json["protocol"], word);
        assert!(bound.len() <= 4096, "{word}");
    }
}

#[test]
fn the_provider_schema_admits_a_configured_providers_projection_and_owns_no_key() {
    let schema: serde_json::Value =
        serde_json::from_str(PROVIDER_SCHEMA).expect("provider schema JSON");
    assert_eq!(schema["type"], "object");
    assert_eq!(schema["additionalProperties"], false);
    assert_eq!(schema["properties"], serde_json::json!({}));
    let validator = jsonschema::validator_for(&schema).expect("a valid provider schema");
    assert!(validator.is_valid(&serde_json::json!({})));
    assert!(!validator.is_valid(&serde_json::json!({"error_map": {}})));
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

#[test]
fn a_spent_budget_is_answered_with_the_dialects_status() {
    let answer = |status: u32, code: u32| {
        let arg =
            records(|r| r.put_pod_tail(t::REFUSAL, &p::RefusalRec { status, code }, b"spent"));
        let mut out = Reply::new();
        assert!(refusal_answer(Some(Door::Realtime), &mut out, arg.as_bytes()).is_ok());
        let (respond, _) = Records::new(out.as_bytes())
            .filter_map(Result::ok)
            .find(|rec| rec.tag == t::RESPOND)
            .and_then(|rec| rec.pod_tail::<p::Respond>().ok())
            .expect("an answer");
        let body = Records::new(out.as_bytes())
            .filter_map(Result::ok)
            .find(|rec| rec.tag == t::BODY)
            .expect("a body")
            .body;
        let body: serde_json::Value = serde_json::from_slice(body).expect("JSON");
        (respond.status, body)
    };
    let (status, body) = answer(402, refused::R_BUDGET);
    assert_eq!(status, 429, "a spent budget carries the dialect's status");
    assert_eq!(body["error"]["type"], reply::QUOTA_EXHAUSTED_TYPE);
    assert_eq!(body["error"]["code"], reply::QUOTA_EXHAUSTED_TYPE);
    assert_eq!(answer(403, refused::R_POLICY).0, 403);
    assert_eq!(answer(429, refused::R_RATE_LIMITED).0, 429);
    assert_eq!(answer(401, refused::R_BAD_CREDENTIAL).0, 401);
}

/// The mint's answer is the ticket and its expiry, members in name order.
#[test]
fn the_mint_answers_expiry_then_value() {
    let mut session = Vec::new();
    SessionConfig::default().write_ga_session(true, &mut session);
    assert_eq!(
        reply::minted_body("abc", 1_800_000_000, &session),
        br#"{"expires_at":1800000000,"session":{"type":"realtime"},"value":"ek_abc"}"#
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
    assert_eq!(reply::call_id_of(&location), Some(id.as_str()));
    assert_eq!(
        reply::call_id_of("https://api.example/v1/realtime/calls/rtc_x?y=1#z"),
        Some("rtc_x")
    );
    assert_eq!(reply::call_id_of("/v1/realtime/calls/not_a_call"), None);
    assert_eq!(reply::call_id_of("/v1/realtime/calls/rtc_"), None);
}

/// The upstream call's form carries the locked session, and ends where busbar's description begins.
#[test]
fn the_call_form_carries_the_locked_session_up_to_the_description() {
    let mut locked = StreamsCfg::default().session;
    locked.instructions = Some("Use the admitted call settings.".into());
    let form = String::from_utf8(reply::call_form(&locked)).unwrap();
    let session: serde_json::Value = serde_json::from_str(
        form.lines()
            .find(|line| line.starts_with('{'))
            .expect("JSON session part"),
    )
    .unwrap();
    assert_eq!(session, serde_json::Value::Object(locked.ga_session()));
    assert!(form.starts_with("--busbar-call-form\r\n"));
    assert!(form.contains("name=\"session\""));
    assert!(
        form.ends_with("Content-Type: application/sdp\r\n\r\n"),
        "{form}"
    );
}

#[test]
fn core_ending_accepts_the_original_prefix_and_the_additive_drain_window() {
    let mut record = p::END_DRAINING.to_le_bytes().to_vec();
    record.extend_from_slice(&0u32.to_le_bytes());
    assert_eq!(
        core_ending(&record),
        Some(("server_draining", std::time::Duration::ZERO))
    );
    record.extend_from_slice(&17_999u64.to_le_bytes());
    assert_eq!(
        core_ending(&record),
        Some(("server_draining", std::time::Duration::from_millis(17_999)))
    );
    for (reason, code) in [
        (p::END_BUDGET_EXHAUSTED, "budget_exhausted"),
        (p::END_REVOKED, "credential_revoked"),
        (p::END_DEADLINE, "session_deadline"),
        (p::END_POLICY_BLOCKED, "policy_blocked"),
    ] {
        record[..4].copy_from_slice(&reason.to_le_bytes());
        assert_eq!(
            core_ending(&record),
            Some((code, std::time::Duration::ZERO))
        );
    }
    assert_eq!(core_ending(&[]), None);
    assert_eq!(core_ending(&p::END_DRAINING.to_le_bytes()), None);
    record[..4].copy_from_slice(&u32::MAX.to_le_bytes());
    assert_eq!(core_ending(&record), None);
}

#[path = "session_fixtures.rs"]
mod session_fixtures;
#[test]
fn live_selection_errors_use_google_status_fields() {
    for (status, code, name) in [
        (400, refused::R_INVALID, "INVALID_ARGUMENT"),
        (403, refused::R_POLICY, "PERMISSION_DENIED"),
    ] {
        let arg = records(|r| {
            r.put_pod_tail(
                t::REFUSAL,
                &p::RefusalRec { status, code },
                b"model selection",
            )
        });
        let mut out = Reply::new();
        refusal_answer(Some(Door::Gemini), &mut out, arg.as_bytes()).unwrap();
        let body = Records::new(out.as_bytes())
            .filter_map(Result::ok)
            .find(|r| r.tag == t::BODY)
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(body.body).unwrap();
        assert_eq!(value["error"]["status"], name);
        assert_eq!(value["error"]["code"], status);
    }
}

#[test]
fn gemini_door_refusals_use_google_status_fields_for_auth_missing_and_budget() {
    let body_of = |door: Option<Door>, status: u32, code: u32| {
        let arg =
            records(|r| r.put_pod_tail(t::REFUSAL, &p::RefusalRec { status, code }, b"core text"));
        let mut out = Reply::new();
        refusal_answer(door, &mut out, arg.as_bytes()).unwrap();
        let body = Records::new(out.as_bytes())
            .filter_map(Result::ok)
            .find(|r| r.tag == t::BODY)
            .unwrap();
        serde_json::from_slice::<serde_json::Value>(body.body).unwrap()
    };
    for (status, code, answered, name) in [
        (401, refused::R_BAD_CREDENTIAL, 401, "UNAUTHENTICATED"),
        (401, refused::R_AUTH_REQUIRED, 401, "UNAUTHENTICATED"),
        (404, refused::R_NOT_FOUND, 404, "NOT_FOUND"),
        (402, refused::R_BUDGET, 429, "RESOURCE_EXHAUSTED"),
    ] {
        let value = body_of(Some(Door::Gemini), status, code);
        assert_eq!(value["error"]["status"], name, "{status} {code}");
        assert_eq!(value["error"]["code"], answered, "{status} {code}");
        if status == 401 {
            assert_eq!(value["error"]["message"], reply::AUTH_FAILURE_MESSAGE);
        }
    }
    let budget = body_of(Some(Door::Realtime), 402, refused::R_BUDGET);
    assert_eq!(budget["error"]["type"], "insufficient_quota");
    assert!(budget["error"].get("status").is_none());
}

/// Events held for a channel not named yet stay within one message's bytes (the documented
/// per-direction bound) and [`HELD_EVENTS`] frames, failing with [`Full`] once the queue fills.
#[test]
fn events_held_for_an_unnamed_channel_are_bounded_in_bytes() {
    let mut leg = Leg::default();
    let mut out = Reply::new();
    let frame = vec![0u8; MESSAGE_BYTES / 2 + 1];
    assert!(leg.event(&mut out, 1, 7, &frame).is_ok());
    assert!(matches!(leg.event(&mut out, 1, 7, &frame), Err(Full)));
    let held: usize = leg.held.iter().map(|(_, f)| f.len()).sum();
    assert!(held <= MESSAGE_BYTES, "{held} bytes held");
    assert_eq!(leg.held.len(), 1, "the second frame is rejected");

    let mut count_leg = Leg::default();
    for _ in 0..HELD_EVENTS {
        assert!(count_leg.event(&mut out, 1, 7, b"{}").is_ok());
    }
    assert!(matches!(count_leg.event(&mut out, 1, 7, b"{}"), Err(Full)));
    assert_eq!(count_leg.held.len(), HELD_EVENTS);
}

/// A session ended on a message piece (a gate refusal, an oversized frame) was read there but that
/// piece is not measured: `end_live` measures it, so the whole duration is stated.
#[test]
fn a_session_ended_by_end_live_on_a_message_piece_states_its_whole_duration() {
    use busbar_plugin_sdk::host::{Host, HostFns};
    static HOST: Host = Host::new(
        0,
        HostFns {
            now: None,
            mono: None,
            random: None,
            crypto: None,
            log: None,
            log_level: None,
            grow: None,
            deployment: None,
            service: None,
        },
    );
    const T0: u64 = 17_000_000_000;
    const T: u64 = 4_321;
    let mut live = accepted_live(Door::Realtime);
    live.clock.read(T0);
    live.clock.accept();
    let mut out = Reply::new();
    assert!(Streaming::live_usage(&mut live, &mut out).is_ok());
    // A message piece: read, not measured.
    live.clock.read(T0 + T * 1_000_000);
    let mut out = Reply::new();
    assert!(Streaming::end_live(&HOST, &mut live, None, &mut out).is_ok());
    assert_eq!(session_ms_stated(&out), [T]);
}

/// `log_bridge::within` must not call `tracing::dispatcher::with_default` on every hot plane call;
/// installing a scoped tracing dispatcher contends global atomics across all cores on every frame.
#[test]
fn log_bridge_within_does_not_install_scoped_tracing_dispatcher_on_hot_path() {
    use busbar_plugin_sdk::host::{Host, HostFns};
    static HOST: Host = Host::new(
        0,
        HostFns {
            now: None,
            mono: None,
            random: None,
            crypto: None,
            log: None,
            log_level: None,
            grow: None,
            deployment: None,
            service: None,
        },
    );
    let bridge = crate::log_bridge::LogBridge::dispatch(&HOST);
    let installed = crate::log_bridge::within(&bridge, || {
        tracing::dispatcher::get_default(|d| d.is::<crate::log_bridge::LogBridge>())
    });
    assert!(
        !installed,
        "log_bridge::within must not install LogBridge via tracing::dispatcher::with_default on the hot path"
    );
}

/// GENERIC UNITS: a session's duration is a thing, `session_ms` (its unit in its name), declared beside the
/// classes a session reports, and outside the turn counters (`CLASSES`, whose index ties to turn counts).
#[test]
fn session_ms_is_a_declared_millisecond_class_outside_the_turn_counters() {
    assert_eq!(SESSION_MS, "session_ms");
    assert_eq!(
        LEDGER_THINGS
            .iter()
            .filter(|thing| **thing == SESSION_MS)
            .count(),
        1
    );
    assert!(!CLASSES.contains(&SESSION_MS));
}

/// The session clock counts whole milliseconds from the far end's acceptance on the host's monotonic
/// readings: nothing before acceptance, the first acceptance only, and never a figure below one already
/// measured.
#[test]
fn the_session_clock_counts_from_acceptance_and_never_decreases() {
    const T0: u64 = 7_000_000_000;
    let mut clock = SessionClock::default();
    clock.read(T0 - 5_000_000_000);
    assert_eq!(clock.measure(), 0, "no duration before the far end accepts");
    clock.read(T0);
    clock.accept();
    assert_eq!(clock.measure(), 0);
    clock.read(T0 + 2_500_999_999);
    assert_eq!(clock.measure(), 2500, "whole milliseconds since acceptance");
    clock.accept();
    clock.read(T0 + 2_600_000_000);
    assert_eq!(clock.measure(), 2600, "the first acceptance is the start");
    clock.read(T0 + 1_000_000_000);
    assert_eq!(clock.measure(), 2600, "a lower reading keeps the figure");
    clock.read(T0 + 4_000_000_000);
    assert_eq!(clock.measure(), 4000);
}

/// The `session_ms` LEDGER rows an answer states, in order.
fn session_ms_stated(r: &Reply) -> Vec<u64> {
    usage_stated(r)
        .into_iter()
        .filter(|(class, _)| class == SESSION_MS)
        .map(|(_, amount)| amount)
        .collect()
}

/// A session that lasts T: each checkpoint (core's timer, which measures the clock before the totals are
/// stated) states the running total of its milliseconds, the totals stay unstated while nothing moved, the
/// figure never decreases, and the session's last word (`end`) states the whole duration T, to the
/// millisecond, measured as it ends.
#[test]
fn a_session_states_its_duration_at_checkpoints_and_at_end() {
    const T0: u64 = 11_000_000_000;
    const T: u64 = 61_234;
    let mut live = accepted_live(Door::Realtime);
    live.clock.read(T0);
    live.clock.accept();
    let mut out = Reply::new();
    assert!(Streaming::live_usage(&mut live, &mut out).is_ok());
    assert!(
        session_ms_stated(&out).is_empty(),
        "no time has passed at acceptance"
    );

    let mut seen = Vec::new();
    for at_ms in [1_000, 30_000, 30_000, 45_500] {
        // The timer path: the reading, the measurement, then the totals.
        live.clock.read(T0 + at_ms * 1_000_000);
        live.clock.measure();
        let mut out = Reply::new();
        assert!(Streaming::live_usage(&mut live, &mut out).is_ok());
        seen.extend(session_ms_stated(&out));
    }
    assert_eq!(
        seen,
        [1_000, 30_000, 45_500],
        "one running total per checkpoint that moved, none when it did not"
    );
    assert!(seen.windows(2).all(|w| w[0] <= w[1]), "never decreases");

    let mut out = Reply::new();
    assert!(Streaming::live_final_usage(&mut live, T0 + T * 1_000_000 + 999_999, &mut out).is_ok());
    let stated = usage_stated(&out);
    assert_eq!(session_ms_stated(&out), [T], "the whole duration, once");
    assert!(
        !stated.iter().any(|(thing, _)| thing == PER_SESSION),
        "the fee, told at acceptance, is not stated again"
    );
    assert!(T >= *seen.last().expect("a checkpoint"));
}

#[test]
fn a_session_ended_at_a_piece_states_the_duration_it_ended_with() {
    const T0: u64 = 13_000_000_000;
    const T: u64 = 62;
    let mut live = accepted_live(Door::Realtime);
    live.clock.read(T0);
    live.clock.accept();
    // The caller's close: the piece's reading, measured (P_END is measured on), the session ended.
    live.clock.read(T0 + T * 1_000_000 + 400_000);
    live.clock.measure();
    live.ended = true;
    // Core's `end`, after the far end was let go and the unit booked: a later reading.
    let mut out = Reply::new();
    assert!(Streaming::live_final_usage(&mut live, T0 + (T + 3) * 1_000_000, &mut out).is_ok());
    assert_eq!(
        session_ms_stated(&out),
        [T],
        "the whole duration is the one measured where the session ended"
    );
}

/// A session whose fee is not owed states no time: a sideband's time is its call's (the call busbar placed
/// counts it, as it pays the one fee), however long the sideband runs.
#[test]
fn a_sideband_states_no_session_time() {
    let mut sideband = accepted_live(Door::Sideband);
    sideband.clock.read(1_000_000_000);
    sideband.clock.accept();
    sideband.clock.read(9_000_000_000);
    sideband.clock.measure();
    let mut out = Reply::new();
    assert!(Streaming::live_usage(&mut sideband, &mut out).is_ok());
    assert!(session_ms_stated(&out).is_empty());
    let mut out = Reply::new();
    assert!(Streaming::live_final_usage(&mut sideband, 20_000_000_000, &mut out).is_ok());
    assert!(session_ms_stated(&out).is_empty());
}

/// The WAKE_AT times an answer asks for, in order.
fn wakes(r: &Reply) -> Vec<u64> {
    Records::new(r.as_bytes())
        .filter_map(Result::ok)
        .filter(|rec| rec.tag == t::WAKE_AT)
        .filter_map(|rec| rec.pod::<p::WakeAt>().ok())
        .map(|wake| wake.mono_ns)
        .collect()
}

/// A quiet live session (no frame, no turn) still states its running `session_ms` once per checkpoint
/// period: the acceptance arms the first checkpoint, and each checkpoint (core's timer, which core clears as
/// it fires) states the totals and arms the next one a period on.
#[test]
fn a_quiet_session_states_session_ms_at_each_period() {
    const T0: u64 = 5_000_000_000;
    let period = deadline(0, CHECKPOINT_SECS);
    let mut live = accepted_live(Door::Realtime);
    live.clock.read(T0);
    live.clock.accept();
    schedule_checkpoint(&mut live, T0);
    let mut out = Reply::new();
    assert!(arm(&live, &mut out).is_ok());
    assert_eq!(wakes(&out), [T0 + period], "the first checkpoint is armed");

    let mut wake = T0 + period;
    for k in 1..=3u64 {
        let mut out = Reply::new();
        assert!(Streaming::checkpoint(&mut live, wake, &mut out).is_ok());
        assert_eq!(
            session_ms_stated(&out),
            [k * u64::from(CHECKPOINT_SECS) * 1000],
            "checkpoint {k} states the running total"
        );
        assert_eq!(wakes(&out), [wake + period], "and arms the next");
        wake += period;
    }
}

/// The checkpoint never displaces the other timers: the next wake is the earliest of the configure timer,
/// the wall-clock ceiling and the checkpoint.
#[test]
fn the_earliest_of_ceiling_configure_and_period_wins() {
    const T0: u64 = 2_000_000_000;
    let period = deadline(0, CHECKPOINT_SECS);
    let mut live = accepted_live(Door::Realtime);
    schedule_checkpoint(&mut live, T0);
    for (ceiling, configure, want) in [
        (Some(T0 + 4_000_000_000), None, T0 + 4_000_000_000),
        (Some(T0 + 30_000_000_000), None, T0 + period),
        (None, Some(T0 + 1_000_000_000), T0 + 1_000_000_000),
        (Some(T0 + period + 1), Some(T0 + period + 2), T0 + period),
    ] {
        live.ceiling_at = ceiling;
        live.configure_at = configure;
        let mut out = Reply::new();
        assert!(arm(&live, &mut out).is_ok());
        assert_eq!(wakes(&out), [want], "{ceiling:?} {configure:?}");
    }
}

/// No wake outlives the session or belongs to a session whose time is not its own: an ended session arms
/// nothing and keeps no checkpoint, its last word asks for no wake, and a sideband (its time is its call's)
/// is given no checkpoint at all.
#[test]
fn no_checkpoint_wake_after_end_or_for_a_sideband() {
    const T0: u64 = 3_000_000_000;
    let mut live = accepted_live(Door::Realtime);
    live.clock.read(T0);
    live.clock.accept();
    schedule_checkpoint(&mut live, T0);
    assert!(live.checkpoint_at.is_some());
    live.ended = true;
    let mut out = Reply::new();
    assert!(arm(&live, &mut out).is_ok());
    assert!(wakes(&out).is_empty(), "an ended session asks for no wake");
    schedule_checkpoint(&mut live, T0 + 1);
    assert_eq!(live.checkpoint_at, None, "and keeps no checkpoint");
    let mut out = Reply::new();
    assert!(Streaming::live_final_usage(&mut live, T0 + 20_000_000_000, &mut out).is_ok());
    assert!(wakes(&out).is_empty(), "the last word asks for no wake");

    let mut sideband = accepted_live(Door::Sideband);
    schedule_checkpoint(&mut sideband, T0);
    assert_eq!(sideband.checkpoint_at, None);
    let mut out = Reply::new();
    assert!(arm(&sideband, &mut out).is_ok());
    assert!(wakes(&out).is_empty(), "a sideband's time is its call's");
}

/// [`provider_path_into`] into a buffer of the test's own.
fn provider_path(base: &str, fixed: Option<&str>, default: &str) -> String {
    let mut path = String::new();
    provider_path_into(base, fixed, default, &mut path);
    path
}

/// [`dial_target_into`] into a buffer of the test's own.
fn dial_target(
    base: &str,
    fixed: Option<&str>,
    door: Door,
    model: Option<&str>,
    attach: Option<&str>,
) -> String {
    let mut path = String::new();
    dial_target_into(base, fixed, door, model, attach, &mut path);
    path
}

/// Gemini Live has no tool_choice: a locked `streams.session.tool_choice` is refused with its name
/// when the Gemini door admits the session and when any door dials a Gemini Live member, never
/// silently dropped; OpenAI Realtime keeps it.
#[test]
fn gemini_live_refuses_a_locked_tool_choice_and_openai_keeps_it() {
    let lock = SessionConfig {
        tool_choice: Some(crate::codec::ir::config::RawJson::from_value(
            &serde_json::json!("required"),
        )),
        ..Default::default()
    };
    let why = lock
        .validate_gemini()
        .expect_err("Gemini Live has no tool_choice");
    assert!(why.contains("tool_choice"), "{why}");
    assert!(lock.validate_openai().is_ok());
    let mut projected = lock.clone();
    assert!(
        crate::dialect::project_lock(&mut projected, Door::Realtime, Door::Gemini).is_err(),
        "a locked tool_choice never reaches a Gemini Live member"
    );
    let mut openai = lock;
    assert!(crate::dialect::project_lock(&mut openai, Door::Realtime, Door::Realtime).is_ok());
    assert_eq!(
        openai.tool_choice,
        Some(crate::codec::ir::config::RawJson::from_value(
            &serde_json::json!("required")
        ))
    );
}

/// An early or stale `P_TIMER` wake on a live session with `session_max_secs` configured must
/// re-arm the earliest remaining deadline rather than prematurely killing the session with
/// `session_expired`; once `ceiling_at` has elapsed, the ceiling closes the session.
#[test]
fn early_or_stale_timer_wake_does_not_kill_live_session_before_ceiling() {
    use busbar_plugin_sdk::host::{Ctx as HostCtx, Host, HostFns};
    use std::sync::atomic::{AtomicU64, Ordering};

    static NOW: AtomicU64 = AtomicU64::new(0);
    extern "C" fn test_mono(_: HostCtx<'_>) -> u64 {
        NOW.load(Ordering::Relaxed)
    }
    static HOST: Host = Host::new(
        0,
        HostFns {
            now: None,
            mono: Some(test_mono),
            random: None,
            crypto: None,
            log: None,
            log_level: None,
            grow: None,
            deployment: None,
            service: None,
        },
    );

    const T0: u64 = 10_000_000_000;
    let read = settings::read(br#"{"session_max_secs":60}"#).expect("valid settings");
    let plane = Streaming {
        log: tracing::Dispatch::none(),
        cfg: read.cfg,
        selection: read.selection,
        calls: std::sync::Arc::default(),
    };
    let mut live = accepted_live(Door::Realtime);
    live.clock.read(T0);
    live.clock.accept();
    live.ceiling_at = Some(deadline(T0, 60));
    schedule_checkpoint(&mut live, T0);
    let checkpoint = live.checkpoint_at.expect("checkpoint scheduled");

    // 1ns before the checkpoint (or a stale 5s configure wake after configure_at was cleared):
    // neither ceiling nor checkpoint is due. Session stays alive and re-arms the checkpoint.
    NOW.store(checkpoint - 1, Ordering::Relaxed);
    let mut out = Reply::new();
    assert!(plane
        .piece_live(&HOST, &mut live, p::FROM_CORE, p::P_TIMER, &[], &mut out)
        .is_ok());
    assert!(
        !live.ended,
        "early timer wake must not end the live session"
    );
    assert_eq!(wakes(&out), [checkpoint]);

    // Once the ceiling has actually elapsed, the session closes cleanly.
    NOW.store(deadline(T0, 60), Ordering::Relaxed);
    let mut out = Reply::new();
    assert!(plane
        .piece_live(&HOST, &mut live, p::FROM_CORE, p::P_TIMER, &[], &mut out)
        .is_ok());
    assert!(live.ended, "due ceiling must end the live session");
    let tags: Vec<_> = Records::new(out.as_bytes())
        .map(|rec| rec.expect("record").tag)
        .collect();
    assert!(
        tags.contains(&t::END) && tags.contains(&t::FINISH),
        "{tags:?}"
    );

    // A carrier may have a shorter provider deadline. A stale wake must respect that
    // deadline too, even when no further media arrives.
    let mut live = accepted_live(Door::Twilio);
    live.far = Door::Gemini;
    live.unit = Some(Unit::for_provider(
        Door::Twilio,
        live.far,
        live.locked.clone(),
        plane.cfg.bridge,
    ));
    live.clock.read(T0);
    live.clock.accept();
    live.ceiling_at = Some(deadline(T0, 60));
    schedule_checkpoint(&mut live, T0);
    NOW.store(T0, Ordering::Relaxed);
    let mut out = Reply::new();
    assert!(plane
        .piece_live(
            &HOST,
            &mut live,
            p::FROM_UPSTREAM,
            p::P_TEXT | p::P_FIN,
            br#"{"goAway":{"timeLeft":"1.250s"}}"#,
            &mut out
        )
        .is_ok());
    let expires = T0 + 1_250_000_000;
    assert!(!live.ended);
    assert_eq!(wakes(&out), [expires]);
    for now in [expires - 1, expires] {
        NOW.store(now, Ordering::Relaxed);
        let mut out = Reply::new();
        assert!(plane
            .piece_live(&HOST, &mut live, p::FROM_CORE, p::P_TIMER, &[], &mut out)
            .is_ok());
        assert_eq!(live.ended, now == expires);
    }
}

/// An early `P_TIMER` wake on an accepted SDP call with `session_max_secs` configured must
/// re-arm the earliest remaining deadline rather than terminating the call with `session_expired`.
#[test]
fn early_timer_wake_does_not_kill_sdp_call_before_ceiling() {
    use busbar_plugin_sdk::host::{Ctx as HostCtx, Host, HostFns};
    use std::sync::atomic::{AtomicU64, Ordering};

    static NOW: AtomicU64 = AtomicU64::new(0);
    extern "C" fn test_mono(_: HostCtx<'_>) -> u64 {
        NOW.load(Ordering::Relaxed)
    }
    static HOST: Host = Host::new(
        0,
        HostFns {
            now: None,
            mono: Some(test_mono),
            random: None,
            crypto: None,
            log: None,
            log_level: None,
            grow: None,
            deployment: None,
            service: None,
        },
    );

    const T0: u64 = 20_000_000_000;
    let read = settings::read(br#"{"session_max_secs":60}"#).expect("valid settings");
    let calls = std::sync::Arc::new(Mutex::new(Calls::default()));
    let mut accepted = Reply::new();
    let session = Streaming::accept_call(
        &calls,
        "rtc_early_timer".into(),
        "alice",
        0,
        ("voice", read.cfg.session.clone(), None),
        b"v=0",
        &mut accepted,
    )
    .expect("call accepted");
    let State::Call(mut call) = session.state else {
        unreachable!("accept_call returns a Call session");
    };
    call.answered = true;
    call.forwarded = true;
    call.told.accepted = true;
    call.clock.read(T0);
    call.clock.accept();
    call.ceiling_at = Some(deadline(T0, 60));
    call.checkpoint_at = Some(deadline(T0, CHECKPOINT_SECS));
    let checkpoint = call.checkpoint_at.expect("checkpoint");

    let plane = Streaming {
        log: tracing::Dispatch::none(),
        cfg: read.cfg,
        selection: read.selection,
        calls,
    };

    NOW.store(checkpoint - 1, Ordering::Relaxed);
    let mut out = Reply::new();
    assert!(plane
        .piece_call(
            &HOST,
            &mut call,
            (p::FROM_CORE, 0),
            p::P_TIMER,
            &[],
            &mut out
        )
        .is_ok());
    assert!(!call.ended, "early timer wake must not end the call");
    assert_eq!(wakes(&out), [checkpoint]);

    NOW.store(deadline(T0, 60), Ordering::Relaxed);
    let mut out = Reply::new();
    assert!(plane
        .piece_call(
            &HOST,
            &mut call,
            (p::FROM_CORE, 0),
            p::P_TIMER,
            &[],
            &mut out
        )
        .is_ok());
    assert!(call.ended, "due ceiling must end the call");
}

/// `end_live` emits a real producer `END` before `FINISH` on committed sessions closed for
/// `policy_blocked` and `session_expired` so core delivers the closing error frame, while
/// `session_deadline` remains a supervisor close without `END`.
#[test]
fn end_live_emits_end_for_policy_blocked_and_session_expired_but_not_deadline() {
    use busbar_plugin_sdk::host::{Host, HostFns};
    static HOST: Host = Host::new(
        0,
        HostFns {
            now: None,
            mono: None,
            random: None,
            crypto: None,
            log: None,
            log_level: None,
            grow: None,
            deployment: None,
            service: None,
        },
    );

    for (reason, want_end) in [
        ("policy_blocked", true),
        (crate::session_pump::SESSION_CEILING_REASON, true),
        ("session_deadline", false),
    ] {
        let mut live = accepted_live(Door::Realtime);
        let mut out = Reply::new();
        assert!(
            Streaming::end_live(&HOST, &mut live, Some((reason, Duration::ZERO)), &mut out).is_ok()
        );
        let tags: Vec<_> = Records::new(out.as_bytes())
            .map(|rec| rec.expect("record").tag)
            .collect();
        assert_eq!(tags.contains(&t::END), want_end, "{reason}: {tags:?}");
        assert_eq!(tags.last(), Some(&t::FINISH), "{reason}: {tags:?}");
    }
}

/// Each synchronous `piece_call` and `piece_live` timer invocation reads the host monotonic clock
/// once rather than taking a second clock reading inside the timer arm.
#[test]
fn piece_call_and_piece_live_read_monotonic_clock_once_per_timer_piece() {
    use busbar_plugin_sdk::host::{Ctx as HostCtx, Host, HostFns};
    use std::sync::atomic::{AtomicU64, Ordering};

    static NOW: AtomicU64 = AtomicU64::new(0);
    static CALLS: AtomicU64 = AtomicU64::new(0);
    extern "C" fn counting_mono(_: HostCtx<'_>) -> u64 {
        CALLS.fetch_add(1, Ordering::Relaxed);
        NOW.load(Ordering::Relaxed)
    }
    static HOST: Host = Host::new(
        0,
        HostFns {
            now: None,
            mono: Some(counting_mono),
            random: None,
            crypto: None,
            log: None,
            log_level: None,
            grow: None,
            deployment: None,
            service: None,
        },
    );

    const T0: u64 = 30_000_000_000;
    let read = settings::read(br#"{"session_max_secs":60}"#).expect("valid settings");
    let calls = std::sync::Arc::new(Mutex::new(Calls::default()));
    let mut accepted = Reply::new();
    let session = Streaming::accept_call(
        &calls,
        "rtc_single_clock".into(),
        "alice",
        0,
        ("voice", read.cfg.session.clone(), None),
        b"v=0",
        &mut accepted,
    )
    .expect("call accepted");
    let State::Call(mut call) = session.state else {
        unreachable!("accept_call returns a Call session");
    };
    call.answered = true;
    call.forwarded = true;
    call.told.accepted = true;
    call.clock.read(T0);
    call.clock.accept();
    call.ceiling_at = Some(deadline(T0, 60));
    call.checkpoint_at = Some(deadline(T0, CHECKPOINT_SECS));

    let plane = Streaming {
        log: tracing::Dispatch::none(),
        cfg: read.cfg,
        selection: read.selection,
        calls,
    };

    NOW.store(T0 + 1_000, Ordering::Relaxed);
    CALLS.store(0, Ordering::Relaxed);
    let mut out = Reply::new();
    assert!(plane
        .piece_call(
            &HOST,
            &mut call,
            (p::FROM_CORE, 0),
            p::P_TIMER,
            &[],
            &mut out
        )
        .is_ok());
    assert_eq!(
        CALLS.load(Ordering::Relaxed),
        1,
        "piece_call timer must read mono_ns once"
    );

    let mut live = accepted_live(Door::Realtime);
    live.clock.read(T0);
    live.clock.accept();
    live.ceiling_at = Some(deadline(T0, 60));
    schedule_checkpoint(&mut live, T0);

    CALLS.store(0, Ordering::Relaxed);
    let mut out = Reply::new();
    assert!(plane
        .piece_live(&HOST, &mut live, p::FROM_CORE, p::P_TIMER, &[], &mut out)
        .is_ok());
    assert_eq!(
        CALLS.load(Ordering::Relaxed),
        1,
        "piece_live timer must read mono_ns once"
    );
}

fn coalesce_head_body(head: &[u8], body: &[u8]) -> Vec<u8> {
    let mut combined = Vec::with_capacity(4 + head.len() + body.len());
    combined.extend_from_slice(
        &u32::try_from(head.len())
            .expect("head fits u32")
            .to_le_bytes(),
    );
    combined.extend_from_slice(head);
    combined.extend_from_slice(body);
    combined
}

#[test]
fn single_ask_describe_advertises_d_single_ask() {
    use busbar_plugin_sdk::host::{Host, HostFns};
    use busbar_plugin_sdk::plugin::__rt::{host::OutLease, image::Admitted};
    use busbar_plugin_sdk::types::Status;

    static HOST: Host = Host::new(
        0,
        HostFns {
            now: None,
            mono: None,
            random: None,
            crypto: None,
            log: None,
            log_level: None,
            grow: None,
            deployment: None,
            service: None,
        },
    );
    let image = Admitted::linked(&crate::PLUGIN).expect("linked plane");
    let mut lease = OutLease::new(vec![0; 1 << 16], 1 << 16).expect("answer storage");
    assert_eq!(image.describe(&HOST, &mut lease), Status::OK);
    let hits: Vec<usize> = lease.with_answer(|bytes| {
        Records::new(bytes)
            .map(|r| r.expect("framed"))
            .filter(|r| r.tag == t::D_SINGLE_ASK)
            .map(|r| r.body.len())
            .collect()
    });
    assert_eq!(
        hits,
        vec![0],
        "D_SINGLE_ASK must be advertised once with empty body"
    );
}

#[test]
fn single_ask_piece_mint_coalesced_matches_split_and_marks_terminal_close() {
    let cfg = StreamsCfg::default();
    let locked = locked_for(Door::Mint, &cfg, cfg.session.clone(), None);
    let make_mint = || Mint {
        locked: locked.clone(),
        entry: "realtime".into(),
        dial: String::new(),
        request: None,
        ttl_s: reply::TTL_SECS,
        target: Some(reply::MintTarget {
            provider: "openai".into(),
            upstream: "openai-rt".into(),
            base_path: "/v1".into(),
            path: None,
        }),
        status: 0,
        remote: Vec::new(),
        minted: None,
        stage: MintStage::Upstream,
    };

    let head = records(|r| {
        r.put_pod(gt::H_STATUS, &U32Rec { value: 200, _r: 0 })?;
        r.put_pair(gt::PAIR, "content-type", b"application/json")
    });
    let mut session_obj = locked.ga_session();
    session_obj.insert("id".into(), serde_json::json!("sess_sa_1"));
    session_obj.insert("object".into(), serde_json::json!("realtime.session"));
    let body = serde_json::to_vec(&serde_json::json!({
        "value": "ek_single_ask_1",
        "expires_at": 1_800_000_000u64,
        "session": session_obj,
    }))
    .expect("provider mint json");
    let now_s = 1_799_999_400;

    let mut split = make_mint();
    let mut split_out = Reply::new();
    assert!(!Streaming::piece_mint(
        &mut split,
        p::FROM_UPSTREAM,
        p::P_HEAD,
        head.as_bytes(),
        now_s,
        &mut split_out
    )
    .expect("split head"));
    assert!(!Streaming::piece_mint(
        &mut split,
        p::FROM_UPSTREAM,
        p::P_BODY,
        &body,
        now_s,
        &mut split_out
    )
    .expect("split body"));
    assert!(!Streaming::piece_mint(
        &mut split,
        p::FROM_UPSTREAM,
        p::P_END,
        &[],
        now_s,
        &mut split_out
    )
    .expect("split end"));

    let mut coalesced = make_mint();
    let mut coalesced_out = Reply::new();
    let combined = coalesce_head_body(head.as_bytes(), &body);
    assert!(!Streaming::piece_mint(
        &mut coalesced,
        p::FROM_UPSTREAM,
        p::P_HEAD | p::P_BODY | p::P_END,
        &combined,
        now_s,
        &mut coalesced_out
    )
    .expect("coalesced mint"));

    assert_eq!(coalesced.stage, MintStage::Issue);
    assert_eq!(coalesced_out.as_bytes(), split_out.as_bytes());
    assert!(
        Records::new(coalesced_out.as_bytes())
            .flatten()
            .any(|r| r.tag == t::I_ISSUE_FOR_RESOURCE),
        "successful provider mint emits I_ISSUE_FOR_RESOURCE"
    );

    // Core issues the sealed ticket -> terminal Mint response requests FINISH_CLOSED.
    let issued = records(|r| {
        r.put_pod_tail(
            t::I_ISSUED,
            &p::IssuedRec {
                check: CHECK,
                status: 0,
                expires_at_s: 1_800_000_000,
            },
            b"busbar_ticket_abc",
        )
    });
    let mut final_out = Reply::new();
    assert!(
        Streaming::piece_mint(
            &mut coalesced,
            p::FROM_CORE,
            p::P_ISSUED,
            issued.as_bytes(),
            now_s,
            &mut final_out
        )
        .expect("issued answer"),
        "final issued mint response must close session"
    );
    assert_eq!(coalesced.stage, MintStage::Done);
    assert!(Records::new(final_out.as_bytes())
        .flatten()
        .any(|r| r.tag == t::RESPOND));

    // A coalesced upstream 502 refusal is this attempt's verdict; the mint waits for the next member.
    let err_head = records(|r| r.put_pod(gt::H_STATUS, &U32Rec { value: 502, _r: 0 }));
    let err_combined = coalesce_head_body(err_head.as_bytes(), br#"{"error":"upstream_down"}"#);
    let mut err_mint = make_mint();
    let mut err_out = Reply::new();
    assert!(
        !Streaming::piece_mint(
            &mut err_mint,
            p::FROM_UPSTREAM,
            p::P_HEAD | p::P_BODY | p::P_END,
            &err_combined,
            now_s,
            &mut err_out
        )
        .expect("coalesced error mint"),
        "a refused provider mint leaves the session open"
    );
    assert_eq!(err_mint.stage, MintStage::Upstream);
    let tags: Vec<_> = Records::new(err_out.as_bytes())
        .flatten()
        .map(|r| r.tag)
        .collect();
    assert_eq!(tags, [t::ATTEMPT]);
}

#[test]
fn single_ask_piece_call_coalesced_matches_split() {
    use busbar_plugin_sdk::host::{Ctx as HostCtx, Host, HostFns};

    extern "C" fn fixed_mono(_: HostCtx<'_>) -> u64 {
        42_000_000_000
    }
    static HOST: Host = Host::new(
        0,
        HostFns {
            now: None,
            mono: Some(fixed_mono),
            random: None,
            crypto: None,
            log: None,
            log_level: None,
            grow: None,
            deployment: None,
            service: None,
        },
    );

    let make = |id: &str| {
        let read = settings::read(br#"{"session_max_secs":60}"#).expect("valid settings");
        let calls = std::sync::Arc::new(Mutex::new(Calls::default()));
        let mut accepted = Reply::new();
        let session = Streaming::accept_call(
            &calls,
            id.into(),
            "alice",
            0,
            ("voice", read.cfg.session.clone(), None),
            b"v=0",
            &mut accepted,
        )
        .expect("call accepted");
        let State::Call(mut call) = session.state else {
            unreachable!("accept_call returns a Call session");
        };
        call.answered = true;
        call.forwarded = true;
        call.origin = Some(reply::MintTarget {
            provider: "openai".into(),
            upstream: "openai-rt".into(),
            base_path: "/v1".into(),
            path: None,
        });
        let plane = Streaming {
            log: tracing::Dispatch::none(),
            cfg: read.cfg,
            selection: read.selection,
            calls,
        };
        (plane, call)
    };

    let head = records(|r| {
        r.put_pod(gt::H_STATUS, &U32Rec { value: 201, _r: 0 })?;
        r.put_pair(gt::PAIR, "content-type", b"application/sdp")?;
        r.put_pair(gt::PAIR, "location", b"/v1/realtime/calls/prov_call_42")
    });
    let sdp = b"v=0\r\no=- 1 2 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n";

    let (split_plane, mut split_call) = make("rtc_split");
    let mut split_out = Reply::new();
    split_plane
        .piece_call(
            &HOST,
            &mut split_call,
            (p::FROM_UPSTREAM, CALL_EXCHANGE),
            p::P_HEAD,
            head.as_bytes(),
            &mut split_out,
        )
        .expect("split head");
    split_plane
        .piece_call(
            &HOST,
            &mut split_call,
            (p::FROM_UPSTREAM, CALL_EXCHANGE),
            p::P_BODY,
            sdp,
            &mut split_out,
        )
        .expect("split body");
    split_plane
        .piece_call(
            &HOST,
            &mut split_call,
            (p::FROM_UPSTREAM, CALL_EXCHANGE),
            p::P_END,
            &[],
            &mut split_out,
        )
        .expect("split end");

    let (coalesced_plane, mut coalesced_call) = make("rtc_coalesced");
    let mut coalesced_out = Reply::new();
    let combined = coalesce_head_body(head.as_bytes(), sdp);
    coalesced_plane
        .piece_call(
            &HOST,
            &mut coalesced_call,
            (p::FROM_UPSTREAM, CALL_EXCHANGE),
            p::P_HEAD | p::P_BODY | p::P_END,
            &combined,
            &mut coalesced_out,
        )
        .expect("coalesced call");

    assert!(coalesced_call.told.accepted);
    assert_eq!(coalesced_out.as_bytes(), split_out.as_bytes());
    assert!(Records::new(coalesced_out.as_bytes())
        .flatten()
        .any(|r| r.tag == t::RENDEZVOUS));
}

#[test]
fn single_ask_piece_live_coalesced_upgrade_refusal_parses_status() {
    use busbar_plugin_sdk::host::{Host, HostFns};

    static HOST: Host = Host::new(
        0,
        HostFns {
            now: None,
            mono: None,
            random: None,
            crypto: None,
            log: None,
            log_level: None,
            grow: None,
            deployment: None,
            service: None,
        },
    );

    let read = settings::read(b"{}").expect("valid settings");
    let plane = Streaming {
        log: tracing::Dispatch::none(),
        cfg: read.cfg,
        selection: read.selection,
        calls: std::sync::Arc::default(),
    };
    let make_live = || {
        let mut live = accepted_live(Door::Realtime);
        live.accepted = false;
        live.committed = false;
        live
    };

    let head = records(|r| {
        r.put_pod(gt::H_STATUS, &U32Rec { value: 401, _r: 0 })?;
        r.put_pair(gt::PAIR, "content-type", b"application/json")
    });
    let combined = coalesce_head_body(head.as_bytes(), br#"{"error":"unauthorized"}"#);

    let mut split_live = make_live();
    let mut split_out = Reply::new();
    plane
        .piece_live(
            &HOST,
            &mut split_live,
            p::FROM_UPSTREAM,
            p::P_HEAD,
            head.as_bytes(),
            &mut split_out,
        )
        .expect("split head");

    let mut coalesced_live = make_live();
    let mut coalesced_out = Reply::new();
    plane
        .piece_live(
            &HOST,
            &mut coalesced_live,
            p::FROM_UPSTREAM,
            p::P_HEAD | p::P_BODY | p::P_END,
            &combined,
            &mut coalesced_out,
        )
        .expect("coalesced refusal");

    assert!(coalesced_live.refused_attempt);
    assert_eq!(coalesced_out.as_bytes(), split_out.as_bytes());
    assert!(Records::new(coalesced_out.as_bytes())
        .flatten()
        .any(|r| r.tag == t::ATTEMPT));
}

/// MONEY: the provider reports a call's usage on its event channel alone. A call that carries media
/// with no such channel ends at its first checkpoint, stating its usage unread; one with a channel
/// goes on.
#[test]
fn a_call_carrying_media_with_no_event_channel_ends_with_its_usage_unread() {
    use busbar_plugin_sdk::host::{Ctx as HostCtx, Host, HostFns};
    use busbar_plugin_sdk::records::ledger::LU_TRUNCATED;

    const NOW: u64 = 50_000_000_000;
    extern "C" fn fixed_mono(_: HostCtx<'_>) -> u64 {
        NOW
    }
    static HOST: Host = Host::new(
        0,
        HostFns {
            now: None,
            mono: Some(fixed_mono),
            random: None,
            crypto: None,
            log: None,
            log_level: None,
            grow: None,
            deployment: None,
            service: None,
        },
    );
    for named in [false, true] {
        let read = settings::read(b"{}").expect("valid settings");
        let calls = std::sync::Arc::new(Mutex::new(Calls::default()));
        let session = Streaming::accept_call(
            &calls,
            "rtc_media".into(),
            "alice",
            0,
            ("voice", read.cfg.session.clone(), None),
            b"v=0",
            &mut Reply::new(),
        )
        .expect("call accepted");
        let State::Call(mut call) = session.state else {
            unreachable!("accept_call returns a Call session");
        };
        call.answered = true;
        call.forwarded = true;
        call.told.accepted = true;
        for (leg, stream) in [(&mut call.client, 5), (&mut call.far, 10)] {
            leg.media[0] = (1, stream);
            leg.media_count = 1;
        }
        if named {
            call.far.channels[0] = (0, 9);
            call.far.channel_count = 1;
        }
        call.checkpoint_at = Some(NOW);
        let plane = Streaming {
            log: tracing::Dispatch::none(),
            cfg: read.cfg,
            selection: read.selection,
            calls,
        };
        let mut out = Reply::new();
        let media = [&5_u64.to_le_bytes()[..], b"media"].concat();
        for (source, flags, bytes) in [
            (
                (p::FROM_CLIENT, CLIENT_EXCHANGE),
                p::P_BINARY | p::P_FIN,
                &media[..],
            ),
            ((p::FROM_CORE, 0), p::P_TIMER, &media[..0]),
        ] {
            assert!(plane
                .piece_call(&HOST, &mut call, source, flags, bytes, &mut out)
                .is_ok());
        }
        assert_eq!(call.ended, !named);
        let unread: Vec<u8> = Records::new(out.as_bytes())
            .filter_map(Result::ok)
            .filter(|rec| rec.tag == gt::LEDGER_UNREAD)
            .map(|rec| rec.body.first().copied().unwrap_or_default())
            .collect();
        if named {
            assert!(unread.is_empty(), "{unread:?}");
        } else {
            assert_eq!(unread, [LU_TRUNCATED]);
        }
    }
}

/// The output gate holds an item's announcement while its audio passes: a barge-in before the first
/// audio still silences the item, as on a route with no gate.
#[test]
fn a_gated_carrier_barge_in_silences_an_item_announced_and_not_yet_heard() {
    let mut live = accepted_live(Door::Twilio);
    live.output = Some(Box::new(SocketOutput::new(Door::Twilio)));
    let Some(Unit::Realtime(unit)) = live.unit.as_mut() else {
        unreachable!("the carrier's member speaks OpenAI Realtime")
    };
    let _ = unit.from_caller(
        br#"{"event":"start","streamSid":"MZ1","start":{"streamSid":"MZ1","mediaFormat":{"encoding":"audio/x-mulaw","sampleRate":8000,"channels":1}}}"#,
    );
    let mut carried = Vec::new();
    for far in [
        &br#"{"type":"response.output_item.added","response_id":"r1","output_index":0,"item":{"id":"i1","type":"message","status":"in_progress","role":"assistant","content":[]}}"#[..],
        br#"{"type":"input_audio_buffer.speech_started","item_id":"u1","audio_start_ms":10}"#,
        br#"{"type":"response.output_audio.delta","response_id":"r1","item_id":"i1","output_index":0,"content_index":0,"delta":"AAAA"}"#,
    ] {
        let mut out = Reply::new();
        assert!(matches!(
            Streaming::screen_piece(&mut live, p::P_TEXT | p::P_FIN, far, &mut out),
            Ok(true)
        ));
        carried.push(
            Records::new(out.as_bytes())
                .filter_map(Result::ok)
                .filter(|rec| rec.tag == t::MSG)
                .count(),
        );
    }
    assert_eq!(
        carried,
        [0, 1, 0],
        "the clear, and none of the item's audio"
    );
}

/// Exercise the mint continuation, where core admission failures used to become 502s.
fn exhausted_mint(
    stage: MintStage,
    upstream_status: u32,
    refusal: &[u8],
) -> (u32, serde_json::Value) {
    let mut mint = Mint {
        locked: SessionConfig::default(),
        entry: "m-rt".into(),
        dial: String::new(),
        request: None,
        ttl_s: 60,
        target: None,
        status: upstream_status,
        remote: Vec::new(),
        minted: None,
        stage,
    };
    let mut out = Reply::new();
    assert!(Streaming::piece_mint(
        &mut mint,
        p::FROM_CORE,
        p::P_EXHAUSTED,
        refusal,
        1,
        &mut out
    )
    .unwrap());
    assert_eq!(mint.stage, MintStage::Done);
    let (respond, _) = Records::new(out.as_bytes())
        .map(Result::unwrap)
        .find(|rec| rec.tag == t::RESPOND)
        .unwrap()
        .pod_tail::<p::Respond>()
        .unwrap();
    let body = Records::new(out.as_bytes())
        .map(Result::unwrap)
        .find(|rec| rec.tag == t::BODY)
        .unwrap();
    (respond.status, serde_json::from_slice(body.body).unwrap())
}

#[test]
fn mint_preserves_core_capacity_status_without_internal_text() {
    let refusal = records(|r| {
        r.put_pod_tail(
            t::REFUSAL,
            &p::RefusalRec {
                status: 503,
                code: busbar_plugin_sdk::fail::failed::F_UNAVAILABLE,
            },
            b"audit journal is at capacity; private operator detail",
        )
    });
    let (status, body) = exhausted_mint(MintStage::Upstream, 0, refusal.as_bytes());
    assert_eq!(status, 503);
    assert_eq!(
        body["error"]["message"],
        "The gateway is temporarily unavailable. Please retry shortly."
    );
    assert_eq!(body["error"]["type"], "server_error");
    assert!(!body.to_string().contains("private operator detail"));
}

#[test]
fn mint_keeps_bad_gateway_for_provider_failures_and_unrecognized_refusals() {
    let unavailable = busbar_plugin_sdk::fail::failed::F_UNAVAILABLE;
    for (status, code) in [(502, unavailable), (503, refused::R_NO_ROUTE)] {
        let refusal = records(|r| {
            r.put_pod_tail(
                t::REFUSAL,
                &p::RefusalRec { status, code },
                b"internal detail",
            )
        });
        let (status, body) = exhausted_mint(MintStage::Upstream, 0, refusal.as_bytes());
        assert_eq!(status, 502);
        assert_eq!(body["error"]["code"], "mint_failed");
    }
    let refusal = records(|r| {
        r.put_pod_tail(
            t::REFUSAL,
            &p::RefusalRec {
                status: 503,
                code: unavailable,
            },
            b"internal detail",
        )
    });
    for (stage, upstream_status) in [
        (MintStage::Upstream, 503),
        (MintStage::Upstream, 200),
        (
            MintStage::FailedProvider("provider mint response was interrupted"),
            200,
        ),
    ] {
        let (status, body) = exhausted_mint(stage, upstream_status, refusal.as_bytes());
        assert_eq!(status, 502);
        assert_eq!(body["error"]["code"], "mint_failed");
    }
    let mut malformed = refusal.as_bytes().to_vec();
    malformed.push(1);
    for bytes in [&[][..], &[1, 2, 3][..], malformed.as_slice()] {
        let (status, body) = exhausted_mint(MintStage::Upstream, 0, bytes);
        assert_eq!(status, 502);
        assert_eq!(body["error"]["code"], "mint_failed");
    }
}
