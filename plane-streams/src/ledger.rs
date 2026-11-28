// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! The generic ledger record (SDK rc.2, owner final): each `LEDGER` row is this request's total so far for one
//! thing, in millionths (1 token, 1 second, 1 session = 1_000_000). Core keeps the latest row per (request,
//! thing) and bills the last one, so a correction is a lower total and stating a total twice changes nothing.
//! The words are the engine's (`busbar_plugin_abi::records::{tag, ledger}`, `Writer::put_ledger`,
//! `Describe::ledger`); the tests read rows back with the engine's layout here.

pub(crate) use busbar_plugin_abi::records::ledger::{
    LD_PRICE_OPTIONAL, LU_TRUNCATED, LU_UNREADABLE, MICROS,
};

#[cfg(test)]
pub(crate) use busbar_plugin_abi::records::ledger::{valid_thing, THING_MAX};
#[cfg(test)]
pub(crate) use busbar_plugin_abi::records::tag::{D_LEDGER, D_LEDGER_SUM, LEDGER, LEDGER_UNREAD};

/// A `LEDGER` row body read back as (thing, total_micros); `None` when it is not one.
#[cfg(test)]
pub(crate) fn row(body: &[u8]) -> Option<(&str, u64)> {
    let total = u64::from_le_bytes(body.get(..8)?.try_into().ok()?);
    let thing = core::str::from_utf8(&body[8..]).ok()?;
    valid_thing(thing).then_some((thing, total))
}

/// A `D_LEDGER` body read back as (thing, flags).
#[cfg(test)]
pub(crate) fn decl(body: &[u8]) -> Option<(&str, u32)> {
    let flags = u32::from_le_bytes(body.get(..4)?.try_into().ok()?);
    if body.get(4..8)? != [0u8; 4] {
        return None;
    }
    let thing = core::str::from_utf8(&body[8..]).ok()?;
    valid_thing(thing).then_some((thing, flags))
}

#[cfg(test)]
mod tests {
    use super::*;
    use busbar_plugin_abi::records::{Records, Reply, Writer};

    /// The engine's numbers and layouts (mr/sdk-ledger), as this plugin reads them back: a row is its total
    /// in millionths, stated as it is, zero included (a lower total is a correction).
    #[test]
    fn the_rows_are_the_engine_layout() {
        assert_eq!(
            (D_LEDGER, D_LEDGER_SUM, LEDGER, LEDGER_UNREAD),
            (0x0050, 0x0051, 0x0061, 0x0062)
        );
        assert_eq!((LD_PRICE_OPTIONAL, LU_UNREADABLE, LU_TRUNCATED), (1, 1, 2));
        assert_eq!(MICROS, 1_000_000);
        let mut out = Reply::new();
        out.put_ledger("tokens.out", 7 * MICROS).expect("room");
        out.put_ledger("tokens.in", 0).expect("room");
        let rows: Vec<_> = Records::new(out.as_bytes())
            .map(|r| r.expect("framed"))
            .filter(|r| r.tag == LEDGER)
            .map(|r| {
                let (thing, total) = row(r.body).expect("a LEDGER row");
                (thing.to_owned(), total)
            })
            .collect();
        assert_eq!(
            rows,
            [
                ("tokens.out".to_owned(), 7_000_000),
                ("tokens.in".to_owned(), 0)
            ]
        );
        let long = "a".repeat(THING_MAX + 1);
        for bad in ["", "Tokens", "a b", long.as_str()] {
            assert!(!valid_thing(bad), "{bad:?}");
        }
    }
}
