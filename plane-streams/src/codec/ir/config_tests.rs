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
fn a_voice_keeps_its_name_or_custom_shape() {
    use serde_json::json;

    for wire in [json!("voice_123"), json!({"id": "voice_123"})] {
        let cfg: SessionConfig = serde_json::from_value(json!({"voice": wire})).unwrap();
        assert_eq!(cfg.voice.as_ref().map(Voice::as_str), Some("voice_123"));
        assert_eq!(serde_json::to_value(&cfg).unwrap()["voice"], wire);
        assert_eq!(cfg.ga_session()["audio"]["output"]["voice"], wire);
        let setup = setup_from_session_config(&cfg);
        let speech = &setup["setup"]["generationConfig"]["speechConfig"];
        let expected = if wire.is_object() {
            json!({"voice":"voice_123"})
        } else {
            json!({"prebuiltVoiceConfig":{"voiceName":"voice_123"}})
        };
        assert_eq!(speech["voiceConfig"], expected);
        let caller = br#"{"setup":{"generation_config":{"speech_config":{"language_code":"en-US","multi_speaker_voice_config":{},"voice_config":{"voice":"other","prebuilt_voice_config":{"voice_name":"other"}}}}}}"#;
        let merged = crate::splice::splice(caller, &gemini_configure_rule(&cfg)).unwrap();
        let value: serde_json::Value = serde_json::from_slice(&merged).unwrap();
        let generation = value["setup"]
            .get("generationConfig")
            .or_else(|| value["setup"].get("generation_config"))
            .unwrap();
        let speech = generation
            .get("speechConfig")
            .or_else(|| generation.get("speech_config"))
            .unwrap();
        assert_eq!(
            speech
                .get("voiceConfig")
                .or_else(|| speech.get("voice_config")),
            Some(&expected)
        );
        assert!(
            speech.get("multiSpeakerVoiceConfig").is_none()
                && speech.get("multi_speaker_voice_config").is_none()
        );
        assert_eq!(speech["language_code"], "en-US");
    }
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
fn openai_vad_checks_only_the_provider_supported_ranges() {
    use serde_json::json;

    for (threshold, timeout, field) in [
        (0.0, 5000, None),
        (1.0, 30000, None),
        (-0.01, 5000, Some("threshold")),
        (1.01, 30000, Some("threshold")),
        (0.5, 4999, Some("idle_timeout_ms")),
        (0.5, 30001, Some("idle_timeout_ms")),
    ] {
        let cfg: SessionConfig = serde_json::from_value(json!({
            "turn_detection": {
                "type": "server_vad",
                "threshold": threshold,
                "idle_timeout_ms": timeout,
                "prefix_padding_ms": 0,
                "silence_duration_ms": u32::MAX
            }
        }))
        .unwrap();
        match field {
            Some(field) => assert!(cfg.validate_openai().unwrap_err().contains(field)),
            None => assert!(cfg.validate_openai().is_ok()),
        }
    }
}

#[test]
fn semantic_vad_timeout_stays_in_the_ir_but_is_unsupported_by_openai() {
    let input = serde_json::json!({
        "turn_detection": {"type": "semantic_vad", "idle_timeout_ms": 5000}
    });
    let cfg: SessionConfig = serde_json::from_value(input).unwrap();
    assert!(cfg
        .validate_openai()
        .unwrap_err()
        .contains("requires server_vad"));
    assert_eq!(
        serde_json::to_value(&cfg).unwrap()["turn_detection"]["idle_timeout_ms"],
        5000
    );
    let ga = cfg.ga_session();
    let vad = &ga["audio"]["input"]["turn_detection"];
    assert_eq!(vad["type"], "semantic_vad");
    assert!(vad.get("idle_timeout_ms").is_none());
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
        gemini_dropped_vad(&server("0.9".parse().unwrap(), false, Some(1000))),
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

/// Each knob a Live member cannot take is audited once per session as the caller's request loss.
#[test]
fn a_dropped_vad_knob_is_audited_once_on_the_session() {
    use crate::door::Door;
    use busbar_plugin_sdk::records::Records;
    let locked = SessionConfig {
        turn_detection: Some(Some(IrVad::ServerVad {
            threshold: "0.9".parse().unwrap(),
            prefix_padding_ms: 300,
            silence_duration_ms: 500,
            create_response: false,
            interrupt_response: true,
            idle_timeout_ms: Some(1000),
        })),
        ..SessionConfig::default()
    };
    let mut drops = crate::ir::seam::Drops::default();
    let mut noted = || {
        let mut out = busbar_plugin_sdk::typed::plane::Staged::new();
        assert!(crate::dialect::note_locked(
            Door::Gemini,
            crate::provider::GEMINI_LIVE,
            &locked,
            &locked,
            &mut drops,
            &mut out,
        )
        .is_ok());
        Records::new(out.as_bytes())
            .map(|rec| String::from_utf8_lossy(rec.expect("a record").body).into_owned())
            .collect::<Vec<_>>()
    };
    let rows = noted();
    assert_eq!(rows.len(), 3, "{rows:?}");
    for (row, path) in rows
        .iter()
        .zip(["threshold", "create_response", "idle_timeout_ms"])
    {
        assert!(
            row.contains(&format!(
                "streams.request_unrepresentable{path} on gemini_live"
            )),
            "{row:?}"
        );
    }
    assert!(noted().is_empty(), "each is said once");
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

/// Every documented diagnostic names this plugin, and its code is `BUSBAR-<plugin>-<number>`.
#[test]
fn every_documented_diagnostic_names_this_plugin_in_its_code() {
    let docs: serde_json::Value =
        serde_json::from_str(include_str!("../../../../docs/diagnostics.json")).unwrap();
    for entry in docs.as_array().unwrap() {
        let number = entry["number"].as_u64().unwrap();
        assert_eq!(entry["plugin"], env!("CARGO_PKG_NAME"), "{number}");
        assert_eq!(
            entry["code"].as_str(),
            Some(format!("BUSBAR-{}-{number}", env!("CARGO_PKG_NAME")).as_str()),
            "{number}"
        );
    }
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

#[test]
fn gemini_checks_its_signed_vad_durations_at_admission() {
    for key in ["prefix_padding_ms", "silence_duration_ms"] {
        let cfg = |n| {
            serde_json::from_value::<SessionConfig>(serde_json::json!({
                "turn_detection":{"type":"server_vad",(key):n}
            }))
            .unwrap()
        };
        let limit = i32::MAX as u32;
        let valid = cfg(limit);
        assert!(valid.validate_gemini().is_ok());
        let field = if key == "prefix_padding_ms" {
            "prefixPaddingMs"
        } else {
            "silenceDurationMs"
        };
        assert_eq!(
            setup_from_session_config(&valid)["setup"]["realtimeInputConfig"]
                ["automaticActivityDetection"][field],
            limit
        );
        let invalid = cfg(limit + 1);
        assert!(invalid.validate_gemini().unwrap_err().contains(key));
        assert!(invalid.validate_openai().is_ok());
    }
}

#[test]
fn locked_vad_thresholds_survive_settings_mint_and_projection() {
    for (raw, equivalent, different) in [
        ("0.99999999", "99999999e-8", "1.0"),
        ("0.50000000000000000001", "50000000000000000001e-20", "0.5"),
        ("0.000000001", "1e-9", "0"),
        ("0.25", "25e-2", "-0.25"),
    ] {
        let settings = format!(
            r#"{{"session":{{"turn_detection":{{"type":"server_vad","threshold":{raw}}}}}}}"#
        );
        let session = crate::settings::read(settings.as_bytes())
            .unwrap()
            .cfg
            .session;
        assert!(session.validate_openai().is_ok());
        let value = session.ga_session();
        let held = value["audio"]["input"]["turn_detection"]["threshold"]
            .as_number()
            .unwrap();
        assert!(Decimal::equivalent(held, &raw.parse().unwrap()));
        let request = |n| {
            format!(
                r#"{{"session":{{"audio":{{"input":{{"turn_detection":{{"threshold":{n}}}}}}}}}}}"#
            )
        };
        for n in [raw, equivalent] {
            assert!(
                crate::reply::mint_ttl(request(n).as_bytes(), &session).is_ok(),
                "{n}"
            );
        }
        assert!(
            crate::reply::mint_ttl(request(different).as_bytes(), &session).is_err(),
            "{different}"
        );
    }
    for outside in ["1.00000000000000000001", "-1e-999"] {
        let raw = format!(r#"{{"turn_detection":{{"type":"server_vad","threshold":{outside}}}}}"#);
        let cfg: SessionConfig = serde_json::from_str(&raw).unwrap();
        assert!(cfg.validate_openai().unwrap_err().contains("threshold"));
    }
}

#[test]
fn gemini_caps_fit_a_signed_wire_integer() {
    for (limit, valid) in [(i32::MAX as u32, true), (i32::MAX as u32 + 1, false)] {
        let cfg = SessionConfig {
            max_output_tokens: Some(MaxOutputTokens::Limit(limit)),
            ..Default::default()
        };
        assert_eq!(cfg.validate_gemini().is_ok(), valid);
    }
}

/// `streams.session.tools` is one list every door shares: its functions, written in either
/// provider's shape, reach each provider in that provider's own shape; any other tool is carried
/// verbatim.
#[test]
fn locked_function_tools_reach_each_provider_in_its_own_shape() {
    let parameters = serde_json::json!({"type":"object","properties":{"city":{"type":"string"}}});
    let realtime = serde_json::json!({"type":"function","name":"lookup","description":"d","parameters":parameters});
    let live = serde_json::json!({"functionDeclarations":[{"name":"lookup","description":"d","parameters":parameters}]});
    let search = serde_json::json!({"googleSearch":{}});
    for tools in [
        vec![RawJson::from_value(&realtime)],
        vec![RawJson::from_value(&live)],
    ] {
        let cfg = SessionConfig {
            tools,
            ..SessionConfig::default()
        };
        assert_eq!(
            cfg.ga_session()["tools"],
            serde_json::json!([realtime]),
            "OpenAI Realtime is told a function tool"
        );
        assert_eq!(
            setup_from_session_config(&cfg)["setup"]["tools"],
            serde_json::json!([live]),
            "Gemini Live is told a function declaration"
        );
    }
    let cfg = SessionConfig {
        tools: vec![RawJson::from_value(&search), RawJson::from_value(&realtime)],
        ..SessionConfig::default()
    };
    assert_eq!(
        setup_from_session_config(&cfg)["setup"]["tools"],
        serde_json::json!([live, search])
    );
}

/// A declaration states its schema under either spelling the Live API takes: both reach an OpenAI
/// Realtime member, natively and bridged.
#[test]
fn a_json_schema_declaration_keeps_its_parameters_when_translated() {
    let schema = serde_json::json!({"type":"object","required":["city"]});
    for key in ["parametersJsonSchema", "parameters_json_schema"] {
        let tools = vec![RawJson::from_value(
            &serde_json::json!({"functionDeclarations":[{"name":"lookup",(key):schema}]}),
        )];
        let (declared, lost) = realtime_functions(&tools);
        assert_eq!((declared.len(), lost), (1, 0), "{key}");
        let bridged = declared[0].parameters.as_ref().map(|raw| raw.get());
        assert_eq!(bridged, Some(schema.to_string().as_str()), "{key}");
        let cfg = SessionConfig {
            tools,
            ..SessionConfig::default()
        };
        assert_eq!(cfg.ga_session()["tools"][0]["parameters"], schema, "{key}");
    }
}

/// A tool object can carry a function list beside a tool only Live runs: the other is counted lost.
#[test]
fn a_native_tool_beside_function_declarations_is_counted_lost() {
    let tools = [RawJson::from_value(&serde_json::json!({
        "functionDeclarations":[{"name":"lookup"}],"googleSearch":{},"codeExecution":null
    }))];
    let (declared, lost) = realtime_functions(&tools);
    assert_eq!((declared.len(), lost), (1, 1));
}
