// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! ONE GEMINI REPORT, ONE PRICE, WHICHEVER DOOR. The plane has two readers of Gemini Live's
//! `usageMetadata`, and both bill:
//!
//! - the DIRECT door (a Live caller on a Live member): `GeminiLiveCodec`'s meter
//!   (`codec/ir/codec/gemini/mod.rs` `usage_from_metadata`, its oversized-frame `projection`),
//!   whose `Metered::Usage` the session pump settles;
//! - the BRIDGE door (an OpenAI Realtime caller on a Live member): the event reader
//!   `dialect::gemini_live::read::down` (`Reader::usage`), whose `Down::Usage` the duplex settles.
//!
//! Each fixture is fed through both; the per-class counts must be equal. A difference means the
//! same Gemini traffic costs a different amount depending on the door the caller used.
//!
//! Owner rule UNREADABLE USAGE: usage that cannot be read is never estimated. A report neither door
//! can read states NOTHING through either door (no byte floor), and the turn it rides on still ends.

use crate::codec::ir::codec::gemini::GeminiLiveCodec;
use crate::codec::ir::codec::peek::MAX_LITE_NODES;
use crate::codec::ir::codec::{MeterDown, Metered};
use crate::codec::ir::usage::IrDuplexUsage;
use crate::dialect::gemini_live::read::down;
use crate::ir::event::Down;
use serde_json::{json, Value};

/// What the direct door bills off one far frame: its last usage report, and whether it ends the
/// turn (the pump settles the turn's last report at its end).
fn direct(frame: &[u8]) -> (Option<IrDuplexUsage>, bool) {
    let mut usage = None;
    let mut ends = false;
    for fact in GeminiLiveCodec.meter_down(frame) {
        match fact {
            Metered::Usage(u) => usage = Some(u),
            Metered::TurnEnd => ends = true,
            Metered::Unread(_) | Metered::ToolOpens(_) => {}
        }
    }
    (usage, ends)
}

/// What the bridge door bills off the same frame: the reader's last `Down::Usage` and whether a
/// `Down::TurnComplete` ends the turn. A frame the reader refuses states nothing (owner rule
/// UNREADABLE USAGE: no byte floor) and, read by this reader alone, shows no turn end: keeping that
/// turn end is the duplex's to do.
fn bridge(frame: &[u8]) -> (Option<IrDuplexUsage>, bool) {
    let arena = bumpalo::Bump::new();
    let Some(read) = down(frame, &arena) else {
        return (None, false);
    };
    let mut usage = None;
    let mut ends = false;
    if let Down::Batch(events) = &read.event.kind {
        for event in events.iter() {
            match event {
                Down::Usage(u) => usage = Some(*u),
                Down::TurnComplete => ends = true,
                _ => {}
            }
        }
    }
    (usage, ends)
}

fn frame(meta: Value) -> Vec<u8> {
    json!({ "usageMetadata": meta }).to_string().into_bytes()
}

fn modality(name: &str, n: u64) -> Value {
    json!({ "modality": name, "tokenCount": n })
}

