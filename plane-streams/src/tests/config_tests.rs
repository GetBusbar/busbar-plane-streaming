// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! Tests for `crates/busbar-plane-streams/src/config.rs`.

use super::*;

/// An empty `streams: {}` decodes to exactly [`StreamsCfg::default`]: the hand-written
/// `Default` and the serde field defaults agree, so an omitted section and an empty one are the
/// same posture.
#[test]
fn an_empty_section_decodes_to_the_default() {
    let empty: StreamsCfg = serde_json::from_str("{}").expect("an empty section parses");
    assert_eq!(empty, StreamsCfg::default());
    assert_eq!(empty.session_max_secs, None, "no ceiling unless configured");
}

/// A typo'd key is refused by the grammar itself, not by a later pass.
#[test]
fn an_unknown_key_is_refused() {
    let err = serde_json::from_str::<StreamsCfg>(r#"{"nonsense_key": 1}"#)
        .expect_err("an unknown key is refused");
    assert!(err.to_string().contains("nonsense_key"), "{err}");
}

/// An unknown key inside the locked session is refused with its settings path.
#[test]
fn an_unknown_key_inside_the_locked_session_is_refused_with_its_path() {
    for (blob, path) in [
        (
            r#"{"session":{"instruction":"be terse"}}"#,
            "streams.session.instruction",
        ),
        (
            r#"{"session":{"voice":{"id":"verse","speed":2}}}"#,
            "streams.session.voice.speed",
        ),
        (
            r#"{"session":{"turn_detection":{"type":"server_vad","silence_ms":300}}}"#,
            "streams.session.turn_detection.silence_ms",
        ),
    ] {
        let err = serde_json::from_str::<StreamsCfg>(blob).expect_err("refused");
        assert!(err.to_string().contains(path), "{blob}: {err}");
    }
    let ok: StreamsCfg =
        serde_json::from_str(r#"{"session":{"instructions":"be terse","voice":"verse"}}"#)
            .expect("every modelled key reads");
    assert_eq!(ok.session.instructions.as_deref(), Some("be terse"));
    let object: StreamsCfg = serde_json::from_str(r#"{"session":{"voice":{"id":"verse"}}}"#)
        .expect("a voice object can name its id");
    assert_eq!(
        object.session.voice.as_ref().map(|voice| voice.as_str()),
        Some("verse")
    );
    let disabled: StreamsCfg =
        serde_json::from_str(r#"{"session":{"voice":null}}"#).expect("voice may be null");
    assert!(disabled.session.voice.is_none());
}

/// The strict key lists name exactly the members the session object serializes: a field added
/// to [`SessionConfig`] or [`IrVad`] must be added to them (each literal below names every
/// field, so a new one fails to compile here first).
#[test]
fn the_strict_key_lists_are_the_session_objects_own_members() {
    use crate::codec::ir::config::Eagerness;
    use crate::codec::ir::config::MaxOutputTokens;
    use crate::codec::ir::media::AudioFormat;
    let keys = |v: serde_json::Value| -> Vec<String> {
        let mut k: Vec<String> = v.as_object().expect("object").keys().cloned().collect();
        k.sort();
        k
    };
    let sorted = |list: &[&str]| -> Vec<String> {
        let mut k: Vec<String> = list.iter().map(|s| (*s).to_string()).collect();
        k.sort();
        k
    };
    let full = SessionConfig {
        authored_vad: None,
        written: Vec::new(),
        model: None,
        modalities: vec!["audio".into()],
        instructions: Some("i".into()),
        voice: Some("v".into()),
        input_audio_format: Some(AudioFormat::Pcm16),
        output_audio_format: Some(AudioFormat::Pcm16),
        turn_detection: Some(None),
        tools: vec![crate::codec::ir::config::RawJson::from_value(
            &serde_json::json!({}),
        )],
        tool_choice: Some(crate::codec::ir::config::RawJson::from_value(
            &serde_json::json!("auto"),
        )),
        max_output_tokens: Some(MaxOutputTokens::Inf),
        context_window_tokens: Some(1),
        output_transcription: false,
    };
    assert_eq!(
        keys(serde_json::to_value(&full).expect("json")),
        sorted(SESSION_KEYS)
    );
    let server = IrVad::ServerVad {
        threshold: crate::codec::ir::config::default_threshold(),
        prefix_padding_ms: 1,
        silence_duration_ms: 1,
        create_response: true,
        interrupt_response: true,
        idle_timeout_ms: Some(30_000),
    };
    let semantic = IrVad::SemanticVad {
        eagerness: Eagerness::Auto,
        create_response: true,
        interrupt_response: true,
        idle_timeout_ms: Some(30_000),
    };
    for (vad, ty) in [(server, "server_vad"), (semantic, "semantic_vad")] {
        let (_, list) = VAD_KEYS.iter().find(|(t, _)| *t == ty).expect("listed");
        assert_eq!(
            keys(serde_json::to_value(&vad).expect("json")),
            sorted(list)
        );
    }
}

/// `server_vad` without a silence window locks the published 500 ms default.
#[test]
fn a_server_vad_naming_no_silence_window_locks_the_published_500ms() {
    let cfg: StreamsCfg = serde_json::from_str(
        r#"{"session":{"turn_detection":{"type":"server_vad","threshold":0.8}}}"#,
    )
    .expect("the section parses");
    let ga = cfg.session.ga_session();
    assert_eq!(
        ga.get("audio")
            .and_then(|a| a.pointer("/input/turn_detection/silence_duration_ms")),
        Some(&serde_json::json!(500)),
        "{ga:?}"
    );
}

/// Locked session modalities name exactly one of audio or text.
#[test]
fn the_locked_sessions_modalities_name_one_of_audio_or_text() {
    for blob in [
        r#"{"session":{"modalities":["audio","text"]}}"#,
        r#"{"session":{"modalities":["video"]}}"#,
        r#"{"session":{"modalities":["text","text"]}}"#,
    ] {
        let err = serde_json::from_str::<StreamsCfg>(blob).expect_err(blob);
        assert!(err.to_string().contains("session.modalities"), "{err}");
    }
    for blob in [
        r#"{"session":{"modalities":["audio"]}}"#,
        r#"{"session":{"modalities":["text"]}}"#,
        r#"{"session":{}}"#,
    ] {
        assert!(serde_json::from_str::<StreamsCfg>(blob).is_ok(), "{blob}");
    }
}

#[test]
fn audit_partial_session_keeps_default_vad_but_explicit_null_disables_it() {
    let cfg: StreamsCfg =
        serde_json::from_str(r#"{"session":{"instructions":"be brief"}}"#).unwrap();
    assert_eq!(
        cfg.session.turn_detection,
        StreamsCfg::default().session.turn_detection
    );
    let cfg: StreamsCfg = serde_json::from_str(r#"{"session":{"turn_detection":null}}"#).unwrap();
    assert_eq!(cfg.session.turn_detection, Some(None));
}

/// A provider-executed `mcp` tool runs at the provider, outside the plane's lock and meter: the
/// locked session refuses it at load, naming its index.
#[test]
fn a_provider_executed_mcp_tool_is_refused_at_load() {
    let err = serde_json::from_str::<StreamsCfg>(
        r#"{"session":{"tools":[{"type":"function","name":"f"},{"type":"mcp","server_label":"s","server_url":"https://example.invalid/mcp"}]}}"#,
    )
    .expect_err("a provider-executed mcp tool is refused");
    assert!(
        err.to_string().contains("streams.session.tools[1]"),
        "{err}"
    );
    serde_json::from_str::<StreamsCfg>(r#"{"session":{"tools":[{"type":"function","name":"f"}]}}"#)
        .expect("a function tool still loads");
}
