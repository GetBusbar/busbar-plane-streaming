// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! GEMINI LIVE CODEC TESTS — what the meter reads off the second dialect (the usage a

use super::*;
use crate::codec::ir::codec::UNREAD_DECODE;
use crate::splice::LockedKeys;

fn b64(bytes: &[u8]) -> String {
    crate::media::base64_encode(bytes)
}

fn down(src: &Value) -> Vec<Metered> {
    GeminiLiveCodec.meter_down(src.to_string().as_bytes())
}

/// The audio the meter counts in a caller frame: each blob's stated format and decoded length;
fn up(src: &Value) -> Vec<(Option<AudioFormat>, usize)> {
    let bytes = src.to_string().into_bytes();
    let top = Lite::read(&bytes).expect("the frame is JSON");
    let mut counted = Vec::new();
    GeminiLiveCodec
        .uplink_audio(&top, &mut |format, len| counted.push((format, len)))
        .expect("valid audio");
    counted
}

/// Whether the meter refuses a caller frame's audio as audio it cannot meter.
fn refused(src: &Value) -> bool {
    let bytes = src.to_string().into_bytes();
    let top = Lite::read(&bytes).expect("the frame is JSON");
    GeminiLiveCodec.uplink_audio(&top, &mut |_, _| {}).is_err()
}

#[test]
fn the_locked_setup_is_told_in_gemini_shape() {
    let locked = SessionConfig {
        model: Some("models/gemini-2.0-flash-exp".into()),
        modalities: vec!["audio".into()],
        instructions: Some("You are a helpful voice agent.".into()),
        voice: Some("Puck".into()),
        turn_detection: Some(Some(IrVad::ServerVad {
            threshold: crate::codec::ir::config::default_threshold(),
            prefix_padding_ms: 300,
            silence_duration_ms: 200,
            create_response: true,
            interrupt_response: true,
            idle_timeout_ms: None,
        })),
        tools: vec![json!({ "functionDeclarations": [ { "name": "lookup" } ] })],
        max_output_tokens: Some(MaxOutputTokens::Limit(2048)),
        ..SessionConfig::default()
    };
    let frame = GeminiLiveCodec
        .locked_frame(&locked)
        .expect("a Gemini session is told its locked setup");
    let back: Value = serde_json::from_slice(&frame).expect("the frame is JSON");
    assert_eq!(back, setup_from_session_config(&locked));
    let s = &back["setup"];
    assert_eq!(s["model"], "models/gemini-2.0-flash-exp");
    assert_eq!(
        s["generationConfig"]["responseModalities"][0], "AUDIO",
        "modalities uppercased to Gemini tokens"
    );
    assert_eq!(
        s["generationConfig"]["speechConfig"]["voiceConfig"]["prebuiltVoiceConfig"]["voiceName"],
        "Puck"
    );
    assert_eq!(s["generationConfig"]["maxOutputTokens"], 2048);
    assert_eq!(
        s["systemInstruction"]["parts"][0]["text"],
        "You are a helpful voice agent."
    );
    assert_eq!(
        s["realtimeInputConfig"]["automaticActivityDetection"]["prefixPaddingMs"],
        300
    );
    assert_eq!(s["tools"][0]["functionDeclarations"][0]["name"], "lookup");
}

/// A Gemini Live session the plane cuts at its ceiling is told the server ends it now
/// (`goAway` with no time left), not left to read a bare socket drop.
#[test]
fn a_gemini_session_cut_at_its_ceiling_is_told_go_away_now() {
    let framed = GeminiLiveCodec
        .ceiling_frame("session_expired", 1800)
        .expect("Gemini Live tells a cut session in-band");
    let v: Value = serde_json::from_slice(&framed).expect("the frame is JSON");
    assert_eq!(v, json!({ "goAway": { "timeLeft": "0s" } }), "{v}");
}

#[test]
fn realtime_input_audio_counts_the_dedicated_blob_or_first_legacy_chunk() {
    let payload = b"pretend-uplink-audio-bytes";

    assert_eq!(
        up(&json!({ "realtimeInput": { "mediaChunks": [
            { "mimeType": "audio/pcm;rate=16000", "data": b64(payload) },
            { "mimeType": "audio/pcm;rate=24000", "data": b64(b"b") },
            { "mimeType": "image/png", "data": b64(b"c") }
        ] } })),
        vec![(Some(AudioFormat::Pcm16At16k), payload.len())]
    );

    assert!(up(&json!({ "realtimeInput": { "mediaChunks": [
        { "mimeType": "image/png", "data": b64(b"frame") },
        { "mimeType": "audio/pcm;rate=24000", "data": b64(payload) }
    ] } }))
    .is_empty());

    assert_eq!(
        up(
            &json!({ "realtimeInput": { "audio": { "mimeType": "audio/pcm;rate=16000", "data": b64(payload) } } })
        ),
        vec![(Some(AudioFormat::Pcm16At16k), payload.len())]
    );
}

#[test]
fn realtime_input_with_both_audio_spellings_is_refused() {
    let src = json!({
        "realtimeInput": {
            "audio": { "mimeType": "audio/pcm;rate=16000", "data": b64(b"ga") },
            "mediaChunks": [ { "mimeType": "audio/pcm;rate=16000", "data": b64(b"legacy") } ]
        }
    });
    assert!(refused(&src));
    let src = json!({
        "realtimeInput": {
            "audio": { "mimeType": "audio/pcm;rate=16000", "data": b64(b"ga") },
            "mediaChunks": [ { "mimeType": "image/jpeg", "data": b64(b"frame") } ]
        }
    });
    assert_eq!(up(&src), vec![(Some(AudioFormat::Pcm16At16k), 2)]);
}

/// An uplink blob whose payload is not base64 counts nothing, never an empty frame; and a frame
#[test]
fn an_undecodable_or_misplaced_gemini_audio_payload_counts_nothing() {
    let blob = json!({ "mimeType": "audio/pcm;rate=16000", "data": b64(b"x") });
    assert!(refused(
        &json!({ "realtimeInput": { "audio": { "mimeType": "audio/pcm;rate=16000", "data": "!!!!" } } })
    ));
    assert!(refused(
        &json!({ "realtimeInput": { "audio": blob }, "setup": {} })
    ));
    assert!(up(&json!({ "realtimeInput": { "audioStreamEnd": true } })).is_empty());
}

#[test]
fn each_call_a_tool_call_delivers_is_one_opened_call() {
    let src = json!({
        "toolCall": { "functionCalls": [
            { "id": "fc_1", "name": "get_weather", "args": { "city": "SF" } },
            { "id": "fc_2", "name": "get_time", "args": {} }
        ] }
    });
    assert_eq!(down(&src), vec![Metered::ToolOpens(2)]);
}

