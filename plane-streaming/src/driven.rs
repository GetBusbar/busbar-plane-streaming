// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! The plane's answers to the kernel plane driver: which door a claim is, and the request each
//! session door sends its far end.

use std::borrow::Cow;
use std::fmt;

use busbar_contract::abi::sdk::cred::{Cred, SealedWrite};
use serde::Serialize;

use crate::ticket::{minted_answer, CALLS_PATH, CALL_FORM_TYPE, SAFETY_IDENTIFIER_HEADER};

/// The media type of a JSON body.
pub const JSON_CONTENT_TYPE: &str = "application/json";
/// The head field naming a body's media type.
pub const FIELD_CONTENT_TYPE: &str = "content-type";
/// The head field naming where a created call lives.
pub const FIELD_LOCATION: &str = "location";
/// The head field a whole answer states its length in.
pub const FIELD_CONTENT_LENGTH: &str = "content-length";

/// The door a claim is, by its index in the snapshot's claims (`crate::plane_door::ROUTES`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Door {
    /// `POST /v1/realtime/client_secrets`: one ticket for a browser session, minted by busbar.
    Mint,
    /// `POST /v1/realtime/calls`: one SDP offer, answered by busbar, which terminates the media.
    Sdp,
    /// The browser's sideband socket.
    Sideband,
    /// The Gemini Live socket.
    Gemini,
    /// The telephony socket.
    Twilio,
    /// `GET /v1/realtime`: plain server-to-server OpenAI Realtime over WS, attached to no call
    /// (the sideband is call-attached only).
    Realtime,
}

impl Door {
    /// The door of claim `claim`; `None` for a claim the plane never published.
    #[must_use]
    pub const fn of(claim: u32) -> Option<Door> {
        match claim {
            0 => Some(Door::Mint),
            1 => Some(Door::Sdp),
            2 => Some(Door::Sideband),
            3 => Some(Door::Gemini),
            4 => Some(Door::Twilio),
            5 => Some(Door::Realtime),
            _ => None,
        }
    }

    /// The door's line on the guest list: its claim (`crate::plane_door::ROUTES`), in claim order.
    #[must_use]
    pub const fn line(self) -> crate::plane_door::Route {
        crate::plane_door::ROUTES[self as usize]
    }

    /// The door's dialect, by its index in the tail's dialects: its line's.
    #[must_use]
    pub const fn dialect(self) -> u32 {
        self.line().dialect
    }

    /// `true` for a door that opens a live session rather than answering one request.
    #[must_use]
    pub const fn is_session(self) -> bool {
        matches!(
            self,
            Door::Sdp | Door::Sideband | Door::Gemini | Door::Twilio | Door::Realtime
        )
    }

    /// The outbound need a far request on this door rides (`OnPieceOut::need`): the socket of
    /// the provider the door's session dials (Gemini Live's for the Gemini door, OpenAI
    /// Realtime's for the sideband, telephony and plain realtime doors), and busbar's own call
    /// to OpenAI Realtime for the SDP door (row 132: busbar terminates the browser's media).
    #[must_use]
    pub const fn rides(self) -> u32 {
        match self {
            Door::Gemini => crate::plane_door::RIDES_LIVE_SOCKET,
            Door::Sdp => crate::plane_door::RIDES_REALTIME_CALL,
            Door::Mint | Door::Sideband | Door::Twilio | Door::Realtime => {
                crate::plane_door::RIDES_REALTIME_SOCKET
            }
        }
    }
}

/// What `arrive` answers for a claimed request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Arrival {
    /// The door.
    pub door: Door,
    /// Index into the tail's op classes: the session open, every door's one operation.
    pub op_class: u32,
    /// Index into the tail's dialects.
    pub dialect: u32,
}

/// `arrive` for claim `claim`: every keyed door opens a session (or mints the ticket one opens
/// with) for a known principal.
#[must_use]
pub const fn arrive(claim: u32) -> Option<Arrival> {
    match Door::of(claim) {
        Some(door) => Some(Arrival {
            door,
            op_class: 0,
            dialect: door.dialect(),
        }),
        None => None,
    }
}

