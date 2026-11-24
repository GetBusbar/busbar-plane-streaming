// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! The live calls busbar placed for its SDP door, by busbar's own call id: each with the verified
//! subject whose offer placed it (a sideband attaches only to its own subject's call, and may attach
//! again after its sideband closes) and the provider's call id once the provider named it.
//!
//! A call leaves when its session ends, or when it is older than [`REALTIME_CALL_MAX_MS`] (it has
//! certainly ended: OpenAI's published limit). Expiry is read on the host's monotonic clock at each
//! record and attach: no tick runs for it. Calls beyond [`MAX_CALLS_PER_SUBJECT`] are refused without
//! evicting live work, and at [`MAX_BROKERED_CALLS`] unexpired rows a new offer is refused instead.

use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;

use foldhash::HashMap;

use crate::codec::ir::config::SessionConfig;
use crate::codec::ir::media::AudioFormat;
use crate::reply::MintTarget;

/// Last negotiable format reported on a primary call's provider data channel. This byte is
/// independent of all other state. Concurrent sideband frames sample it without blocking.
#[derive(Debug)]
pub(crate) struct CallInputFormat(AtomicU8);

impl Default for CallInputFormat {
    fn default() -> Self {
        Self(AtomicU8::new(AudioFormat::Pcm16 as u8))
    }
}

impl CallInputFormat {
    pub(crate) fn observe(&self, format: AudioFormat) {
        if format.session_negotiable() {
            self.0.store(format as u8, Ordering::Relaxed);
        }
    }

    pub(crate) fn current(&self) -> AudioFormat {
        match self.0.load(Ordering::Relaxed) {
            n if n == AudioFormat::G711Ulaw as u8 => AudioFormat::G711Ulaw,
            n if n == AudioFormat::G711Alaw as u8 => AudioFormat::G711Alaw,
            _ => AudioFormat::Pcm16,
        }
    }
}

/// The accepted provider call and policy a sideband inherits after its owner is verified.
#[derive(Debug)]
pub(crate) struct Attachment {
    pub call_id: String,
    pub origin: MintTarget,
    pub member: Option<String>,
    pub locked: SessionConfig,
    pub negotiated_input: Option<Arc<CallInputFormat>>,
}

/// The most live calls busbar has placed for its SDP door that an instance keeps the owner of.
pub const MAX_BROKERED_CALLS: usize = 4096;

/// The most live brokered calls one subject keeps at once.
pub const MAX_CALLS_PER_SUBJECT: usize = MAX_BROKERED_CALLS / 64;

/// The longest an OpenAI Realtime call lives, in milliseconds: OpenAI's published limit, "The
/// maximum duration of a Realtime session is 60 minutes."
pub const REALTIME_CALL_MAX_MS: u64 = 60 * 60 * 1000;

/// One brokered call's row.
struct Row {
    /// The verified subject whose offer created the call.
    owner: String,
    /// Published once the provider accepts the call and names it.
    attachment: Option<Arc<Attachment>>,
    /// Monotonic milliseconds at reservation, then at acceptance for the live call.
    recorded: u64,
}

/// Live calls held for a configured instance, shared across overlapping opens when possible.
#[derive(Default)]
pub struct Calls {
    rows: HashMap<String, Row>,
    per_subject: HashMap<String, usize>,
    /// The oldest possible recording time. Removals may leave it earlier than any live row.
    oldest_recorded_at: Option<u64>,
}

impl Calls {
    /// Free rows at least [`REALTIME_CALL_MAX_MS`] old when any row could have expired.
    fn expire(&mut self, now_ms: u64) {
        let mut expired = Vec::new();
        let mut oldest_live: Option<u64> = None;
        for (call, row) in &self.rows {
            if now_ms.saturating_sub(row.recorded) >= REALTIME_CALL_MAX_MS {
                expired.push(crate::cold::owned(call));
            } else {
                oldest_live = Some(oldest_live.unwrap_or(row.recorded).min(row.recorded));
            }
        }
        for call in expired {
            self.end(&call);
        }
        self.oldest_recorded_at = oldest_live;
    }