#[test]
fn transcription_audio_and_unknown_frames_meter_nothing() {
    for src in [
        json!({ "serverContent": { "modelTurn": { "parts": [
            { "inlineData": { "mimeType": "audio/pcm;rate=24000", "data": b64(&[1, 2]) } }
        ] } } }),
        json!({ "serverContent": { "inputTranscription": { "text": "hi" } } }),
        json!({ "serverContent": { "interrupted": true } }),
        json!({ "setupComplete": {} }),
        json!({ "toolCallCancellation": { "ids": ["fc_1"] } }),
        json!({ "goAway": { "timeLeft": "10s" } }),
    ] {
        assert!(down(&src).is_empty(), "{src}");
    }
    assert!(GeminiLiveCodec.meter_down(b"not json").is_empty());
}

/// Only a `serverContent` that states `turnComplete: true` (in either spelling) ends the turn:
/// `generationComplete` and `interrupted` are followed by it, so neither ends the turn itself.
#[test]
fn only_turn_complete_ends_the_turn() {
    for src in [
        json!({ "serverContent": { "turnComplete": true } }),
        json!({ "server_content": { "turn_complete": true } }),
        json!({ "serverContent": { "turnComplete": true, "generationComplete": true } }),
    ] {
        assert_eq!(down(&src), vec![Metered::TurnEnd], "{src}");
    }
    for src in [
        json!({ "serverContent": { "turnComplete": false } }),
        json!({ "serverContent": { "generationComplete": true } }),
        json!({ "serverContent": { "interrupted": true } }),
        json!({ "toolCallCancellation": { "ids": ["fc_1"], "turnComplete": true } }),
    ] {
        assert!(down(&src).is_empty(), "{src}");
    }
}

#[test]
fn usage_metadata_extracts_split_token_classes() {
    let src = json!({
        "usageMetadata": {
            "promptTokenCount": 95,
            "responseTokenCount": 50,
            "totalTokenCount": 145,
            "cachedContentTokenCount": 5,
            "promptTokensDetails": [
                { "modality": "AUDIO", "tokenCount": 80 },
                { "modality": "TEXT", "tokenCount": 15 }
            ],
            "responseTokensDetails": [
                { "modality": "AUDIO", "tokenCount": 40 },
                { "modality": "TEXT", "tokenCount": 10 }
            ]
        }
    });
    let u = &usage_of(src["usageMetadata"].clone());
    assert_eq!(u.audio_in, 80);
    assert_eq!(u.text_in, 15);
    assert_eq!(u.audio_out, 40);
    assert_eq!(u.text_out, 10);
    assert_eq!(u.cached, 5);
}

/// The counts a turn ledgers beside the token classes: the tool-use prompt tokens and the part of
/// Google's stated total its itemized counts do not reach, each its own class (A33A-S).
fn apart(u: &IrDuplexUsage) -> Vec<(&'static str, u64)> {
    crate::session::class_counts(Some(u), crate::session::TurnCounters::default())
        .into_iter()
        .filter(|(class, _)| ["tool_use_prompt_tokens", "unitemized_tokens"].contains(class))
        .collect()
}

/// A partial report ledgers exactly the counts Google stated (A33A-S, owner rule
/// LEDGER-PLANE-DECIDES: never invent counts): a stated total above the itemized counts is its own
/// class `unitemized_tokens`, never attributed to input or output; the cached slice never stands in
/// for a prompt count Google did not state; the prompt breakdown is the input attribution verbatim,
/// and the cache breakdown attributes the prompt only when the prompt breakdown states no modality.
#[test]
fn partial_reports_ledger_the_stated_counts_and_attribute_no_remainder() {
    type Apart = &'static [(&'static str, u64)];
    type Classes = (u64, u64, u64, u64, u64, u64, u64);
    let cases: [(Value, Classes, Apart); 7] = [
        (
            json!({"promptTokenCount":80, "totalTokenCount":100}),
            (80, 0, 0, 0, 0, 0, 0),
            &[("unitemized_tokens", 20)],
        ),
        (
            json!({"promptTokenCount":0, "totalTokenCount":10}),
            (0, 0, 0, 0, 0, 0, 0),
            &[("unitemized_tokens", 10)],
        ),
        (
            json!({"responseTokenCount":0, "totalTokenCount":10}),
            (0, 0, 0, 0, 0, 0, 0),
            &[("unitemized_tokens", 10)],
        ),
        (
            json!({"promptTokenCount":5,"responseTokenCount":2,"cacheTokensDetails":[{"modality":"TEXT","tokenCount":"future"}]}),
            (5, 0, 0, 0, 2, 0, 0),
            &[],
        ),
        (
            json!({
                "prompt_token_count":100, "total_token_count":130,
                "cache_tokens_details":[{"modality":"AUDIO","token_count":80}],
                "response_tokens_details":[{"modality":"AUDIO","token_count":6}]
            }),
            (20, 80, 0, 0, 0, 6, 80),
            &[("unitemized_tokens", 24)],
        ),
        (
            // c2: cached rows fill the modalities the prompt breakdown states no row for, per row
            // (cache rows above the prompt are unread: see the unread golden).
            json!({
                "promptTokensDetails":[{"modality":"TEXT","tokenCount":9},{"modality":"AUDIO","tokenCount":4}],
                "cacheTokensDetails":[{"modality":"AUDIO","tokenCount":3},{"modality":"IMAGE","tokenCount":2}],
                "toolUsePromptTokensDetails":[{"modality":"AUDIO","tokenCount":2}]
            }),
            (7, 4, 2, 0, 0, 0, 5),
            &[("tool_use_prompt_tokens", 2)],
        ),
        (
            json!({"promptTokensDetails":[{"tokenCount":12}],
                "cacheTokensDetails":[{"modality":"AUDIO","tokenCount":7}]}),
            (5, 7, 0, 0, 0, 0, 7),
            &[],
        ),
    ];
    for (metadata, expected, extra) in cases {
        let frame = json!({"usageMetadata":metadata}).to_string();
        let metered = GeminiLiveCodec.meter_down(frame.as_bytes());
        let [Metered::Usage(u)] = metered.as_slice() else {
            panic!("expected usage for {frame}")
        };
        assert_eq!(
            (
                u.text_in,
                u.audio_in,
                u.image_in,
                u.video_in,
                u.text_out,
                u.audio_out,
                u.cached
            ),
            expected,
            "{frame}"
        );
        assert_eq!(apart(u), extra, "{frame}");
        let mut projected = Vec::<Metered>::new();
        projection::meter(frame.as_bytes(), &mut projected);
        assert_eq!(projected, metered);
    }
}