impl Door {
    /// The request a session's far-end turn on this door sends: the socket doors dial the
    /// dialect's realtime socket (the credential is the kernel's, never in the target); the SDP
    /// door places busbar's own call ([`call_attempt`]), its caller named by `caller_ref` for
    /// attribution; the mint door dials nothing (`None`).
    #[must_use]
    pub fn route(self, caller_ref: Option<&str>) -> Option<Attempt<'_>> {
        let socket = |target| Attempt {
            verb: "GET",
            target,
            fields: Vec::new(),
        };
        Some(match self {
            Door::Mint => return None,
            Door::Sdp => call_attempt(caller_ref),
            Door::Sideband | Door::Twilio | Door::Realtime => socket(REALTIME_SOCKET_PATH),
            Door::Gemini => socket(GEMINI_SOCKET_PATH),
        })
    }
}

/// The realtime socket an OpenAI Realtime session dials, under the member's base URL.
pub const REALTIME_SOCKET_PATH: &str = "/v1/realtime";

/// The sideband door's path, before its `{call_id}` segment.
pub const SIDEBAND_PREFIX: &str = "/v1/realtime/sideband/";

/// Busbar's call a sideband arrival's `target` names: its `{call_id}` segment, less any query
/// or fragment.
#[must_use]
pub fn sideband_call_id(target: &str) -> Option<&str> {
    let id = target.strip_prefix(SIDEBAND_PREFIX)?;
    let id = id.split(['?', '#']).next().unwrap_or(id);
    let well_formed = !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    well_formed.then_some(id)
}

/// The socket a Gemini Live session dials, under the member's base URL.
pub const GEMINI_SOCKET_PATH: &str =
    "/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent";

/// A request head bound for the far end: verb and target explicit, then its head fields. The
/// kernel adds the credential and sends it; the target is under the member's base URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attempt<'a> {
    /// The verb.
    pub verb: &'static str,
    /// The target, under the member's base URL.
    pub target: &'static str,
    /// The head fields, in order, their values the plane's own words or the caller's lent ones.
    pub fields: Vec<(&'static str, &'a str)>,
}

/// The SDP door's far-end request head: busbar's own call to the provider, one form
/// ([`crate::ticket::call_form`]) carrying the locked session and busbar's description, and the
/// caller named for the provider's attribution of the session (`OpenAI-Safety-Identifier`, the
/// kernel's caller reference, never the principal).
#[must_use]
pub fn call_attempt(caller: Option<&str>) -> Attempt<'_> {
    let mut fields = vec![(FIELD_CONTENT_TYPE, CALL_FORM_TYPE)];
    if let Some(r) = caller.filter(|r| !r.is_empty()) {
        fields.push((SAFETY_IDENTIFIER_HEADER, r));
    }
    Attempt {
        verb: "POST",
        target: CALLS_PATH,
        fields,
    }
}

/// A caller's answer body: public bytes, or a mint's answer sealed by the SDK (it carries
/// busbar's bearer ticket, which this plane never holds as text and cannot read back: R7).
pub enum Body {
    /// Public bytes (a refusal's text).
    Public(Vec<u8>),
    /// The SDK's sealed write: the door moves it into the host's reply buffer
    /// (`SealedWrite::stream_into`).
    Sealed(SealedWrite),
}

impl Body {
    /// The length in bytes (public: the head states it).
    #[must_use]
    pub fn len(&self) -> usize {
        match self {
            Self::Public(b) => b.len(),
            Self::Sealed(w) => w.len(),
        }
    }
}

/// What the caller is answered.
pub struct Reply {
    /// The status.
    pub status: u16,
    /// The head fields, in order.
    pub fields: Vec<(&'static str, Cow<'static, str>)>,
    /// The body.
    pub body: Body,
}

impl std::fmt::Debug for Reply {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            status,
            fields,
            body,
        } = self;
        f.debug_struct("Reply")
            .field("status", status)
            .field("fields", fields)
            .field("body", &format_args!("<redacted {} bytes>", body.len()))
            .finish()
    }
}

/// The OpenAI REST error envelope the realtime SDKs read, its members in name order.
#[derive(Serialize)]
struct ErrorEnvelope<'a> {
    error: ErrorBody<'a>,
}

/// The envelope's `error`, its members in name order (`param` is always `null`).
#[derive(Serialize)]
struct ErrorBody<'a> {
    code: &'static str,
    message: fmt::Arguments<'a>,
    param: (),
    #[serde(rename = "type")]
    kind: &'static str,
}

