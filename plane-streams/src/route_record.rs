// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! The record every route states (plane kind, route record): what the key is judged against and
//! whether money moves. Every field is stated for every route; nothing is a default. Core refuses
//! a plane whose route leaves one out, so a route cannot be declared without its admission. Who
//! may call a route is core configuration, never this record.
//!
//! The wire layout is shared by every plane; this plane states only the forms its routes use.

use busbar_plugin_sdk::plane::{CALLERS_SHARED, MONEY_UNIT, SCOPE_NONE, SCOPE_WALK};
use busbar_plugin_sdk::typed::plane::Items;
use busbar_plugin_sdk::typed::Describe;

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

    /// This route's `D_ROUTE_ADMISSION` item: its scope word, money word and the kind a walk judges under.
    pub(crate) fn describe(&self, d: &mut Describe<'_>, route: u32) {
        let (scope, kind) = match self.scope {
            Scope::None => (SCOPE_NONE, ""),
            Scope::Walk(kind) => (SCOPE_WALK, kind),
        };
        let money = match self.money {
            Money::Unit => MONEY_UNIT,
        };
        d.route_admission(route, scope, money, CALLERS_SHARED, kind);
    }
}