/// Google's reported counts are ledgered verbatim, never the larger of two related counts
/// (A33A-S): a prompt count below its cached slice stays the prompt count, a tool-use scalar
/// below its breakdown stays the scalar, and a prompt modality row below the cached row of the
/// same modality stays the prompt row.
#[test]
fn reported_counts_are_used_verbatim_never_the_larger_of_two() {
    // A cached count above its prompt, or a cached row above the stated prompt row of its modality,
    // is unread (c2, as the OpenAI reader): `reports_that_cannot_stand_as_stated_are_unread_never_zeroed`.
    let u = usage_of(json!({"promptTokenCount": 10, "cachedContentTokenCount": 10}));
    assert_eq!((u.text_in, u.cached), (10, 10), "{u:?}");
    let u = usage_of(json!({
        "promptTokenCount": 10,
        "toolUsePromptTokenCount": 3,
        "toolUsePromptTokensDetails": [ { "modality": "AUDIO", "tokenCount": 5 } ]
    }));
    assert_eq!((u.text_in, u.audio_in), (10, 0), "{u:?}");
    assert_eq!(apart(&u), [("tool_use_prompt_tokens", 3)], "{u:?}");
    // A cached row at or below the stated prompt row of its modality leaves the prompt row as
    // stated; a cached row fills a modality the prompt breakdown states no row for (per row).
    let u = usage_of(json!({
        "promptTokenCount": 10,
        "promptTokensDetails": [ { "modality": "AUDIO", "tokenCount": 4 } ],
        "cacheTokensDetails": [
            { "modality": "AUDIO", "tokenCount": 3 },
            { "modality": "IMAGE", "tokenCount": 2 }
        ]
    }));
    assert_eq!(
        (u.audio_in, u.image_in, u.text_in, u.cached),
        (4, 2, 4, 5),
        "{u:?}"
    );
    // The response's audio row is judged against responseTokenCount alone; thinking rides beside it.
    let u = usage_of(json!({
        "responseTokenCount": 5, "thoughtsTokenCount": 4,
        "responseTokensDetails": [ { "modality": "AUDIO", "tokenCount": 5 } ]
    }));
    assert_eq!((u.audio_out, u.text_out), (5, 4), "{u:?}");
}

/// A33A-S J1/J2: a report whose counts cannot stand as Google stated them is unreadable (owner rule
/// UNREADABLE USAGE: nothing stated, the session marked once), on the meter and its projection
/// alike: a cached slice with no prompt count (an input of 0 would read an absent count as fact),
/// and modality rows above the scalar they break down (billing them would exceed Google's own
/// prompt or response count; text is never zeroed to make room).
#[test]
fn reports_that_cannot_stand_as_stated_are_unread_never_zeroed() {
    for metadata in [
        json!({"cached_content_token_count":7}),
        json!({"cachedContentTokenCount":2,"toolUsePromptTokenCount":5}),
        json!({"totalTokenCount":20,"responseTokenCount":6,"cachedContentTokenCount":2}),
        json!({"cacheTokensDetails":[{"modality":"AUDIO","tokenCount":7}]}),
        json!({"promptTokenCount":10,"promptTokensDetails":[{"modality":"AUDIO","tokenCount":12}]}),
        json!({"promptTokenCount":10,"promptTokensDetails":[
            {"modality":"IMAGE","tokenCount":6},{"modality":"VIDEO","tokenCount":5}]}),
        json!({"promptTokenCount":10,"cacheTokensDetails":[{"modality":"AUDIO","tokenCount":12}]}),
        json!({"responseTokenCount":5,"responseTokensDetails":[{"modality":"AUDIO","tokenCount":7}]}),
        // c1: the audio row is judged against responseTokenCount, not response plus thinking.
        json!({"responseTokenCount":5,"thoughtsTokenCount":4,
            "responseTokensDetails":[{"modality":"AUDIO","tokenCount":7}]}),
        // c2 (as the OpenAI reader): cached above the prompt count, a cached row above the stated
        // prompt row of its modality, cache rows above cachedContentTokenCount.
        json!({"promptTokenCount":10,"cachedContentTokenCount":12}),
        json!({"promptTokenCount":10,"promptTokensDetails":[{"modality":"TEXT","tokenCount":10}],
            "cacheTokensDetails":[{"modality":"AUDIO","tokenCount":10}]}),
        json!({"promptTokenCount":10,"promptTokensDetails":[{"modality":"AUDIO","tokenCount":9}],
            "cacheTokensDetails":[{"modality":"TEXT","tokenCount":2}]}),
        json!({"promptTokenCount":10,"promptTokensDetails":[{"modality":"AUDIO","tokenCount":4}],
            "cacheTokensDetails":[{"modality":"AUDIO","tokenCount":6}]}),
        json!({"promptTokenCount":10,"cachedContentTokenCount":3,
            "cacheTokensDetails":[{"modality":"AUDIO","tokenCount":5}]}),
        json!({
            "promptTokensDetails":[{"modality":"TEXT","tokenCount":9},{"modality":"AUDIO","tokenCount":4}],
            "cacheTokensDetails":[{"modality":"AUDIO","tokenCount":6},{"modality":"IMAGE","tokenCount":5},{"modality":"VIDEO","tokenCount":3}]
        }),
        // c4 (one rule with the OpenAI reader's `exceeds`): the FULL row sum, text and unspecified
        // rows included, above promptTokenCount or responseTokenCount.
        json!({"promptTokenCount":10,"promptTokensDetails":[
            {"modality":"TEXT","tokenCount":8},{"modality":"AUDIO","tokenCount":4}]}),
        json!({"promptTokenCount":10,"promptTokensDetails":[{"tokenCount":11}]}),
        json!({"responseTokenCount":5,"responseTokensDetails":[
            {"modality":"TEXT","tokenCount":4},{"modality":"AUDIO","tokenCount":2}]}),
        json!({"responseTokenCount":5,"responseTokensDetails":[{"tokenCount":6}]}),
        // c3 (as the OpenAI reader): a stated total below the itemized counts.
        json!({"promptTokenCount":10,"responseTokenCount":5,"totalTokenCount":12}),
        json!({"promptTokenCount":10,"toolUsePromptTokenCount":3,"totalTokenCount":12}),
    ] {
        let frame = json!({"usageMetadata":metadata}).to_string();
        let metered = GeminiLiveCodec.meter_down(frame.as_bytes());
        assert!(
            matches!(metered.as_slice(), [Metered::Unread(UNREAD_DECODE)]),
            "{frame}: {metered:?}"
        );
        let mut projected = Vec::<Metered>::new();
        projection::meter(frame.as_bytes(), &mut projected);
        assert_eq!(projected, metered, "{frame}");
    }
    // A zero cached count claims no prompt tokens, and rows equal to their scalar stand.
    let u = usage_of(json!({"cachedContentTokenCount":0,"responseTokenCount":3}));
    assert_eq!((u.text_in, u.text_out, u.cached), (0, 3, 0), "{u:?}");
    let u = usage_of(json!({"promptTokenCount":10,"promptTokensDetails":[
        {"modality":"AUDIO","tokenCount":10}]}));
    assert_eq!((u.audio_in, u.text_in), (10, 0), "{u:?}");
}

