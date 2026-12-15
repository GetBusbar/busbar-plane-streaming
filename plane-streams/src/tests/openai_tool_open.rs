// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! A Realtime member's function call is billed when its item is added, a frame too large for the
//! bounded whole-frame reader included: the item's type is read by the selected-field projection.

use crate::codec::ir::codec::peek::MAX_LITE_NODES;
use crate::codec::ir::codec::{MeterDown, Metered, OpenAiRealtimeCodec, UNREAD_DECODE};
use serde_json::json;

/// One `response.output_item.added` whose item, of type `kind`, is too wide for the bounded reader.
fn wide_added(kind: &str) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "type": "response.output_item.added",
        "item": {
            "type": kind,
            "call_id": "c",
            "name": "f",
            "arguments": "",
            "extension": vec![0; MAX_LITE_NODES],
        },
    }))
    .unwrap()
}

/// A function call added past the bounded reader still opens one tool call; any other item opens
/// none.
#[test]
fn an_oversized_function_call_item_still_opens_its_call() {
    assert_eq!(
        OpenAiRealtimeCodec.meter_down(&wide_added("function_call")),
        vec![Metered::ToolOpens(1)]
    );
    assert!(OpenAiRealtimeCodec
        .meter_down(&wide_added("message"))
        .is_empty());
}

/// One `response.output_item.added` too wide for the bounded reader, carrying `item` (raw JSON)
/// where one is given.
fn wide_with(item: Option<&str>) -> Vec<u8> {
    let mut frame = br#"{"type":"response.output_item.added","extension":[0"#.to_vec();
    for _ in 0..MAX_LITE_NODES {
        frame.extend_from_slice(b",0");
    }
    frame.push(b']');
    if let Some(item) = item {
        frame.extend_from_slice(br#","item":"#);
        frame.extend_from_slice(item.as_bytes());
    }
    frame.push(b'}');
    frame
}

/// An oversized added item whose type cannot be read (no item, an item that is no object, no
/// type, a type that is no string) may have opened a call: the unit is marked unread, never
/// billed nothing silently.
#[test]
fn an_oversized_added_item_whose_type_cannot_be_read_is_marked_unread() {
    let unread = [Metered::Unread(UNREAD_DECODE)];
    assert_eq!(OpenAiRealtimeCodec.meter_down(&wide_with(None)), unread);
    for item in [
        r#""function_call""#,
        r#"{"call_id":"c","name":"f"}"#,
        r#"{"type":7,"call_id":"c"}"#,
        r#"{"type":null,"call_id":"c"}"#,
    ] {
        assert_eq!(
            OpenAiRealtimeCodec.meter_down(&wide_with(Some(item))),
            unread,
            "{item}"
        );
    }
    assert!(OpenAiRealtimeCodec
        .meter_down(&wide_with(Some(r#"{"type":"function_call_output"}"#)))
        .is_empty());
}

/// An added item in a frame too deep and too wide for any whole-frame read, and invalid besides,
/// is still recognized by its event type: the unit is marked unread.
#[test]
fn a_malformed_oversized_added_item_is_marked_unread() {
    let depth = busbar_plugin_sdk::json::MAX_JSON_DEPTH + 8;
    let mut frame =
        br#"{"type":"response.output_item.added","item":{"type":"function_call","name":"\ud800"},"deep":"#
            .to_vec();
    frame.extend(std::iter::repeat_n(b'[', depth));
    frame.extend(std::iter::repeat_n(b']', depth));
    frame.extend_from_slice(br#","pad":""#);
    frame.extend(std::iter::repeat_n(b'a', MAX_LITE_NODES));
    frame.extend_from_slice(br#""}"#);
    assert_eq!(
        OpenAiRealtimeCodec.meter_down(&frame),
        vec![Metered::Unread(UNREAD_DECODE)]
    );
}
