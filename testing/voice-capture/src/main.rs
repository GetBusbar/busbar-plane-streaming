// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! Runs one scenario script (`scenarios/<dialect>/<name>.json`) against a live voice endpoint and writes the frames
//! it sent and saw to `<out>/transcript.jsonl`, in the schema `plane-streams-plugin/tests/voice_capture.rs` checks.
//!
//! A manual tool: it needs a key and fails without one (it never skips and reports success). The key is read from the
//! environment, sent as a header, and never printed or written: the transcript's connect note carries the URL
//! without its query string.
//!
//! ```text
//! voice-capture --scenario scenarios/gemini/tools.json --family 2.5 --out DIR
//! voice-capture --scenario scenarios/openai/tools.json --out DIR      # through busbar
//! ```
//!
//! Environment:
//! - gemini: `GEMINI_API_KEY`, and the model per family in `BUSBAR_CAPTURE_GEMINI_25_MODEL` or
//!   `BUSBAR_CAPTURE_GEMINI_3_MODEL` (a model id as the Live API names it, e.g. `models/...`);
//! - openai (through busbar): `BUSBAR_CAPTURE_URL` (the `ws://` or `wss://` realtime URL of the busbar door) and
//!   `BUSBAR_CAPTURE_TOKEN` (the bearer token busbar accepts).

use std::fs::{self, File};
use std::io::{ErrorKind, Write};
use std::net::TcpStream;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tungstenite::client::IntoClientRequest;
use tungstenite::http::HeaderValue;
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, WebSocket};

const GEMINI_URL: &str = "wss://generativelanguage.googleapis.com/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent";

/// 96 ms of 16 kHz PCM16 silence is 3072 zero bytes, which base64 writes as 4096 `A`.
const SILENCE_96_MS: &str = include_str!("silence_96ms.b64");

type Ws = WebSocket<MaybeTlsStream<TcpStream>>;

struct Capture {
    ws: Ws,
    out: File,
    start: Instant,
    last_call_id: Option<String>,
    credential: String,
}

impl Capture {
    fn line(&mut self, dir: &str, key: &str, body: Value) -> Result<(), String> {
        let t_ms = u64::try_from(self.start.elapsed().as_millis()).unwrap_or(u64::MAX);
        let line = json!({"dir": dir, "t_ms": t_ms, key: body});
        if line.to_string().contains(&self.credential) {
            return Err("refused to record a frame containing the capture credential".to_owned());
        }
        writeln!(self.out, "{line}").map_err(|e| format!("write transcript: {e}"))
    }

    fn send(&mut self, mut frame: Value) -> Result<(), String> {
        if let Some(id) = self.last_call_id.as_deref() {
            substitute(&mut frame, id);
        }
        let text = frame.to_string();
        self.line("client", "event", frame)?;
        self.ws
            .send(Message::text(text))
            .map_err(|_| "WebSocket send failed".to_owned())
    }

    /// Read one frame within `wait`; `None` on timeout. Binary frames are JSON too (Gemini sends them so).
    fn read(&mut self, wait: Duration) -> Result<Option<Value>, String> {
        set_read_timeout(&mut self.ws, wait.max(Duration::from_millis(1)))?;
        match self.ws.read() {
            Ok(Message::Text(t)) => serde_json::from_str(t.as_str())
                .map(Some)
                .map_err(|_| "server sent invalid JSON".to_owned()),
            Ok(Message::Binary(b)) => serde_json::from_slice(&b)
                .map(Some)
                .map_err(|_| "server sent invalid JSON".to_owned()),
            Ok(Message::Close(_)) => Err("server closed before the scenario finished".to_owned()),
            Ok(_) => Ok(None),
            Err(tungstenite::Error::Io(e))
                if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
            {
                Ok(None)
            }
            Err(tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed) => {
                Err("server connection closed before the scenario finished".to_owned())
            }
            Err(_) => Err("WebSocket read failed".to_owned()),
        }
    }

    /// Record every frame until `deadline`, or until one matches `spec` when given. Returns whether one matched.
    fn pump(&mut self, deadline: Instant, spec: Option<&str>) -> Result<bool, String> {
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(false);
            }
            let Some(ev) = self.read(left)? else { continue };
            if let Some(id) = call_id(&ev) {
                self.last_call_id = Some(id);
            }
            let hit = spec.is_some_and(|s| matches(&ev, s));
            self.line("server", "event", ev)?;
            if hit {
                return Ok(true);
            }
        }
    }
}

fn set_read_timeout(ws: &mut Ws, d: Duration) -> Result<(), String> {
    match ws.get_mut() {
        MaybeTlsStream::Plain(s) => s.set_read_timeout(Some(d)),
        MaybeTlsStream::Rustls(s) => s.sock.set_read_timeout(Some(d)),
        _ => return Err("unsupported WebSocket stream".to_owned()),
    }
    .map_err(|_| "could not set WebSocket read timeout".to_owned())
}

/// Match an OpenAI event type or a present Gemini event. A boolean event must be true.
fn matches(ev: &Value, spec: &str) -> bool {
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
        _ => !matches!(at, Value::Null | Value::Bool(false)),
    }
}

