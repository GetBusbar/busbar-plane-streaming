// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! The words and bodies the plane answers a client in: the OpenAI REST error envelope the realtime
//! SDKs read, the mint's answer, busbar's own call id and the upstream call's form. Every body here
//! is written once per mint, call or refusal: the cold path, never per frame.

use crate::codec::ir::config::SessionConfig;

/// The lifetime the ticket core issues is asked for, in seconds (core may clamp it).
pub const TTL_SECS: u64 = 600;

/// The mint's refusal of a body that is not the client-secrets request.
const MINT_BODY_UNREAD_TEXT: &str =
    "the client secret request body is not a JSON object with expires_after and session";

/// The mint's refusal of an invalid lifetime or an unsupported anchor.
const MINT_SECONDS_TEXT: &str = "expires_after.seconds must be an integer from 10 to 7200";
const MINT_ANCHOR_TEXT: &str = "expires_after.anchor must be created_at";

/// The mint's refusal of a body session the locked session does not say.
const MINT_SESSION_CONFLICT_TEXT: &str =
    "the requested session conflicts with the session this endpoint is locked to";

/// The client-secrets request body: the ticket's lifetime and the session it should sell.
#[derive(serde::Deserialize, Default)]
#[serde(default)]
pub(crate) struct MintAsk {
    expires_after: serde_json::Map<String, serde_json::Value>,
    session: Option<serde_json::Map<String, serde_json::Value>>,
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
    MintAsk::read(body)?.ttl(locked)
}

/// A request whose structure and lifetime can be validated before its member grant arrives.
pub(crate) struct MintRequest {
    pub ttl_s: u64,
    session: Option<serde_json::Map<String, serde_json::Value>>,
}

impl MintAsk {
    /// The request body: empty, or a JSON object.
    pub(crate) fn read(body: &[u8]) -> Result<Self, &'static str> {
        match body.trim_ascii_start().first().copied() {
            None => Ok(Self::default()),
            Some(b'{') => serde_json::from_slice(body).map_err(|_| MINT_BODY_UNREAD_TEXT),
            _ => Err(MINT_BODY_UNREAD_TEXT),
        }
    }

    pub(crate) fn take_model(&mut self) -> Result<Option<String>, &'static str> {
        match self
            .session
            .as_mut()
            .and_then(|fields| fields.remove("model"))
        {
            None => Ok(None),
            Some(serde_json::Value::String(name)) => Ok(Some(name)),
            Some(_) => Err("session.model must be a model name"),
        }
    }

    /// The lifetime asked for, once the body session is checked against the `locked` session.
    pub(crate) fn ttl(self, locked: &SessionConfig) -> Result<u64, &'static str> {
        let request = self.request()?;
        request.validate_session(locked)?;
        Ok(request.ttl_s)
    }

    /// The validated lifetime and the body session, still to be checked against a lock.
    pub(crate) fn request(self) -> Result<MintRequest, &'static str> {
        if self
            .expires_after
            .get("anchor")
            .is_some_and(|anchor| anchor.as_str() != Some("created_at"))
        {
            return Err(MINT_ANCHOR_TEXT);
        }
        let ttl_s = match self.expires_after.get("seconds") {
            None => TTL_SECS,
            Some(seconds) => seconds
                .as_u64()
                .filter(|seconds| (10..=7200).contains(seconds))
                .ok_or(MINT_SECONDS_TEXT)?
                .min(TTL_SECS),
        };
        Ok(MintRequest {
            ttl_s,
            session: self.session,
        })
    }
}

impl MintRequest {
    pub fn validate_session(&self, locked: &SessionConfig) -> Result<(), &'static str> {
        if let Some(session) = &self.session {
            if !session.is_empty()
                && !said_by(
                    session,
                    &locked.ga_session(),
                    &["audio", "input", "turn_detection", "threshold"],
                )
            {
                return Err(MINT_SESSION_CONFLICT_TEXT);
            }
        }
        Ok(())
    }
}

