// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! The six doors of the plane: each is one `D_ROUTE` the plane declares, in the order its id counts
//! (`route` = position + 1), with the method, auth classes and dialect it speaks.

use busbar_plugin_abi::plane::{AUTH_PRINCIPAL, AUTH_TICKET, ROUTE_UPGRADE};

/// `RouteRec.methods` bit of GET (the kept route encoding; the MIN-3 ABI names no method bits).
pub const GET: u32 = 1;
/// `RouteRec.methods` bit of POST.
pub const POST: u32 = 1 << 2;

/// The request header the telephony door's sender signs in: core runs the configured auth instances
/// that read it on that route only (`D_ROUTE_CRED_HEADER`).
pub const TWILIO_SIGNATURE_HEADER: &str = "x-twilio-signature";

/// The sideband door's path, before its `{call_id}` segment.
pub const SIDEBAND_PREFIX: &str = "/v1/realtime/sideband/";

/// The realtime socket an OpenAI Realtime session dials, under the member's base URL.
pub const REALTIME_SOCKET_PATH: &str = "/v1/realtime";

/// The socket a Gemini Live session dials, under the member's base URL.
pub const GEMINI_SOCKET_PATH: &str =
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

    /// The door's `RouteRec.auth` mask. The SDP door takes a key or the ticket the mint door minted
    /// (core classifies per request); every other door takes a key; the telephony door's key is the
    /// sender's signature (`TWILIO_SIGNATURE_HEADER`).
    #[must_use]
    pub const fn auth(self) -> u32 {
        match self {
            Door::Sdp => AUTH_PRINCIPAL | AUTH_TICKET,
            _ => AUTH_PRINCIPAL,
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

    /// The provider protocol a member must speak for this door, `None` where any will do.
    #[must_use]
    pub const fn provider(self) -> Option<&'static str> {
        match self {
            Door::Mint => None,
            Door::Gemini => Some("gemini"),
            _ => Some("openai"),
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
