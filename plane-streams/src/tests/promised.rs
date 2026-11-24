// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! What the website promises of the streaming plane, proven on the session the plane opens.
//!
//! C41, `pages/planes/streaming.astro:144`: "Choose the voice, instructions and available tools in
//! your session configuration. Caller updates cannot replace those settings."
//! Existing tests that prove parts of it: `session_pump_tests::
//! a_callers_session_update_keeps_its_fields_and_takes_the_locked_keys` and
//! `a_callers_response_create_cannot_override_the_locked_instructions_or_tools` (OpenAI Realtime,
//! instructions and tools only, no locked voice), `a_gemini_callers_setup_keeps_its_fields_and_takes_
//! the_locked_instruction` (Gemini Live, instructions only), and `splice_tests::
//! audit_response_cannot_override_locked_voice_modality_or_tool_choice` (one `response.create`
//! splice). None locks all three on one session and searches every byte the plane states toward
//! the far end, in both dialects: [`c41`] does.
//!
//! C55, `pages/planes/streaming.astro:152` (and `data/planes.ts:33`, "Metered on: Audio and text
//! tokens in and out, audio seconds, tool calls"): "Track audio and text tokens in both
//! directions, audio seconds and tool calls as session usage. Attaching a sideband to a browser
//! call does not bill the provider's mirrored usage twice."
//! Existing tests that prove parts of it: `session_unit_tests::
//! one_full_turn_reports_the_six_classes_the_served_plane_metered` (one tool call, one second),
//! `plane_tests::the_billable_classes_are_the_declared_ones` (every class a session reports is one
//! the plane declares) and `plane_tests::usage_is_stated_only_when_it_moved`. No test attaches a
//! sideband: [`c55`] does.
//!
//! Each session here is the one the plane opens for its door (`plane.rs`, `Unit::open`): the
//! section's session locked by `locked_for`, over `SessionUnit::open_for(<codec>, locked, door)`
//! (the sideband's far end mirrored), owed the lock at the far end's acceptance on the native doors
//! (`owe_lock`), never on the sideband. Exact integers throughout.

use bytes::Bytes;

use crate::codec::ir::codec::gemini::GeminiLiveCodec;
use crate::codec::ir::codec::OpenAiRealtimeCodec;
use crate::codec::ir::config::SessionConfig;
use crate::config::StreamsCfg;
use crate::door::Door;
use crate::plane::locked_for;
use crate::session_unit::{SessionUnit, CLASSES};

fn json(v: &serde_json::Value) -> Vec<u8> {
    serde_json::to_vec(v).expect("json")
}

fn text(frames: &[Bytes]) -> String {
    frames
        .iter()
        .map(|f| String::from_utf8_lossy(f).into_owned())
        .collect::<Vec<_>>()
        .join("\n")
}

