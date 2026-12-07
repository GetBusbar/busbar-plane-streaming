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

#![forbid(unsafe_code)]
#![doc(test(attr(forbid(unsafe_code))))]

mod paid_guard;
mod scenario;

use scenario::Step;
use std::fs::{self, File};
use std::io::{ErrorKind, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tungstenite::client::IntoClientRequest;
use tungstenite::http::HeaderValue;
use tungstenite::protocol::frame::coding::CloseCode;
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, WebSocket};

const GEMINI_URL: &str = "wss://generativelanguage.googleapis.com/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent";

/// 96 ms of 16 kHz PCM16 silence is 3072 zero bytes, which base64 writes as 4096 `A`.
const SILENCE_96_MS: &str = include_str!("silence_96ms.b64");

type Ws = WebSocket<MaybeTlsStream<TcpStream>>;

enum Incoming {
    Event(Value),
    Idle,
    Closed,
}

struct Capture {
    ws: Ws,
    out: File,
    start: Instant,
    last_call_id: Option<String>,
    credential: String,
    budget: paid_guard::Budget,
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

    /// Read one frame within `wait`, distinguishing timeout from a normal close. Binary frames are JSON too (Gemini sends them so).
    fn read(&mut self, wait: Duration) -> Result<Incoming, String> {
        set_read_timeout(&mut self.ws, wait.max(Duration::from_millis(1)))?;
        match self.ws.read() {
            Ok(Message::Text(t)) => serde_json::from_str(t.as_str())
                .map(Incoming::Event)
                .map_err(|_| "server sent invalid JSON".to_owned()),
            Ok(Message::Binary(b)) => serde_json::from_slice(&b)
                .map(Incoming::Event)
                .map_err(|_| "server sent invalid JSON".to_owned()),
            Ok(Message::Close(frame)) => {
                if frame.as_ref().is_some_and(|f| f.code != CloseCode::Normal) {
                    return Err("server closed with an unsuccessful WebSocket status".to_owned());
                }
                Ok(Incoming::Closed)
            }
            Ok(_) => Ok(Incoming::Idle),
            Err(tungstenite::Error::Io(e))
                if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
            {
                Ok(Incoming::Idle)
            }
            Err(tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed) => {
                Err("server connection closed before the scenario finished".to_owned())
            }
            Err(_) => Err("WebSocket read failed".to_owned()),
        }
    }

    /// Record frames for the given interval or until the requested observations are complete.
    fn pump(
        &mut self,
        ms: u64,
        mut complete: impl FnMut(Option<&Value>) -> bool,
    ) -> Result<bool, String> {
        let deadline = Instant::now()
            .checked_add(Duration::from_millis(ms))
            .ok_or("wait exceeds the clock range")?;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(false);
            }
            let ev = match self.read(left)? {
                Incoming::Idle => continue,
                Incoming::Closed if complete(None) => return Ok(true),
                Incoming::Closed => {
                    return Err("server closed before the scenario finished".to_owned())
                }
                Incoming::Event(ev) => ev,
            };
            if let Err(e) = self.budget.observe(&ev) {
                self.line("server", "event", ev)?;
                self.line("meta", "note", json!(e.clone()))?;
                let _ = self.ws.close(None);
                return Err(e);
            }
            if let Some(id) = call_id(&ev) {
                self.last_call_id = Some(id);
            }
            let hit = complete(Some(&ev));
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
        Value::String(s) if s == "$tool_call_id" => id.clone_into(s),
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
    // paid-guard: never in CI, once per request digest, capped per run.
    paid_guard::refuse_in_ci(|k| std::env::var(k).ok())?;
    let path = arg(args, "--scenario").ok_or("--scenario PATH is required")?;
    let out_dir = arg(args, "--out").ok_or("--out DIR is required")?;
    let scenario_text = fs::read_to_string(&path).map_err(|e| format!("{path}: {e}"))?;
    let scenario: Value =
        serde_json::from_str(&scenario_text).map_err(|e| format!("{path}: {e}"))?;
    let dialect = scenario["dialect"]
        .as_str()
        .ok_or("scenario has no dialect")?
        .to_owned();

