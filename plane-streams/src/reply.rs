// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! Cold-path HTTP/JSON reply builders: error envelopes, mint responses, call IDs, and SDP forms.

use std::collections::BTreeMap;

use bumpalo::Bump;

use crate::codec::ir::codec::peek::decimal::Decimal;
use crate::codec::ir::codec::peek::{Lite, Num};
use crate::codec::ir::config::SessionConfig;
use crate::json_wire::{self, Obj};

/// Default ticket lifetime requested from core, in seconds.
pub const TTL_SECS: u64 = 600;

const MINT_BODY_UNREAD_TEXT: &str =
    "the client secret request body is not a JSON object with expires_after and session";
const MINT_SECONDS_TEXT: &str = "expires_after.seconds must be an integer from 10 to 7200";
const MINT_ANCHOR_TEXT: &str = "expires_after.anchor must be created_at";
const MINT_SESSION_CONFLICT_TEXT: &str =
    "the requested session conflicts with the session this endpoint is locked to";

pub(crate) struct MintAsk {
    anchor_ok: bool,
    seconds: Result<u64, &'static str>,
    model: Option<Result<String, &'static str>>,
    session_raw: Option<Vec<u8>>,
    model_taken: bool,
}

impl Default for MintAsk {
    fn default() -> Self {
        Self {
            anchor_ok: true,
            seconds: Ok(TTL_SECS),
            model: None,
            session_raw: None,
            model_taken: false,
        }
    }
}

/// Parses a mint request body, validates requested session keys against `locked`, and returns the capped TTL.
///
/// # Errors
/// Returns a static refusal message if the body, lifetime, or requested session conflicts with `locked`.
pub fn mint_ttl(body: &[u8], locked: &SessionConfig) -> Result<u64, &'static str> {
    MintAsk::read(body)?.ttl(locked)
}

pub(crate) struct MintRequest {
    pub ttl_s: u64,
    session_raw: Option<Vec<u8>>,
    model_taken: bool,
}

impl MintAsk {
    pub(crate) fn read(body: &[u8]) -> Result<Self, &'static str> {
        let trimmed = body.trim_ascii_start();
        let Some(&first) = trimmed.first() else {
            return Ok(Self::default());
        };
        if first != b'{' {
            return Err(MINT_BODY_UNREAD_TEXT);
        }
        let arena = Bump::new();
        let top = Lite::read_in(body, &arena).ok_or(MINT_BODY_UNREAD_TEXT)?;
        if !matches!(top, Lite::Obj(_)) || top.as_number().is_some() {
            return Err(MINT_BODY_UNREAD_TEXT);
        }
        let mut ask = Self::default();
        match top
            .only("expires_after")
            .map_err(|_| MINT_BODY_UNREAD_TEXT)?
        {
            None => {}
            Some(ea @ Lite::Obj(_)) if ea.as_number().is_none() => {
                ask.anchor_ok = ea
                    .get("anchor")
                    .is_none_or(|a| matches!(a, Lite::Str(s) if s == "created_at"));
                ask.seconds = match ea.get("seconds") {
                    None => Ok(TTL_SECS),
                    Some(v) => v
                        .as_number()
                        .and_then(|(u, _)| u)
                        .filter(|s| (10..=7200).contains(s))
                        .map(|s| s.min(TTL_SECS))
                        .ok_or(MINT_SECONDS_TEXT),
                };
            }
            Some(_) => return Err(MINT_BODY_UNREAD_TEXT),
        }
        match top.only("session").map_err(|_| MINT_BODY_UNREAD_TEXT)? {
            None | Some(Lite::Null) => {}
            Some(sess @ Lite::Obj(_)) if sess.as_number().is_none() => {
                ask.model = match sess.get("model") {
                    None => None,
                    Some(Lite::Str(name)) => Some(Ok(name.as_ref().to_owned())),
                    Some(_) => Some(Err("session.model must be a model name")),
                };
                let raw = crate::spans::last_member(body, "session")
                    .flatten()
                    .ok_or(MINT_BODY_UNREAD_TEXT)?;
                ask.session_raw = Some(raw.to_vec());
            }
            Some(_) => return Err(MINT_BODY_UNREAD_TEXT),
        }
        Ok(ask)
    }

    pub(crate) fn take_model(&mut self) -> Result<Option<String>, &'static str> {
        self.model_taken = true;
        self.model.take().transpose()
    }

    /// The lifetime asked for, once the body session is checked against the `locked` session.
    pub(crate) fn ttl(self, locked: &SessionConfig) -> Result<u64, &'static str> {
        let request = self.request()?;
        request.validate_session(locked)?;
        Ok(request.ttl_s)
    }

    /// The validated lifetime and the body session, still to be checked against a lock.
    pub(crate) fn request(self) -> Result<MintRequest, &'static str> {
        if !self.anchor_ok {
            return Err(MINT_ANCHOR_TEXT);
        }
        let ttl_s = self.seconds?;
        Ok(MintRequest {
            ttl_s,
            session_raw: self.session_raw,
            model_taken: self.model_taken,
        })
    }
}

