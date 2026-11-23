// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! The record every route states (plane kind, route record): what the key is judged against and
//! whether money moves. Every field is stated for every route; nothing is a default. Core refuses
//! a plane whose route leaves one out, so a route cannot be declared without its admission. Who
//! may call a route is core configuration, never this record.
//!
//! The wire layout is shared by every plane; this plane states only the forms its routes use.

/// `D_ROUTE_ADMISSION`: four little-endian words (route, scope, money, callers), then the walk
/// kind as text (empty when the scope has no walk).
pub(crate) const D_ROUTE_ADMISSION: u16 = 0x019A;

const SCOPE_NONE: u32 = 1;
const SCOPE_WALK: u32 = 2;
const MONEY_NONE: u32 = 1;
const MONEY_UNIT: u32 = 2;
/// No route of this plane keeps state per caller: the callers word is always "shared".
const CALLERS_SHARED: u32 = 1;

/// What the key is judged against.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Scope {
    /// Nothing, said outright.
    None,
    /// The name the plane hands core's walk is judged under this kind.
    Walk(&'static str),
}

/// Whether money moves on the route.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Money {
    None,
    /// A unit: limits and money run, and a 2xx before money was admitted is this plane's fault.
    Unit,
}

/// One route's admission, as its plane states it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Admission {
    pub scope: Scope,
    pub money: Money,
}

impl Admission {
    /// A principal's request that core's walk judges under `kind` and that opens a unit.
    pub(crate) const fn walk(kind: &'static str) -> Self {
        Self {
            scope: Scope::Walk(kind),
            money: Money::Unit,
        }
    }

    /// A principal's request judged against nothing, with a unit.
    pub(crate) const fn principal() -> Self {
        Self {
            scope: Scope::None,
            money: Money::Unit,
        }
    }

    /// Scope none and money none: a route that judges no scope and moves no money.
    pub(crate) const fn free() -> Self {
        Self {
            scope: Scope::None,
            money: Money::None,
        }
    }

    /// The body of this route's `D_ROUTE_ADMISSION` item.
    pub(crate) fn item(&self, route: u32) -> Vec<u8> {
        let (scope, kind) = match self.scope {
            Scope::None => (SCOPE_NONE, ""),
            Scope::Walk(kind) => (SCOPE_WALK, kind),
        };
        let money = match self.money {
            Money::None => MONEY_NONE,
            Money::Unit => MONEY_UNIT,
        };
        let mut body = Vec::with_capacity(16 + kind.len());
        for word in [route, scope, money, CALLERS_SHARED] {
            body.extend_from_slice(&word.to_le_bytes());
        }
        body.extend_from_slice(kind.as_bytes());
        body
    }
}

#[cfg(test)]
mod tests {
    use crate::door::Door;
    use busbar_plugin_abi::plane as wire;

    #[test]
    fn the_session_and_mint_admission_records_use_the_host_wire_words() {
        for (door, scope, money, kind) in [
            (
                Door::Realtime,
                wire::SCOPE_WALK,
                wire::MONEY_UNIT,
                crate::settings::ROOT_TERM,
            ),
            (Door::Sdp, wire::SCOPE_NONE, wire::MONEY_UNIT, ""),
            (Door::Mint, wire::SCOPE_NONE, wire::MONEY_NONE, ""),
        ] {
            let mut expected = Vec::new();
            for word in [door.route(), scope, money, wire::CALLERS_SHARED] {
                expected.extend_from_slice(&word.to_le_bytes());
            }
            expected.extend_from_slice(kind.as_bytes());
            assert_eq!(door.admission().item(door.route()), expected, "{door:?}");
        }
    }
}
