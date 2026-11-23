// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! The words and bodies the plane answers a client in: the OpenAI REST error envelope the realtime
//! SDKs read, the mint's answer, busbar's own call id and the upstream call's form. Every body here
//! is written once per mint, call or refusal: the cold path, never per frame.

use crate::codec::ir::config::SessionConfig;

/// The lifetime the ticket core issues is asked for, in seconds (core may clamp it).
pub const TTL_SECS: u64 = 600;

/// The mint's refusal of a body that is not the client-secrets request.
pub const MINT_BODY_UNREAD_TEXT: &str =
    "the client secret request body is not a JSON object with expires_after and session";

/// The mint's refusal of a lifetime of no time at all.
pub const MINT_NO_LIFETIME_TEXT: &str = "expires_after.seconds must be greater than 0";

/// The mint's refusal of a body session the locked session does not say.
pub const MINT_SESSION_CONFLICT_TEXT: &str =
    "the requested session conflicts with the session this endpoint is locked to";

/// The client-secrets request body: the ticket's lifetime and the session it should sell.
#[derive(serde::Deserialize, Default)]
#[serde(default)]
struct MintAsk {
    expires_after: Option<ExpiresAfter>,
    session: Option<serde_json::Map<String, serde_json::Value>>,
}

/// The lifetime the body asks for, counted from the mint (its `anchor` is the creation time, the
/// only one the specification names).
#[derive(serde::Deserialize)]
struct ExpiresAfter {
    seconds: u64,
}

/// The lifetime the mint asks core for, read from the mint's request `body` against the `locked`
/// session the ticket sells: the body's `expires_after.seconds` under the [`TTL_SECS`] ceiling (the
/// ceiling when the body names none). A body `session` is accepted only when the locked session
/// says every member it names, with the same value: the ticket sells the locked session and
/// nothing else, so any other is refused rather than dropped.
///
/// # Errors
/// The reason the mint refuses the body.
pub fn mint_ttl(body: &[u8], locked: &SessionConfig) -> Result<u64, &'static str> {
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(TTL_SECS);
    }
    let ask: MintAsk = serde_json::from_slice(body).map_err(|_| MINT_BODY_UNREAD_TEXT)?;
    if let Some(session) = &ask.session {
        if !said_by(session, &locked.ga_session()) {
            return Err(MINT_SESSION_CONFLICT_TEXT);
        }
    }
    match ask.expires_after {
        None => Ok(TTL_SECS),
        Some(ExpiresAfter { seconds: 0 }) => Err(MINT_NO_LIFETIME_TEXT),
        Some(ExpiresAfter { seconds }) => Ok(seconds.min(TTL_SECS)),
    }
}

/// Whether `locked` says every member of `asked`, with the same value (objects member by member).
fn said_by(
    asked: &serde_json::Map<String, serde_json::Value>,
    locked: &serde_json::Map<String, serde_json::Value>,
) -> bool {
    asked.iter().all(|(key, value)| {
        locked.get(key).is_some_and(|held| match (value, held) {
            (serde_json::Value::Object(asked), serde_json::Value::Object(held)) => {
                said_by(asked, held)
            }
            _ => value == held,
        })
    })
}

/// The media type of a session description.
pub const SDP_CONTENT_TYPE: &str = "application/sdp";

/// The content type of a JSON body.
pub const JSON_CONTENT_TYPE: &str = "application/json";

/// The boundary word, written once for both [`FORM_BOUNDARY`] and [`CALL_FORM_TYPE`].
macro_rules! form_boundary {
    () => {
        "busbar-call-form"
    };
}

/// The boundary of the upstream call's form.
pub const FORM_BOUNDARY: &str = form_boundary!();

/// The upstream call's content type: a form under [`FORM_BOUNDARY`].
pub const CALL_FORM_TYPE: &str = concat!("multipart/form-data; boundary=", form_boundary!());

/// The prefix of a call id, busbar's and the provider's alike.
const CALL_ID_PREFIX: &str = "rtc_";

/// The status a failed mint is answered with.
pub const MINT_FAILED_STATUS: u32 = 502;

/// The status a mint for a key outside the session model's grant is refused with.
pub const MINT_NOT_GRANTED_STATUS: u32 = 403;

/// The status an upstream call that failed is answered with.
pub const CALL_FAILED_STATUS: u32 = 502;

/// The words a call, a session or an offer refused at the plane's bound is answered with.
pub const CALLS_FULL_TEXT: &str =
    "busbar is holding as many realtime calls as it admits at once; retry once one has ended";

/// The words a realtime call whose ticket could not be read is refused with.
pub const TICKET_UNREAD_TEXT: &str = "the realtime call's ticket could not be read";

/// Why no ticket is asked for when the section names no session model: a ticket is good only for
/// the member its call is routed to.
pub const NO_SESSION_MEMBER_TEXT: &str =
    "the streams section names no session model, so there is no member a ticket could be good for";

