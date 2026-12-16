// SPDX-License-Identifier: Apache-2.0
//! The paid-capture guard of the Rust capture driver (W-PAID-GUARD; owner rulings 30 Nov and 1 Dec), the counterpart of
//! the Agents SDK driver's `paid-guard.mjs`. A paid provider call happens once, from the Mac with the owner's Keychain
//! key, and its transcript is replayed forever:
//! - [`refuse_in_ci`]: a capture never runs in CI (CI holds no paid key; busbar-ci's `paid-guard` self-check refuses any
//!   job that names one or a live paid endpoint);
//! - [`request_digest`] + [`refuse_if_captured`]: the capture is content-addressed by the digest of what it sends; a
//!   committed record holding that digest refuses the run unless `CAPTURE_FORCE=1`;
//! - [`Budget`]: a per-run cap on responses, tokens and estimated USD; the first frame past a cap ends the run.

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
/// the server reports running totals). USD is tokens times `CAPTURE_USD_PER_MTOK` (default 12, the highest Live
/// list price per million, so an over-estimate).
pub struct Budget {
    max_responses: u64,
    max_tokens: u64,
    max_usd: f64,
    usd_per_mtok: f64,
    responses: u64,
    tokens: u64,
}

impl Budget {
    /// Caps from `CAPTURE_MAX_REQUESTS` (default 8), `CAPTURE_MAX_TOKENS` (100000), `CAPTURE_MAX_USD` (1) and the
    /// price from `CAPTURE_USD_PER_MTOK` (12).
    pub fn from_env(get: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let num = |name: &str, default: f64| -> Result<f64, String> {
            match get(name) {
                None => Ok(default),
                Some(v) => v
                    .parse::<f64>()
                    .ok()
                    .filter(|n| n.is_finite() && *n > 0.0)
                    .ok_or_else(|| format!("{name} must be a positive number")),
            }
        };
        Ok(Self {
            max_responses: num("CAPTURE_MAX_REQUESTS", 8.0)? as u64,
            max_tokens: num("CAPTURE_MAX_TOKENS", 100_000.0)? as u64,
            max_usd: num("CAPTURE_MAX_USD", 1.0)?,
            usd_per_mtok: num("CAPTURE_USD_PER_MTOK", 12.0)?,
            responses: 0,
            tokens: 0,
        })
    }

    /// Counts one server frame; `Err` names the cap it went past.
    pub fn observe(&mut self, event: &Value) -> Result<(), String> {
        if event["type"] == "response.created" || event["serverContent"]["turnComplete"] == true {
            self.responses = self.responses.saturating_add(1);
        }
        let mut n = event["usageMetadata"]["totalTokenCount"]
            .as_u64()
            .unwrap_or(0);
        if event["type"] == "response.done" {
            n = n.saturating_add(
                event["response"]["usage"]["total_tokens"]
                    .as_u64()
                    .unwrap_or(0),
            );
        }
        self.tokens = self.tokens.saturating_add(n);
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

    /// The estimated spend so far.
    pub fn usd(&self) -> f64 {
        self.tokens as f64 * self.usd_per_mtok / 1e6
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
