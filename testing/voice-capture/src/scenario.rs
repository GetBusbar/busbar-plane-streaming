// SPDX-License-Identifier: Apache-2.0
//! Scenario operations shared by the capture driver and its offline checks.

use serde_json::Value;

pub enum Step<'a> {
    Send(&'a Value),
    Silence(u64),
    Wait(u64),
    WaitFor { spec: &'a str, timeout: u64 },
    Observe { required: Vec<&'a str>, window: u64 },
}

pub fn steps<'a>(scenario: &'a Value, dialect: &str) -> Result<Vec<Step<'a>>, String> {
    let steps = scenario["steps"]
        .as_array()
        .filter(|v| !v.is_empty())
        .ok_or("steps must be a non-empty array")?;
    steps
        .iter()
        .enumerate()
        .map(|(i, value)| {
            let fields = value
                .as_object()
                .ok_or_else(|| format!("step {i} must be an object"))?;
            if fields.len() == 1 {
                if let Some(frame) = fields.get("send").filter(|v| v.is_object()) {
                    return Ok(Step::Send(frame));
                }
                if let Some(ms) = fields.get("wait_ms").and_then(Value::as_u64) {
                    return Ok(Step::Wait(ms));
                }
                if dialect == "gemini" {
                    if let Some(ms) = fields.get("silence_ms").and_then(Value::as_u64) {
                        return Ok(Step::Silence(ms));
                    }
                }
            } else if fields.len() == 2 {
                if let (Some(spec), Some(timeout)) = (
                    fields
                        .get("wait_for")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty()),
                    fields.get("timeout_ms").and_then(Value::as_u64),
                ) {
                    return Ok(Step::WaitFor { spec, timeout });
                }
                if let (Some(names), Some(window)) = (
                    fields
                        .get("observe")
                        .and_then(Value::as_array)
                        .filter(|names| !names.is_empty()),
                    fields.get("window_ms").and_then(Value::as_u64),
                ) {
                    if let Some(required) = names
                        .iter()
                        .map(|name| name.as_str().filter(|s| !s.is_empty()))
                        .collect()
                    {
                        return Ok(Step::Observe { required, window });
                    }
                }
            }
            Err(format!(
                "step {i} needs one valid send, wait_ms, silence_ms, wait_for or observe operation"
            ))
        })
        .collect()
}

/// A wait with several observations accepts one combined frame or separate frames in either order.
pub fn observed(pending: &mut Vec<&str>, event: &Value) -> bool {
    pending.retain(|spec| !matches(event, spec));
    pending.is_empty()
}

/// Match an OpenAI event type or a present Gemini event. A boolean event must be true.
pub fn matches(ev: &Value, spec: &str) -> bool {
    if let Some(status) = spec.strip_prefix("response.done:") {
        return ev.get("type").and_then(Value::as_str) == Some("response.done")
            && ev.pointer("/response/status").and_then(Value::as_str) == Some(status);
    }
    if ev.get("type").and_then(Value::as_str) == Some(spec) {
        return true;
    }
    let mut at = ev;
    for part in spec.split('.') {
        match at.get(part) {
            Some(next) => at = next,
            None => return false,
        }
    }
    match spec {
        "serverContent.interrupted" | "serverContent.turnComplete" => at.as_bool() == Some(true),
        "usageMetadata" => at.is_object(),
        _ => !matches!(at, Value::Null | Value::Bool(false)),
    }
}

#[cfg(test)]
mod match_tests {
    use super::{matches, observed, steps, Step};
    use serde_json::json;

    #[test]
    fn runner_dispatch_reads_the_validated_operations() {
        let script = json!({"steps":[{"send":{"type":"x"}},{"silence_ms":96},{"wait_ms":10},{"wait_for":"response.done:cancelled","timeout_ms":100},{"observe":["serverContent.turnComplete","usageMetadata"],"window_ms":200}]});
        let decoded = steps(&script, "gemini").unwrap();
        let [Step::Send(frame), Step::Silence(96), Step::Wait(10), Step::WaitFor {
            spec: "response.done:cancelled",
            timeout: 100,
        }, Step::Observe {
            required,
            window: 200,
        }] = decoded.as_slice()
        else {
            panic!("unexpected operations")
        };
        assert_eq!(frame["type"], "x");
        let complete = json!({"serverContent":{"turnComplete":true}});
        let usage = json!({"usageMetadata":{"totalTokenCount":1}});
        for events in [[&complete, &usage], [&usage, &complete]] {
            let mut pending = required.clone();
            assert!(!observed(&mut pending, events[0]));
            assert!(observed(&mut pending, events[1]));
        }
        let mut pending = required.clone();
        assert!(observed(
            &mut pending,
            &json!({"serverContent":{"turnComplete":true}, "usageMetadata":{}})
        ));
    }

    #[test]
    fn response_done_checks_the_requested_terminal_status() {
        for status in ["cancelled", "failed", "incomplete", "completed"] {
            let event = json!({"type":"response.done","response":{"status":status}});
            assert!(matches(&event, "response.done"));
            assert_eq!(
                matches(&event, "response.done:cancelled"),
                status == "cancelled"
            );
            assert_eq!(
                matches(&event, "response.done:completed"),
                status == "completed"
            );
        }
        assert!(!matches(
            &json!({"type":"response.created","response":{"status":"completed"}}),
            "response.done:completed"
        ));
    }
    #[test]
    fn gemini_boolean_waits_require_an_event() {
        let path = "serverContent.interrupted";
        assert!(!super::matches(
            &serde_json::json!({"serverContent":{"interrupted":false}}),
            path
        ));
        for value in [
            serde_json::Value::Null,
            serde_json::json!("true"),
            serde_json::json!(1),
        ] {
            assert!(!super::matches(
                &serde_json::json!({"serverContent":{"interrupted":value}}),
                path
            ));
        }
        assert!(super::matches(
            &serde_json::json!({"serverContent":{"interrupted":true}}),
            path
        ));
        assert!(super::matches(
            &serde_json::json!({"setupComplete":{}}),
            "setupComplete"
        ));
    }
}