/// The call id a tool-call frame carries: Gemini `toolCall.functionCalls[0].id`, OpenAI `call_id` or `item.call_id`.
fn call_id(ev: &Value) -> Option<String> {
    let found = ev
        .pointer("/toolCall/functionCalls/0/id")
        .or_else(|| ev.get("call_id"))
        .or_else(|| ev.pointer("/item/call_id"))?;
    found.as_str().map(str::to_owned)
}

/// Replace every string equal to `$tool_call_id` with the last call id seen.
fn substitute(v: &mut Value, id: &str) {
    match v {
        Value::String(s) if s == "$tool_call_id" => *s = id.to_owned(),
        Value::Array(a) => a.iter_mut().for_each(|x| substitute(x, id)),
        Value::Object(o) => o.values_mut().for_each(|x| substitute(x, id)),
        _ => {}
    }
}

fn arg(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .cloned()
}

fn env(name: &str) -> Result<String, String> {
    std::env::var(name)
        .ok()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| format!("{name} is not set (the capture needs it; it never skips)"))
}

fn run(args: &[String]) -> Result<(), String> {
    let path = arg(args, "--scenario").ok_or("--scenario PATH is required")?;
    let out_dir = arg(args, "--out").ok_or("--out DIR is required")?;
    let scenario: Value =
        serde_json::from_str(&fs::read_to_string(&path).map_err(|e| format!("{path}: {e}"))?)
            .map_err(|e| format!("{path}: {e}"))?;
    let dialect = scenario["dialect"]
        .as_str()
        .ok_or("scenario has no dialect")?
        .to_owned();

    let steps = scenario["steps"]
        .as_array()
        .ok_or("scenario has no steps")?;
    if dialect == "openai" && steps.iter().any(|step| step.get("silence_ms").is_some()) {
        return Err("silence_ms requires the Gemini audio input envelope".to_owned());
    }

    let (url, header, value, setup) = match dialect.as_str() {
        "gemini" => {
            let model_env = match arg(args, "--family").as_deref() {
                Some("2.5") => "BUSBAR_CAPTURE_GEMINI_25_MODEL",
                Some("3") => "BUSBAR_CAPTURE_GEMINI_3_MODEL",
                _ => {
                    return Err(
                        "--family 2.5 or --family 3 is required for a gemini scenario".to_owned(),
                    )
                }
            };
            let mut setup = scenario
                .get("setup")
                .and_then(Value::as_object)
                .ok_or("a gemini scenario needs a setup object")?
                .clone();
            setup.insert("model".to_owned(), Value::String(env(model_env)?));
            (
                GEMINI_URL.to_owned(),
                "x-goog-api-key",
                env("GEMINI_API_KEY")?,
                Some(Value::Object(setup)),
            )
        }
        "openai" => (
            env("BUSBAR_CAPTURE_URL")?,
            "authorization",
            format!("Bearer {}", env("BUSBAR_CAPTURE_TOKEN")?),
            None,
        ),
        other => return Err(format!("unknown dialect {other:?}")),
    };

    let mut request = url
        .as_str()
        .into_client_request()
        .map_err(|_| "invalid capture URL".to_owned())?;
    let mut hv = HeaderValue::from_str(&value)
        .map_err(|_| "the key is not a valid header value".to_owned())?;
    hv.set_sensitive(true);
    request.headers_mut().insert(header, hv);
    let (ws, _) =
        tungstenite::connect(request).map_err(|_| "WebSocket connect failed".to_owned())?;

    fs::create_dir_all(&out_dir).map_err(|e| format!("{out_dir}: {e}"))?;
    let out = File::create(format!("{out_dir}/transcript.jsonl"))
        .map_err(|e| format!("{out_dir}: {e}"))?;
    let mut cap = Capture {
        ws,
        out,
        start: Instant::now(),
        last_call_id: None,
        credential: value.strip_prefix("Bearer ").unwrap_or(&value).to_owned(),
    };

    cap.line("meta", "note", json!("WebSocket connected"))?;
    if let Some(setup) = setup {
        cap.send(json!({ "setup": setup }))?;
    }

    for step in steps {
        if let Some(frame) = step.get("send") {
            cap.send(frame.clone())?;
        } else if let Some(ms) = step.get("silence_ms").and_then(Value::as_u64) {
            for _ in 0..ms.div_ceil(96) {
                let frame = json!({"realtimeInput": {"audio": {"mimeType": "audio/pcm;rate=16000", "data": SILENCE_96_MS.trim()}}});
                cap.send(frame)?;
                cap.pump(Instant::now() + Duration::from_millis(96), None)?;
            }
        } else if let Some(ms) = step.get("wait_ms").and_then(Value::as_u64) {
            cap.pump(Instant::now() + Duration::from_millis(ms), None)?;
        } else if let Some(spec) = step.get("wait_for").and_then(Value::as_str) {
            let ms = step
                .get("timeout_ms")
                .and_then(Value::as_u64)
                .ok_or("wait_for needs timeout_ms")?;
            if !cap.pump(Instant::now() + Duration::from_millis(ms), Some(spec))? {
                cap.line(
                    "meta",
                    "note",
                    json!(format!("TIMEOUT waiting for {spec} ({ms} ms)")),
                )?;
                return Err(format!("scenario timed out waiting for {spec}"));
            }
        }
    }
    cap.line("meta", "note", json!("scenario finished"))?;
    let _ = cap.ws.close(None);
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("voice-capture: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod match_tests {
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