/// Why no ticket is asked for when the locked session is larger than core keeps with a ticket.
pub const RECORD_TOO_LARGE_TEXT: &str =
    "the locked session is larger than core keeps with a ticket (MAX_ISSUED_RECORD)";

/// The audit action a request member the far dialect cannot carry is recorded under (outcome
/// `degraded`; the resource reads `<knob> on <egress>`).
pub const REQUEST_UNREPRESENTABLE_ACTION: &str = "streams.request_unrepresentable";

/// The egress a Gemini Live session's dropped knobs are named against.
pub const GEMINI_EGRESS: &str = "gemini_live";

/// Diagnostic 7110: a field was dropped or approximated at the seam (declared in `ERRORS`).
pub const FIELD_DROPPED: u16 = 7110;

/// The diagnostics this plane declares (`Describe::errors`); text in `docs/diagnostics.json`.
pub const ERRORS: &[u16] = &[FIELD_DROPPED];

/// The audit action a mint the plane refuses is recorded under.
pub const MINT_AUDIT_ACTION: &str = "realtime_ticket.mint";

/// The message the realtime dialects answer a bad or missing credential with.
pub const AUTH_FAILURE_MESSAGE: &str = "Incorrect API key provided.";

/// The error code the realtime dialects answer a bad or missing credential with.
pub const AUTH_FAILURE_CODE: &str = "invalid_api_key";

/// The error type (and code) a refusal for a spent budget is answered with.
pub const QUOTA_EXHAUSTED_TYPE: &str = "insufficient_quota";

/// The resource naming member `entry` under the plane's one grant kind, its root term
/// (`streams:<entry>`): what the mint asks the key's grant of, what its ticket is good for and what
/// a refused mint is audited under.
#[must_use]
pub fn entry_resource(entry: &str) -> String {
    let kind = crate::settings::ROOT_TERM;
    crate::cold::words(format_args!("{kind}:{entry}"))
}

/// The OpenAI REST error envelope of type `kind`, `message` and `code` as given, its members in name
/// order (`param` is always `null`).
#[must_use]
fn error_shape(kind: &str, message: &str, code: Option<&str>) -> Vec<u8> {
    /// The envelope.
    #[derive(serde::Serialize)]
    struct Envelope<'a> {
        error: Body<'a>,
    }
    /// The envelope's `error`.
    #[derive(serde::Serialize)]
    struct Body<'a> {
        code: Option<&'a str>,
        message: &'a str,
        param: (),
        #[serde(rename = "type")]
        kind: &'a str,
    }
    crate::cold::json(&Envelope {
        error: Body {
            code,
            message,
            param: (),
            kind,
        },
    })
    .unwrap_or_default()
}

/// The OpenAI REST error envelope: `status` read as the error's type.
#[must_use]
fn error_envelope(status: u32, message: &str, code: Option<&str>) -> Vec<u8> {
    let kind = match status {
        401 => "authentication_error",
        403 => "permission_error",
        404 => "not_found_error",
        429 => "rate_limit_error",
        400..=499 => "invalid_request_error",
        _ => "server_error",
    };
    error_shape(kind, message, code)
}

/// The status a core refusal is answered with in the realtime dialects: a spent budget carries the
/// dialects' own quota status (docs/migration-1.6.md: OpenAI `insufficient_quota` and Gemini
/// `RESOURCE_EXHAUSTED` are both 429) in place of core's generic 402; every other refusal keeps the
/// status core chose. The status only: the refusal itself stands.
#[must_use]
pub const fn refusal_status(status: u32, code: u32) -> u32 {
    match code {
        busbar_plugin_abi::fail::refused::R_BUDGET => 429,
        _ => status,
    }
}

/// A core refusal (`code` its generic R_* code) rendered in the dialects' own vendor terms: an
/// authentication refusal reads as the vendor's, a spent budget as `insufficient_quota`, every other
/// refusal as the status and text core chose.
#[must_use]
pub fn refusal_render(status: u32, code: u32, text: &str) -> Vec<u8> {
    use busbar_plugin_abi::fail::refused;
    match code {
        refused::R_AUTH_REQUIRED | refused::R_BAD_CREDENTIAL | refused::R_EXPIRED => {
            error_envelope(status, AUTH_FAILURE_MESSAGE, Some(AUTH_FAILURE_CODE))
        }
        refused::R_BUDGET => error_shape(QUOTA_EXHAUSTED_TYPE, text, Some(QUOTA_EXHAUSTED_TYPE)),
        _ => error_envelope(status, text, None),
    }
}

/// The 502 for a mint that failed for `reason`.
#[must_use]
pub fn mint_failed(reason: &str) -> Vec<u8> {
    error_shape(
        "server_error",
        &crate::cold::words(format_args!(
            "streaming ephemeral-secret mint failed: {reason}"
        )),
        Some("mint_failed"),
    )
}