    let steps = scenario::steps(&scenario, &dialect)?;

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
    // The digest of what the capture sends: the scenario, its dialect and family, and the setup (with the model). The
    // record is committed under the kit's captures/ (scenarios/<dialect>/<name>.json -> captures/<dialect>-<name>[-<family>].json).
    let family = arg(args, "--family").unwrap_or_default();
    let setup_text = setup.as_ref().map(Value::to_string).unwrap_or_default();
    let digest = paid_guard::request_digest(&[
        scenario_text.as_bytes(),
        dialect.as_bytes(),
        family.as_bytes(),
        setup_text.as_bytes(),
    ]);
    let scenario_path = Path::new(&path);
    let kit = scenario_path
        .parent()
        .and_then(Path::parent)
        .and_then(Path::parent)
        .ok_or("the scenario is not under <kit>/scenarios/<dialect>/")?;
    let stem = scenario_path
        .file_stem()
        .and_then(|s| s.to_str())
        .ok_or("the scenario has no name")?;
    let suffix = if family.is_empty() {
        String::new()
    } else {
        format!("-{family}")
    };
    let record = kit
        .join("captures")
        .join(format!("{dialect}-{stem}{suffix}.json"));
    paid_guard::refuse_if_captured(
        &record,
        &digest,
        std::env::var("CAPTURE_FORCE").is_ok_and(|v| v == "1"),
    )?;
    let budget = paid_guard::Budget::from_env(|k| std::env::var(k).ok())?;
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
        budget,
    };

    cap.line("meta", "note", json!("WebSocket connected"))?;
    if let Some(setup) = setup {
        cap.send(json!({ "setup": setup }))?;
    }

    for step in steps {
        match step {
            Step::Send(frame) => cap.send(frame.clone())?,
            Step::Silence(ms) => {
                for _ in 0..ms.div_ceil(96) {
                    let frame = json!({"realtimeInput": {"audio": {"mimeType": "audio/pcm;rate=16000", "data": SILENCE_96_MS.trim()}}});
                    cap.send(frame)?;
                    cap.pump(96, |_| false)?;
                }
            }
            Step::Wait(ms) => {
                cap.pump(ms, |_| false)?;
            }
            Step::WaitFor { spec, timeout } => {
                if !cap.pump(timeout, |event| {
                    event.is_some_and(|e| scenario::matches(e, spec))
                })? {
                    cap.line(
                        "meta",
                        "note",
                        json!(format!("TIMEOUT waiting for {spec} ({timeout} ms)")),
                    )?;
                    return Err(format!("scenario timed out waiting for {spec}"));
                }
            }
            Step::Observe {
                mut required,
                window,
            } => {
                // Continue recording later usage updates even after seeing the first report.
                cap.pump(window, |event| match event {
                    Some(event) => {
                        scenario::observed(&mut required, event);
                        false
                    }
                    None => required.is_empty(),
                })?;
                if !required.is_empty() {
                    let missing = required.join(", ");
                    cap.line(
                        "meta",
                        "note",
                        json!(format!("Missing {missing} after {window} ms")),
                    )?;
                    return Err(format!("scenario did not observe {missing}"));
                }
            }
        }
    }
    cap.line("meta", "note", json!("scenario finished"))?;
    let _ = cap.ws.close(None);
    let note = format!("{dialect} {stem}{suffix}: transcript in {out_dir}");
    fs::create_dir_all(kit.join("captures")).map_err(|e| format!("captures: {e}"))?;
    fs::write(
        &record,
        format!("{:#}\n", cap.budget.record(&digest, &note)),
    )
    .map_err(|e| format!("{}: {e}", record.display()))?;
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