    /// Whether a new call may be brokered for `subject` at `now_ms`: the instance holds fewer than
    /// [`MAX_BROKERED_CALLS`] unexpired rows and the subject fewer than [`MAX_CALLS_PER_SUBJECT`].
    fn admits(&mut self, now_ms: u64, subject: &str) -> bool {
        if self.has_capacity(subject) {
            return true;
        }
        if self
            .oldest_recorded_at
            .is_none_or(|oldest| now_ms.saturating_sub(oldest) < REALTIME_CALL_MAX_MS)
        {
            return false;
        }
        self.expire(now_ms);
        self.has_capacity(subject)
    }

    fn has_capacity(&self, subject: &str) -> bool {
        self.rows.len() < MAX_BROKERED_CALLS
            && self
                .per_subject
                .get(subject)
                .is_none_or(|rows| *rows < MAX_CALLS_PER_SUBJECT)
    }

    /// Busbar's call `call` was created for `subject` at `now_ms`. `false`, recording nothing, at a bound.
    pub fn record(&mut self, call: &str, subject: &str, now_ms: u64) -> bool {
        if self.rows.contains_key(call) || !self.admits(now_ms, subject) {
            return false;
        }
        // A call placed with no subject is no sideband's to attach to: it counts toward the instance's
        // bound, but toward no subject's cap.
        if !subject.is_empty() {
            *self
                .per_subject
                .entry(crate::cold::owned(subject))
                .or_insert(0) += 1;
        }
        self.rows.insert(
            crate::cold::owned(call),
            Row {
                owner: crate::cold::owned(subject),
                attachment: None,
                recorded: now_ms,
            },
        );
        self.oldest_recorded_at = Some(self.oldest_recorded_at.unwrap_or(now_ms).min(now_ms));
        true
    }

    /// Start the live row's lifetime on acceptance. A reservation lost during setup cannot
    /// become an unaccounted live call. The cached oldest time remains a safe lower bound.
    pub(crate) fn activate(&mut self, call: &str, now_ms: u64) -> bool {
        let Some(row) = self.rows.get_mut(call) else {
            return false;
        };
        if now_ms.saturating_sub(row.recorded) >= REALTIME_CALL_MAX_MS {
            return false;
        }
        row.recorded = now_ms;
        true
    }

    /// Publish the attachment once, while the reservation is live and owned.
    pub(crate) fn named(&mut self, call: &str, attachment: Attachment, now_ms: u64) -> bool {
        let Some(row) = self.rows.get_mut(call) else {
            return false;
        };
        if row.attachment.is_some()
            || row.owner.is_empty()
            || now_ms.saturating_sub(row.recorded) >= REALTIME_CALL_MAX_MS
        {
            return false;
        }
        row.attachment = Some(Arc::new(attachment));
        true
    }

    /// The provider's call busbar's call `call` resolves to, when `call` is live at `now_ms` and
    /// `subject`'s.
    pub(crate) fn attach(
        &mut self,
        call: &str,
        subject: &str,
        now_ms: u64,
    ) -> Option<Arc<Attachment>> {
        let live = self
            .rows
            .get(call)
            .is_some_and(|row| now_ms.saturating_sub(row.recorded) < REALTIME_CALL_MAX_MS);
        if !live {
            self.end(call);
            return None;
        }
        self.rows
            .get(call)
            .filter(|row| !subject.is_empty() && row.owner == subject)
            .and_then(|row| row.attachment.clone())
    }

    /// Whether busbar's call `call` is held at all (any subject's): the tests' reading.
    #[cfg(test)]
    #[must_use]
    pub fn holds(&self, call: &str) -> bool {
        self.rows.contains_key(call)
    }

    /// `call` ended: its row is freed. Answers whether it was held.
    pub fn end(&mut self, call: &str) -> bool {
        let Some(row) = self.rows.remove(call) else {
            return false;
        };
        if let Some(rows) = self.per_subject.get_mut(row.owner.as_str()) {
            *rows = rows.saturating_sub(1);
            if *rows == 0 {
                self.per_subject.remove(row.owner.as_str());
            }
        }
        if self.rows.is_empty() {
            self.oldest_recorded_at = None;
        }
        true
    }

    /// How many calls are held: the tests' reading.
    #[cfg(test)]
    #[must_use]
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    /// Whether no call is held: the tests' reading.
    #[cfg(test)]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }
}

#[cfg(test)]
#[path = "tests/calls_tests.rs"]
mod tests;
