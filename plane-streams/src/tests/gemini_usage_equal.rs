// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! ONE GEMINI REPORT, ONE PRICE, WHICHEVER DOOR, for a frame the bridge's whole-frame reader refuses,
//! whatever the refusal's cause: its size (too many nodes) or its shape (a `goAway` without
//! `timeLeft`). Equality is the rule, not the refusal's cause (designer 1A, 24 Nov 22:15, p1).
//! The plane has two readers of Gemini Live's `usageMetadata`:
//!
//! - the DIRECT door (a Live caller on a Live member): `GeminiLiveCodec`'s meter, whose
//!   oversized-frame `projection` reads the report of a frame too large for the whole-frame reader;
//! - the BRIDGE door (an OpenAI Realtime caller on a Live member): the event reader
//!   `dialect::gemini_live::read::down`, whose `Down::Usage` the duplex states and whose
//!   `Down::UsageUnread` marks the unit; a frame it refuses states nothing and marks the unit only
//!   when the frame names a usage report (`dialect/duplex.rs`, `far_end_piece_into`, s5).
//!
//! The same refused frame must read the same through both: its report stated exactly, or, when
//! the report cannot be read, one unread mark and nothing stated (owner rule UNREADABLE USAGE).

use crate::codec::ir::codec::gemini::GeminiLiveCodec;
use crate::codec::ir::codec::peek::{Head, MAX_LITE_NODES};
use crate::codec::ir::codec::{MeterDown, Metered, UNREAD_DECODE};
use crate::codec::ir::config::SessionConfig;
use crate::codec::ir::usage::IrDuplexUsage;
use crate::dialect::gemini_live::read::down;
use crate::dialect::Duplex;
use crate::ir::event::Down;
use crate::session_unit::{Plan, UsageUnread};

/// What one door reads off one far frame: its last usage report, whether it marks the unit unread,
/// and whether it ends the turn.
type Read = (Option<IrDuplexUsage>, bool, bool);

/// What the direct door reads off one far frame.
fn direct(frame: &[u8]) -> Read {
    let (mut usage, mut unread, mut ends) = (None, false, false);
    for fact in GeminiLiveCodec.meter_down(frame) {
        match fact {
            Metered::Usage(u) => usage = Some(u),
            Metered::Unread(_) => unread = true,
            Metered::TurnEnd => ends = true,
            Metered::ToolOpens(_) => {}
        }
    }
    (usage, unread, ends)
}

/// What the bridge door reads off the same frame: the reader's last `Down::Usage`, a
/// `Down::UsageUnread`, and a `Down::TurnComplete`; a frame the reader refuses states nothing and
/// marks the unit only when it names a usage report, as `Duplex::far_end_piece_into` does.
fn bridge_reads(frame: &[u8]) -> Read {
    let arena = bumpalo::Bump::new();
    let Some(read) = down(frame, &arena) else {
        let names_usage = Head::read_naming(frame, &["usageMetadata", "usage_metadata"])
            .is_some_and(|head| head.named);
        return (None, names_usage, false);
    };
    let (mut usage, mut unread, mut ends) = (None, false, false);
    if let Down::Batch(events) = &read.event.kind {
        for event in events.iter() {
            match event {
                Down::Usage(u) => usage = Some(*u),
                Down::UsageUnread => unread = true,
                Down::TurnComplete => ends = true,
                _ => {}
            }
        }
    }
    (usage, unread, ends)
}

