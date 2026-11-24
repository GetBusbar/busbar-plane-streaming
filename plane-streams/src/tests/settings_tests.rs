// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

use super::*;

/// An output cap at or above the context window is refused, naming both settings (the 1.5 grammar
/// test, over every shape the bag arrives in).
#[test]
fn an_output_cap_at_or_above_the_context_window_is_refused_naming_both_settings() {
    for (blob, words) in [
        (
            r#"{"max_output_tokens":4096,"context_window_tokens":4096}"#,
            "streams.max_output_tokens (4096) must be below streams.context_window_tokens (4096)",
        ),
        (
            r#"{"max_output_tokens":8192,"context_window_tokens":4096}"#,
            "streams.max_output_tokens (8192) must be below streams.context_window_tokens (4096)",
        ),
    ] {
        for bag in [
            blob.to_owned(),
            format!(r#"{{"streams":{blob},"models":{{}}}}"#),
        ] {
            let refused = read(bag.as_bytes()).expect_err(&bag);
            assert!(refused.contains(words), "{bag}: {refused}");
        }
    }
}

#[test]
fn a_written_session_requires_an_object_on_the_lifecycle_path() {
    for bag in [
        br#"{"session":[]}"#.as_slice(),
        br#"{"streams":{"session":[]}}"#.as_slice(),
    ] {
        assert!(read(bag).unwrap_err().contains("streams.session"));
    }
}

/// An empty bag, `{}` and a null or empty wrapped section load the defaults, with the section's
/// two ceilings applied to the locked session.
#[test]
fn the_default_bags_load_the_default_section() {
    for blob in [
        &b""[..],
        &b"{}"[..],
        &br#"{"streams":{}}"#[..],
        &br#"{"streams":null}"#[..],
        &br#"{"public_url":"https://gw.example"}"#[..],
        &br#"{"public_url":null}"#[..],
    ] {
        let read = read(blob).expect("the defaults load");
        assert_eq!(
            (read.cfg.max_output_tokens, read.cfg.context_window_tokens),
            (4096, 32_768)
        );
        let locked = crate::plane::with_ceilings(read.cfg.session.clone(), &read.cfg);
        assert_eq!(
            locked.ga_session()["truncation"]["token_limits"]["post_instructions"],
            28_672
        );
    }
}

/// Core's `public_url` is core's: the operator's bag never carries it into the section, and a bag
/// holding only it is canonical already (nothing to write back).
#[test]
fn the_public_url_is_core_s_and_a_canonical_bag_writes_nothing_back() {
    let read = read(br#"{"public_url":"https://gw.example","session_max_secs":600}"#).unwrap();
    assert_eq!(read.canonical, None);
    assert_eq!(read.media, None);
    assert_eq!(
        read.cfg.session_max_secs.map(std::num::NonZeroU32::get),
        Some(600)
    );
}

/// The 1.5 wrapper is lifted, and handed back as the bare section.
#[test]
fn the_wrapped_section_is_lifted_and_handed_back_canonical() {
    let old = br#"{"streams":{"models":{"realtime":{"provider":"rt"}},"session":{"model":"realtime","voice":"alloy"}},
        "models":{"lane":{"provider":"openai"}},"providers":{"openai":{}}}"#;
    let read = read(old).unwrap();
    let canonical = read.canonical.expect("an older shape is converted");
    let again = super::read(canonical.as_bytes()).unwrap();
    assert_eq!(again.canonical, None, "canonical is a fixed point");
    assert_eq!(again.cfg, read.cfg);
    assert_eq!(
        read.selection.default_entry(crate::door::Door::Mint),
        Some("realtime")
    );
    assert!(!canonical.contains("providers"), "{canonical}");
}

#[test]
fn a_converted_bag_preserves_the_public_url_at_its_canonical_path() {
    for (bag, url) in [
        (
            r#"{"streams":{"public_url":"https://gw.example"}}"#,
            r#""https://gw.example""#,
        ),
        (
            r#"{"streams":null,"public_url":"https://gw.example"}"#,
            r#""https://gw.example""#,
        ),
        (
            r#"{"streams":{"public_url":null},"public_url":null}"#,
            "null",
        ),
        (r#"{"streams":{"public_url":null}}"#, "null"),
        (
            r#"{"media":{"listen":"203.0.113.5:4000"},"public_url":null}"#,
            "null",
        ),
    ] {
        let canonical = read(bag.as_bytes()).unwrap().canonical.expect("converted");
        assert_eq!(canonical, format!(r#"{{"public_url":{url}}}"#), "{bag}");
        assert!(read(canonical.as_bytes()).unwrap().canonical.is_none());
    }
}

#[test]
fn public_url_copies_are_validated_independently_and_must_agree() {
    for (bag, message) in [
        (
            r#"{"streams":{"public_url":3},"public_url":"https://gw.example"}"#,
            "`streams.public_url` must be a string or null",
        ),
        (
            r#"{"streams":{"public_url":"https://gw.example"},"public_url":[]}"#,
            "`public_url` must be a string or null",
        ),
        (
            r#"{"streams":{"public_url":"https://gw.example"},"public_url":null}"#,
            "`streams.public_url` conflicts with `public_url`",
        ),
    ] {
        let error = read(bag.as_bytes()).expect_err(bag);
        assert!(error.contains(message), "{error}");
    }
}

/// The media listener leaves the bag for core's route config.
#[test]
fn the_media_listener_leaves_the_bag_for_core() {
    let read = read(br#"{"media":{"listen":"203.0.113.5:4000"}}"#).unwrap();
    assert_eq!(
        read.media,
        Some(MediaCfg {
            listen: "203.0.113.5:4000".to_owned()
        })
    );
    let canonical = read.canonical.expect("converted");
    assert!(!canonical.contains("media"), "{canonical}");
}

/// The section's own `models` (its members at MEMBER_PATH, core's to read) stays in the bag as the
/// operator wrote it: a canonical bag holding them converts nothing, and the session reads as written.
#[test]
fn the_sections_members_are_core_s_and_stay_in_the_bag() {
    let read =
        read(br#"{"models":{"realtime":{"provider":"openai"}},"session":{"model":"realtime"}}"#)
            .expect("a section holding its members opens");
    assert_eq!(read.canonical, None);
    assert_eq!(
        read.selection.default_entry(crate::door::Door::Mint),
        Some("realtime")
    );
    // Converted for its media listener, the section keeps its members in the bag handed back.
    let read = super::read(
        br#"{"models":{"realtime":{"provider":"openai"}},"media":{"listen":"203.0.113.5:4000"}}"#,
    )
    .expect("converted");
    let canonical = read.canonical.expect("the media listener is converted");
    assert!(canonical.contains(r#""models""#), "{canonical}");
    assert!(!canonical.contains("media"), "{canonical}");
}

/// A section the plane does not own without the plane's own is refused, and so is a bag that is no
/// object, and an unknown key is refused with the grammar's words.
#[test]
fn a_bag_that_is_no_section_is_refused() {
    assert!(read(br#"{"providers":{}}"#).is_err());
    assert!(read(b"[]").is_err());
    assert!(read(br#"{"nonsense":1}"#).is_err());
}

/// The describe-time schema and the reader agree on representative bags: every shape the schema
/// admits the reader takes (the canonical section, core's `public_url`, the 1.5 wrapper), and the
/// ones the schema refuses the reader refuses.
#[test]
fn the_schema_and_the_reader_agree() {
    let schema: serde_json::Value =
        serde_json::from_str(include_str!("../settings.schema.json")).expect("schema JSON");
    let validator = jsonschema::validator_for(&schema).expect("a valid settings schema");
    for (bag, accepted) in [
        (r#"{}"#, true),
        (r#"{"public_url":"https://gw.example"}"#, true),
        (r#"{"public_url":null,"session_max_secs":600}"#, true),
        (
            r#"{"models":{"realtime":{"provider":"rt"}},"session":{"model":"realtime","voice":"alloy"}}"#,
            true,
        ),
        (
            r#"{"streams":{"session":{}},"models":{},"providers":{}}"#,
            true,
        ),
        (r#"{"streams":null}"#, true),
        (r#"{"streams":{"public_url":"https://gw.example"}}"#, true),
        (r#"{"streams":{"public_url":null}}"#, true),
        (r#"{"streams":{"public_url":3}}"#, false),
        (r#"{"media":{"listen":"203.0.113.5:4000"}}"#, true),
        // The section's member map is core's: a map (or null) of any members, never a scalar.
        (
            r#"{"models":{"realtime":{"provider":"openai"}},"session":{"model":"realtime"}}"#,
            true,
        ),
        (r#"{"models":null}"#, true),
        (r#"{"doors":{},"session":{"model":"voice"}}"#, false),
        (r#"{"doors":{},"session":{"voice":"marin"}}"#, false),
        (r#"{"doors":{},"session":{"voice":{"id":"Puck"}}}"#, false),
        (
            r#"{"doors":{},"session":{"voice":{"gemini_live":"Puck"}}}"#,
            true,
        ),
        (r#"{"models":5}"#, false),
        (r#"{"session_max_secs":0}"#, false),
        // The operator may shorten the plane's stated ceiling, never lift it past it.
        (r#"{"session_max_secs":3600}"#, true),
        (r#"{"session_max_secs":3601}"#, false),
        // The translated session's bounds are operator settings with stated defaults.
        (r#"{"bridge":{"calls":8,"configure_secs":2}}"#, true),
        (r#"{"bridge":{"calls":0}}"#, false),
        (r#"{"bridge":{"configure_secs":0}}"#, false),
        (r#"{"bridge":{"queue":1}}"#, false),
        (r#"{"nonsense":1}"#, false),
        (r#"{"public_url":5}"#, false),
        (r#"{"max_output_tokens":"many"}"#, false),
    ] {
        let value: serde_json::Value = serde_json::from_str(bag).unwrap();
        assert_eq!(validator.is_valid(&value), accepted, "schema: {bag}");
        if accepted {
            assert!(read(bag.as_bytes()).is_ok(), "reader: {bag}");
        } else {
            assert!(read(bag.as_bytes()).is_err(), "reader: {bag}");
        }
    }
}

const EXAMPLE: &[u8] = include_bytes!("../../tests/fixtures/streams-model-selection.json");

#[test]
fn example_selects_its_own_members_and_far_voices() {
    use crate::door::Door;
    let read = read(EXAMPLE).expect("P2 example");
    let schema: serde_json::Value =
        serde_json::from_str(include_str!("../settings.schema.json")).unwrap();
    assert!(jsonschema::validator_for(&schema)
        .unwrap()
        .is_valid(&serde_json::from_slice(EXAMPLE).unwrap()));
    for (door, entry, voice) in [
        (Door::Realtime, "gpt-realtime-2", "marin"),
        (Door::Twilio, "gpt-realtime-2", "marin"),
        (Door::Gemini, "gemini-live", "Puck"),
        (Door::Mint, "gpt-realtime-2", "marin"),
        (Door::Sdp, "gpt-realtime-2", "marin"),
        (Door::Sideband, "gpt-realtime-2", "marin"),
    ] {
        assert_eq!(read.selection.default_entry(door), Some(entry));
        assert_eq!(read.selection.voice(door), Some(voice));
    }
    for name in [
        "gemini-live",
        "gemini-live-2.5-flash",
        "models/gemini-live-2.5-flash",
    ] {
        assert_eq!(
            read.selection.resolve(Door::Gemini, name),
            Some("gemini-live")
        );
    }
    assert!(read.selection.resolve(Door::Realtime, "missing").is_none());
}

#[test]
fn defaults_and_aliases_are_checked_at_load() {
    for bag in [
        r#"{"doors":{"other":"a"}}"#,
        r#"{"doors":{"realtime":"missing"}}"#,
        r#"{"doors":{"sdp":"a"},"models":{"a":{"provider":"p","protocol":"gemini_live"}}}"#,
        r#"{"models":{"a":{"provider":"p","upstream_model":"m"},"b":{"provider":"p","upstream_model":"m"}}}"#,
        r#"{"models":{"a":{"provider":"p","upstream_model":"b"},"b":{"provider":"q"}}}"#,
        r#"{"models":{"a":{"provider":"p","protocol":"gemini_live","upstream_model":"models/m"},"b":{"provider":"q","protocol":"gemini_live","upstream_model":"m"}}}"#,
        r#"{"doors":{"gemini":"a"},"models":{"a":{"provider":"p"}},"session":{"voice":{"openai_realtime":"marin"}}}"#,
    ] {
        assert!(read(bag.as_bytes()).is_err(), "{bag}");
    }
    assert!(read(br#"{"models":{"a":{"provider":"p","protocol":"gemini_live","upstream_model":"m"},"b":{"provider":"q","protocol":"openai_realtime","upstream_model":"m"}}}"#).is_ok());
}

#[test]
fn legacy_media_requires_an_object_or_null() {
    for wrong in [
        r#"{"media":[]}"#,
        r#"{"streams":{"media":["127.0.0.1:4000"]}}"#,
    ] {
        assert!(read(wrong.as_bytes()).unwrap_err().contains("media"));
    }
}