/// Whether `locked` says every member of `asked`, with the same value (objects member by member).
fn said_by(
    asked: &serde_json::Map<String, serde_json::Value>,
    locked: &serde_json::Map<String, serde_json::Value>,
    threshold_path: &[&str],
) -> bool {
    asked.iter().all(|(key, value)| {
        locked.get(key).is_some_and(|held| match (value, held) {
            (serde_json::Value::Object(asked), serde_json::Value::Object(held)) => {
                let tail = threshold_path.strip_prefix(&[key.as_str()]).unwrap_or(&[]);
                said_by(asked, held, tail)
            }
            (serde_json::Value::Number(asked), serde_json::Value::Number(held))
                if threshold_path == [key.as_str()] =>
            {
                crate::codec::ir::codec::peek::decimal::Decimal::equivalent(asked, held)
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

/// The refusal of a mint by a caller with no verified credential (the anonymous principal): a client
/// secret is a credential core issues only to a verified caller, so nothing is minted or dialled.
pub const MINT_ANONYMOUS_TEXT: &str =
    "streams.mint_anonymous: a realtime client secret is issued only to a verified caller";

/// Named fail-closed refusal while SDP media cannot provide screened output.
pub const OUTPUT_GATE_SDP_UNSUPPORTED_TEXT: &str =
    "streams.output_gate_sdp_unsupported: output screening is unavailable for SDP media calls";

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

/// Diagnostic 7113: a session-end control frame was rendered to the caller (core's own 7113,
/// PLANE_NEST_CROSS_CLAIM, is a different namespace and stays unchanged).
pub const SESSION_END_RENDERED: u16 = 7113;

/// The provider refused or closed the translated session before readiness.
pub const BRIDGE_UNAVAILABLE: u16 = 7111;
/// The provider announced its session limit and closed.
pub const BACKEND_SESSION_LIMIT: u16 = 7112;
/// A session exhausted a configured bridge bound.
pub const BRIDGE_OVERFLOW: u16 = 7117;

/// The diagnostics this plane declares (`Describe::errors`); text in `docs/diagnostics.json`.
pub const ERRORS: &[u16] = &[
    FIELD_DROPPED,
    BRIDGE_UNAVAILABLE,
    BACKEND_SESSION_LIMIT,
    SESSION_END_RENDERED,
    BRIDGE_OVERFLOW,
];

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
        busbar_plugin_sdk::fail::refused::R_BUDGET => 429,
        _ => status,
    }
}

/// A core refusal (`code` its generic R_* code) rendered in the dialects' own vendor terms: an
/// authentication refusal reads as the vendor's, a spent budget as `insufficient_quota`, every other
/// refusal as the status and text core chose.
#[must_use]
pub fn refusal_render(status: u32, code: u32, text: &str) -> Vec<u8> {
    use busbar_plugin_sdk::fail::refused;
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
const EPHEMERAL_KEY_PREFIX: &str = "ek_";

/// The caller's answer to a mint: core's credential presented as the dialect's ephemeral key and
/// its expiry and the provider's native session metadata, without reconstructing a session response
/// from request configuration.
#[must_use]
pub fn minted_body(
    credential: &str,
    expires_at: u64,
    session: &serde_json::Map<String, serde_json::Value>,
) -> Vec<u8> {
    /// The answer.
    #[derive(serde::Serialize)]
    struct Minted<'a> {
        expires_at: u64,
        session: &'a serde_json::Map<String, serde_json::Value>,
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
        session,
        value: EphemeralKey(credential),
    })
    .unwrap_or_default()
}

/// Native metadata from the provider, kept apart from the credential sealed by core.
/// No Debug implementation: neither the raw provider answer nor its secret is diagnostic data.
#[derive(serde::Deserialize)]
pub(crate) struct ProviderMint {
    pub value: String,
    pub expires_at: u64,
    pub session: serde_json::Map<String, serde_json::Value>,
}

impl ProviderMint {
    /// Read a realtime mint with its credential in the top-level `value`. An older wrapper may
    /// omit the session type if its object is exactly `realtime.session`. A present type must
    /// explicitly identify a realtime session. A nested credential cannot leave as metadata.
    pub fn read(bytes: &[u8], now_s: u64) -> Result<Self, &'static str> {
        const INVALID_MINT: &str = "invalid provider mint";
        if bytes.trim_ascii_start().first() != Some(&b'{') {
            return Err(INVALID_MINT);
        }
        let mut minted: Self = serde_json::from_slice(bytes).map_err(|_| INVALID_MINT)?;
        // Older provider wrappers identify their session only by its object.
        // Our GA response also requires the corresponding type discriminator.
        if !minted.session.contains_key("type") {
            minted.session.insert("type".into(), "realtime".into());
        }
        if !valid_secret(&minted.value)
            || minted.expires_at <= now_s
            || !minted
                .session
                .get("id")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|s| !s.is_empty())
            || minted
                .session
                .get("object")
                .and_then(serde_json::Value::as_str)
                != Some("realtime.session")
            || minted
                .session
                .get("type")
                .is_some_and(|kind| kind.as_str() != Some("realtime"))
            || minted
                .session
                .get("client_secret")
                .is_some_and(|value| !value.is_null())
            || minted.session.iter().any(|(key, value)| {
                key.contains(&minted.value) || contains_secret(value, &minted.value)
            })
        {
            return Err(INVALID_MINT);
        }
        Ok(minted)
    }
}

/// A provider response containing its credential in metadata is not safe to publish. Refuse it
/// without copying, logging or rewriting native metadata.
fn contains_secret(value: &serde_json::Value, secret: &str) -> bool {
    match value {
        serde_json::Value::String(text) => text.contains(secret),
        serde_json::Value::Array(values) => {
            values.iter().any(|value| contains_secret(value, secret))
        }
        serde_json::Value::Object(values) => values
            .iter()
            .any(|(key, value)| key.contains(secret) || contains_secret(value, secret)),
        _ => false,
    }
}

/// A provider credential can only be presented as one HTTP bearer value.
fn valid_secret(secret: &str) -> bool {
    !secret.is_empty() && secret.bytes().all(|b| b.is_ascii_graphic())
}

/// The exact provider leg to which a minted secret belongs. A later walk cannot disclose it to
/// another provider, even if both providers serve the same public model name.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub(crate) struct MintTarget {
    pub provider: String,
    pub upstream: String,
    pub base_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

/// Version two of the plane's opaque record, stored only through core's sealed ticket service.
/// Version one was a bare SessionConfig and had no provider credential; it cannot be redeemed.
#[derive(serde::Deserialize)]
pub(crate) struct TicketRecord {
    version: u32,
    pub locked: SessionConfig,
    /// Stored outside the public session grammar so callers cannot set this policy field.
    context_window_tokens: Option<u32>,
    #[serde(flatten)]
    pub grant: ProviderGrant,
}

/// Provider-leg custody after core has redeemed a ticket. Never formatted or logged.
#[derive(serde::Deserialize)]
pub(crate) struct ProviderGrant {
    /// The canonical member, distinct from the wire model. Absent on earlier v2 tickets.
    #[serde(default)]
    pub entry: Option<String>,
    pub provider_secret: String,
    pub expires_at: u64,
    pub target: MintTarget,
    /// Public catalog member approved at issue. Earlier version-two records omit it. Only the ticket fixtures
    /// read it (the SDP door names a ticket's member by `entry`).
    #[cfg(test)]
    pub member: Option<String>,
}

impl std::fmt::Debug for ProviderGrant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderGrant").finish_non_exhaustive()
    }
}