/// A well-formed frame whose other members exceed the bounded whole-frame reader, carrying
/// `report` as its `usageMetadata`.
fn oversized(report: &str) -> Vec<u8> {
    let calls = vec!["{}"; MAX_LITE_NODES].join(",");
    format!(r#"{{"toolCall":{{"functionCalls":[{calls}]}},"usageMetadata":{report}}}"#).into_bytes()
}

const REPORT: &str = r#"{"promptTokenCount":4,"responseTokenCount":2}"#;

/// A well-formed frame whose report is readable but whose other members exceed the bounded
/// whole-frame reader: the direct door projects the report and states it exactly; the bridge door
/// must read and state that same report, never mark it unread.
#[test]
fn an_oversized_frame_bills_its_report_equal_through_both_doors() {
    let bytes = oversized(REPORT);
    let direct_read = direct(&bytes);
    assert!(
        direct_read.0.is_some() && !direct_read.1,
        "the direct door reads the report: {direct_read:?}"
    );
    assert_eq!(
        direct_read,
        bridge_reads(&bytes),
        "the doors bill an oversized frame differently"
    );

    // A frame refused for its SHAPE, not its size: a `goAway` without `timeLeft` that names usage.
    // The direct door bills its report; the bridge door must bill it equal (designer 1A 22:15, p1).
    let shape = br#"{"goAway":{},"usageMetadata":{"responseTokenCount":7}}"#;
    let direct_shape = direct(shape);
    assert!(
        direct_shape.0.is_some() && !direct_shape.1,
        "the direct door bills the report of a frame refused for its shape: {direct_shape:?}"
    );
    assert_eq!(
        direct_shape,
        bridge_reads(shape),
        "the doors bill a frame refused for its shape differently"
    );
}

/// An OpenAI Realtime caller's bridge to a Live member, its setup complete.
fn live_bridge() -> Duplex {
    let mut unit = Duplex::new(
        SessionConfig {
            model: Some("test".into()),
            ..Default::default()
        },
        Default::default(),
    );
    let mut p = Plan::default();
    unit.configure(&mut p);
    unit.far_end_piece_into(br#"{"setupComplete":{}}"#, &mut p);
    unit
}

/// What the bridge's unit states after `frames`, in order.
fn after(frames: &[&[u8]]) -> Duplex {
    let mut unit = live_bridge();
    for frame in frames {
        unit.far_end_piece_into(frame, &mut Plan::default());
    }
    unit
}

/// THE RULE A REFUSED FRAME NAMING USAGE FOLLOWS on the bridge door. A frame the whole-frame reader
/// refuses, for any cause (its size or its shape), that names `usageMetadata` / `usage_metadata` is
/// read as the direct door's meter reads it (designer 1A 22:15, p1: equality is the rule, not the
/// refusal's cause):
/// - the meter reads its report: the report is stated, equal to the same report read whole, and the
///   unit is not marked;
/// - the meter cannot read its report: nothing is stated and the unit carries one LEDGER_UNREAD mark
///   (s5's mark, `decode` on `gemini_live`); never a statement and a mark for one report, never two
///   marks.
///
/// A frame refused for its shape rather than its size (a `goAway` without `timeLeft`) follows the
/// same rule: a report the meter reads is stated, equal to the same report read whole, and the unit
/// is not marked; a report it cannot read marks the unit once and states nothing.
#[test]
fn a_refused_frame_naming_usage_is_stated_when_the_meter_reads_it_and_marked_once_when_not() {
    let mark = Some(UsageUnread {
        reason: UNREAD_DECODE,
        dialect: crate::provider::GEMINI_LIVE,
    });
    let whole = format!(r#"{{"usageMetadata":{REPORT}}}"#).into_bytes();
    let read_whole = after(&[whole.as_slice()]).units();
    assert_ne!(
        read_whole.totals, [0; 10],
        "the report read whole is stated"
    );

    let projected = after(&[oversized(REPORT).as_slice()]).units();
    assert_eq!(
        projected.totals, read_whole.totals,
        "a refused frame whose report the meter reads states it, equal on both doors"
    );
    assert_eq!(projected.unread, None, "and marks nothing");

    let unreadable = oversized(r#""n/a""#);
    assert_eq!(
        direct(&unreadable),
        (None, true, false),
        "the direct door marks it"
    );
    let marked = after(&[unreadable.as_slice(), unreadable.as_slice()]).units();
    assert_eq!(
        marked.totals, [0; 10],
        "an unreadable report states nothing"
    );
    assert_eq!(marked.unread, mark, "and marks the unit once");

    let alone = br#"{"usageMetadata":{"responseTokenCount":7}}"#;
    let read_alone = after(&[alone.as_slice()]).units();
    assert_ne!(
        read_alone.totals, [0; 10],
        "that report read whole is stated"
    );
    let shape = br#"{"goAway":{},"usageMetadata":{"responseTokenCount":7}}"#;
    let refused = after(&[shape.as_slice()]).units();
    assert_eq!(
        refused.totals, read_alone.totals,
        "a frame refused for its shape states its report, equal on both doors"
    );
    assert_eq!(refused.unread, None, "and marks nothing");
    let shape_unreadable = br#"{"goAway":{},"usageMetadata":"n/a"}"#;
    assert_eq!(
        direct(shape_unreadable),
        (None, true, false),
        "the direct door marks a frame refused for its shape whose report it cannot read"
    );
    let marked = after(&[shape_unreadable.as_slice(), shape_unreadable.as_slice()]).units();
    assert_eq!(marked.totals, [0; 10], "its report states nothing");
    assert_eq!(marked.unread, mark, "and marks the unit once");
}
