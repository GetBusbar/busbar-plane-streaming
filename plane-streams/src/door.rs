// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! The six doors of the plane: each is one `D_ROUTE` the plane declares, in the order its id counts
//! (`route` = position + 1), with the method, caller class and dialect it speaks.

use busbar_plugin_sdk::plane::{CALLER_HOLDER, CALLER_SIGNED, ROUTE_UPGRADE};

use crate::route_record::Admission;

/// `RouteRec.methods` bit of GET (the kept route encoding; the MIN-3 ABI names no method bits).
pub const GET: u32 = 1;
/// `RouteRec.methods` bit of POST.
pub const POST: u32 = 1 << 2;

/// The sideband door's path, before its `{call_id}` segment.
const SIDEBAND_PREFIX: &str = "/v1/realtime/sideband/";

/// The realtime socket an OpenAI Realtime session dials, under the member's base URL.
const REALTIME_SOCKET_PATH: &str = "/v1/realtime";

/// The socket a Gemini Live session dials, under the member's base URL.
const GEMINI_SOCKET_PATH: &str =
    "/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent";

/// The provider call path busbar places its own call on (the SDP door).
pub const CALLS_PATH: &str = "/v1/realtime/calls";

/// The door a request arrived at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Door {
    /// `POST /v1/realtime/client_secrets`: one ticket for a browser session, minted by core.
    Mint,
    /// `POST /v1/realtime/calls`: one SDP offer, answered by busbar, which terminates the media.
    Sdp,
    /// The browser's sideband socket, attached to a call busbar placed.
    Sideband,
    /// The Gemini Live socket.
    Gemini,
    /// The telephony socket.
    Twilio,
    /// `GET /v1/realtime`: plain server-to-server OpenAI Realtime over a socket.
    Realtime,
}

impl Door {
    /// Every door, in route-id order.
    pub const ALL: [Door; 6] = [
        Door::Mint,
        Door::Sdp,
        Door::Sideband,
        Door::Gemini,
        Door::Twilio,
        Door::Realtime,
    ];

    /// The door of `D_ROUTE` id `route` (ids count from 1); `None` for an id the plane never declared.
    #[must_use]
    pub fn of_route(route: u32) -> Option<Door> {
        let at = usize::try_from(route.checked_sub(1)?).ok()?;
        Self::ALL.get(at).copied()
    }

    /// The door's `D_ROUTE` id.
    #[must_use]
    pub const fn route(self) -> u32 {
        self as u32 + 1
    }

    /// The path pattern the door is declared under.
    #[must_use]
    pub const fn pattern(self) -> &'static str {
        match self {
            Door::Mint => "/v1/realtime/client_secrets",
            Door::Sdp => "/v1/realtime/calls",
            Door::Sideband => "/v1/realtime/sideband/{call_id}",
            Door::Gemini => "/v1/realtime/gemini/{call_id}",
            Door::Twilio => "/twilio/{call_id}",
            Door::Realtime => "/v1/realtime",
        }
    }

    /// The door's method bit.
    #[must_use]
    pub const fn methods(self) -> u32 {
        match self {
            Door::Mint | Door::Sdp => POST,
            _ => GET,
        }
    }

    /// The door's `RouteRec.flags`: the four socket doors are upgrade routes.
    #[must_use]
    pub const fn flags(self) -> u32 {
        match self {
            Door::Sideband | Door::Gemini | Door::Twilio | Door::Realtime => ROUTE_UPGRADE,
            Door::Mint | Door::Sdp => 0,
        }
    }

    /// Whether the door's units ask core to issue a credential (`I_ISSUE_FOR_RESOURCE`, stated as
    /// `D_ROUTE_ISSUES`): the mint door alone. Core refuses an issue on any other door.
    #[must_use]
    pub const fn issues(self) -> bool {
        matches!(self, Door::Mint)
    }

    /// The door's caller class (`D_ROUTE_CALLER`): who the route admits, never how core verifies
    /// them. The telephony door's caller is a signed sender: the carrier signs each request, and the
    /// route is not served until core config binds it to the auth instances that verify it
    /// (`streams.routes.<id>.auth_instances`). Every other door admits a credential holder, and the
    /// SDP door also accepts the ticket core issued at the mint door.
    #[must_use]
    pub const fn caller(self) -> u32 {
        match self {
            Door::Twilio => CALLER_SIGNED,
            _ => CALLER_HOLDER,
        }
    }

    /// The door's record (`route_record`): what the key is judged against, and whether money moves.
    ///
    /// The mint door checks its grant explicitly, then mints at the provider over core's walk and
    /// asks core to seal the result: scope none and a unit, since a provider is dialled and only a
    /// unit forwards (its limits run; a gate hook refuses before the walk). The SDP door is entered
    /// with a key or with the ticket the mint door sold: scope none (a ticket names its own
    /// session) and a unit. Each socket door opens a live session on
    /// a member core's walk picks: the member's name is judged against the key under the plane's
    /// one grant kind, its root term ([`crate::settings::ROOT_TERM`]: a key granted
    /// `voice-eu` of it opens sessions on that member and no other), and the session is a unit.
    #[must_use]
    pub(crate) const fn admission(self) -> Admission {
        match self {
            Door::Mint | Door::Sdp => Admission::principal(),
            Door::Sideband | Door::Gemini | Door::Twilio | Door::Realtime => {
                Admission::walk(crate::settings::ROOT_TERM)
            }
        }
    }

    /// `true` for a door that opens a live session rather than answering one request.
    #[must_use]
    pub const fn is_session(self) -> bool {
        !matches!(self, Door::Mint)
    }

    /// The path a session on this door dials upstream, under the member's base URL.
    #[must_use]
    pub const fn dial_path(self) -> &'static str {
        match self {
            Door::Gemini => GEMINI_SOCKET_PATH,
            Door::Sdp => CALLS_PATH,
            _ => REALTIME_SOCKET_PATH,
        }
    }

    /// The realtime dialect a member's provider must speak for this door (its `protocol`, one of
    /// the plane's own far-end words), `None` where any will do.
    #[must_use]
    pub const fn provider(self) -> Option<&'static str> {
        match self {
            Door::Gemini => Some(crate::provider::GEMINI_LIVE),
            _ => Some(crate::provider::OPENAI_REALTIME),
        }
    }
}

