// SPDX-License-Identifier: Apache-2.0
//! The paid-capture guard of the Rust capture driver (W-PAID-GUARD): the interface the guard's tests are written
//! against. The behaviour lands in the next commits.

use std::path::Path;

use serde_json::Value;

pub fn refuse_in_ci(_get: impl Fn(&str) -> Option<String>) -> Result<(), String> {
    todo!("paid guard: refuse in CI")
}

pub fn request_digest(_parts: &[&[u8]]) -> String {
    todo!("paid guard: request digest")
}

pub fn refuse_if_captured(_record: &Path, _digest: &str, _force: bool) -> Result<(), String> {
    todo!("paid guard: refuse a captured digest")
}

pub struct Budget;

impl Budget {
    pub fn from_env(_get: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        todo!("paid guard: budget from env")
    }

    pub fn observe(&mut self, _event: &Value) -> Result<(), String> {
        todo!("paid guard: budget observe")
    }

    pub fn record(&self, _digest: &str, _note: &str) -> Value {
        todo!("paid guard: budget record")
    }
}
