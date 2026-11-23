// SPDX-License-Identifier: Apache-2.0
//! Session-owned translation losses: one coded warning and audit per direction and type.
//! Copied in purpose from plane-llm's codec/drops.rs; no thread-local scope crosses driver calls.
use busbar_plugin_abi::plane::{self as p, tag as t};
use busbar_plugin_abi::records::{Full, Writer};
use std::collections::BTreeSet;

/// The side of the translation that lost a member.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Direction {
    /// Caller to far end.
    Request,
    /// Far end to caller.
    Response,
}

/// The endpoints and direction of one translation attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Seam {
    /// Which way the message travels.
    pub direction: Direction,
    /// The caller's dialect.
    pub ingress: &'static str,
    /// The far end's dialect.
    pub egress: &'static str,
}

/// A lost source member, ready for the ABI audit writer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Dropped {
    /// The translation that dropped it.
    pub seam: Seam,
    /// Source wire path or event type.
    pub path: &'static str,
}
impl Dropped {
    /// Record this loss on the request's audit chain.
    pub fn audit(self, out: &mut impl Writer) -> Result<(), Full> {
        let (action, preposition, dialect) = match self.seam.direction {
            Direction::Request => (
                crate::reply::REQUEST_UNREPRESENTABLE_ACTION,
                "on",
                self.seam.egress,
            ),
            Direction::Response => (
                "streams.response_unrepresentable",
                "from",
                self.seam.ingress,
            ),
        };
        let text = crate::cold::words(format_args!("{} {preposition} {dialect}", self.path));
        let verdict = p::AUDIT_DEGRADED.to_le_bytes();
        let action_len = u32::try_from(action.len()).map_err(|_| Full)?.to_le_bytes();
        out.put_parts(
            t::AUDIT,
            &[&verdict, &action_len, action.as_bytes(), text.as_bytes()],
        )
    }
}

/// Losses already announced in one live session; allocated only when a loss occurs.
#[derive(Debug, Default)]
pub struct Drops {
    seen: BTreeSet<(Direction, &'static str)>,
}
impl Drops {
    /// Open one synchronous translation scope over the session's loss ledger.
    pub fn scope(&mut self, seam: Seam) -> Scope<'_> {
        Scope { drops: self, seam }
    }
}
/// One synchronous attempt, borrowing its session's ledger.
pub struct Scope<'a> {
    drops: &'a mut Drops,
    seam: Seam,
}
impl Scope<'_> {
    /// Warn and return the audit fact on the first occurrence of this loss in the session.
    pub fn note(&mut self, path: &'static str) -> Option<Dropped> {
        if !self.drops.seen.insert((self.seam.direction, path)) {
            return None;
        }
        tracing::warn!(diag = u64::from(crate::reply::FIELD_DROPPED),
            direction = ?self.seam.direction, ingress = self.seam.ingress,
            egress = self.seam.egress, path = %path, "field dropped at the session seam");
        Some(Dropped {
            seam: self.seam,
            path,
        })
    }
}
