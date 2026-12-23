// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

use super::*;

/// An output cap at or above the context window is refused, naming both settings.
#[test]
fn an_output_cap_at_or_above_the_context_window_is_refused_naming_both_settings() {
    for (bag, words) in [
        (
            r#"{"max_output_tokens":4096,"context_window_tokens":4096}"#,
            "streams.max_output_tokens (4096) must be below streams.context_window_tokens (4096)",
        ),
        (
            r#"{"max_output_tokens":8192,"context_window_tokens":4096}"#,
            "streams.max_output_tokens (8192) must be below streams.context_window_tokens (4096)",
        ),
    ] {
        let refused = read(bag.as_bytes()).expect_err(bag);
        assert!(refused.contains(words), "{bag}: {refused}");
    }
}

#[test]
fn a_written_session_requires_an_object_on_the_lifecycle_path() {
    assert!(read(br#"{"session":[]}"#)
        .unwrap_err()
        .contains("streams.session"));
}

/// An empty bag and `{}` load the defaults, with the section's two ceilings applied to the locked
/// session.
#[test]
fn the_default_bags_load_the_default_section() {
    for blob in [
        &b""[..],
        &b"{}"[..],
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

/// Core's `public_url` is core's: the operator's bag never carries it into the section.
#[test]
fn the_public_url_is_core_s_and_never_reaches_the_section() {
    let read = read(br#"{"public_url":"https://gw.example","session_max_secs":600}"#).unwrap();
    assert_eq!(
        read.cfg.session_max_secs.map(std::num::NonZeroU32::get),
        Some(600)
    );
}

/// The section's own `models` (its members at MEMBER_PATH, core's to read) stays in the bag as the
/// operator wrote it, and the session reads as written.
#[test]
fn the_sections_members_are_core_s_and_stay_in_the_bag() {
    let read =
        read(br#"{"models":{"realtime":{"provider":"openai"}},"session":{"model":"realtime"}}"#)
            .expect("a section holding its members opens");
    assert_eq!(
        read.selection.default_entry(crate::door::Door::Mint),
        Some("realtime")
    );
}

/// A key the section does not own is refused (a `streams` wrapper, a `providers` section, a `media`
/// listener among them), and so is a bag that is no object.
#[test]
fn a_bag_that_is_no_section_is_refused() {
    assert!(read(br#"{"providers":{}}"#).is_err());
    assert!(read(br#"{"streams":{}}"#).is_err());
    assert!(read(br#"{"media":{"listen":"203.0.113.5:4000"}}"#).is_err());
    assert!(read(b"[]").is_err());
    assert!(read(br#"{"nonsense":1}"#).is_err());
}

/// The describe-time schema and the reader agree on representative bags: every shape the schema
/// admits the reader takes (the section, core's `public_url`), and the ones the schema refuses the
/// reader refuses.
#[test]
fn the_schema_and_the_reader_agree() {
    let schema: serde_json::Value =
        serde_json::from_str(include_str!("../settings.schema.json")).expect("schema JSON");
    let validator = jsonschema::validator_for(&schema).expect("a valid settings schema");
    for (bag, accepted) in [
        (r#"{}"#, true),
        (r#"{"streams":{}}"#, false),
        (r#"{"streams":null,"providers":{}}"#, false),
        (r#"{"providers":{}}"#, false),
        (
            r#"{"models":{"realtime-main":{"provider":"openai"}},"doors":{"realtime":"realtime-main"}}"#,
            true,
        ),
        (
            r#"{"doors":{"openai-realtime":{"default":"realtime-main"}}}"#,
            false,
        ),
        (r#"{"public_url":"https://gw.example"}"#, true),
        (r#"{"public_url":null,"session_max_secs":600}"#, true),
        (
            r#"{"models":{"realtime":{"provider":"rt"}},"session":{"model":"realtime","voice":"alloy"}}"#,
            true,
        ),
        // The section's member map is core's: a map (or null) of any members, never a scalar.
        (
            r#"{"models":{"realtime":{"provider":"openai"}},"session":{"model":"realtime"}}"#,
            true,
        ),
        (r#"{"models":null}"#, true),
        (
            r#"{"models":{"m":{"provider":"p","upstream_model":"m-1","default_max_tokens":64,"reasoning":true,"prompt_caching":false}}}"#,
            true,
        ),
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
        // The 1.5 section `media` listener moved to core route config; the schema refuses it as the reader does.
        (r#"{"media":{"listen":"203.0.113.5:4000"}}"#, false),
        (r#"{"media":null}"#, false),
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
        assert_eq!(
            read.selection.voice(door).map(|held| held.as_str()),
            Some(voice)
        );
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
fn the_member_schema_owns_the_plane_s_member_keys() {
    let schema: serde_json::Value =
        serde_json::from_str(include_str!("../settings.schema.json")).expect("schema JSON");
    assert_eq!(
        schema["$defs"]["section"]["properties"]["models"]["anyOf"][0]["additionalProperties"]
            ["$ref"],
        "#/$defs/member"
    );
    let member = &schema["$defs"]["member"];
    assert!(
        member.get("type").is_none(),
        "a member's value is not constrained"
    );
    let properties = member["properties"].as_object().expect("the member keys");
    let mut owned: Vec<&str> = properties.keys().map(String::as_str).collect();
    owned.sort_unstable();
    assert_eq!(
        owned,
        [
            "default_max_tokens",
            "prompt_caching",
            "reasoning",
            "upstream_model"
        ]
    );
    let roles: Vec<(&str, &serde_json::Value)> = properties
        .iter()
        .filter_map(|(key, property)| {
            property
                .get("x-busbar-role")
                .map(|role| (key.as_str(), role))
        })
        .collect();
    assert_eq!(
        roles,
        [("upstream_model", &serde_json::json!("upstream-name"))]
    );
    // Owning is not judging: a value the plane's read judges still passes the schema, as before.
    let validator = jsonschema::validator_for(&schema).expect("a valid settings schema");
    for bag in [
        r#"{"models":{"m":{"provider":"p","default_max_tokens":"many","reasoning":"yes"}}}"#,
        r#"{"models":{"m":5}}"#,
    ] {
        let value: serde_json::Value = serde_json::from_str(bag).unwrap();
        assert!(validator.is_valid(&value), "{bag}");
    }
}

/// A Live caller bridged to an OpenAI Realtime member is held to the member's own lock rules: a
/// written turn detection the native Realtime door refuses is refused before the dial, never sent to
/// the member to fail there after the session fee is owed.
#[test]
fn a_live_caller_on_a_realtime_member_is_refused_a_lock_the_member_refuses() {
    use crate::codec::ir::config::SessionConfig;
    use crate::door::Door;
    let raw = r#"{"turn_detection":{"type":"server_vad","threshold":1.5}}"#;
    let lock: SessionConfig = serde_json::from_str(raw).expect("a lock");
    assert!(lock.validate_gemini().is_ok(), "the Live door admits it");
    assert!(
        lock.validate_openai().is_err(),
        "a Realtime member refuses it"
    );
    let mut bridged = lock;
    assert!(
        crate::dialect::project_lock(&mut bridged, Door::Gemini, Door::Realtime).is_err(),
        "the Live caller's lock is refused before its Realtime member is dialled"
    );
    let ok = r#"{"turn_detection":{"type":"server_vad","threshold":0.5}}"#;
    let mut admissible: SessionConfig = serde_json::from_str(ok).expect("a lock");
    assert!(crate::dialect::project_lock(&mut admissible, Door::Gemini, Door::Realtime).is_ok());
}

/// A lock every OpenAI Realtime session would be refused is refused at load, where a door reaches
/// such a member.
#[test]
fn a_lock_a_reachable_realtime_member_refuses_is_refused_at_load() {
    let bag = |door: &str, protocol: &str, vad: &str| {
        format!(
            r#"{{"doors":{{"{door}":"a"}},"models":{{"a":{{"provider":"p","protocol":"{protocol}"}}}},"session":{{"turn_detection":{{"type":"server_vad",{vad}}}}}}}"#
        )
    };
    for vad in [r#""threshold":5"#, r#""idle_timeout_ms":1000"#] {
        for door in ["realtime", "gemini"] {
            let bag = bag(door, "openai_realtime", vad);
            assert!(read(bag.as_bytes()).is_err(), "{bag}");
        }
        let live = bag("gemini", "gemini_live", vad);
        assert!(read(live.as_bytes()).is_ok(), "{live}");
    }
}
