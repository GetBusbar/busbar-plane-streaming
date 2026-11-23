// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

use super::*;

#[test]
fn audit_ga_limits_and_semantic_default() {
    for (input, expected) in [(0, 1), (8000, 4096), (17, 17)] {
        let cfg = SessionConfig {
            max_output_tokens: Some(MaxOutputTokens::Limit(input)),
            ..Default::default()
        };
        assert_eq!(cfg.ga_session()["max_output_tokens"], expected);
    }
    let vad: IrVad = serde_json::from_str(r#"{"type":"semantic_vad"}"#).unwrap();
    assert_eq!(
        vad,
        IrVad::SemanticVad {
            eagerness: Eagerness::Auto,
            create_response: true,
            interrupt_response: true,
            idle_timeout_ms: None,
        }
    );
}

#[test]
fn a_voice_is_a_bare_name_or_an_id_object() {
    let named: SessionConfig = serde_json::from_str(r#"{"voice":"marin"}"#).unwrap();
    let object: SessionConfig = serde_json::from_str(r#"{"voice":{"id":"voice_123"}}"#).unwrap();
    assert_eq!(named.voice.as_deref(), Some("marin"));
    assert_eq!(object.voice.as_deref(), Some("voice_123"));
}

#[test]
fn semantic_vad_carries_create_response_interrupt_response_and_idle_timeout() {
    let vad: IrVad = serde_json::from_str(
        r#"{"type":"semantic_vad","eagerness":"high","create_response":false,"interrupt_response":false,"idle_timeout_ms":5000}"#,
    )
    .unwrap();
    assert_eq!(
        vad,
        IrVad::SemanticVad {
            eagerness: Eagerness::High,
            create_response: false,
            interrupt_response: false,
            idle_timeout_ms: Some(5000),
        }
    );
    let server: IrVad =
        serde_json::from_str(r#"{"type":"server_vad","idle_timeout_ms":9000}"#).unwrap();
    assert!(matches!(
        server,
        IrVad::ServerVad {
            idle_timeout_ms: Some(9000),
            ..
        }
    ));
}

#[test]
fn g711_alaw_is_a_negotiable_telephony_format() {
    assert_eq!(
        AudioFormat::from_wire("g711_alaw"),
        Some(AudioFormat::G711Alaw)
    );
    assert!(AudioFormat::G711Alaw.session_negotiable());
    assert_eq!(AudioFormat::G711Alaw.bytes_per_ms(), 8);
    assert_eq!(
        AudioFormat::G711Alaw.ga_format(),
        serde_json::json!({ "type": "audio/pcma" })
    );
}

#[test]
fn semantic_interrupt_response_is_told_to_gemini() {
    for (interrupt, handling) in [
        (true, "START_OF_ACTIVITY_INTERRUPTS"),
        (false, "NO_INTERRUPTION"),
    ] {
        let cfg = SessionConfig {
            turn_detection: Some(Some(IrVad::SemanticVad {
                eagerness: Eagerness::Auto,
                create_response: true,
                interrupt_response: interrupt,
                idle_timeout_ms: None,
            })),
            ..SessionConfig::default()
        };
        let setup = setup_from_session_config(&cfg);
        assert_eq!(
            setup["setup"]["realtimeInputConfig"]["activityHandling"],
            handling
        );
    }
}

#[test]
fn the_vad_knobs_gemini_cannot_carry_are_named() {
    let server = |threshold, create_response, idle_timeout_ms| SessionConfig {
        turn_detection: Some(Some(IrVad::ServerVad {
            threshold,
            prefix_padding_ms: 300,
            silence_duration_ms: 500,
            create_response,
            interrupt_response: true,
            idle_timeout_ms,
        })),
        ..SessionConfig::default()
    };
    assert!(gemini_dropped_vad(&server(default_threshold(), true, None)).is_empty());
    assert_eq!(
        gemini_dropped_vad(&server(0.9, false, Some(1000))),
        ["threshold", "create_response", "idle_timeout_ms"]
    );
    let semantic = SessionConfig {
        turn_detection: Some(Some(IrVad::SemanticVad {
            eagerness: Eagerness::High,
            create_response: false,
            interrupt_response: true,
            idle_timeout_ms: None,
        })),
        ..SessionConfig::default()
    };
    assert_eq!(
        gemini_dropped_vad(&semantic),
        ["eagerness", "create_response"]
    );
}

#[test]
fn the_gemini_drop_is_declared_and_audited_under_the_seam_action() {
    use crate::reply;
    assert_eq!(
        reply::REQUEST_UNREPRESENTABLE_ACTION,
        "streams.request_unrepresentable"
    );
    assert_eq!(reply::GEMINI_EGRESS, "gemini_live");
    assert!(reply::ERRORS.contains(&reply::FIELD_DROPPED));
    assert!(include_str!("../../../../docs/diagnostics.json")
        .contains(&format!("\"number\": {}", reply::FIELD_DROPPED)));
}

#[test]
fn every_declared_diagnostic_has_its_documented_entry() {
    use crate::reply;
    let docs: serde_json::Value =
        serde_json::from_str(include_str!("../../../../docs/diagnostics.json")).unwrap();
    let documented: Vec<u64> = docs
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["number"].as_u64().unwrap())
        .collect();
    for code in [
        reply::BRIDGE_UNAVAILABLE,
        reply::BACKEND_SESSION_LIMIT,
        reply::SESSION_END_RENDERED,
        reply::BRIDGE_OVERFLOW,
    ] {
        assert!(reply::ERRORS.contains(&code), "{code} is declared");
    }
    for code in reply::ERRORS {
        assert!(
            documented.contains(&u64::from(*code)),
            "{code} is documented"
        );
    }
    assert_eq!(documented.len(), reply::ERRORS.len(), "no undeclared entry");
}

#[test]
fn seam_gemini_reports_explicit_defaults_but_never_implicit_defaults() {
    let explicit: crate::config::StreamsCfg = serde_json::from_str(
        r#"{"session":{"turn_detection":{"type":"server_vad","threshold":0.5,"create_response":true}}}"#
    ).unwrap();
    assert_eq!(
        gemini_dropped_vad(&explicit.session),
        ["threshold", "create_response"]
    );
    let implicit: crate::config::StreamsCfg = serde_json::from_str(r#"{"session":{}}"#).unwrap();
    assert_eq!(gemini_dropped_vad(&implicit.session), Vec::<&str>::new());
}