impl MintRequest {
    pub fn validate_session(&self, locked: &SessionConfig) -> Result<(), &'static str> {
        let Some(raw) = self.session_raw.as_deref() else {
            return Ok(());
        };
        let arena = Bump::new();
        let asked = Lite::read_in(raw, &arena).ok_or(MINT_SESSION_CONFLICT_TEXT)?;
        let Lite::Obj(members) = asked else {
            return Err(MINT_SESSION_CONFLICT_TEXT);
        };
        let has_remaining = members
            .iter()
            .any(|(k, _)| !(self.model_taken && k.as_ref() == "model"));
        if !has_remaining {
            return Ok(());
        }
        let mut locked_bytes = Vec::new();
        locked.write_ga_session(true, &mut locked_bytes);
        let locked_lite = Lite::read_in(&locked_bytes, &arena).ok_or(MINT_SESSION_CONFLICT_TEXT)?;
        if !said_by_lite(
            &asked,
            &locked_lite,
            &["audio", "input", "turn_detection", "threshold"],
            self.model_taken,
        ) {
            return Err(MINT_SESSION_CONFLICT_TEXT);
        }
        Ok(())
    }
}

/// Whether `locked` says every member of `asked`, with the same value (objects member by member).
fn said_by_lite(
    asked: &Lite<'_>,
    locked: &Lite<'_>,
    threshold_path: &[&str],
    skip_model: bool,
) -> bool {
    let (Lite::Obj(asked_members), Lite::Obj(_)) = (asked, locked) else {
        return false;
    };
    // Deduplicate caller keys in O(n log n) with last-wins semantics matching serde_json::Map.
    let mut deduped: BTreeMap<&str, &Lite<'_>> = BTreeMap::new();
    for (key, value) in *asked_members {
        let key_str = key.as_ref();
        if skip_model && key_str == "model" {
            continue;
        }
        deduped.insert(key_str, value);
    }
    for (key_str, value) in deduped {
        let Some(held) = locked.get(key_str) else {
            return false;
        };
        let matched = match (value, held) {
            (Lite::Obj(_), Lite::Obj(_)) => {
                let tail = threshold_path.strip_prefix(&[key_str]).unwrap_or(&[]);
                said_by_lite(value, held, tail, false)
            }
            (Lite::Num(a), Lite::Num(b)) if threshold_path == [key_str] => equivalent_num(*a, *b),
            _ => json_wire::lite_eq(value, held),
        };
        if !matched {
            return false;
        }
    }
    true
}

fn equivalent_num(left: Num<'_>, right: Num<'_>) -> bool {
    use std::fmt::Write as _;
    struct Stack([u8; 64], usize);
    impl Stack {
        fn format_non_decimal(&mut self, n: Num<'_>) -> Option<&str> {
            let _ = write!(self, "{n}");
            std::str::from_utf8(&self.0[..self.1]).ok()
        }
    }
    impl std::fmt::Write for Stack {
        fn write_str(&mut self, s: &str) -> std::fmt::Result {
            let bytes = s.as_bytes();
            if bytes.len() > self.0.len() - self.1 {
                return Err(std::fmt::Error);
            }
            self.0[self.1..self.1 + bytes.len()].copy_from_slice(bytes);
            self.1 += bytes.len();
            Ok(())
        }
    }
    let mut a_buf = Stack([0; 64], 0);
    let mut b_buf = Stack([0; 64], 0);
    let a = match left {
        Num::Decimal(raw) => raw,
        other => match a_buf.format_non_decimal(other) {
            Some(s) => s,
            None => return false,
        },
    };
    let b = match right {
        Num::Decimal(raw) => raw,
        other => match b_buf.format_non_decimal(other) {
            Some(s) => s,
            None => return false,
        },
    };
    Decimal::equivalent_str(a, b)
}