/// Breakdown rows that sum past `u64::MAX` state no total: never a wrapped one that would pass the
/// rows-above-their-count checks, so the report is unread, whichever split overflowed.
#[test]
fn rows_summing_past_the_widest_count_are_unread_never_wrapped() {
    let mut cache = Split::default();
    cache.record("AUDIO", 90);
    cache.record("MODALITY_UNSPECIFIED", u64::MAX - 89);
    let report = UsageMetadata {
        prompt_count: Some(100),
        cached_count: Some(10),
        cache,
        ..UsageMetadata::default()
    };
    assert!(report.classes().is_none(), "{report:?}");
    for overflowing in [
        |m: &mut UsageMetadata| m.prompt.record("TEXT", u64::MAX),
        |m: &mut UsageMetadata| m.tool.record("TEXT", u64::MAX),
        |m: &mut UsageMetadata| m.response.record("AUDIO", u64::MAX),
    ] {
        let mut report = UsageMetadata::default();
        report.prompt.record("TEXT", 1);
        report.tool.record("TEXT", 1);
        report.response.record("TEXT", 1);
        assert!(report.classes().is_some(), "{report:?}");
        overflowing(&mut report);
        assert!(report.classes().is_none(), "{report:?}");
    }
}

/// Top-level `usageMetadata` can accompany a message type, including setup completion.
#[test]
fn usage_metadata_alongside_a_message_type_is_metered() {
    let usage = json!({
        "promptTokenCount": 95,
        "responseTokenCount": 50,
        "totalTokenCount": 145,
        "promptTokensDetails": [
            { "modality": "AUDIO", "tokenCount": 80 },
            { "modality": "TEXT", "tokenCount": 15 }
        ],
        "responseTokensDetails": [
            { "modality": "AUDIO", "tokenCount": 40 },
            { "modality": "TEXT", "tokenCount": 10 }
        ]
    });
    let frames = [
        json!({ "serverContent": { "turnComplete": true }, "usageMetadata": usage }),
        json!({
            "toolCall": { "functionCalls": [ { "id": "fc_1", "name": "f", "args": {} } ] },
            "usageMetadata": usage
        }),
        json!({ "setupComplete": {}, "usageMetadata": usage }),
        json!({ "setup_complete": {}, "usage_metadata": usage }),
    ];
    // The frame that ends the turn says so after its report: the report is that turn's last.
    for (src, (opened, ended)) in frames.into_iter().zip([(0, 1), (1, 0), (0, 0), (0, 0)]) {
        let ir = down(&src);
        let usages: Vec<&IrDuplexUsage> = ir
            .iter()
            .filter_map(|e| match e {
                Metered::Usage(u) => Some(u),
                _ => None,
            })
            .collect();
        assert_eq!(usages.len(), 1, "one usage report for {src}: {ir:?}");
        let u = usages[0];
        assert_eq!(
            (u.audio_in, u.text_in, u.audio_out, u.text_out),
            (80, 15, 40, 10)
        );

        assert_eq!(ir.len(), opened + 1 + ended, "{ir:?}");
        assert!(matches!(ir[opened], Metered::Usage(_)), "{ir:?}");
        assert_eq!(
            ir[opened + 1..],
            vec![Metered::TurnEnd; ended][..],
            "{ir:?}"
        );
    }
}

/// Missing modality breakdowns fall back to the stated usage totals.
#[test]
fn usage_falls_back_to_stated_totals_when_the_modality_breakdown_is_absent() {
    let src = json!({
        "usageMetadata": {
            "promptTokenCount": 95,
            "responseTokenCount": 50,
            "totalTokenCount": 145
        }
    });
    let u = &usage_of(src["usageMetadata"].clone());
    assert_eq!(
        u.audio_in + u.text_in,
        95,
        "the turn's stated prompt total must not be dropped to zero"
    );
    assert_eq!(
        u.audio_out + u.text_out,
        50,
        "the turn's stated response total must not be dropped to zero"
    );

    let billed = crate::session::class_counts(Some(u), crate::session::TurnCounters::default());
    let sum_of = |names: &[&str]| -> u64 {
        billed
            .iter()
            .filter(|(c, _)| names.contains(c))
            .map(|(_, n)| n)
            .sum()
    };
    assert_eq!(
        sum_of(&["audio_tokens_in", "text_tokens_in"]),
        95,
        "the input classes bill the stated total, never zero"
    );
    assert_eq!(
        sum_of(&["audio_tokens_out", "text_tokens_out"]),
        50,
        "the output classes bill the stated total, never zero"
    );
}

/// The usage a Gemini `usageMetadata` object reads as.
fn usage_of(meta: Value) -> IrDuplexUsage {
    match down(&json!({ "usageMetadata": meta })).as_slice() {
        [Metered::Usage(u)] => *u,
        other => panic!("expected one usage report, got {other:?}"),
    }
}

/// Image and video prompt tokens are billed.
#[test]
fn image_and_video_prompt_tokens_are_billed() {
    let u = usage_of(json!({
        "promptTokenCount": 160,
        "responseTokenCount": 50,
        "totalTokenCount": 210,
        "promptTokensDetails": [
            { "modality": "AUDIO", "tokenCount": 80 },
            { "modality": "TEXT", "tokenCount": 15 },
            { "modality": "IMAGE", "tokenCount": 25 },
            { "modality": "VIDEO", "tokenCount": 40 }
        ],
        "responseTokensDetails": [
            { "modality": "AUDIO", "tokenCount": 40 },
            { "modality": "TEXT", "tokenCount": 10 }
        ]
    }));
    assert_eq!(
        (u.audio_in, u.text_in, u.image_in, u.video_in),
        (80, 15, 25, 40),
        "{u:?}"
    );
    assert_eq!((u.audio_out, u.text_out), (40, 10), "{u:?}");
    let billed = crate::session::class_counts(Some(&u), crate::session::TurnCounters::default());
    for (class, n) in [
        (crate::meta::CLASS_IMAGE_TOKENS_IN, 25),
        (crate::meta::CLASS_VIDEO_TOKENS_IN, 40),
    ] {
        assert!(billed.contains(&(class, n)), "{class:?}: {billed:?}");
    }
}

/// Tool-use prompt tokens are their own class `tool_use_prompt_tokens` (A33A-S, as busbar-plane-llm
/// ledgers Gemini's `toolUsePromptTokenCount`): never added to input, never lost, and a stated total
/// that counts them closes against them (no unitemized remainder).
#[test]
fn tool_use_prompt_tokens_are_their_own_class_never_input() {
    let u = usage_of(json!({
        "promptTokenCount": 95,
        "toolUsePromptTokenCount": 30,
        "responseTokenCount": 50,
        "totalTokenCount": 175,
        "promptTokensDetails": [
            { "modality": "AUDIO", "tokenCount": 80 },
            { "modality": "TEXT", "tokenCount": 15 }
        ],
        "toolUsePromptTokensDetails": [ { "modality": "TEXT", "tokenCount": 30 } ]
    }));
    assert_eq!((u.audio_in, u.text_in), (80, 15), "{u:?}");
    assert_eq!(u.audio_out + u.text_out, 50, "{u:?}");
    assert_eq!(apart(&u), [("tool_use_prompt_tokens", 30)], "{u:?}");
}