/// The units a session reports to core, by the class name each is stated under.
fn named<C>(s: &SessionUnit<C>) -> Vec<(&'static str, u64)>
where
    C: crate::codec::ir::codec::DuplexReader + crate::splice::LockedKeys,
{
    s.units()
        .reported_counts()
        .map(|(index, amount)| {
            let class = usize::try_from(index)
                .ok()
                .and_then(|i| CLASSES.get(i).copied())
                .expect("a reported index names a declared class");
            (class, amount)
        })
        .collect()
}

/// C41: the operator's voice, instructions and tools hold for the session; a caller frame that
/// sets each is refused or forwarded with the locked values, and the far end never receives the
/// caller's.
mod c41 {
    use super::*;

    const LOCKED_VOICE: &str = "operator-voice-41";
    const LOCKED_INSTRUCTIONS: &str = "operator-instructions-41";
    const LOCKED_TOOL: &str = "operator_tool_41";
    const CALLER_VOICE: &str = "caller-voice-41";
    const CALLER_INSTRUCTIONS: &str = "caller-instructions-41";
    const CALLER_TOOL: &str = "caller_tool_41";

    /// The section's session with the operator's voice, instructions and `tools`, as `door` locks it.
    fn locked(door: Door, tools: serde_json::Value) -> SessionConfig {
        let mut cfg = StreamsCfg::default();
        cfg.session.voice = Some(LOCKED_VOICE.into());
        cfg.session.instructions = Some(LOCKED_INSTRUCTIONS.to_owned());
        cfg.session.tools = vec![tools];
        locked_for(door, &cfg, cfg.session.clone(), None)
    }

    /// Every caller frame goes to `s` in turn; each one's upstream bytes carry none of the caller's
    /// three values. Answers everything stated toward the far end.
    fn drive<C>(s: &mut SessionUnit<C>, frames: &[Vec<u8>]) -> String
    where
        C: crate::codec::ir::codec::DuplexReader + crate::splice::LockedKeys,
    {
        let mut upstream = Vec::new();
        for frame in frames {
            let plan = s.from_caller(frame);
            let up = text(&plan.to_far_end);
            for caller in [CALLER_VOICE, CALLER_INSTRUCTIONS, CALLER_TOOL] {
                assert!(
                    !up.contains(caller),
                    "the far end received the caller's {caller}: {up}\n(frame: {})",
                    String::from_utf8_lossy(frame)
                );
            }
            upstream.push(up);
        }
        upstream.join("\n")
    }

    /// OpenAI Realtime (the plain socket door): a caller's `session.update` (each value in the GA
    /// and the pre-GA spelling), its `response.create` and a second `session.update` later in the
    /// session never put the caller's voice, instructions or tools in front of the far end, and
    /// the far end is told the operator's.
    #[test]
    fn openai_realtime_a_caller_cannot_replace_the_locked_voice_instructions_or_tools() {
        let tool = serde_json::json!({"type":"function","name":LOCKED_TOOL,
            "parameters":{"type":"object"}});
        let mut s = SessionUnit::open(OpenAiRealtimeCodec, locked(Door::Realtime, tool), false);
        s.owe_lock();
        let caller_tools = serde_json::json!([{"type":"function","name":CALLER_TOOL,
            "parameters":{"type":"object"}}]);
        let update = json(&serde_json::json!({"type":"session.update","session":{
            "type":"realtime",
            "voice":CALLER_VOICE,
            "instructions":CALLER_INSTRUCTIONS,
            "tools":caller_tools,
            "audio":{"output":{"voice":CALLER_VOICE}}}}));
        let response = json(&serde_json::json!({"type":"response.create","response":{
            "voice":CALLER_VOICE,
            "instructions":CALLER_INSTRUCTIONS,
            "tools":caller_tools,
            "audio":{"output":{"voice":CALLER_VOICE}}}}));
        let upstream = drive(&mut s, &[update.clone(), response, update]);
        for operator in [LOCKED_VOICE, LOCKED_INSTRUCTIONS, LOCKED_TOOL] {
            assert!(
                upstream.contains(operator),
                "the far end is told the operator's {operator}: {upstream}"
            );
        }
    }

    /// Gemini Live: a caller's `setup` naming its own voice (`speechConfig`), system instruction
    /// and tools reaches the far end with the operator's in their place.
    #[test]
    fn gemini_live_a_caller_cannot_replace_the_locked_voice_instructions_or_tools() {
        let tool = serde_json::json!({"functionDeclarations":[{"name":LOCKED_TOOL}]});
        let locked = locked(Door::Gemini, tool);
        assert!(
            locked.validate_gemini().is_ok(),
            "the lock is one Gemini Live can state"
        );
        let mut s = SessionUnit::open(GeminiLiveCodec, locked, false);
        s.owe_lock();
        let setup = json(&serde_json::json!({"setup":{
            "model":"models/gemini-live",
            "generationConfig":{"responseModalities":["AUDIO"],
                "speechConfig":{"voiceConfig":{"prebuiltVoiceConfig":{"voiceName":CALLER_VOICE}}}},
            "systemInstruction":{"parts":[{"text":CALLER_INSTRUCTIONS}]},
            "tools":[{"functionDeclarations":[{"name":CALLER_TOOL}]}]}}));
        let upstream = drive(&mut s, &[setup]);
        for operator in [LOCKED_VOICE, LOCKED_INSTRUCTIONS, LOCKED_TOOL] {
            assert!(
                upstream.contains(operator),
                "the far end is told the operator's {operator}: {upstream}"
            );
        }
    }
}

/// C55: a session reports exactly the units it served, each once, under the classes the plane
/// declared; a sideband attached to the same call adds nothing for the provider's mirrored events.
mod c55 {
    use super::*;
    use crate::meta;

    /// Two seconds of 24 kHz PCM16 uplink (48 bytes a millisecond).
    const UPLINK_BYTES: usize = 96_000;

    /// The provider's usage report for the turn: 10 audio and 3 text tokens in (1 of them cached,
    /// attribution only), 20 audio and 4 text tokens out.
    fn usage_done() -> Vec<u8> {
        json(
            &serde_json::json!({"type":"response.done","response":{"usage":{
            "input_token_details":{"audio_tokens":10,"text_tokens":3,"cached_tokens":1},
            "output_token_details":{"audio_tokens":20,"text_tokens":4}}}}),
        )
    }

    /// The provider opening a function call `id`.
    fn call_opened(id: &str) -> Vec<u8> {
        json(&serde_json::json!({"type":"response.output_item.added",
            "item":{"type":"function_call","call_id":id,"name":"lookup"}}))
    }

    /// The session the plane opens for `door` over OpenAI Realtime.
    fn session(door: Door) -> SessionUnit<OpenAiRealtimeCodec> {
        let cfg = StreamsCfg::default();
        SessionUnit::open_for(
            OpenAiRealtimeCodec,
            locked_for(door, &cfg, cfg.session.clone(), None),
            door,
        )
    }

    /// The scripted browser call: two seconds of caller audio, two tool calls and the turn's usage
    /// report, then the call ends.
    fn scripted_call() -> SessionUnit<OpenAiRealtimeCodec> {
        let mut s = session(Door::Sdp);
        let pcm = crate::media::base64_encode(&vec![0u8; UPLINK_BYTES]);
        let _ = s.from_caller(&json(
            &serde_json::json!({"type":"input_audio_buffer.append","audio":pcm}),
        ));
        let _ = s.from_far_end(&call_opened("c1"));
        let _ = s.from_far_end(&call_opened("c2"));
        let _ = s.from_far_end(&usage_done());
        s
    }

    /// The exact (unit, count) pairs of the call, each class once, and no class the plane did not
    /// declare (the cached attribution is never a class of its own).
    fn served() -> Vec<(&'static str, u64)> {
        vec![
            (meta::CLASS_AUDIO_TOKENS_IN, 10),
            (meta::CLASS_AUDIO_TOKENS_OUT, 20),
            (meta::CLASS_TEXT_TOKENS_IN, 3),
            (meta::CLASS_TEXT_TOKENS_OUT, 4),
            (meta::CLASS_AUDIO_SECONDS_IN, 2),
            (meta::CLASS_TOOL_CALLS, 2),
        ]
    }

    /// MONEY: the scripted session reports exactly what it served, each class once, and the end of
    /// the session settles nothing a second time.
    #[test]
    fn a_session_reports_exactly_the_units_it_served_each_once() {
        let mut s = scripted_call();
        assert_eq!(named(&s), served());
        let _ = s.end();
        assert_eq!(named(&s), served(), "the end bills nothing again");
    }

    /// MONEY, USAGE-BOUND: every class a session can report is one the plane declares, so a
    /// figure the provider reports outside them is never billed under a class of its own.
    #[test]
    fn a_session_reports_no_class_the_plane_did_not_declare() {
        let s = scripted_call();
        for (class, _) in named(&s) {
            assert!(CLASSES.contains(&class), "{class}");
        }
        assert!(
            !CLASSES.iter().any(|c| c.contains("cached")),
            "cached input is attribution, never a class"
        );
    }

    #[test]
    fn a_sideband_preserves_the_placed_calls_session_settings() {
        let update = br#"{"type":"session.update","session":{"type":"realtime"}}"#;
        let mut sideband = session(Door::Sideband);
        assert!(sideband.from_caller(update).to_far_end.is_empty());

        let cancel = br#"{"type":"response.cancel"}"#;
        let control = sideband.from_caller(cancel);
        assert_eq!(control.to_far_end.len(), 1);
        assert_eq!(control.to_far_end[0].as_ref(), cancel.as_slice());

        let mut socket = session(Door::Realtime);
        assert_eq!(socket.from_caller(update).to_far_end.len(), 1);
    }

    /// MONEY: a sideband attached to the browser call receives the provider's mirror of the
    /// call's usage report. The call already billed it: the sideband relays it to its caller and
    /// reports nothing for it.
    #[test]
    fn a_sideband_replaying_the_providers_usage_report_bills_nothing() {
        let call = scripted_call();
        let mut sideband = session(Door::Sideband);
        let mirrored = usage_done();
        let plan = sideband.from_far_end(&mirrored);
        assert_eq!(
            text(&plan.to_caller),
            String::from_utf8_lossy(&mirrored),
            "the mirrored event still reaches the sideband's caller"
        );
        let _ = sideband.end();
        assert_eq!(
            named(&sideband),
            Vec::<(&str, u64)>::new(),
            "the provider's mirrored usage is billed once, on the call"
        );
        assert_eq!(named(&call), served());
    }

    /// MONEY: the provider's mirror of the call's two tool calls on the sideband counts no tool
    /// call again.
    #[test]
    fn a_sideband_replaying_the_providers_tool_calls_bills_nothing() {
        let mut sideband = session(Door::Sideband);
        let _ = sideband.from_far_end(&call_opened("c1"));
        let _ = sideband.from_far_end(&call_opened("c2"));
        let _ = sideband.end();
        assert_eq!(
            named(&sideband),
            Vec::<(&str, u64)>::new(),
            "the call's tool calls are billed once, on the call"
        );
    }

    /// MONEY (`docs/voice.md`, browser sideband: "audio injected directly on the sideband still
    /// contributes ingress seconds"): the sideband's own uplink is its own to bill, the
    /// provider's mirror of the turn's usage still adds nothing to it.
    #[test]
    fn a_sideband_still_meters_the_audio_it_injects() {
        let mut sideband = session(Door::Sideband);
        let pcm = crate::media::base64_encode(&vec![0u8; UPLINK_BYTES]);
        let _ = sideband.from_caller(&json(
            &serde_json::json!({"type":"input_audio_buffer.append","audio":pcm}),
        ));
        let _ = sideband.from_far_end(&usage_done());
        let _ = sideband.end();
        assert_eq!(named(&sideband), vec![(meta::CLASS_AUDIO_SECONDS_IN, 2)]);
    }
}
