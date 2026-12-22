// SPDX-License-Identifier: Apache-2.0
//! Paid-capture guard for the voice capture driver: blocks runs in CI, deduplicates by request
//! digest unless `CAPTURE_FORCE=1`, and enforces per-run response/token/USD ceilings.

use std::fs;
use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Stdio};

use serde_json::{json, Value};

/// Refuses when any CI marker is set in the environment `get` reads.
pub fn refuse_in_ci(get: impl Fn(&str) -> Option<String>) -> Result<(), String> {
    for name in ["CI", "GITLAB_CI", "CI_JOB_ID"] {
        if get(name).is_some_and(|v| !v.is_empty()) {
            return Err(format!(
                "a paid capture never runs in CI ({name} is set): run it once from the Mac"
            ));
        }
    }
    Ok(())
}

/// sha256 over every part in order, each length-prefixed so no two inputs share a digest; lowercase hex.
pub fn request_digest(parts: &[&[u8]]) -> String {
    let spawn = |prog: &str, args: &[&str]| {
        Command::new(prog)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
    };
    let mut child = match spawn("sha256sum", &[]) {
        Ok(child) => child,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            spawn("shasum", &["-a", "256"]).expect("run shasum -a 256")
        }
        Err(e) => panic!("run sha256sum: {e}"),
    };
    {
        let mut stdin = child.stdin.take().expect("stdin pipe");
        for part in parts {
            write!(stdin, "{}:", part.len()).expect("write part length");
            stdin.write_all(part).expect("write part bytes");
        }
    }
    let output = child.wait_with_output().expect("wait for sha256 tool");
    assert!(
        output.status.success(),
        "sha256 tool failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let hex = String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .next()
        .expect("sha256 hex digest")
        .to_ascii_lowercase();
    assert_eq!(hex.len(), 64, "sha256 digest must be 64 hex chars: {hex}");
    hex
}

/// Refuses when the committed record at `record` already holds `digest`, unless `force`.
pub fn refuse_if_captured(record: &Path, digest: &str, force: bool) -> Result<(), String> {
    if force {
        return Ok(());
    }
    // Only a record that does not exist means "not captured": one that cannot be read refuses.
    let text = match fs::read_to_string(record) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("{}: {e}", record.display())),
    };
    let held: Value =
        serde_json::from_str(&text).map_err(|e| format!("{}: {e}", record.display()))?;
    if held["request_digest"].as_str() == Some(digest) {
        return Err(format!(
            "{} already holds request {}: replay it (CAPTURE_FORCE=1 re-captures)",
            record.display(),
            digest.get(..16).unwrap_or(digest)
        ));
    }
    Ok(())
}

/// The per-run cap. Responses are counted at OpenAI `response.created` and Gemini `serverContent.turnComplete`; tokens
/// from OpenAI `response.done` usage and every Gemini `usageMetadata.totalTokenCount` (summed, an over-estimate if
/// the server reports running totals). USD is each provider's tokens times its dearest list price, an over-estimate;
/// `CAPTURE_USD_PER_MTOK` replaces both prices.
pub struct Budget {
    max_responses: u64,
    max_tokens: u64,
    max_usd: f64,
    usd_per_mtok: Option<f64>,
    responses: u64,
    tokens: u64,
    usd: f64,
}

/// The highest Realtime list price per million tokens: audio output.
const OPENAI_USD_PER_MTOK: f64 = 64.0;
/// The highest Live list price per million tokens: audio output.
const GEMINI_USD_PER_MTOK: f64 = 12.0;

impl Budget {
    /// Caps from `CAPTURE_MAX_REQUESTS` (default 8), `CAPTURE_MAX_TOKENS` (100000), `CAPTURE_MAX_USD` (1) and the
    /// price from `CAPTURE_USD_PER_MTOK` (default 64 for OpenAI and 12 for Gemini tokens).
    pub fn from_env(get: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let num = |name: &str| -> Result<Option<f64>, String> {
            match get(name) {
                None => Ok(None),
                Some(v) => v
                    .parse::<f64>()
                    .ok()
                    .filter(|n| n.is_finite() && *n > 0.0)
                    .map(Some)
                    .ok_or_else(|| format!("{name} must be a positive number")),
            }
        };
        Ok(Self {
            max_responses: num("CAPTURE_MAX_REQUESTS")?.unwrap_or(8.0) as u64,
            max_tokens: num("CAPTURE_MAX_TOKENS")?.unwrap_or(100_000.0) as u64,
            max_usd: num("CAPTURE_MAX_USD")?.unwrap_or(1.0),
            usd_per_mtok: num("CAPTURE_USD_PER_MTOK")?,
            responses: 0,
            tokens: 0,
            usd: 0.0,
        })
    }

    /// Counts one server frame; `Err` names the cap it went past.
    pub fn observe(&mut self, event: &Value) -> Result<(), String> {
        if event["type"] == "response.created" || event["serverContent"]["turnComplete"] == true {
            self.responses = self.responses.saturating_add(1);
        }
        let gemini = &event["usageMetadata"]["totalTokenCount"];
        self.spend(gemini, GEMINI_USD_PER_MTOK);
        if event["type"] == "response.done" {
            let openai = &event["response"]["usage"]["total_tokens"];
            self.spend(openai, OPENAI_USD_PER_MTOK);
        }
        if self.responses > self.max_responses {
            return Err(format!(
                "cap: {} responses > CAPTURE_MAX_REQUESTS {}",
                self.responses, self.max_responses
            ));
        }
        if self.tokens > self.max_tokens {
            return Err(format!(
                "cap: {} tokens > CAPTURE_MAX_TOKENS {}",
                self.tokens, self.max_tokens
            ));
        }
        if self.usd() > self.max_usd {
            return Err(format!(
                "cap: est. USD {:.4} > CAPTURE_MAX_USD {}",
                self.usd(),
                self.max_usd
            ));
        }
        Ok(())
    }

    /// Counts a report of `total` tokens at `list` USD per million, or at the operator's own price.
    fn spend(&mut self, total: &Value, list: f64) {
        let tokens = total.as_u64().unwrap_or(0);
        self.tokens = self.tokens.saturating_add(tokens);
        self.usd += tokens as f64 * self.usd_per_mtok.unwrap_or(list) / 1e6;
    }

    /// The estimated spend so far.
    pub fn usd(&self) -> f64 {
        self.usd
    }

    /// The committed capture record: the digest, what was spent and the caps.
    pub fn record(&self, digest: &str, note: &str) -> Value {
        json!({
            "request_digest": digest,
            "note": note,
            "responses": self.responses,
            "tokens": self.tokens,
            "usd_estimate": (self.usd() * 1e4).round() / 1e4,
            "caps": {"requests": self.max_responses, "tokens": self.max_tokens, "usd": self.max_usd},
        })
    }
}