/// Busbar's call a sideband arrival's `path` names: its `{call_id}` segment, less any query or
/// fragment.
#[must_use]
pub fn sideband_call_id(path: &str) -> Option<&str> {
    let id = path.strip_prefix(SIDEBAND_PREFIX)?;
    let id = id.split(['?', '#']).next().unwrap_or(id);
    let well_formed = !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    well_formed.then_some(id)
}

#[cfg(test)]
mod record_tests {
    use super::*;
    use crate::route_record::{Money, Scope};

    /// Every door states a record that fits it: the mint door (it dials the provider) judges
    /// nothing and opens a unit; the SDP door (a credential holder) judges nothing and opens a unit; every socket door is a
    /// GET upgrade route that walks the root term with a unit.
    #[test]
    fn every_door_states_a_record_that_fits_it() {
        for door in Door::ALL {
            let admission = door.admission();
            if door.flags() == ROUTE_UPGRADE {
                assert_eq!(door.methods(), GET, "{door:?}");
                assert_eq!(
                    admission.scope,
                    Scope::Walk(crate::settings::ROOT_TERM),
                    "{door:?}"
                );
                assert_eq!(admission.money, Money::Unit, "{door:?}");
            } else {
                assert_eq!(admission.scope, Scope::None, "{door:?}");
            }
        }
        assert_eq!(Door::Mint.admission().money, Money::Unit);
        assert_eq!(Door::Sdp.admission().money, Money::Unit);
        // The SDP door admits a credential holder, core's issued ticket included, and states scope
        // none: a ticket names its own session.
        assert_eq!(Door::Sdp.caller(), CALLER_HOLDER);
        assert_eq!(Door::Sdp.admission().scope, Scope::None);
        // The telephony door's sender signs; it opens a unit like every other socket door.
        assert_eq!(Door::Twilio.caller(), CALLER_SIGNED);
        assert_eq!(Door::Twilio.admission().money, Money::Unit);
    }

    /// Only the mint door states that its units issue a credential (D_ROUTE_ISSUES, which
    /// `testing/conformance/cases.toml` checks the image states), and it is a data route of holders.
    #[test]
    fn the_mint_door_alone_issues_and_is_a_data_route_of_holders() {
        let issuing: Vec<Door> = Door::ALL.into_iter().filter(|d| d.issues()).collect();
        assert_eq!(issuing, [Door::Mint]);
        assert_eq!(
            Door::Mint.route(),
            1,
            "cases.toml states D_ROUTE_ISSUES for route 1"
        );
        assert_eq!(Door::Mint.flags(), 0, "a data route: no ROUTE_* class bit");
        assert_eq!(Door::Mint.caller(), CALLER_HOLDER);
    }

    /// The one grant kind a socket door walks is the plane's root term, the very constant
    /// `describe` states as `D_ROOT_TERM`: a key reaches a member here only through its grant of
    /// that kind, never through another plane's.
    #[test]
    fn every_socket_door_walks_the_root_term() {
        for door in Door::ALL {
            if door.flags() == ROUTE_UPGRADE {
                assert_eq!(
                    door.admission().scope,
                    Scope::Walk(crate::settings::ROOT_TERM),
                    "{door:?}"
                );
            }
        }
    }
}
