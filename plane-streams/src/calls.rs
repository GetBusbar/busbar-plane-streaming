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

use crate::codec::ir::media::AudioFormat;
use foldhash::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};

/// Input format last accepted on the primary call; sidebands sample it per audio frame.
#[derive(Debug, Default)]
pub(crate) struct CallInputFormat(AtomicBool);

impl CallInputFormat {
    pub(crate) fn observe(&self, format: AudioFormat) {
        if format.session_negotiable() {
            self.0
                .store(format == AudioFormat::G711Ulaw, Ordering::Relaxed);
        }
    }
    pub(crate) fn current(&self) -> AudioFormat {
        if self.0.load(Ordering::Relaxed) {
            AudioFormat::G711Ulaw
        } else {
            AudioFormat::Pcm16
        }
    }
}

/// The most live calls busbar has placed for its SDP door that an instance keeps the owner of.
pub const MAX_BROKERED_CALLS: usize = 4096;

/// The most live brokered calls one subject keeps at once.
pub const MAX_CALLS_PER_SUBJECT: usize = MAX_BROKERED_CALLS / 64;

/// The longest an OpenAI Realtime call lives, in milliseconds: OpenAI's published limit, "The
/// maximum duration of a Realtime session is 60 minutes."
pub const REALTIME_CALL_MAX_MS: u64 = crate::config::SESSION_CEILING_SECS as u64 * 1000;

/// Immutable route and accepted policy of a brokered call.
#[derive(Clone, Debug)]
pub(crate) struct Binding {
    pub negotiated_input: Option<std::sync::Arc<CallInputFormat>>,
    pub locked: crate::codec::ir::config::SessionConfig,
    pub member: Option<String>,
    pub provider: String,
    pub upstream: String,
    pub base_path: String,
}

/// One brokered call's row.
struct Row {
    /// The verified subject whose offer created the call.
    owner: String,
    /// The provider's call id, once the provider's answer to busbar's call named it.
    upstream: Option<String>,
    /// The monotonic reading (milliseconds) when the call was recorded.
    recorded: u64,
    binding: Option<std::sync::Arc<Binding>>,
}

/// The calls an instance holds.
#[derive(Default)]
pub struct Calls {
    rows: HashMap<String, Row>,
    per_subject: HashMap<String, usize>,
}

impl Calls {
    /// Every row older than [`REALTIME_CALL_MAX_MS`] at `now_ms` is freed: its call has ended.
    fn expire(&mut self, now_ms: u64) {
        for (_, row) in self
            .rows
            .extract_if(|_, row| now_ms.saturating_sub(row.recorded) >= REALTIME_CALL_MAX_MS)
        {
            Self::release_subject(&mut self.per_subject, &row.owner);
        }
    }

    /// Whether a new call may be brokered for `subject` at `now_ms`: the instance holds fewer than
    /// [`MAX_BROKERED_CALLS`] unexpired rows and the subject fewer than [`MAX_CALLS_PER_SUBJECT`].
    fn admits(&mut self, now_ms: u64, subject: &str) -> bool {
        if self.has_capacity(subject) {
            return true;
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
                upstream: None,
                recorded: now_ms,
                binding: None,
            },
        );
        true
    }

    /// The provider named busbar's call `call` `upstream`.
    pub fn named(&mut self, call: &str, upstream: &str) {
        if let Some(row) = self.rows.get_mut(call) {
            if row.binding.is_none() {
                row.upstream = Some(crate::cold::owned(upstream));
            }
        }
    }

    /// Publish the provider id and accepted policy together, once.
    pub(crate) fn accepted(
        &mut self,
        call: &str,
        upstream: &str,
        binding: std::sync::Arc<Binding>,
    ) {
        if let Some(row) = self.rows.get_mut(call) {
            if row.binding.is_none() {
                row.upstream = Some(crate::cold::owned(upstream));
                row.binding = Some(binding);
            }
        }
    }

    /// Resolve an owned, accepted call together with its immutable binding.
    pub(crate) fn attached(
        &mut self,
        call: &str,
        subject: &str,
        now_ms: u64,
    ) -> Option<(String, std::sync::Arc<Binding>)> {
        let upstream = self.attach(call, subject, now_ms)?;
        Some((upstream, self.rows.get(call)?.binding.clone()?))
    }

    /// The provider's call busbar's call `call` resolves to, when `call` is live at `now_ms` and
    /// `subject`'s.
    pub fn attach(&mut self, call: &str, subject: &str, now_ms: u64) -> Option<String> {
        let row = self.rows.get(call)?;
        if now_ms.saturating_sub(row.recorded) >= REALTIME_CALL_MAX_MS {
            self.end(call);
            return None;
        }
        if subject.is_empty() || row.owner != subject {
            return None;
        }
        row.upstream.clone()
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
        Self::release_subject(&mut self.per_subject, &row.owner);
        true
    }

    fn release_subject(per_subject: &mut HashMap<String, usize>, owner: &str) {
        if let Some(rows) = per_subject.get_mut(owner) {
            *rows = rows.saturating_sub(1);
            if *rows == 0 {
                per_subject.remove(owner);
            }
        }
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