/// The media type of a session description.
pub const SDP_CONTENT_TYPE: &str = "application/sdp";

/// The content type of a JSON body.
pub const JSON_CONTENT_TYPE: &str = "application/json";

/// The boundary word, shared across [`CALL_FORM_TYPE`], [`FORM_CLOSING`], and [`call_form`].
macro_rules! form_boundary {
    () => {
        "busbar-call-form"
    };
}

/// The upstream call's content type: a multipart form using `form_boundary!()`.
pub const CALL_FORM_TYPE: &str = concat!("multipart/form-data; boundary=", form_boundary!());

/// The closing boundary line of the upstream call's multipart form.
pub const FORM_CLOSING: &[u8] = concat!("\r\n--", form_boundary!(), "--\r\n").as_bytes();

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

/// Diagnostic 7113: a session-end control frame was rendered to the caller.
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

#[must_use]
fn error_shape(kind: &str, message: &str, code: Option<&str>) -> Vec<u8> {
    let mut out = Vec::with_capacity(96 + message.len());
    let mut root = Obj::open(&mut out);
    root.field_obj("error", |body| {
        match code {
            Some(c) => body.field_str("code", c),
            None => body.field_null("code"),
        }
        body.field_str("message", message);
        body.field_null("param");
        body.field_str("type", kind);
    });
    root.close();
    out
}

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

/// Maps a core refusal status/code to the realtime dialect HTTP status (`R_BUDGET` maps to 429).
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

// Browser realtime SDKs expect client secrets prefixed with `ek_`.
const EPHEMERAL_KEY_PREFIX: &str = "ek_";

/// Formats the mint response with core's credential prefixed as an ephemeral key.
#[must_use]
pub fn minted_body(credential: &str, expires_at: u64, session: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(64 + session.len() + credential.len());
    let mut root = Obj::open(&mut out);
    root.field_u64("expires_at", expires_at);
    root.field_raw("session", session);
    root.field_str_parts("value", &[EPHEMERAL_KEY_PREFIX, credential]);
    root.close();
    out
}

/// Native metadata from the provider, kept apart from the credential sealed by core.
/// No Debug implementation: neither the raw provider answer nor its secret is diagnostic data.
pub(crate) struct ProviderMint {
    pub value: String,
    pub expires_at: u64,
    pub session: Vec<u8>,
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
        let arena = Bump::new();
        let top = Lite::read_in(bytes, &arena).ok_or(INVALID_MINT)?;
        if !matches!(top, Lite::Obj(_)) || top.as_number().is_some() {
            return Err(INVALID_MINT);
        }
        let value = match top.only("value").map_err(|_| INVALID_MINT)? {
            Some(Lite::Str(s)) => s.as_ref(),
            _ => return Err(INVALID_MINT),
        };
        let expires_at = match top.only("expires_at").map_err(|_| INVALID_MINT)? {
            Some(v) => v.as_number().and_then(|(u, _)| u).ok_or(INVALID_MINT)?,
            None => return Err(INVALID_MINT),
        };
        let sess = match top.only("session").map_err(|_| INVALID_MINT)? {
            Some(sess @ Lite::Obj(_)) if sess.as_number().is_none() => sess,
            _ => return Err(INVALID_MINT),
        };
        if !valid_secret(value)
            || expires_at <= now_s
            || !matches!(sess.get("id"), Some(Lite::Str(s)) if !s.is_empty())
            || !matches!(sess.get("object"), Some(Lite::Str(s)) if s == "realtime.session")
            || sess
                .get("type")
                .is_some_and(|kind| !matches!(kind, Lite::Str(s) if s == "realtime"))
            || sess
                .get("client_secret")
                .is_some_and(|v| !matches!(v, Lite::Null))
            || contains_secret_lite(sess, value)
        {
            return Err(INVALID_MINT);
        }
        let Lite::Obj(members) = sess else {
            return Err(INVALID_MINT);
        };
        let mut session = Vec::with_capacity(bytes.len());
        crate::codec::ir::config::put_lite_obj_canonical(
            &mut session,
            members,
            Some(("type", "realtime")),
        );
        Ok(Self {
            value: value.to_owned(),
            expires_at,
            session,
        })
    }
}