/// Thought tokens are billed as output.
#[test]
fn thought_tokens_are_billed_as_output() {
    let u = usage_of(json!({
        "promptTokenCount": 95,
        "responseTokenCount": 50,
        "thoughtsTokenCount": 120,
        "totalTokenCount": 265,
        "responseTokensDetails": [
            { "modality": "AUDIO", "tokenCount": 40 },
            { "modality": "TEXT", "tokenCount": 10 }
        ]
    }));
    assert_eq!(u.audio_in + u.text_in, 95, "{u:?}");
    assert_eq!((u.audio_out, u.text_out), (40, 130), "{u:?}");
}

/// Google's total above the sum of its itemized counts is ledgered, as its own class
/// `unitemized_tokens` (A33A-S): the remainder is never attributed to input or output.
#[test]
fn googles_total_above_its_parts_is_its_own_class_never_input_or_output() {
    let u = usage_of(json!({
        "promptTokenCount": 95,
        "responseTokenCount": 50,
        "totalTokenCount": 160
    }));
    assert_eq!(u.audio_in + u.text_in, 95, "{u:?}");
    assert_eq!(u.audio_out + u.text_out, 50, "{u:?}");
    assert_eq!(apart(&u), [("unitemized_tokens", 15)], "{u:?}");
}

#[test]
fn cached_content_tokens_are_not_billed_twice() {
    let src = json!({
        "usageMetadata": {
            "promptTokenCount": 1000,
            "responseTokenCount": 0,
            "totalTokenCount": 1000,
            "cachedContentTokenCount": 800,
            "promptTokensDetails": [
                { "modality": "AUDIO", "tokenCount": 1000 },
                { "modality": "TEXT", "tokenCount": 0 }
            ],
            "responseTokensDetails": []
        }
    });
    let u = &usage_of(src["usageMetadata"].clone());

    assert_eq!(u.audio_in, 1000);
    assert_eq!(u.cached, 800);

    let billed = crate::session::class_counts(Some(u), crate::session::TurnCounters::default());
    assert!(
        billed.iter().all(|(c, _)| *c != "cached_tokens"),
        "the cached subset is never a class of its own: {billed:?}"
    );
    assert_eq!(
        billed.iter().map(|(_, n)| n).sum::<u64>(),
        1000,
        "the billed classes sum to the turn's input, never to 1800"
    );
}

#[test]
fn audio_format_from_mime_probe() {
    assert_eq!(
        audio_format_from_mime("audio/pcm;rate=24000"),
        Some(AudioFormat::Pcm16)
    );
    assert_eq!(
        audio_format_from_mime("audio/pcm;rate=16000"),
        Some(AudioFormat::Pcm16At16k)
    );
    assert_eq!(
        audio_format_from_mime("audio/pcm"),
        Some(AudioFormat::Pcm16At16k),
        "an untagged uplink blob is the uplink's own 16 kHz"
    );
    assert_eq!(audio_format_from_mime("text/plain"), None);
    assert_eq!(audio_format_from_mime("video/mp4"), None);
}

/// An unrecognized rate is refused rather than matched by substring.
#[test]
fn a_stated_but_unrecognized_rate_is_refused_not_substring_matched() {
    assert_eq!(
        audio_format_from_mime("audio/pcm;rate=160000"),
        None,
        "160000 is a stated rate this dialect does not recognize, not 16 kHz"
    );
    assert_eq!(
        audio_format_from_mime("audio/pcm;rate=240000"),
        None,
        "240000 is a stated rate this dialect does not recognize, not an untagged blob"
    );
}

/// The Gemini session receives the operator lock that disables barge-in.
#[test]
fn a_lock_that_turns_barge_in_off_is_told_to_gemini() {
    let vad = |interrupt_response| SessionConfig {
        turn_detection: Some(Some(IrVad::ServerVad {
            threshold: crate::codec::ir::config::default_threshold(),
            prefix_padding_ms: 300,
            silence_duration_ms: 500,
            create_response: true,
            interrupt_response,
            idle_timeout_ms: None,
        })),
        ..SessionConfig::default()
    };
    let off = setup_from_session_config(&vad(false));
    assert_eq!(
        off["setup"]["realtimeInputConfig"]["activityHandling"], "NO_INTERRUPTION",
        "{off}"
    );
    assert_eq!(
        off["setup"]["realtimeInputConfig"]["automaticActivityDetection"]["silenceDurationMs"],
        500
    );
    let on = setup_from_session_config(&vad(true));
    assert_eq!(
        on["setup"]["realtimeInputConfig"]["activityHandling"], "START_OF_ACTIVITY_INTERRUPTS",
        "{on}"
    );
}

#[test]
fn proto_audio_names_are_accepted_at_every_consumed_level() {
    for ri in ["realtimeInput", "realtime_input"] {
        for chunks in ["mediaChunks", "media_chunks"] {
            for mime in ["mimeType", "mime_type"] {
                let mut blob = serde_json::Map::new();
                blob.insert(mime.into(), json!("audio/pcm;rate=16000"));
                blob.insert("data".into(), json!(b64(&vec![0; 32_000])));
                let mut input = serde_json::Map::new();
                input.insert(chunks.into(), json!([blob]));
                let mut top = serde_json::Map::new();
                top.insert(ri.into(), Value::Object(input));
                assert_eq!(
                    up(&Value::Object(top)),
                    vec![(Some(AudioFormat::Pcm16At16k), 32_000)]
                );
            }
        }
    }
    assert!(refused(&json!({"realtime_input": {
        "audio": {"mime_type":"audio/pcm", "data":b64(b"ga")},
        "media_chunks":[{"mime_type":"audio/pcm", "data":b64(b"legacy")}]
    }})));
}

