// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

use busbar_contract::abi::sdk::cred::{Cred, NotJsonText, SealedJson, SealedWrite};

use crate::codec::ir::config::SessionConfig;

/// The prefix of every ticket the plane's mint door answers: the plane's issued-id prefix,
/// declared on its Statement, so the host leads every ticket it mints for the plane with it.
pub const TICKET_PREFIX: &str = "ek_";

/// The lifetime a minted ticket is asked for, in seconds.
pub const TTL_SECS: u64 = 600;

/// The provider's call path, and busbar's own, under which a created call is named.
pub const CALLS_PATH: &str = "/v1/realtime/calls";

/// The media type of a session description.
pub const SDP_CONTENT_TYPE: &str = "application/sdp";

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

/// The header busbar's call names its caller in, so the provider can attribute the browser's
/// session: the kernel's caller reference, never the principal.
pub const SAFETY_IDENTIFIER_HEADER: &str = "OpenAI-Safety-Identifier";

/// The prefix of a call id, busbar's and the provider's alike.
const CALL_ID_PREFIX: &str = "rtc_";

/// The caller's answer to a mint: the ticket and its expiry, and nothing else, members in name
/// order.
pub fn minted_answer(ticket: &Cred, expires_at_unix: u64) -> Result<SealedWrite, NotJsonText> {
    SealedJson::new()
        .public("expires_at", expires_at_unix)
        .sealed("value", ticket)
        .encoded()
}

/// The record stored with a ticket: the session config its session is locked to, serialized once
/// per mint (the cold module's copy).
pub fn ticket_record(locked: &SessionConfig) -> Result<Vec<u8>, String> {
    crate::cold::locked_record(locked)
}

/// The session config a ticket's record locks: read as session config is read.
pub use crate::codec::ir::config::locked_by;

/// The upstream call's form ([`CALL_FORM_TYPE`]): its body up to the opened part busbar's own
/// description fills, written once per placed call (the cold module's copy). The session part is
/// the session object as `serde_json` writes it compactly (its `Display`).
pub fn call_form(locked: &SessionConfig) -> Result<Vec<u8>, String> {
    let session = serde_json::Value::Object(locked.ga_session());
    Ok(crate::cold::words(format_args!(
        "--{FORM_BOUNDARY}\r\n\
         Content-Disposition: form-data; name=\"session\"\r\n\
         Content-Type: application/json\r\n\r\n\
         {session}\r\n\
         --{FORM_BOUNDARY}\r\n\
         Content-Disposition: form-data; name=\"sdp\"\r\n\
         Content-Type: {SDP_CONTENT_TYPE}\r\n\r\n"
    ))
    .into_bytes())
}

/// The lowercase hex digits a call id spells its randomness in.
const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";

/// How long busbar's own call id is: [`CALL_ID_PREFIX`] and two hex digits per random byte.
const CALL_ID_LEN: usize = CALL_ID_PREFIX.len() + 32;

/// Busbar's own call id, from 16 bytes of the host's randomness: spelled on the stack, kept as
/// one owned copy per placed call (the cold module's).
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

/// The `Location` of busbar's call `id`, written once per placed call (the cold module's copy).
#[must_use]
pub fn call_location(id: &str) -> String {
    crate::cold::words(format_args!("{CALLS_PATH}/{id}"))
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

#[cfg(test)]
#[path = "tests/ticket_tests.rs"]
mod tests;
