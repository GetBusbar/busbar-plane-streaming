// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! The plane's own members (PV-7): a session's model is one of the members in the plane's own block
//! (`streams.models`), never a model of another plane's block; the plane claims only its own dialect
//! words (two realtime far-end words and the telephony caller word), never the model plane's; and a
//! door declines a member whose provider speaks the other realtime dialect before anything is dialled.

use super::*;
use crate::provider::{GEMINI_LIVE, OPENAI_REALTIME};
use crate::settings::read;
use busbar_plugin_abi::records::{Rec, Reply};

/// The telephony caller dialect: an ingress word the plane reads on its telephony door, never a
/// provider word, so the plane states it nowhere core reads provider words.
const TWILIO_MEDIA_STREAMS: &str = "twilio_media_streams";

/// `session.model` resolves in the section's own `models` only: a bag whose session names one of its
/// members opens, bare or wrapped, and the member the mint binds its ticket to is that member.
#[test]
fn the_session_model_resolves_in_streams_models_only() {
    for bag in [
        &br#"{"models":{"voice-eu":{"provider":"rt"}},"session":{"model":"voice-eu"}}"#[..],
        &br#"{"streams":{"models":{"voice-eu":{"provider":"rt","model":"gpt-realtime"}},
            "session":{"model":"voice-eu"}}}"#[..],
    ] {
        let read =
            read(bag).unwrap_or_else(|refused| panic!("a member of streams.models: {refused}"));
        assert_eq!(read.cfg.session.model.as_deref(), Some("voice-eu"));
    }
    // A section with no session model names no member and opens (the mint then has nothing to bind).
    assert!(read(br#"{"models":{"voice-eu":{"provider":"rt"}}}"#).is_ok());
}

/// A model present only in another plane's block (the model plane's `pools.models` lanes, or the
/// outer `models` a 1.6-dev wrapper carried) is not this plane's member: the bag is refused, naming
/// `streams.models`, and nothing is carried over (streaming is new in 1.6.0).
#[test]
fn a_model_present_only_under_pools_models_is_refused_naming_streams_models() {
    for bag in [
        &br#"{"streams":{"session":{"model":"voice-eu"}},
            "pools":{"models":{"voice-eu":{"provider":"openai"}}}}"#[..],
        &br#"{"streams":{"session":{"model":"voice-eu"}},
            "models":{"voice-eu":{"provider":"openai"}},"providers":{"openai":{}}}"#[..],
        &br#"{"session":{"model":"voice-eu"}}"#[..],
        &br#"{"models":null,"session":{"model":"voice-eu"}}"#[..],
        &br#"{"models":{"other":{"provider":"rt"}},"session":{"model":"voice-eu"}}"#[..],
    ] {
        let refused = read(bag).expect_err(&String::from_utf8_lossy(bag));
        assert!(
            refused.starts_with(
                "streams.session.model: `voice-eu` is not a member of `streams.models`"
            ),
            "{}: {refused}",
            String::from_utf8_lossy(bag)
        );
    }
}

/// The describe lists exactly two dialect words (D_DIALECT: the upstream dialects, each a word a
/// provider entry states as its `protocol`): the two realtime far-end words. The telephony caller
/// word is an ingress dialect, never dialled, so it is no provider word and core refuses an entry
/// stating it. The model plane's `openai` and `gemini` are not claimed, and every outbound
/// presentation row names a claimed far-end word.
#[test]
fn the_describe_lists_exactly_the_two_far_end_dialect_words() {
    assert_eq!(DIALECTS.as_slice(), [OPENAI_REALTIME, GEMINI_LIVE]);
    for word in [TWILIO_MEDIA_STREAMS, "openai", "gemini"] {
        assert!(
            !DIALECTS.contains(&word),
            "`{word}` is not a provider word of this plane"
        );
    }
    assert_eq!(
        [OPENAI_REALTIME, GEMINI_LIVE, TWILIO_MEDIA_STREAMS],
        ["openai_realtime", "gemini_live", "twilio_media_streams"]
    );
    let rows: Vec<&str> = DIALECT_AUTH.iter().map(|(word, _)| *word).collect();
    assert_eq!(rows, [OPENAI_REALTIME, GEMINI_LIVE]);
}

/// The OpenAI doors (the SDP offer, the sideband, the telephony and the plain realtime socket) decline
/// a member whose provider speaks Gemini Live, and the Gemini door one that speaks OpenAI Realtime:
/// one ATTEMPT decline and nothing dialled (no carrier, no method, no path). A member of the door's
/// own dialect is dialled, and the decline writes nothing for it.
#[test]
fn the_openai_doors_refuse_a_gemini_live_member_before_a_dial() {
    let declined = |door: Door, dialect: &str| {
        let mut out = Reply::new();
        let declined = decline_foreign(door, dialect, &mut out).expect("the records fit");
        let tags: Vec<u16> = Records::new(out.as_bytes())
            .filter_map(Result::ok)
            .map(|rec: Rec<'_>| rec.tag)
            .collect();
        (declined, tags, out)
    };
    let cases = [
        (Door::Sdp, GEMINI_LIVE),
        (Door::Sideband, GEMINI_LIVE),
        (Door::Twilio, GEMINI_LIVE),
        (Door::Realtime, GEMINI_LIVE),
        (Door::Gemini, OPENAI_REALTIME),
    ];
    for (door, foreign) in cases {
        let (was, tags, out) = declined(door, foreign);
        assert!(was, "{door:?} declines a {foreign} member");
        assert_eq!(tags, [t::ATTEMPT], "{door:?}: one decline, nothing dialled");
        let (attempt, _) = first::<p::AttemptRec>(out.as_bytes(), t::ATTEMPT).expect("ATTEMPT");
        assert_eq!(attempt.verdict, p::ATT_DECLINE, "{door:?}");
        let own = door
            .provider()
            .expect("a door that dials states its dialect");
        let (was, tags, _) = declined(door, own);
        assert!(
            !was && tags.is_empty(),
            "{door:?} dials its own {own} member"
        );
    }
}

#[test]
fn telephony_declines_live_before_dial_naming_both_audio_formats() {
    let mut out = Reply::new();
    assert!(decline_foreign(Door::Twilio, GEMINI_LIVE, &mut out).unwrap());
    let (_, reason) = first::<p::AttemptRec>(out.as_bytes(), t::ATTEMPT).unwrap();
    assert_eq!(
        reason,
        b"Twilio g711_ulaw/8000Hz/mono cannot be relayed to Gemini Live PCM16"
    );
}