#[test]
fn proto_audio_duplicates_follow_wire_order_and_malformed_values_refuse() {
    for (frame, expected) in [
        (
            r#"{"realtimeInput":{"audio":{"mimeType":"audio/pcm;rate=24000","mime_type":"audio/pcm;rate=16000","data":"AAAA"}}}"#,
            Some(AudioFormat::Pcm16At16k),
        ),
        (
            r#"{"realtime_input":{"audio":{"mime_type":"audio/pcm;rate=16000","mimeType":"audio/pcm;rate=24000","data":"AAAA"}}}"#,
            Some(AudioFormat::Pcm16),
        ),
    ] {
        let top = Lite::read(frame.as_bytes()).unwrap();
        let mut got = Vec::new();
        assert!(GeminiLiveCodec
            .uplink_audio(&top, &mut |f, n| got.push((f, n)))
            .is_ok());
        assert_eq!(
            got,
            expected.map(|f| vec![(Some(f), 3)]).unwrap_or_default(),
            "{frame}"
        );
    }
    for frame in [
        r#"{"realtime_input":"bad"}"#,
        r#"{"realtime_input":{"media_chunks":{}}}"#,
        r#"{"realtime_input":{"audio":{"mime_type":false,"data":"AAAA"}}}"#,
        r#"{"realtime_input":{"audio":{"mime_type":false,"data":"AAAA"},"audio":{"mimeType":"audio/pcm","data":"AAAA"}}}"#,
        r#"{"realtime_input":{"media_chunks":false,"mediaChunks":[]}}"#,
        r#"{"realtime_input":{"audio":{"mimeType":"audio/pcm","data":"!!!!","data":"AAAA"}}}"#,
        r#"{"realtime_input":{"audio":{"mime_type":false,"mimeType":"audio/pcm","data":"AAAA"}}}"#,
        r#"{"realtime_input":"bad","realtimeInput":{"audio":{"mimeType":"audio/pcm","data":"AAAA"}}}"#,
        r#"{"realtime_input":{"audio":{"mimeType":"audio/pcm","mime_type":null,"data":"AAAA"}}}"#,
        r#"{"realtime_input":null,"realtimeInput":{"audio":{"mimeType":"audio/pcm","data":"AAAA"}}}"#,
    ] {
        let top = Lite::read(frame.as_bytes()).unwrap();
        assert!(
            GeminiLiveCodec.uplink_audio(&top, &mut |_, _| {}).is_err(),
            "{frame}"
        );
    }
}