impl TicketRecord {
    pub fn read(bytes: &[u8]) -> Result<Self, &'static str> {
        // Decode through Value for the locked session's tagged VAD settings.
        let mut ticket: Self = serde_json::from_slice::<serde_json::Value>(bytes)
            .and_then(serde_json::from_value)
            .map_err(|_| TICKET_UNREAD_TEXT)?;
        if ticket.version != 2 || !valid_secret(&ticket.grant.provider_secret) {
            return Err(TICKET_UNREAD_TEXT);
        }
        ticket.locked.context_window_tokens = ticket.context_window_tokens;
        Ok(ticket)
    }
}

/// Serialize once into the existing core sealing intent; no provider credential appears in the
/// public mint answer, describe, metrics or logs (D9105).
pub(crate) fn ticket_record(
    entry: &str,
    locked: &SessionConfig,
    member: &str,
    minted: &ProviderMint,
    target: &MintTarget,
) -> Result<Vec<u8>, String> {
    #[derive(serde::Serialize)]
    struct Record<'a> {
        version: u32,
        entry: &'a str,
        locked: &'a SessionConfig,
        context_window_tokens: Option<u32>,
        member: &'a str,
        provider_secret: &'a str,
        expires_at: u64,
        target: &'a MintTarget,
    }
    crate::cold::locked_record(&Record {
        version: 2,
        entry,
        locked,
        context_window_tokens: locked.context_window_tokens,
        member,
        provider_secret: &minted.value,
        expires_at: minted.expires_at,
        target,
    })
}

/// The provider mint receives the governed session, with the selected provider's wire model.
pub(crate) fn mint_request(locked: &SessionConfig, ttl_s: u64) -> Vec<u8> {
    #[derive(serde::Serialize)]
    struct Expiry {
        anchor: &'static str,
        seconds: u64,
    }
    #[derive(serde::Serialize)]
    struct Request {
        expires_after: Expiry,
        session: serde_json::Map<String, serde_json::Value>,
    }
    crate::cold::json(&Request {
        expires_after: Expiry {
            anchor: "created_at",
            seconds: ttl_s,
        },
        session: locked.ga_session(),
    })
    .unwrap_or_default()
}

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

/// A 400, 401, 403, 404 or 429 refusal body in the `{"error":{"code","message","status"}}` shape:
/// `code` the HTTP status and `status` its canonical status word (INVALID_ARGUMENT,
/// UNAUTHENTICATED, PERMISSION_DENIED, NOT_FOUND, RESOURCE_EXHAUSTED; once per refusal).
#[must_use]
pub fn status_error_render(code: u32, text: &str) -> Vec<u8> {
    let status = match code {
        400 => "INVALID_ARGUMENT",
        401 => "UNAUTHENTICATED",
        404 => "NOT_FOUND",
        429 => "RESOURCE_EXHAUSTED",
        _ => "PERMISSION_DENIED",
    };
    #[derive(serde::Serialize)]
    struct Detail<'a> {
        code: u32,
        message: &'a str,
        status: &'a str,
    }
    #[derive(serde::Serialize)]
    struct Body<'a> {
        error: Detail<'a>,
    }
    serde_json::to_vec(&Body {
        error: Detail {
            code,
            message: text,
            status,
        },
    })
    .unwrap_or_default()
}
