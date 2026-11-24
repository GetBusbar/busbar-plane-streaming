//! Present but unreadable billed counts bill the usage floor.

use super::gemini::GeminiLiveCodec;
use super::*;
use serde_json::{json, Value};

fn wire(v: &Value) -> Vec<u8> {
    v.to_string().into_bytes()
}

/// Whether `ir` is one usage report billing the floor over a report of `src`'s bytes.
fn floored(ir: &[Metered], src: &Value) -> bool {
    let floor = (src.to_string().len() as u64 / 4).max(1);
    matches!(ir, [Metered::Usage(u)] if u.floor && u.text_out == floor
        && (u.audio_in, u.audio_out, u.text_in, u.image_in, u.video_in, u.cached) == (0, 0, 0, 0, 0, 0))
}

#[test]
fn openai_done_requires_a_response_object_with_optional_usage() {
    for src in [
        json!({"type":"response.done"}),
        json!({"type":"response.done","response":null}),
        json!({"type":"response.done","response":42}),
        json!({"type":"response.done","response":[]}),
    ] {
        assert!(floored(&OpenAiRealtimeCodec.meter_down(&wire(&src)), &src));
    }
    for response in [json!({}), json!({"usage":null})] {
        let src = json!({"type":"response.done","response":response});
        assert_eq!(
            OpenAiRealtimeCodec.meter_down(&wire(&src)),
            vec![Metered::Usage(IrDuplexUsage::default())]
        );
    }
}

#[test]
fn openai_realtime_bills_the_floor_for_a_stringified_count() {
    for usage in [
        json!({"input_tokens": "1500", "output_tokens": 9}),
        json!({"input_tokens": 10, "output_tokens": 9, "input_token_details": {"audio_tokens": "8"}}),
        json!({"input_tokens": 10, "output_tokens": 9, "input_token_details": {"cached_tokens": "3"}}),
    ] {
        let src = json!({"type": "response.done", "response": {"usage": usage}});
        let ir = OpenAiRealtimeCodec.meter_down(&wire(&src));
        assert!(
            floored(&ir, &src),
            "{usage} bills the floor, never zero: {ir:?}"
        );
    }
}

#[test]
fn openai_realtime_absent_counts_still_read_as_zero() {
    let src = json!({"type": "response.done", "response": {"usage": {"output_tokens": 9}}});
    let ir = OpenAiRealtimeCodec.meter_down(&wire(&src));
    let [Metered::Usage(u)] = ir.as_slice() else {
        panic!("expected Usage, got {ir:?}")
    };
    assert_eq!((u.text_in, u.text_out, u.cached), (0, 9, 0));
}

#[test]
fn openai_realtime_floors_an_unreadable_aggregate_even_with_valid_directional_counts() {
    for total in [json!(-1), json!(2.5), json!("19")] {
        let src = json!({
            "type": "response.done",
            "response": {"usage": {"total_tokens": total, "input_tokens": 10, "output_tokens": 9}}
        });
        assert!(floored(&OpenAiRealtimeCodec.meter_down(&wire(&src)), &src));
    }
}

#[test]
fn gemini_live_bills_the_floor_for_a_stringified_count() {
    for um in [
        json!({"promptTokenCount": "95", "responseTokenCount": 50}),
        json!({"promptTokenCount": 95, "responseTokenCount": 50, "cachedContentTokenCount": "5"}),
        json!({"promptTokensDetails": [{"modality": "AUDIO", "tokenCount": "80"}]}),
    ] {
        let src = json!({"usageMetadata": um});
        let ir = GeminiLiveCodec.meter_down(&wire(&src));
        assert!(
            floored(&ir, &src),
            "{um} bills the floor, never zero: {ir:?}"
        );
    }
}

#[test]
fn gemini_live_absent_counts_still_read_as_zero() {
    let src = json!({"usageMetadata": {"responseTokenCount": 50}});
    let ir = GeminiLiveCodec.meter_down(&wire(&src));
    let [Metered::Usage(u)] = ir.as_slice() else {
        panic!("expected Usage, got {ir:?}")
    };
    assert_eq!((u.text_in, u.text_out, u.cached), (0, 50, 0));
}

#[test]
fn openai_realtime_checks_the_consumed_usage_detail_objects() {
    for member in ["input_token_details", "output_token_details"] {
        for details in [json!(42), json!("unknown"), json!([]), json!(false)] {
            let src = json!({
                "type": "response.done",
                "response": {"usage": {"input_tokens": 10, "output_tokens": 9, (member): details}}
            });
            assert!(floored(&OpenAiRealtimeCodec.meter_down(&wire(&src)), &src));
        }
    }

    let src = json!({
        "type": "response.done",
        "response": {"usage": {
            "input_tokens": 10,
            "input_token_details": {"audio_tokens": null, "cached_tokens_details": "opaque"},
            "output_token_details": null
        }}
    });
    let ir = OpenAiRealtimeCodec.meter_down(&wire(&src));
    assert!(matches!(ir.as_slice(), [Metered::Usage(u)] if !u.floor && u.text_in == 10));
}

/// Present usage that is not an object bills the floor in both dialects.
#[test]
fn a_present_usage_that_is_not_an_object_bills_the_floor_in_both_dialects() {
    for usage in [json!("n/a"), json!(42), json!([1, 2])] {
        let src = json!({"type": "response.done", "response": {"usage": usage}});
        let ir = OpenAiRealtimeCodec.meter_down(&wire(&src));
        assert!(
            floored(&ir, &src),
            "OpenAI usage {usage} bills the floor: {ir:?}"
        );
        let src = json!({"usageMetadata": usage});
        let ir = GeminiLiveCodec.meter_down(&wire(&src));
        assert!(
            floored(&ir, &src),
            "Gemini usageMetadata {usage} bills the floor: {ir:?}"
        );
    }
    let src = json!({"type": "response.done", "response": {"usage": null}});
    let ir = OpenAiRealtimeCodec.meter_down(&wire(&src));
    assert!(
        matches!(ir.as_slice(), [Metered::Usage(u)] if !u.floor && *u == IrDuplexUsage::default()),
        "a null OpenAI usage is no report: {ir:?}"
    );
    let ir = GeminiLiveCodec.meter_down(&wire(&json!({"usageMetadata": null})));
    assert!(
        ir.iter()
            .all(|m| matches!(m, Metered::Usage(u) if !u.floor)),
        "a null Gemini usageMetadata bills no floor: {ir:?}"
    );
}

#[test]
fn openai_bills_only_exact_decimal_counts() {
    for (raw, expected) in [
        ("64.0", Some(64)),
        ("12000e-3", Some(12)),
        ("0.12e2", Some(12)),
        ("-0.00e54", Some(0)),
        ("1.00000000000000000001", None),
        ("1e-999999999999999999999", None),
        ("-1e-9999", None),
        ("9007199254740991.0", Some(9_007_199_254_740_991)),
        ("9007199254740992.0", None),
        ("9007199254740992", Some(9_007_199_254_740_992)),
        ("18446744073709551615", Some(u64::MAX)),
        ("18446744073709551616", None),
    ] {
        let frame = format!(
            r#"{{"type":"response.done","response":{{"usage":{{"output_tokens":{raw}}}}}}}"#
        );
        let result = OpenAiRealtimeCodec.meter_down(frame.as_bytes());
        let [Metered::Usage(usage)] = result.as_slice() else {
            panic!("{raw}: {result:?}")
        };
        assert_eq!((!usage.floor).then_some(usage.text_out), expected, "{raw}");
    }
}