/// Competing message kinds are ambiguous even when every individual field is valid.
/// Neither wire order nor protobuf spelling may turn one into an admitted audio frame.
#[test]
fn competing_client_kinds_refuse_before_admitting_audio() {
    for content in ["clientContent", "client_content"] {
        for realtime in ["realtimeInput", "realtime_input"] {
            let audio =
                format!(r#""{realtime}":{{"audio":{{"mimeType":"audio/pcm","data":"AAAA"}}}}"#);
            let content = format!(r#""{content}":{{}}"#);
            for frame in [
                format!("{{{audio},{content}}}"),
                format!("{{{content},{audio}}}"),
            ] {
                let top = Lite::read(frame.as_bytes()).unwrap();
                let mut got = Vec::new();
                assert!(
                    GeminiLiveCodec
                        .uplink_audio(&top, &mut |f, n| got.push((f, n)))
                        .is_err(),
                    "{frame}"
                );
                assert!(got.is_empty(), "no ambiguous audio is admitted: {frame}");
            }
        }
    }
}

#[test]
fn proto_usage_and_tool_aliases_keep_all_billable_classes() {
    let src = json!({"tool_call":{"function_calls":[{"id":"one"},{"id":"two"}]},
    "usage_metadata":{
        "prompt_token_count":10, "response_token_count":7,
        "tool_use_prompt_token_count":3, "thoughts_token_count":2,
        "cached_content_token_count":4, "total_token_count":23,
        "prompt_tokens_details":[{"modality":"AUDIO","token_count":5},{"modality":"IMAGE","token_count":2},{"modality":"VIDEO","token_count":1}],
        "tool_use_prompt_tokens_details":[{"modality":"TEXT","token_count":3}],
        "response_tokens_details":[{"modality":"AUDIO","token_count":6}]
    }});
    let got = down(&src);
    assert_eq!(got.len(), 2);
    assert!(matches!(got[0], Metered::ToolOpens(2)));
    let Metered::Usage(u) = got[1] else {
        panic!("usage: {got:?}");
    };
    assert_eq!(
        (
            u.audio_in,
            u.text_in,
            u.image_in,
            u.video_in,
            u.audio_out,
            u.text_out,
            u.cached
        ),
        (5, 2, 2, 1, 6, 3, 4)
    );
    assert_eq!(
        apart(&u),
        [("tool_use_prompt_tokens", 3), ("unitemized_tokens", 1)]
    );
}

#[test]
fn proto_usage_duplicate_aliases_are_ordered_and_invalid_selected_counts_are_marked_unread() {
    for (frame, want) in [
        (
            r#"{"usageMetadata":{"promptTokenCount":2,"prompt_token_count":5}}"#,
            5,
        ),
        (
            r#"{"usage_metadata":{"prompt_token_count":5,"promptTokenCount":2}}"#,
            2,
        ),
        (
            r#"{"usageMetadata":{"promptTokenCount":2},"usage_metadata":{"prompt_token_count":7}}"#,
            7,
        ),
    ] {
        let got = GeminiLiveCodec.meter_down(frame.as_bytes());
        assert!(
            matches!(got.as_slice(), [Metered::Usage(u)] if u.text_in == want),
            "{got:?}"
        );
    }
    for frame in [
        r#"{"usage_metadata":{"prompt_token_count":false}}"#,
        r#"{"usage_metadata":{"prompt_tokens_details":{}}}"#,
        r#"{"usage_metadata":{"thoughtsTokenCount":null,"thoughts_token_count":1}}"#,
        r#"{"usage_metadata":{"tool_use_prompt_tokens_details":[3]}}"#,
        r#"{"usage_metadata":{"responseTokensDetails":[{"tokenCount":null,"token_count":2}]}}"#,
        r#"{"usage_metadata":{"responseTokensDetails":[{"modality":null,"modality":"AUDIO"}]}}"#,
        r#"{"usage_metadata":{"prompt_tokens_details":[{"token_count":false}]}}"#,
        r#"{"usageMetadata":null,"usage_metadata":{"prompt_token_count":2}}"#,
    ] {
        let got = GeminiLiveCodec.meter_down(frame.as_bytes());
        assert!(
            matches!(got.as_slice(), [Metered::Unread(UNREAD_DECODE)]),
            "{got:?}"
        );
    }
}

#[test]
fn downlink_distinct_oneof_members_are_marked_unread_but_aliases_keep_wire_order() {
    for frame in [
        r#"{"server_content":{},"tool_call":{"function_calls":[{}]}}"#,
        r#"{"toolCall":{"functionCalls":[{}]},"server_content":{}}"#,
    ] {
        assert!(matches!(
            GeminiLiveCodec.meter_down(frame.as_bytes()).as_slice(),
            [Metered::Unread(UNREAD_DECODE)]
        ));
    }
    assert_eq!(
        GeminiLiveCodec.meter_down(
            br#"{"tool_call":{"function_calls":[{},{}]},"toolCall":{"functionCalls":[{}]}}"#
        ),
        vec![Metered::ToolOpens(1)]
    );
}

#[test]
fn audit_mime_and_client_content() {
    for mime in [
        "audio/pcmu",
        "audio/pcma",
        "audio/pcm;rate=8000;rate=24000",
        "audio/pcm;rate=16000;rate=8000",
    ] {
        assert_eq!(audio_format_from_mime(mime), None);
    }
    assert_eq!(
        audio_format_from_mime("audio/pcm;rate=\"16000\""),
        Some(AudioFormat::Pcm16At16k)
    );
    assert_eq!(
        up(
            &json!({"clientContent":{"turns":[{"parts":[{"inlineData":{"mimeType":"audio/pcm;rate=16000","data":"AQID"}}]}]}})
        ),
        vec![(Some(AudioFormat::Pcm16At16k), 3)]
    );
    let cfg = SessionConfig {
        model: Some("gemini-live".into()),
        context_window_tokens: Some(32768),
        max_output_tokens: Some(MaxOutputTokens::Limit(4096)),
        ..Default::default()
    };
    let setup = setup_from_session_config(&cfg);
    assert_eq!(setup["setup"]["model"], "models/gemini-live");
    assert_eq!(
        setup["setup"]["contextWindowCompression"]["triggerTokens"],
        28672
    );
    assert!(matches!(
        down(&json!({"toolCall":{"functionCalls":[]},"setupComplete":{}})).as_slice(),
        [Metered::Unread(UNREAD_DECODE)]
    ));
}

#[test]
fn audit_billing_parse_skips_payloads_and_bounds_nodes() {
    let frame = br#"{"serverContent":{"modelTurn":{"parts":[{"inlineData":{"data":"secret audio"}}]}},"usageMetadata":{"promptTokenCount":3}}"#;
    assert!(
        matches!(GeminiLiveCodec.meter_down(frame).as_slice(), [Metered::Usage(u)] if u.text_in == 3),
        "the report is read past the payload it skips"
    );
    let frame = format!(
        "{{\"toolCall\":{{\"functionCalls\":[{}]}}}}",
        vec!["0"; super::super::peek::MAX_LITE_NODES].join(",")
    );
    assert!(matches!(
        GeminiLiveCodec.meter_down(frame.as_bytes()).as_slice(),
        [Metered::Unread(UNREAD_DECODE)]
    ));
}

#[test]
fn a_frame_with_invalid_utf8_inside_a_string_is_not_json_and_is_not_billed_a_floor() {
    // DEP-3: the validity check reads every byte; a lax reader that skips a string unread would take this
    // frame as JSON the meter merely cannot read whole, and bill the floor.
    let mut frame = br#"{"usageMetadata":""#.to_vec();
    frame.push(0xff);
    frame.extend_from_slice(br#""}"#);
    assert!(GeminiLiveCodec.meter_down(&frame).is_empty());
}

#[test]
fn invalid_turn_boundary_warns_and_retains_the_measured_report() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    let warnings = Arc::new(AtomicUsize::new(0));
    let writer = Arc::clone(&warnings);
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .with_writer(move || {
            writer.fetch_add(1, Ordering::Relaxed);
            std::io::sink()
        })
        .finish();
    tracing::subscriber::with_default(subscriber, || {
        for fields in [
            r#""turnComplete":"true""#,
            r#""turnComplete":true,"turn_complete":null"#,
        ] {
            let frame = format!(
                r#"{{"serverContent":{{{fields}}},"usageMetadata":{{"responseTokenCount":7}}}}"#
            );
            assert!(
                matches!(GeminiLiveCodec.meter_down(frame.as_bytes()).as_slice(), [Metered::Usage(u)] if u.text_out == 7)
            );
        }
        let aliases = br#"{"server_content":{"turn_complete":false,"turnComplete":true}}"#;
        assert_eq!(GeminiLiveCodec.meter_down(aliases), vec![Metered::TurnEnd]);
    });
    assert_eq!(warnings.load(Ordering::Relaxed), 2);
}

#[test]
fn usage_and_tool_counts_survive_each_others_errors() {
    let usage = json!({"responseTokenCount":9,"responseTokensDetails":[{"modality":"AUDIO","tokenCount":4}]});
    let good_tools = json!({"functionCalls":[{},{}]});
    let bad_tools = json!({"functionCalls":"unavailable"});
    let bad_usage = json!({"responseTokenCount":false});
    // Unreadable tool calls beside a readable report: the calls go unbilled, so the session is
    // marked unread, and the report still keeps its own classes.
    for unreadable in [
        json!({"functionCalls":"unavailable"}),
        json!({"functionCalls":[{"id":"a","name":"f","args":{}},7]}),
    ] {
        assert!(
            matches!(down(&json!({"usageMetadata":usage,"toolCall":unreadable})).as_slice(),
            [Metered::Unread(UNREAD_DECODE), Metered::Usage(u)] if u.audio_out == 4 && u.text_out == 5),
            "{unreadable}"
        );
    }
    assert!(matches!(
        down(&json!({"usageMetadata":bad_usage,"toolCall":good_tools})).as_slice(),
        [Metered::ToolOpens(2), Metered::Unread(UNREAD_DECODE)]
    ));
    assert!(matches!(
        down(&json!({"toolCall":bad_tools})).as_slice(),
        [Metered::Unread(UNREAD_DECODE)]
    ));
    assert!(matches!(
        down(&json!({"toolCall":bad_tools,"usageMetadata":bad_usage})).as_slice(),
        [Metered::Unread(UNREAD_DECODE)]
    ));
}

fn large_parts() -> String {
    // Each text part contributes three Lite nodes (object, key, string).
    vec![r#"{"text":"hello"}"#; super::super::peek::MAX_LITE_NODES / 3 + 1].join(",")
}

#[test]
fn opaque_model_content_preserves_reports_boundaries_and_alias_order() {
    let parts = large_parts();
    let content = r#""modelTurn":{"parts":[PARTS]}"#;
    let middle = format!(r#"{{"serverContent":{{{content}}}}}"#);
    let end = format!(r#"{{"serverContent":{{{content},"turnComplete":true}}}}"#);
    let report = r#"{"usageMetadata":{"responseTokenCount":9}}"#;
    let mut out = Vec::new();
    for frame in [middle.as_str(), report, middle.as_str(), end.as_str()] {
        out.extend(GeminiLiveCodec.meter_down(frame.replace("PARTS", &parts).as_bytes()));
    }
    assert!(matches!(out.as_slice(), [Metered::Usage(u), Metered::TurnEnd] if u.text_out == 9));

    // Compare the same fields on both paths, including overwritten aliases, a null conflict,
    // an escaped name, independent failed fields and conflicting oneof members.
    for frame in [
        r#"{"serverContent":{"modelTurn":{"parts":[PARTS]},"turn_complete":true,"turnComplete":false},"usageMetadata":{"promptTokenCount":1},"usage_metadata":{"prompt_token_count":3}}"#,
        r#"{"serverContent":{"modelTurn":{"parts":[PARTS]},"turn\u0043omplete":true},"usageMetadata":{"responseTokenCount":2}}"#,
        r#"{"serverContent":{"modelTurn":{"parts":[PARTS]},"turnComplete":true,"turn_complete":null},"usageMetadata":{"responseTokenCount":2}}"#,
        r#"{"toolCall":{"functionCalls":[{"name":"describe","args":{"items":[PARTS]}}]},"usageMetadata":{"responseTokenCount":2}}"#,
    ] {
        let small = GeminiLiveCodec.meter_down(frame.replace("PARTS", "").as_bytes());
        let large = GeminiLiveCodec.meter_down(frame.replace("PARTS", &parts).as_bytes());
        assert_eq!(large, small);
    }
    for frame in [
        r#"{"serverContent":{"modelTurn":{"parts":[PARTS]}},"toolCall":{},"usageMetadata":{"responseTokenCount":2}}"#,
        r#"{"serverContent":{"modelTurn":{"parts":[PARTS]}},"usageMetadata":null,"usage_metadata":{}}"#,
    ] {
        let large = frame.replace("PARTS", &parts);
        assert!(matches!(
            GeminiLiveCodec.meter_down(large.as_bytes()).as_slice(),
            [Metered::Unread(UNREAD_DECODE)]
        ));
    }
}

#[test]
fn oversized_metered_members_preserve_independent_facts() {
    let calls = vec!["{}"; super::super::peek::MAX_LITE_NODES].join(",");
    let frame = format!(
        r#"{{"toolCall":{{"functionCalls":[{calls}]}},"usageMetadata":{{"responseTokenCount":2}}}}"#
    );
    assert!(
        matches!(GeminiLiveCodec.meter_down(frame.as_bytes()).as_slice(), [Metered::Usage(u)] if u.text_out == 2)
    );

    let frame = format!(
        r#"{{"usageMetadata":{{"promptTokensDetails":[{calls}]}},"serverContent":{{"turnComplete":true}}}}"#
    );
    assert!(matches!(
        GeminiLiveCodec.meter_down(frame.as_bytes()).as_slice(),
        [Metered::Unread(UNREAD_DECODE), Metered::TurnEnd]
    ));
}

#[test]
fn projection_validates_the_entire_frame_before_emitting_usage() {
    let prefix = format!(
        r#"{{"usageMetadata":{{"promptTokenCount":3}},"serverContent":{{"modelTurn":{{"parts":[{}]}}}},"extra":"#,
        large_parts()
    );
    let paired = [prefix.as_bytes(), br#""\ud83d\ude00"}"#].concat();
    assert!(matches!(GeminiLiveCodec.meter_down(&paired).as_slice(),
        [Metered::Usage(u)] if u.text_in == 3));
    let depth = busbar_plugin_sdk::json::MAX_JSON_DEPTH + 1;
    let too_deep = format!("{}0{}}}", "[".repeat(depth), "]".repeat(depth));
    for suffix in [
        &b"[}"[..],
        b"true} {}",
        b"\"\xff\"}",
        br#""\ud800"}"#,
        too_deep.as_bytes(),
    ] {
        let frame = [prefix.as_bytes(), suffix].concat();
        assert!(GeminiLiveCodec.meter_down(&frame).is_empty());
    }
}

#[test]
fn gemini_requires_each_wire_count_to_fit_signed_int32_before_summing() {
    let accepted = usage_of(json!({
        "promptTokenCount": i32::MAX, "toolUsePromptTokenCount": i32::MAX,
        "responseTokensDetails":[{"modality":"AUDIO", "tokenCount":i32::MAX}]
    }));
    assert_eq!(accepted.text_in, i32::MAX as u64);
    assert_eq!(accepted.audio_out, i32::MAX as u64);
    assert_eq!(
        apart(&accepted),
        [("tool_use_prompt_tokens", i32::MAX as u64)]
    );
    let overflow = u64::from(i32::MAX as u32) + 1;
    for metadata in [
        json!({"promptTokenCount":overflow}),
        json!({"response_token_count":overflow}),
        json!({"totalTokenCount":overflow}),
        json!({"cachedContentTokenCount":overflow}),
        json!({"toolUsePromptTokenCount":overflow}),
        json!({"thoughtsTokenCount":overflow}),
        json!({"promptTokensDetails":[{"token_count":overflow}]}),
    ] {
        let frame = json!({"usageMetadata":metadata}).to_string();
        let full = GeminiLiveCodec.meter_down(frame.as_bytes());
        let mut projected = Vec::<Metered>::new();
        projection::meter(frame.as_bytes(), &mut projected);
        assert!(
            matches!(full.as_slice(), [Metered::Unread(UNREAD_DECODE)]),
            "{frame}"
        );
        assert_eq!(full, projected, "{frame}");
    }
}

/// A malformed tool list never adds a tool-call fee: the calls go unbilled, so the session is marked
/// unread, and the readable report beside it still keeps its own classes.
#[test]
fn malformed_tool_entries_never_add_a_tool_call_fee() {
    for filler in [String::new(), large_parts()] {
        for invalid in ["null", "19", "[]"] {
            let frame = format!(
                r#"{{"unused":[{filler}],"toolCall":{{"functionCalls":[{{}},{invalid}]}},"usageMetadata":{{"responseTokenCount":9}}}}"#
            );
            let units = GeminiLiveCodec.meter_down(frame.as_bytes());
            assert!(
                matches!(
                    units.as_slice(),
                    [Metered::Unread(UNREAD_DECODE), Metered::Usage(u)] if u.text_out == 9
                ),
                "{invalid}: {units:?}"
            );
        }
    }
}

/// Reviewer 1 money ruling (FINAL-REPIN 160363 (c)): a count sent as a JSON string is not the
/// number Google states. It states nothing and marks the report unread, never billed, on the
/// codec and the projection reader alike.
#[test]
fn quoted_gemini_counts_state_nothing_and_mark_the_report_unread() {
    for text in ["12", "1.2e1", "2147483648", "-2", "1.1", "twelve"] {
        let frame = json!({"usageMetadata":{"responseTokensDetails":[{"modality":"AUDIO","tokenCount":text}]}}).to_string();
        let facts = GeminiLiveCodec.meter_down(frame.as_bytes());
        let mut projected = Vec::<Metered>::new();
        projection::meter(frame.as_bytes(), &mut projected);
        assert!(
            matches!(facts.as_slice(), [Metered::Unread(_)]),
            "{text}: {facts:?}"
        );
        assert_eq!(facts, projected, "{text}");
        assert_eq!(
            down(&json!({"usageMetadata":{"responseTokenCount":text}})),
            vec![Metered::Unread(UNREAD_DECODE)],
            "{text}"
        );
    }
}