/// The usage blocks: every documented `UsageMetadata` field, alone and together.
fn fixtures() -> Vec<(&'static str, Value)> {
    vec![
        (
            "text only",
            json!({
                "promptTokenCount": 10,
                "responseTokenCount": 5,
                "totalTokenCount": 15,
                "promptTokensDetails": [modality("TEXT", 10)],
                "responseTokensDetails": [modality("TEXT", 5)],
            }),
        ),
        (
            "audio in and out",
            json!({
                "promptTokenCount": 100,
                "responseTokenCount": 50,
                "totalTokenCount": 150,
                "promptTokensDetails": [modality("AUDIO", 80), modality("TEXT", 20)],
                "responseTokensDetails": [modality("AUDIO", 50)],
            }),
        ),
        (
            "mixed modalities",
            json!({
                "promptTokenCount": 300,
                "responseTokenCount": 40,
                "totalTokenCount": 340,
                "promptTokensDetails": [
                    modality("TEXT", 20),
                    modality("AUDIO", 100),
                    modality("IMAGE", 80),
                    modality("VIDEO", 100),
                ],
                "responseTokensDetails": [modality("TEXT", 10), modality("AUDIO", 30)],
            }),
        ),
        (
            "unidentified modality rows",
            json!({
                "promptTokenCount": 30,
                "responseTokenCount": 3,
                "promptTokensDetails": [
                    modality("MODALITY_UNSPECIFIED", 10),
                    { "tokenCount": 5 },
                    modality("DOCUMENT", 15),
                ],
            }),
        ),
        (
            "cached content",
            json!({
                "promptTokenCount": 200,
                "cachedContentTokenCount": 120,
                "responseTokenCount": 10,
                "totalTokenCount": 210,
                "promptTokensDetails": [modality("TEXT", 50), modality("AUDIO", 150)],
                "cacheTokensDetails": [modality("AUDIO", 100), modality("TEXT", 20)],
            }),
        ),
        (
            "cached content without its breakdown",
            json!({
                "promptTokenCount": 40,
                "cachedContentTokenCount": 60,
                "responseTokenCount": 4,
            }),
        ),
        (
            "unreadable cache breakdown",
            json!({
                "promptTokenCount": 40,
                "cachedContentTokenCount": 30,
                "responseTokenCount": 4,
                "cacheTokensDetails": "not a list",
            }),
        ),
        (
            "thoughts",
            json!({
                "promptTokenCount": 10,
                "responseTokenCount": 20,
                "thoughtsTokenCount": 30,
                "totalTokenCount": 60,
            }),
        ),
        (
            "tool use prompt",
            json!({
                "promptTokenCount": 10,
                "toolUsePromptTokenCount": 7,
                "responseTokenCount": 5,
                "totalTokenCount": 22,
            }),
        ),
        (
            "tool use prompt with modality rows",
            json!({
                "promptTokenCount": 10,
                "toolUsePromptTokenCount": 9,
                "toolUsePromptTokensDetails": [modality("TEXT", 4), modality("AUDIO", 5)],
                "responseTokenCount": 5,
            }),
        ),
        (
            "missing details, response count missing",
            json!({ "promptTokenCount": 9, "totalTokenCount": 20 }),
        ),
        (
            "missing details, prompt count missing",
            json!({ "responseTokenCount": 9, "totalTokenCount": 20 }),
        ),
        ("only a total", json!({ "totalTokenCount": 33 })),
        ("an empty report", json!({})),
        (
            "details exceed their scalars, total exceeds both",
            json!({
                "promptTokenCount": 50,
                "responseTokenCount": 10,
                "totalTokenCount": 200,
                "promptTokensDetails": [modality("AUDIO", 70), modality("TEXT", 10)],
                "responseTokensDetails": [modality("AUDIO", 4)],
            }),
        ),
        (
            "details fall short of their scalars, total below their sum",
            json!({
                "promptTokenCount": 90,
                "responseTokenCount": 30,
                "totalTokenCount": 50,
                "promptTokensDetails": [modality("AUDIO", 20)],
                "responseTokensDetails": [modality("AUDIO", 10)],
            }),
        ),
        (
            "snake_case spellings",
            json!({
                "prompt_token_count": 12,
                "response_token_count": 6,
                "cached_content_token_count": 4,
                "tool_use_prompt_token_count": 2,
                "thoughts_token_count": 1,
                "total_token_count": 21,
                "prompt_tokens_details": [{ "modality": "AUDIO", "token_count": 8 }],
                "response_tokens_details": [{ "modality": "AUDIO", "token_count": 6 }],
            }),
        ),
        (
            "an unreadable breakdown states nothing",
            json!({ "promptTokenCount": 10, "promptTokensDetails": "x" }),
        ),
        (
            "an unreadable count states nothing",
            json!({ "promptTokenCount": "ten", "responseTokenCount": 1 }),
        ),
    ]
}

/// The fixtures whose report cannot be read: owner rule UNREADABLE USAGE, they state nothing.
const UNREADABLE: [&str; 2] = [
    "an unreadable breakdown states nothing",
    "an unreadable count states nothing",
];

/// Every usage block bills the same classes through the direct and the bridge door; a block that
/// cannot be read states nothing through either (never a byte floor).
#[test]
fn every_gemini_usage_block_bills_equal_classes_through_both_doors() {
    let mut differ = Vec::new();
    for (name, meta) in fixtures() {
        let bytes = frame(meta);
        let (direct, _) = direct(&bytes);
        let (bridge, _) = bridge(&bytes);
        let readable = !UNREADABLE.contains(&name);
        assert_eq!(
            direct.is_some(),
            readable,
            "{name}: the direct door states a report exactly when it reads one: {direct:?}"
        );
        assert_eq!(
            bridge.is_some(),
            readable,
            "{name}: the bridge door states a report exactly when it reads one: {bridge:?}"
        );
        if direct != bridge {
            differ.push(format!("{name}: direct {direct:?} != bridge {bridge:?}"));
        }
    }
    assert!(differ.is_empty(), "{}", differ.join("\n"));
}