/// A refusal the door answers itself: `status`, and the OpenAI REST error envelope naming the
/// error's `kind`, `code` and `message`.
fn refusal(
    status: u16,
    kind: &'static str,
    code: &'static str,
    message: fmt::Arguments<'_>,
) -> Reply {
    #[expect(
        clippy::disallowed_methods,
        reason = "error: a refusal's body, written once for the one request it refuses"
    )]
    let body = serde_json::to_vec(&ErrorEnvelope {
        error: ErrorBody {
            code,
            message,
            param: (),
            kind,
        },
    });
    Reply {
        status,
        fields: vec![(FIELD_CONTENT_TYPE, Cow::Borrowed(JSON_CONTENT_TYPE))],
        body: Body::Public(body.unwrap_or_default()),
    }
}

/// The status the served plane answers a failed mint with.
pub const MINT_FAILED_STATUS: u16 = 502;

/// The served plane's 502 for a mint that failed for `reason`: the OpenAI REST error envelope
/// the realtime SDKs read.
#[must_use]
pub fn mint_failed(reason: &str) -> Reply {
    refusal(
        MINT_FAILED_STATUS,
        "server_error",
        "mint_failed",
        format_args!("streaming ephemeral-secret mint failed: {reason}"),
    )
}
/// THE UNIT'S AUDIT ROW OF A REFUSAL the door answers itself (the plane's words for the kernel's
/// audit chain, written under the unit's principal, which the plane never sees): an action and the
/// resource it names. The row's outcome is `rejected`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rejected {
    /// The action refused.
    pub action: &'static str,
    /// The resource it names: the pool the refusal is about, never the caller's key.
    pub resource: String,
}

/// The audit action a mint the door refuses is recorded under.
pub const MINT_AUDIT_ACTION: &str = "realtime_ticket.mint";

/// The audit action an SDP offer the door refuses is recorded under.
pub const OFFER_AUDIT_ACTION: &str = "realtime_call.offer";

/// The audit resource naming the pool of `entry` (the scope the grant is judged under).
#[must_use]
pub fn pool_resource(entry: &str) -> String {
    #[expect(
        clippy::disallowed_methods,
        reason = "error: the audit row of a refused request names its pool, once per refusal"
    )]
    let resource = format!("pool:{entry}");
    resource
}

/// The status an SDP offer arriving as a plain request is refused with: 501 Not Implemented
/// (RFC 9110 section 15.6.2): the door serves the offer only as a call session over the WebRTC
/// carrier, which this unit does not carry.
pub const SDP_PLAIN_REQUEST_STATUS: u16 = 501;

/// The refusal for an SDP offer that reached the SDP door as a plain request.
#[must_use]
pub fn sdp_plain_request() -> Reply {
    refusal(
        SDP_PLAIN_REQUEST_STATUS,
        "server_error",
        "session_carrier_required",
        format_args!(
            "an SDP offer opens a realtime call over the WebRTC carrier, which this \
             listener does not carry; send the offer to a listener serving WebRTC"
        ),
    )
}

/// The status a mint for a key outside the session model's grant is refused with.
pub const MINT_NOT_GRANTED_STATUS: u16 = 403;

/// The refusal of a mint whose key's grant does not reach `entry`, the model the ticket's call
/// would be routed to (R10 grant ruling): the OpenAI REST error envelope the realtime SDKs read
/// (`permission_error`, code `not_granted`), naming the entry and never the key.
#[must_use]
pub fn mint_not_granted(entry: &str) -> Reply {
    refusal(
        MINT_NOT_GRANTED_STATUS,
        "permission_error",
        "not_granted",
        format_args!(
            "this key is not granted the session's model `{entry}`, so no ephemeral secret is \
             minted for it"
        ),
    )
}

/// Why a minted ticket was not answered: it is not text.
pub const MINTED_NOT_TEXT: &str = "the minted ticket is not text";

/// The caller's answer to a mint busbar answered: the ticket, sealed, and its expiry.
#[must_use]
pub fn minted(ticket: &Cred, expires_at_unix: u64) -> Reply {
    match minted_answer(ticket, expires_at_unix) {
        Ok(answer) => Reply {
            status: 200,
            fields: vec![(FIELD_CONTENT_TYPE, Cow::Borrowed(JSON_CONTENT_TYPE))],
            body: Body::Sealed(answer),
        },
        Err(_) => mint_failed(MINTED_NOT_TEXT),
    }
}

#[cfg(test)]
#[path = "tests/driven_tests.rs"]
mod tests;