/// The refusal of a mint whose key's grant does not reach `entry`: naming the entry and never the key.
#[must_use]
pub fn mint_not_granted(entry: &str) -> Vec<u8> {
    error_shape(
        "permission_error",
        &crate::cold::words(format_args!(
            "this key is not granted the session's model `{entry}`, so no ephemeral secret is \
             minted for it"
        )),
        Some("not_granted"),
    )
}

/// The 502 for an upstream call the provider did not accept.
#[must_use]
pub fn call_failed(status: u32) -> Vec<u8> {
    error_shape(
        "server_error",
        &crate::cold::words(format_args!(
            "the provider did not accept the realtime call (status {status})"
        )),
        Some("call_failed"),
    )
}

/// The prefix the OpenAI Realtime dialect presents a client secret under (`ek_...`, the
/// vendor document's form, which browser SDKs check). Core's credential follows it unchanged, and
/// core admits a short prefix before its own credential text, so the presented secret redeems.
pub const EPHEMERAL_KEY_PREFIX: &str = "ek_";

/// The caller's answer to a mint: core's credential presented as the dialect's ephemeral key and
/// its expiry, members in name order: the secret, its expiry and the session it is bound to (the locked one,
/// in the specification's `session` shape).
#[must_use]
pub fn minted_body(credential: &str, expires_at: u64, locked: &SessionConfig) -> Vec<u8> {
    /// The answer.
    #[derive(serde::Serialize)]
    struct Minted<'a> {
        expires_at: u64,
        session: serde_json::Map<String, serde_json::Value>,
        value: EphemeralKey<'a>,
    }
    /// Core's credential under the dialect's prefix, written as one JSON string with no copy.
    struct EphemeralKey<'a>(&'a str);
    impl serde::Serialize for EphemeralKey<'_> {
        fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
            s.collect_str(&format_args!("{EPHEMERAL_KEY_PREFIX}{}", self.0))
        }
    }
    crate::cold::json(&Minted {
        expires_at,
        session: locked.ga_session(),
        value: EphemeralKey(credential),
    })
    .unwrap_or_default()
}

/// The record stored with a ticket: the session config its session is locked to, serialized once
/// per mint.
///
/// # Errors
/// The words a session that did not serialize is told in.
pub fn ticket_record(locked: &SessionConfig) -> Result<Vec<u8>, String> {
    crate::cold::locked_record(locked)
}

/// The session config a ticket's record locks: read as session config is read.
pub use crate::codec::ir::config::locked_by;

/// The upstream call's form ([`CALL_FORM_TYPE`]): its body up to the opened part busbar's own
/// description fills, written once per placed call.
#[must_use]
pub fn call_form(locked: &SessionConfig) -> Vec<u8> {
    let session = serde_json::Value::Object(locked.ga_session());
    crate::cold::words(format_args!(
        "--{FORM_BOUNDARY}\r\n\
         Content-Disposition: form-data; name=\"session\"\r\n\
         Content-Type: application/json\r\n\r\n\
         {session}\r\n\
         --{FORM_BOUNDARY}\r\n\
         Content-Disposition: form-data; name=\"sdp\"\r\n\
         Content-Type: {SDP_CONTENT_TYPE}\r\n\r\n"
    ))
    .into_bytes()
}

/// The lowercase hex digits a call id spells its randomness in.
const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";

/// How long busbar's own call id is: [`CALL_ID_PREFIX`] and two hex digits per random byte.
const CALL_ID_LEN: usize = CALL_ID_PREFIX.len() + 32;

/// Busbar's own call id, from 16 bytes of the host's randomness.
#[must_use]
pub fn call_id(random: &[u8; 16]) -> String {
    let mut id = [0u8; CALL_ID_LEN];
    let (prefix, digits) = id.split_at_mut(CALL_ID_PREFIX.len());
    prefix.copy_from_slice(CALL_ID_PREFIX.as_bytes());
    let (pairs, _) = digits.as_chunks_mut::<2>();
    for (pair, b) in pairs.iter_mut().zip(random) {
        pair[0] = HEX_DIGITS[usize::from(b >> 4)];
        pair[1] = HEX_DIGITS[usize::from(b & 0x0f)];
    }
    std::str::from_utf8(&id)
        .map(crate::cold::owned)
        .unwrap_or_default()
}

/// The `Location` of busbar's call `id`.
#[must_use]
pub fn call_location(id: &str) -> String {
    crate::cold::words(format_args!("{}/{id}", crate::door::CALLS_PATH))
}

/// A call id in a `Location`: the last path segment that is one, less any query or fragment.
#[must_use]
pub fn call_id_of(location: &str) -> Option<String> {
    location
        .split(['?', '#'])
        .next()
        .unwrap_or(location)
        .rsplit('/')
        .find(|seg| seg.starts_with(CALL_ID_PREFIX) && seg.len() > CALL_ID_PREFIX.len())
        .filter(|seg| {
            seg.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        })
        .map(crate::cold::owned)
}