/// The same block riding beside `turnComplete` settles that turn equally through both doors.
#[test]
fn a_report_beside_the_turn_end_bills_equal_classes_through_both_doors() {
    let mut differ = Vec::new();
    for (name, meta) in fixtures() {
        let bytes = json!({ "serverContent": { "turnComplete": true }, "usageMetadata": meta })
            .to_string()
            .into_bytes();
        // (usage, ends the turn): a report neither door can read states nothing in both, and the
        // turn it rides on still ends in both (today the bridge reader refuses the whole frame and
        // loses the turn end).
        let direct = direct(&bytes);
        let bridge = bridge(&bytes);
        assert!(direct.1, "{name}: the direct door saw no turn end");
        if direct != bridge {
            differ.push(format!("{name}: direct {direct:?} != bridge {bridge:?}"));
        }
    }
    assert!(differ.is_empty(), "{}", differ.join("\n"));
}

/// Three running reports in one turn: each is read equally, and the turn's final stated totals
/// (the last report before the turn end, which both doors settle) are equal.
#[test]
fn a_cumulative_sequence_of_three_reports_settles_equal_final_totals() {
    let reports = [
        json!({ "usageMetadata": {
            "promptTokenCount": 40, "responseTokenCount": 2, "totalTokenCount": 42,
            "promptTokensDetails": [modality("AUDIO", 30), modality("TEXT", 10)],
            "responseTokensDetails": [modality("AUDIO", 2)],
        }}),
        json!({ "usageMetadata": {
            "promptTokenCount": 40, "responseTokenCount": 9, "totalTokenCount": 49,
            "promptTokensDetails": [modality("AUDIO", 30), modality("TEXT", 10)],
            "responseTokensDetails": [modality("AUDIO", 7), modality("TEXT", 2)],
        }}),
        json!({ "serverContent": { "turnComplete": true }, "usageMetadata": {
            "promptTokenCount": 40, "responseTokenCount": 25, "thoughtsTokenCount": 3,
            "cachedContentTokenCount": 10, "totalTokenCount": 68,
            "promptTokensDetails": [modality("AUDIO", 30), modality("TEXT", 10)],
            "cacheTokensDetails": [modality("TEXT", 10)],
            "responseTokensDetails": [modality("AUDIO", 20), modality("TEXT", 5)],
        }}),
    ];
    let (mut direct_last, mut bridge_last) = (None, None);
    for (at, report) in reports.iter().enumerate() {
        let bytes = report.to_string().into_bytes();
        let (d, d_ends) = direct(&bytes);
        let (b, b_ends) = bridge(&bytes);
        assert_eq!(d, b, "report {at}: the doors read different classes");
        assert_eq!(d_ends, at == 2, "report {at}: direct turn end");
        assert_eq!(b_ends, at == 2, "report {at}: bridge turn end");
        direct_last = d.or(direct_last);
        bridge_last = b.or(bridge_last);
    }
    let settled = direct_last.expect("the direct door settles a report");
    assert_eq!(Some(settled), bridge_last, "the final stated totals differ");
}

/// A well-formed frame whose report is readable but whose other members exceed the bounded
/// whole-frame reader: the direct door projects the report and bills it exactly; the bridge door's
/// reader refuses the whole frame (it used to bill the duplex's byte floor, which the owner rule
/// UNREADABLE USAGE removes): the readable report must be read and billed exactly there too.
#[test]
fn an_oversized_frame_bills_its_report_equal_through_both_doors() {
    let calls = vec!["{}"; MAX_LITE_NODES].join(",");
    let bytes = format!(
        r#"{{"toolCall":{{"functionCalls":[{calls}]}},"usageMetadata":{{"promptTokenCount":4,"responseTokenCount":2}}}}"#
    )
    .into_bytes();
    let (direct, _) = direct(&bytes);
    let (bridge, _) = bridge(&bytes);
    assert_eq!(
        direct, bridge,
        "the doors bill an oversized frame differently"
    );
}