/// A provider response containing its credential in metadata is not safe to publish. Refuse it
/// without copying, logging or rewriting native metadata.
fn contains_secret_lite(value: &Lite<'_>, secret: &str) -> bool {
    match value {
        Lite::Str(text) => text.contains(secret),
        Lite::Arr(values) => values.iter().any(|v| contains_secret_lite(v, secret)),
        Lite::Obj(members) => members
            .iter()
            .any(|(key, v)| key.contains(secret) || contains_secret_lite(v, secret)),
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
pub(crate) struct TicketRecord {
    pub locked: SessionConfig,
    pub grant: ProviderGrant,
}

/// Provider-leg custody after core has redeemed a ticket. Never formatted or logged.
pub(crate) struct ProviderGrant {
    /// The canonical member, distinct from the wire model. Absent on earlier v2 tickets.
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
        #[derive(serde::Deserialize)]
        struct RawTicketRecord {
            version: u32,
            locked: SessionConfig,
            context_window_tokens: Option<u32>,
            #[serde(default)]
            entry: Option<String>,
            provider_secret: String,
            expires_at: u64,
            target: MintTarget,
            #[cfg(test)]
            #[serde(default)]
            member: Option<String>,
        }

        let mut raw: RawTicketRecord =
            serde_json::from_slice(bytes).map_err(|_| TICKET_UNREAD_TEXT)?;
        if raw.version != 2 || !valid_secret(&raw.provider_secret) {
            return Err(TICKET_UNREAD_TEXT);
        }
        raw.locked.context_window_tokens = raw.context_window_tokens;
        Ok(Self {
            locked: raw.locked,
            grant: ProviderGrant {
                entry: raw.entry,
                provider_secret: raw.provider_secret,
                expires_at: raw.expires_at,
                target: raw.target,
                #[cfg(test)]
                member: raw.member,
            },
        })
    }
}

// Serializes v2 ticket payload for core's sealed ticket store; never exposed in responses or logs.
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
    let mut session = Vec::new();
    locked.write_ga_session(true, &mut session);
    let mut out = Vec::with_capacity(64 + session.len());
    let mut root = Obj::open(&mut out);
    root.field_obj("expires_after", |ea| {
        ea.field_str("anchor", "created_at");
        ea.field_u64("seconds", ttl_s);
    });
    root.field_raw("session", &session);
    root.close();
    out
}

const CALL_FORM_PREFIX: &[u8] = concat!(
    "--",
    form_boundary!(),
    "\r\nContent-Disposition: form-data; name=\"session\"\r\nContent-Type: application/json\r\n\r\n"
)
.as_bytes();

const CALL_FORM_MID: &[u8] = concat!(
    "\r\n--",
    form_boundary!(),
    "\r\nContent-Disposition: form-data; name=\"sdp\"\r\nContent-Type: application/sdp\r\n\r\n"
)
.as_bytes();

/// The upstream call's form ([`CALL_FORM_TYPE`]): its body up to the opened part busbar's own
/// description fills, written once per placed call.
#[must_use]
pub fn call_form(locked: &SessionConfig) -> Vec<u8> {
    let mut out = Vec::with_capacity(CALL_FORM_PREFIX.len() + CALL_FORM_MID.len() + 128);
    out.extend_from_slice(CALL_FORM_PREFIX);
    locked.write_ga_session(true, &mut out);
    out.extend_from_slice(CALL_FORM_MID);
    out
}

const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";
const CALL_ID_LEN: usize = CALL_ID_PREFIX.len() + 32;

/// Formats a `rtc_` call ID from 16 random bytes.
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
        .map(str::to_owned)
        .unwrap_or_default()
}

/// The `Location` of busbar's call `id`.
#[must_use]
pub fn call_location(id: &str) -> String {
    crate::cold::words(format_args!("{}/{id}", crate::door::CALLS_PATH))
}

/// A call id in a `Location`: the last path segment that is one, less any query or fragment.
#[must_use]
pub fn call_id_of(location: &str) -> Option<&str> {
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
    let mut out = Vec::with_capacity(64 + text.len());
    let mut root = Obj::open(&mut out);
    root.field_obj("error", |detail| {
        detail.field_u32("code", code);
        detail.field_str("message", text);
        detail.field_str("status", status);
    });
    root.close();
    out
}
