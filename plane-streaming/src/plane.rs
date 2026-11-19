// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! The streaming plane as a MIN-3 `kind: plane` plugin: [`Streaming`] implements the SDK's `Open` and
//! `Plane` traits and nothing else of the host's surface.
//!
//! ## What the plane states
//!
//! `describe` declares six doors (`D_ROUTE`, [`Door`]): the ticket mint, the SDP offer door, and four
//! socket doors marked `ROUTE_UPGRADE` (sideband, Gemini Live, telephony, plain OpenAI Realtime); the
//! realtime dialects and their typed outbound credential presentation (`D_DIALECT`,
//! `D_DIALECT_AUTH`); the billable classes a session counts in (`D_USAGE_CLASS`); the telephony door's
//! signature header (`D_ROUTE_CRED_HEADER`); core's `public_url` position (`D_PUBLIC_URL_PATH`).
//!
//! ## What a session is
//!
//! The per-request protocol state is [`Session`], owned by the shim's slots: the mint's locked config,
//! the SDP door's call, or one live duplex session over [`SessionUnit`] (the pump, the codec's decode
//! state, the cumulative units). Nothing is kept across requests except [`Calls`], the live calls busbar
//! placed (a sideband attaches only to its own subject's call).
//!
//! ## What the plane never does
//!
//! It never opens a socket, mints a ticket, signs, routes, retries, prices or authenticates. It
//! states intents (`MINT`, `ENTITLE`, `RENDEZVOUS`, `UP_NEW`, `FORWARD`) and reports usage; core
//! decides and runs them.

use std::sync::Mutex;

use busbar_plugin_abi::fail::{refused, Fail};
use busbar_plugin_abi::host::{level, Host, HostExt};
use busbar_plugin_abi::need::ChainBytes;
use busbar_plugin_abi::plane::{self as p, tag as t};
use busbar_plugin_abi::plugin::{Describe, Endpoints, Open};
use busbar_plugin_abi::records::{core_cfg, settled, tag as gt, Full, Out, Records, Reply, Writer};
use busbar_plugin_abi::types::Bytes;
use busbar_plugin_abi::Plane;

use crate::calls::Calls;
use crate::codec::ir::codec::gemini::GeminiLiveCodec;
use crate::codec::ir::codec::OpenAiRealtimeCodec;
use crate::codec::ir::config::{MaxOutputTokens, SessionConfig};
use crate::codec::ir::media::AudioFormat;
use crate::config::StreamsCfg;
use crate::door::{sideband_call_id, Door, TWILIO_SIGNATURE_HEADER};
use crate::meta;
use crate::reply;
use crate::session_unit::{Carry, Frame, Plan, SessionUnit, CLASSES, TEXT_TOKENS_OUT};
use crate::settings;

/// JSON Schema for the settings document, embedded in the describe answer. It covers every shape
/// `check` accepts: the canonical section and the older ones `open` converts.
const SETTINGS_SCHEMA: &str = include_str!("settings.schema.json");

/// The grant kind a session is admitted under, as the mint's ticket scope names it.
const SCOPE: &str = "session";

/// The scope kind a key's pool grant is judged under: the mint asks it over the entry its ticket's
/// call will be routed to.
const POOL_SCOPE: &str = "pool";

/// The per-session fee unit: a count of 0 or 1, reported 1 once the far end first answers the session.
pub const PER_SESSION: &str = meta::CLASS_SESSION;

/// The dialects the plane can encode, in the order D_DIALECT lists them: the three realtime wire
/// dialects, then the provider protocols a member's provider states, as the far-end spellings of
/// the two realtime dialects (`openai` is spoken as OpenAI Realtime, `gemini` as Gemini Live).
pub const DIALECTS: [&str; 5] = [
    crate::provider::OPENAI_REALTIME,
    crate::provider::GEMINI_LIVE,
    crate::provider::TWILIO_MEDIA_STREAMS,
    "openai",
    "gemini",
];

/// The typed outbound credential presentation of each far-end dialect: OpenAI Realtime takes
/// `Authorization: Bearer` (no header fields), Gemini Live its key in `x-goog-api-key`.
const DIALECT_AUTH: [(&str, Option<&str>); 4] = [
    (crate::provider::OPENAI_REALTIME, None),
    (crate::provider::GEMINI_LIVE, Some("x-goog-api-key")),
    ("openai", None),
    ("gemini", Some("x-goog-api-key")),
];

/// The presentation word of a header-carried key (core's `PRESENT_HEADER`).
const PRESENT_HEADER: &str = "header";

/// The unit and name of each billable class a session may report.
const USAGE_CLASSES: [(&str, u32); 9] = [
    (meta::CLASS_AUDIO_TOKENS_IN, p::UNIT_TOKENS),
    (meta::CLASS_AUDIO_TOKENS_OUT, p::UNIT_TOKENS),
    (meta::CLASS_TEXT_TOKENS_IN, p::UNIT_TOKENS),
    (meta::CLASS_TEXT_TOKENS_OUT, p::UNIT_TOKENS),
    (meta::CLASS_AUDIO_SECONDS_IN, p::UNIT_COUNT),
    (meta::CLASS_TOOL_CALLS, p::UNIT_COUNT),
    (meta::CLASS_IMAGE_TOKENS_IN, p::UNIT_TOKENS),
    (meta::CLASS_VIDEO_TOKENS_IN, p::UNIT_TOKENS),
    (PER_SESSION, p::UNIT_COUNT),
];

/// The section's token ceilings over the session params `locked`: the per-response output cap is
/// `streams.max_output_tokens`, or the session's own where that is lower, and the context window is
/// `streams.context_window_tokens`.
#[must_use]
pub fn with_ceilings(mut locked: SessionConfig, cfg: &StreamsCfg) -> SessionConfig {
    let cap = match locked.max_output_tokens {
        Some(MaxOutputTokens::Limit(n)) => n.min(cfg.max_output_tokens),
        _ => cfg.max_output_tokens,
    };
    locked.max_output_tokens = Some(MaxOutputTokens::Limit(cap));
    locked.context_window_tokens = Some(cfg.context_window_tokens);
    locked
}

/// The session `door` locks under `cfg`: the section's session, with the carrier's 8 kHz µ-law both
/// ways on the telephony door (so it passes straight through with no resample; the format is
/// physical, so it is asserted again after any later edit), under the section's two ceilings.
#[must_use]
pub fn locked_for(
    door: Door,
    cfg: &StreamsCfg,
    base: SessionConfig,
    wire: Option<&str>,
) -> SessionConfig {
    let mut base = cfg.wire_session(base, wire);
    if door == Door::Twilio {
        base.input_audio_format = Some(AudioFormat::G711Ulaw);
        base.output_audio_format = Some(AudioFormat::G711Ulaw);
    }
    with_ceilings(base, cfg)
}

/// The session over its door's codec.
#[derive(Debug)]
enum Unit {
    /// The OpenAI Realtime far end (the sideband, telephony and plain realtime sockets, and the
    /// browser's call busbar terminates, its events on the call's data channel).
    Realtime(SessionUnit<OpenAiRealtimeCodec>),
    /// The Gemini Live far end.
    Gemini(SessionUnit<GeminiLiveCodec>),
}

macro_rules! each {
    ($unit:expr, |$u:ident| $body:expr) => {
        match $unit {
            Unit::Realtime($u) => $body,
            Unit::Gemini($u) => $body,
        }
    };
}

impl Unit {
    /// A session of `door` locked to `locked`.
    fn open(door: Door, locked: SessionConfig) -> Unit {
        match door {
            Door::Gemini => Unit::Gemini(SessionUnit::open(GeminiLiveCodec, locked, false)),
            Door::Twilio => Unit::Realtime(SessionUnit::open(OpenAiRealtimeCodec, locked, true)),
            _ => Unit::Realtime(SessionUnit::open(OpenAiRealtimeCodec, locked, false)),
        }
    }
}

/// One live duplex session on a socket door.
#[derive(Debug)]
struct Live {
    door: Door,
    /// The session params, locked at the open (the unit is built per attempt, over the wire model).
    locked: SessionConfig,
    unit: Option<Unit>,
    /// The provider's call a sideband attaches to.
    attach: Option<String>,
    /// The far end accepted the session: its fee unit is incurred.
    accepted: bool,
    /// The client has its 101: the upgrade is committed and the session continues on the adopted
    /// socket. Until then every answer may still be an attempt verdict or the client's refusal.
    committed: bool,
    /// The far end refused this attempt's upgrade and the plane told core so (ATTEMPT): the rest of
    /// that attempt's exchange is not the session's, until core dials the next attempt.
    refused_attempt: bool,
    /// The session is over: no frame is relayed after it.
    ended: bool,
}

/// The SDP door's call: busbar terminates the browser's media and places its own call.
struct Call {
    locked: SessionConfig,
    unit: Unit,
    /// The calls this instance holds: the row of this call is freed when the session is dropped,
    /// whether it ended or core cancelled it.
    calls: std::sync::Arc<Mutex<Calls>>,
    /// The member's base path, as the attempt named it: busbar's own call is placed under it.
    base_path: String,
    /// Busbar's own call id (named in the `Location` the browser is answered with).
    id: String,
    /// The description busbar answered the browser's offer with, until the call is placed.
    answer: Option<String>,
    /// The provider call's response status and `Location`-named call id.
    status: u32,
    provider_call: Option<String>,
    /// The provider's answer description, as it arrives.
    remote: Vec<u8>,
    /// The browser's data channel stream, and the provider's, as first seen.
    client_stream: Option<u64>,
    far_stream: Option<u64>,
    /// The browser has its answer: the call is placed.
    answered: bool,
    accepted: bool,
    ended: bool,
}

impl std::fmt::Debug for Call {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Call").finish_non_exhaustive()
    }
}

impl Drop for Call {
    fn drop(&mut self) {
        lock(&self.calls).end(&self.id);
    }
}

/// The one-request mint door.
#[derive(Debug)]
struct Mint {
    locked: SessionConfig,
    /// The pool entry the ticket's call will be routed to, when the section names a model.
    entry: Option<String>,
}

/// One request's protocol state (IF §6.5: owned by the shim slots).
#[derive(Debug)]
pub struct Session {
    state: State,
}

#[derive(Debug)]
enum State {
    Mint(Box<Mint>),
    Call(Box<Call>),
    Live(Box<Live>),
}

/// The check id the plane's one `ENTITLE`, `MINT` or `RENDEZVOUS` intent carries.
const CHECK: u32 = 1;

/// The SDP door's client exchange (the browser's media session) and the RTC leg busbar dials.
const CLIENT_EXCHANGE: u32 = 1;
const RTC_EXCHANGE: u32 = 0;
/// The upstream HTTP exchange that carries busbar's own call form.
const CALL_EXCHANGE: u32 = 1;

/// The plugin: the section it runs on, and the live calls it brokered.
pub struct Streaming {
    cfg: StreamsCfg,
    calls: std::sync::Arc<Mutex<Calls>>,
    /// The canonical settings, when `open` converted an older shape.
    canonical: Option<String>,
    /// The media listener an older bag named, as core route config.
    media: Option<String>,
}

impl std::fmt::Debug for Streaming {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Streaming").finish_non_exhaustive()
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A settings refusal: `R_CONFIG`, naming the setting.
fn config_refusal(text: String) -> Fail {
    Fail::refused_because(refused::R_CONFIG, text)
}

/// The verified subject of a request (the identity's `ID_SUBJECT`), empty for a public request.
fn subject_of(identity: Bytes<'_>) -> String {
    Records::new(identity.get())
        .filter_map(Result::ok)
        .find(|rec| rec.tag == gt::ID_SUBJECT)
        .and_then(|rec| rec.text().ok())
        .map(crate::cold::owned)
        .unwrap_or_default()
}

/// One whole answer: status, content type and a body, then END.
fn respond(out: &mut Out<'_>, status: u32, content_type: &str, body: &[u8]) -> Result<(), Full> {
    out.put_pod(t::RESPOND, &p::Respond { status, flags: 0 })?;
    out.put_pair(gt::PAIR, "content-type", content_type.as_bytes())?;
    if !body.is_empty() {
        out.put(t::BODY, body)?;
    }
    out.put(t::END, &[])
}

/// One JSON answer.
fn respond_json(out: &mut Out<'_>, status: u32, body: &[u8]) -> Result<(), Full> {
    respond(out, status, reply::JSON_CONTENT_TYPE, body)
}

/// One message to the client (core writes it as the dialect's one frame): every frame the session
/// emits is one TEXT message.
fn to_client(out: &mut Out<'_>, frame: &[u8]) -> Result<(), Full> {
    out.put_pod_tail(
        t::MSG,
        &p::MsgRec {
            flags: p::MSG_TEXT | p::MSG_FIN,
            _r: 0,
        },
        frame,
    )
}

/// One message to the upstream on exchange 0.
fn to_far(out: &mut Out<'_>, frame: &[u8]) -> Result<(), Full> {
    out.put_pod_tail(
        t::UP_MSG,
        &p::MsgRec {
            flags: p::MSG_TEXT | p::MSG_FIN,
            _r: 0,
        },
        frame,
    )
}

/// One message on a data channel of `exchange`, `stream` its channel.
fn on_exchange(out: &mut Out<'_>, exchange: u32, stream: u64, frame: &[u8]) -> Result<(), Full> {
    out.put_pod_tail(
        t::EX_MSG,
        &p::ExMsg {
            exchange,
            flags: p::MSG_TEXT | p::MSG_FIN,
            stream,
        },
        frame,
    )
}

/// The session is over: close the upstream and the client, then ask core to end it.
fn finish(out: &mut Out<'_>) -> Result<(), Full> {
    out.put(t::UP_END, &[])?;
    out.put(t::END, &[])?;
    out.put(t::FINISH, &[])
}

/// The session's cumulative units, as `USAGE` records: a later one replaces an earlier one for the
/// same class, so every answer states the running total. The fee unit is 1 once the far end
/// first answered the session.
fn usage(
    out: &mut Out<'_>,
    units: crate::session_unit::CumulativeUnits,
    floored: bool,
    accepted: bool,
) -> Result<(), Full> {
    for (index, amount) in units.reported_counts() {
        let Some(class) = usize::try_from(index).ok().and_then(|i| CLASSES.get(i)) else {
            continue;
        };
        let source = if floored && index == TEXT_TOKENS_OUT {
            p::SRC_FLOOR
        } else {
            p::SRC_REPORTED
        };
        out.put_pod_tail(
            t::USAGE,
            &p::UsageRec {
                amount,
                scale: 0,
                source,
            },
            class.as_bytes(),
        )?;
    }
    if accepted {
        out.put_pod_tail(
            t::USAGE,
            &p::UsageRec {
                amount: 1,
                scale: 0,
                source: p::SRC_REPORTED,
            },
            PER_SESSION.as_bytes(),
        )?;
    }
    Ok(())
}

/// The frames a plan owes, as the session's `exchange`/`stream` carry them. `far` is how a frame
/// bound for the far end is written, `near` how one bound for the client is.
fn write_plan(
    out: &mut Out<'_>,
    plan: &Plan,
    mut far: impl FnMut(&mut Out<'_>, &[u8]) -> Result<(), Full>,
    mut near: impl FnMut(&mut Out<'_>, &[u8]) -> Result<(), Full>,
) -> Result<(), Full> {
    for frame in &plan.to_far_end {
        far(out, frame)?;
    }
    for frame in &plan.to_caller {
        near(out, frame)?;
    }
    Ok(())
}

/// A piece's frames written straight into the ABI buffer while their bytes are borrowed. Keep the
/// first output failure so the session finishes processing the piece before the driver returns it.
struct PieceWriter<'a, 'b, F, N> {
    out: &'a mut Out<'b>,
    far: F,
    near: N,
    result: Result<(), Full>,
}

impl<'a, 'b, F, N> PieceWriter<'a, 'b, F, N>
where
    F: FnMut(&mut Out<'_>, &[u8]) -> Result<(), Full>,
    N: FnMut(&mut Out<'_>, &[u8]) -> Result<(), Full>,
{
    fn new(out: &'a mut Out<'b>, far: F, near: N) -> Self {
        Self {
            out,
            far,
            near,
            result: Ok(()),
        }
    }
}

impl<'frame, F, N> Carry<'frame> for PieceWriter<'_, '_, F, N>
where
    F: FnMut(&mut Out<'_>, &[u8]) -> Result<(), Full>,
    N: FnMut(&mut Out<'_>, &[u8]) -> Result<(), Full>,
{
    fn far_end(&mut self, frame: Frame<'frame>) {
        if self.result.is_ok() {
            self.result = (self.far)(self.out, frame.bytes());
        }
    }

    fn caller(&mut self, frame: Frame<'frame>) {
        if self.result.is_ok() {
            self.result = (self.near)(self.out, frame.bytes());
        }
    }
}

/// The first eight bytes of a rendezvous exchange's piece are the stream id (a `U64Rec`).
fn split_stream(bytes: &[u8]) -> Option<(u64, &[u8])> {
    let (head, rest) = bytes.split_first_chunk::<8>()?;
    Some((u64::from_le_bytes(*head), rest))
}

/// H_STATUS and the named fields of a FROM_UPSTREAM `P_HEAD`.
fn read_head(bytes: &[u8]) -> (u32, Option<String>) {
    let mut status = 0;
    let mut location = None;
    for rec in Records::new(bytes).filter_map(Result::ok) {
        if rec.tag == gt::H_STATUS {
            status = rec
                .pod::<busbar_plugin_abi::records::U32Rec>()
                .map_or(0, |v| v.value);
        } else if rec.tag == gt::PAIR {
            if let Ok((name, value)) = rec.pair() {
                if name.eq_ignore_ascii_case("location") {
                    location = std::str::from_utf8(value).ok().map(crate::cold::owned);
                }
            }
        }
    }
    (status, location)
}

/// The far end accepted the upgrade or the call.
fn accepted_status(status: u32) -> bool {
    (101..300).contains(&status)
}

/// The attempt verdict and failure class for a far end that refused a socket door's upgrade with
/// `status`: a refused credential or spent account marks the member down (HARD); any other refusal
/// is this member's failure of this request, and another member may serve it (RETRY).
fn attempt_verdict(status: u32) -> (u32, u32) {
    match status {
        401 | 403 => (p::ATT_HARD, p::FC_AUTH),
        402 => (p::ATT_HARD, p::FC_BILLING),
        429 => (p::ATT_RETRY, p::FC_RATE_LIMIT),
        408 | 504 => (p::ATT_RETRY, p::FC_TIMEOUT),
        503 => (p::ATT_RETRY, p::FC_OVERLOADED),
        500..=599 => (p::ATT_RETRY, p::FC_SERVER),
        _ => (p::ATT_RETRY, p::FC_PROTOCOL),
    }
}

/// A dialect word that names `door`'s provider protocol (or the realtime dialect it is spoken as).
fn speaks(door: Door, dialect: &str) -> bool {
    match door.provider() {
        None => true,
        Some(provider) => {
            dialect.is_empty()
                || dialect == provider
                || (provider == "openai" && dialect == crate::provider::OPENAI_REALTIME)
                || (provider == "gemini" && dialect == crate::provider::GEMINI_LIVE)
        }
    }
}

/// The path a session dials upstream: the member's base path, the door's socket and its query.
fn dial_target(base_path: &str, door: Door, model: Option<&str>, attach: Option<&str>) -> String {
    let mut target = String::new();
    target.push_str(base_path.trim_end_matches('/'));
    target.push_str(door.dial_path());
    if let Some(call) = attach {
        target.push_str("?call_id=");
        target.extend(url::form_urlencoded::byte_serialize(call.as_bytes()));
    } else if door != Door::Gemini {
        if let Some(model) = model.filter(|m| !m.is_empty()) {
            target.push_str("?model=");
            target.extend(url::form_urlencoded::byte_serialize(model.as_bytes()));
        }
    }
    target
}

impl Open for Streaming {
    async fn open(_h: &'static Host, config: ChainBytes) -> Result<Self, Fail> {
        let read = config.with(settings::read).map_err(config_refusal)?;
        let media = read
            .media
            .as_ref()
            .and_then(crate::cold::json)
            .map(|json| String::from_utf8_lossy(&json).into_owned());
        Ok(Self {
            cfg: read.cfg,
            calls: std::sync::Arc::new(Mutex::new(Calls::default())),
            canonical: read.canonical,
            media,
        })
    }

    fn settled(&self, w: &mut Out<'_>) -> Result<(), Full> {
        let Some(bag) = &self.canonical else {
            return Ok(());
        };
        settled::config(w, bag.as_bytes())?;
        if let Some(media) = &self.media {
            let route = Door::Sdp.route().to_string();
            settled::core_cfg(w, core_cfg::ROUTE_MEDIA, &route, media.as_bytes())?;
        }
        Ok(())
    }

    fn check(_h: &Host, config: &[u8], _ends: &mut Endpoints<'_>) -> Result<(), Fail> {
        settings::read(config).map(|_| ()).map_err(config_refusal)
    }

    fn describe(d: &mut Describe<'_>) {
        d.methods(p::REQUIRED | p::M_RENDER)
            .schema(SETTINGS_SCHEMA)
            .public_url_path("/public_url");
        for door in Door::ALL {
            d.item(
                t::D_ROUTE,
                &pod_tail(
                    &[door.route(), door.methods(), door.flags(), door.auth()],
                    door.pattern().as_bytes(),
                ),
            );
        }
        d.item(
            t::D_ROUTE_CRED_HEADER,
            &pod_tail(
                &[Door::Twilio.route(), 0],
                TWILIO_SIGNATURE_HEADER.as_bytes(),
            ),
        );
        for dialect in DIALECTS {
            d.item_text(t::D_DIALECT, dialect);
        }
        for (dialect, key_header) in DIALECT_AUTH {
            d.item_nested(t::D_DIALECT_AUTH, |n| {
                n.put_text(gt::TEXT, dialect)?;
                n.put_text(gt::TEXT, PRESENT_HEADER)?;
                match key_header {
                    Some(name) => n.put_text(t::DA_KEY_HEADER, name),
                    None => Ok(()),
                }
            });
        }
        for (class, unit) in USAGE_CLASSES {
            // No class states an expected amount: NaN leaves it out of candidate cost recipes.
            let mut body = pod_tail(&[unit, 0], &[]);
            body.extend_from_slice(&f64::NAN.to_le_bytes());
            body.extend_from_slice(class.as_bytes());
            d.item(t::D_USAGE_CLASS, &body);
        }
    }
}

/// A pod of `u32` words (in the order its fields lie) followed by its tail: a record body.
fn pod_tail(words: &[u32], tail: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(words.len() * 4 + tail.len());
    for word in words {
        body.extend_from_slice(&word.to_le_bytes());
    }
    body.extend_from_slice(tail);
    body
}

/// The first record tagged `tag` in `bytes`, as pod `T` and its tail.
fn first<T: busbar_plugin_abi::records::Pod>(bytes: &[u8], tag: u16) -> Option<(T, &[u8])> {
    Records::new(bytes)
        .filter_map(Result::ok)
        .find(|rec| rec.tag == tag)
        .and_then(|rec| rec.pod_tail::<T>().ok())
}

/// The failure of an `Out` that is full, or of a host that cannot draw randomness.
fn internal() -> Fail {
    Fail::failed(busbar_plugin_abi::fail::failed::F_INTERNAL)
}

/// The ticket mint intent for `locked`, or the answer to the caller when the mint cannot be asked.
fn ask_mint(out: &mut Out<'_>, locked: &SessionConfig) -> Result<(), Full> {
    let record = match reply::ticket_record(locked) {
        Ok(record) => record,
        Err(reason) => {
            return respond_json(out, reply::MINT_FAILED_STATUS, &reply::mint_failed(&reason));
        }
    };
    let mut tail = Reply::new();
    tail.put_text(t::MT_SCOPE, SCOPE)?;
    tail.put_text(t::MT_AUDIENCE, "ticket")?;
    tail.put_text(t::MT_PREFIX, reply::TICKET_PREFIX)?;
    tail.put(t::MT_RECORD, &record)?;
    out.put_pod_tail(
        t::MINT,
        &p::MintRec {
            check: CHECK,
            flags: p::MINT_ONCE,
            ttl_s: reply::TTL_SECS,
        },
        tail.as_bytes(),
    )
}

impl Streaming {
    /// The host's monotonic clock in milliseconds: the broker's age.
    fn now_ms(h: &Host) -> u64 {
        h.mono_ns() / 1_000_000
    }

    fn open_mint(&self, out: &mut Out<'_>) -> Result<Session, Fail> {
        let locked = locked_for(Door::Mint, &self.cfg, self.cfg.session.clone(), None);
        let entry = self.cfg.session.model.clone();
        match &entry {
            // The key's grant of the session's model, asked before the mint (a mint routes nowhere).
            Some(entry) => out.put_pod_tail(
                t::ENTITLE,
                &p::EntitleRec {
                    check: CHECK,
                    _r: 0,
                },
                crate::cold::words(format_args!("{POOL_SCOPE}:{entry}")).as_bytes(),
            )?,
            None => ask_mint(out, &locked)?,
        }
        Ok(Session {
            state: State::Mint(Box::new(Mint { locked, entry })),
        })
    }

    fn open_call(
        &self,
        h: &Host,
        req: &p::PlaneReq<'_>,
        body: Bytes<'_>,
        out: &mut Out<'_>,
    ) -> Result<Session, Fail> {
        let subject = subject_of(req.identity);
        let record = req.ticket_record.get();
        let base = if req.auth == p::AUTH_TICKET && !record.is_empty() {
            reply::locked_by(record).map_err(|why| {
                h.log(
                    level::WARN,
                    &crate::cold::words(format_args!(
                        "the realtime call's ticket could not be read: {why}"
                    )),
                );
                Fail::refused_because(refused::R_BAD_CREDENTIAL, reply::TICKET_UNREAD_TEXT)
            })?
        } else {
            self.cfg.session.clone()
        };
        let locked = locked_for(Door::Sdp, &self.cfg, base, None);
        let offer = std::str::from_utf8(body.get())
            .map_err(|_| Fail::refused_because(refused::R_INVALID, "the SDP offer is not text"))?;
        let random = h.random::<16>().map_err(|_| internal())?;
        let id = reply::call_id(&random);
        if !lock(&self.calls).record(&id, &subject, Self::now_ms(h)) {
            return Err(Fail::refused_because(
                refused::R_RATE_LIMITED,
                reply::CALLS_FULL_TEXT,
            ));
        }
        out.put_pod_tail(
            t::RENDEZVOUS,
            &p::RendezvousRec {
                exchange: CLIENT_EXCHANGE,
                flags: p::RV_ACCEPT,
            },
            offer.as_bytes(),
        )?;
        Ok(Session {
            state: State::Call(Box::new(Call {
                unit: Unit::open(Door::Sdp, locked.clone()),
                locked,
                id,
                calls: std::sync::Arc::clone(&self.calls),
                base_path: String::new(),
                answer: None,
                status: 0,
                provider_call: None,
                remote: Vec::new(),
                client_stream: None,
                far_stream: None,
                answered: false,
                accepted: false,
                ended: false,
            })),
        })
    }

    fn open_live(
        &self,
        h: &Host,
        door: Door,
        req: &p::PlaneReq<'_>,
        out: &mut Out<'_>,
    ) -> Result<Session, Fail> {
        let attach = if door == Door::Sideband {
            let call = sideband_call_id(req.path.get())
                .ok_or_else(|| Fail::refused(refused::R_NOT_FOUND))?;
            let subject = subject_of(req.identity);
            let provider = lock(&self.calls).attach(call, &subject, Self::now_ms(h));
            Some(provider.ok_or_else(|| {
                Fail::refused_because(
                    refused::R_NOT_FOUND,
                    "no such realtime call for this caller",
                )
            })?)
        } else {
            None
        };
        let locked = locked_for(door, &self.cfg, self.cfg.session.clone(), None);
        if door == Door::Gemini {
            if let Err(why) = locked.validate_gemini() {
                return Err(Fail::refused_because(refused::R_CONFIG, why.to_owned()));
            }
        }
        // FORWARD: core picks the member and calls `upstream`. The upgrade route's commit, RESPOND(101),
        // is the answer to the far end's acceptance (the attempt rule): a request answer never carries
        // both a FORWARD and a to-client record (IF §8.6, FAULT BadRecords naming FORWARD).
        out.put_pod(
            t::FORWARD,
            &p::Forward {
                flags: p::FWD_STREAM,
                _r: 0,
            },
        )?;
        if let Some(model) = &self.cfg.session.model {
            out.put_fact_text(p::W_MODEL, model)?;
        }
        out.put_fact(p::W_STREAM, 1)?;
        Ok(Session {
            state: State::Live(Box::new(Live {
                door,
                locked,
                unit: None,
                attach,
                accepted: false,
                committed: false,
                refused_attempt: false,
                ended: false,
            })),
        })
    }

    /// A mint door's piece from core: the grant answer, then the minted ticket.
    fn piece_mint(m: &Mint, flags: u32, bytes: &[u8], out: &mut Out<'_>) -> Result<(), Fail> {
        if flags & p::P_ENTITLE != 0 {
            let granted = first::<p::EntitleAns>(bytes, t::ENTITLE_ANS)
                .is_some_and(|(ans, _)| ans.granted == 1);
            if granted {
                ask_mint(out, &m.locked)?;
            } else {
                let entry = m.entry.as_deref().unwrap_or_default();
                let resource = reply::pool_resource(entry);
                out.put_pod_tail(
                    t::AUDIT,
                    &p::AuditRec {
                        verdict: p::AUDIT_REJECTED,
                        action_len: u32::try_from(reply::MINT_AUDIT_ACTION.len())
                            .map_err(|_| internal())?,
                    },
                    &[reply::MINT_AUDIT_ACTION.as_bytes(), resource.as_bytes()].concat(),
                )?;
                respond_json(
                    out,
                    reply::MINT_NOT_GRANTED_STATUS,
                    &reply::mint_not_granted(entry),
                )?;
            }
        } else if flags & p::P_MINTED != 0 {
            match first::<p::MintedRec>(bytes, t::MINTED) {
                Some((minted, ticket)) if minted.status == 0 => match std::str::from_utf8(ticket) {
                    Ok(ticket) => {
                        respond_json(out, 200, &reply::minted_body(ticket, minted.expires_at_s))?
                    }
                    Err(_) => respond_json(
                        out,
                        reply::MINT_FAILED_STATUS,
                        &reply::mint_failed("the minted ticket is not text"),
                    )?,
                },
                _ => respond_json(
                    out,
                    reply::MINT_FAILED_STATUS,
                    &reply::mint_failed("the host refused the ticket"),
                )?,
            }
        }
        Ok(())
    }

    /// The SDP door's piece.
    fn piece_call(
        &self,
        call: &mut Call,
        from: u32,
        exchange: u32,
        flags: u32,
        bytes: &[u8],
        out: &mut Out<'_>,
    ) -> Result<(), Fail> {
        if call.ended {
            return Ok(());
        }
        match from {
            p::FROM_CORE if flags & p::P_RV_FAILED != 0 || flags & p::P_EXHAUSTED != 0 => {
                call.ended = true;
                respond_json(out, reply::CALL_FAILED_STATUS, &reply::call_failed(0))?;
                out.put(t::FINISH, &[])?;
            }
            p::FROM_CORE if flags & p::P_RENDEZVOUS != 0 && exchange == CLIENT_EXCHANGE => {
                // Busbar's answer to the browser's offer is held until the provider's call is up.
                call.answer = std::str::from_utf8(bytes).ok().map(crate::cold::owned);
                out.put_pod(t::FORWARD, &p::Forward { flags: 0, _r: 0 })?;
                if let Some(model) = &self.cfg.session.model {
                    out.put_fact_text(p::W_MODEL, model)?;
                }
            }
            p::FROM_CORE if flags & p::P_RENDEZVOUS != 0 && exchange == RTC_EXCHANGE => {
                // The RTC leg's local offer: placed as busbar's own call to the provider.
                let mut form = reply::call_form(&call.locked);
                form.extend_from_slice(bytes);
                form.extend_from_slice(
                    crate::cold::words(format_args!("\r\n--{}--\r\n", reply::FORM_BOUNDARY))
                        .as_bytes(),
                );
                out.put_pod(
                    t::UP_NEW,
                    &p::UpNew {
                        exchange: CALL_EXCHANGE,
                        carrier: p::CARRIER_HTTP,
                        outbound: p::OUTBOUND_DEFAULT,
                        _r: 0,
                    },
                )?;
                out.put_text(gt::H_METHOD, "POST")?;
                let path = crate::cold::words(format_args!(
                    "{}{}",
                    call.base_path.trim_end_matches('/'),
                    crate::door::CALLS_PATH
                ));
                out.put_text(gt::H_PATH, &path)?;
                out.put_pair(gt::PAIR, "content-type", reply::CALL_FORM_TYPE.as_bytes())?;
                out.put(t::UP_BODY, &form)?;
                out.put(t::UP_END, &[])?;
            }
            p::FROM_UPSTREAM if exchange == CALL_EXCHANGE => {
                if flags & p::P_HEAD != 0 {
                    let (status, location) = read_head(bytes);
                    call.status = status;
                    call.provider_call = location.as_deref().and_then(reply::call_id_of);
                }
                if flags & p::P_BODY != 0 {
                    call.remote.extend_from_slice(bytes);
                }
                if flags & p::P_ERROR != 0 {
                    call.status = 0;
                }
                if flags & (p::P_END | p::P_ERROR) != 0 {
                    Self::call_placed(call, out)?;
                }
            }
            p::FROM_CLIENT if exchange == CLIENT_EXCHANGE => {
                if flags & (p::P_TEXT | p::P_BINARY) != 0 {
                    if let Some((stream, frame)) = split_stream(bytes) {
                        call.client_stream.get_or_insert(stream);
                        let far = call.far_stream.unwrap_or(stream);
                        let mut writer = PieceWriter::new(
                            out,
                            |o, f| on_exchange(o, RTC_EXCHANGE, far, f),
                            |o, f| on_exchange(o, CLIENT_EXCHANGE, stream, f),
                        );
                        let ended =
                            each!(&mut call.unit, |u| u.caller_piece_into(frame, &mut writer));
                        writer.result?;
                        Self::call_usage(call, out)?;
                        if ended {
                            call.ended = true;
                            finish(out)?;
                        }
                    }
                } else if flags & (p::P_END | p::P_ERROR) != 0 {
                    call.ended = true;
                    each!(&mut call.unit, |u| u.end_session());
                    Self::call_usage(call, out)?;
                    finish(out)?;
                }
            }
            p::FROM_UPSTREAM if exchange == RTC_EXCHANGE => {
                if flags & (p::P_TEXT | p::P_BINARY) != 0 {
                    if let Some((stream, frame)) = split_stream(bytes) {
                        call.far_stream.get_or_insert(stream);
                        let near = call.client_stream.unwrap_or(stream);
                        let mut writer = PieceWriter::new(
                            out,
                            |o, f| on_exchange(o, RTC_EXCHANGE, stream, f),
                            |o, f| on_exchange(o, CLIENT_EXCHANGE, near, f),
                        );
                        let ended =
                            each!(&mut call.unit, |u| u.far_end_piece_into(frame, &mut writer));
                        writer.result?;
                        Self::call_usage(call, out)?;
                        if ended {
                            call.ended = true;
                            finish(out)?;
                        }
                    }
                } else if flags & (p::P_END | p::P_ERROR) != 0 {
                    call.ended = true;
                    each!(&mut call.unit, |u| u.end_session());
                    Self::call_usage(call, out)?;
                    finish(out)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// The provider's answer to busbar's call is whole: the browser is answered, or told why not.
    fn call_placed(call: &mut Call, out: &mut Out<'_>) -> Result<(), Fail> {
        if call.answered {
            return Ok(());
        }
        call.answered = true;
        if !accepted_status(call.status) {
            call.ended = true;
            respond_json(
                out,
                reply::CALL_FAILED_STATUS,
                &reply::call_failed(call.status),
            )?;
            out.put(t::FINISH, &[])?;
            return Ok(());
        }
        let remote = String::from_utf8_lossy(&call.remote).into_owned();
        out.put_pod_tail(
            t::RENDEZVOUS,
            &p::RendezvousRec {
                exchange: RTC_EXCHANGE,
                flags: p::RV_REMOTE,
            },
            remote.as_bytes(),
        )?;
        if let Some(provider) = call.provider_call.as_deref() {
            lock(&call.calls).named(&call.id, provider);
        }
        call.accepted = true;
        let answer = call.answer.take().unwrap_or_default();
        out.put_pod(
            t::RESPOND,
            &p::Respond {
                status: 201,
                flags: 0,
            },
        )?;
        out.put_pair(gt::PAIR, "content-type", reply::SDP_CONTENT_TYPE.as_bytes())?;
        out.put_pair(
            gt::PAIR,
            "location",
            reply::call_location(&call.id).as_bytes(),
        )?;
        out.put(t::BODY, answer.as_bytes())?;
        out.put(t::END, &[])?;
        Self::call_usage(call, out)?;
        Ok(())
    }

    fn call_usage(call: &mut Call, out: &mut Out<'_>) -> Result<(), Full> {
        let units = each!(&call.unit, |u| u.units());
        let floored = each!(&call.unit, |u| u.floored());
        usage(out, units, floored, call.accepted)
    }

    /// A socket door's piece.
    fn piece_live(
        &self,
        h: &Host,
        live: &mut Live,
        from: u32,
        flags: u32,
        bytes: &[u8],
        out: &mut Out<'_>,
    ) -> Result<(), Fail> {
        if live.ended {
            return Ok(());
        }
        let message = flags & (p::P_TEXT | p::P_BINARY) != 0;
        match from {
            p::FROM_CLIENT if message => {
                let locked = live.locked.clone();
                let door = live.door;
                let unit = live.unit.get_or_insert_with(|| Unit::open(door, locked));
                let mut writer = PieceWriter::new(out, to_far, to_client);
                let ended = each!(unit, |u| u.caller_piece_into(bytes, &mut writer));
                writer.result?;
                Self::live_usage(live, out)?;
                if ended {
                    live.ended = true;
                    finish(out)?;
                }
            }
            // The rest of an attempt the far end refused is not the session's: core walks on.
            p::FROM_UPSTREAM if live.refused_attempt => {}
            p::FROM_UPSTREAM if flags & p::P_HEAD != 0 => {
                let (status, _) = read_head(bytes);
                if !accepted_status(status) {
                    if live.committed {
                        live.ended = true;
                        return finish(out).map_err(Fail::from);
                    }
                    // Before the commit a refusal is this attempt's, not the client's: core dials the
                    // next member or answers P_EXHAUSTED, and nothing reaches the client until then.
                    live.refused_attempt = true;
                    let (verdict, class) = attempt_verdict(status);
                    out.put_pod_tail(
                        t::ATTEMPT,
                        &p::AttemptRec {
                            verdict,
                            class,
                            retry_after_s: 0,
                        },
                        crate::cold::words(format_args!(
                            "the far end refused the upgrade (status {status})"
                        ))
                        .as_bytes(),
                    )?;
                    return Ok(());
                }
                // The far end accepted: the client's upgrade commits now (ATT_OK implied), and the
                // same session continues on the adopted socket.
                if !live.committed {
                    out.put_pod(
                        t::RESPOND,
                        &p::Respond {
                            status: 101,
                            flags: 0,
                        },
                    )?;
                    live.committed = true;
                }
                live.accepted = true;
                // The native sockets are told the locked session as the far end accepts them; the
                // telephony carrier's is told at its `start`, the sideband's call is already locked.
                if matches!(live.door, Door::Realtime | Door::Gemini) {
                    if let Some(unit) = live.unit.as_mut() {
                        if let Some(lock) = each!(unit, |u| u.initial_lock()) {
                            to_far(out, &lock)?;
                        }
                    }
                }
                if let Some(secs) = self.cfg.session_max_secs {
                    out.put_pod(
                        t::WAKE_AT,
                        &p::WakeAt {
                            mono_ns: h.mono_ns().saturating_add(
                                u64::from(secs.get()).saturating_mul(1_000_000_000),
                            ),
                        },
                    )?;
                }
                Self::live_usage(live, out)?;
            }
            p::FROM_UPSTREAM if message => {
                let Some(unit) = live.unit.as_mut() else {
                    return Ok(());
                };
                let mut writer = PieceWriter::new(out, to_far, to_client);
                let ended = each!(unit, |u| u.far_end_piece_into(bytes, &mut writer));
                writer.result?;
                Self::live_usage(live, out)?;
                if ended {
                    live.ended = true;
                    finish(out)?;
                }
            }
            p::FROM_CORE if flags & p::P_TIMER != 0 => {
                if let (Some(secs), Some(unit)) = (self.cfg.session_max_secs, live.unit.as_mut()) {
                    let mut plan = Plan::default();
                    each!(unit, |u| u
                        .close_at_ceiling_into(u64::from(secs.get()), &mut plan));
                    write_plan(out, &plan, to_far, to_client)?;
                    Self::live_usage(live, out)?;
                    live.ended = true;
                    finish(out)?;
                }
            }
            _ if flags & (p::P_END | p::P_ERROR | p::P_CLIENT_GONE | p::P_EXHAUSTED) != 0 => {
                if let Some(unit) = live.unit.as_mut() {
                    each!(unit, |u| u.end_session());
                }
                Self::live_usage(live, out)?;
                live.ended = true;
                if live.committed || flags & p::P_CLIENT_GONE != 0 {
                    finish(out)?;
                } else {
                    // The client never had its 101: it is told why (core's refusal when core gave
                    // up on every member, else the far end's failure), then the session ends.
                    let (status, body) = match first::<p::RefusalRec>(bytes, t::REFUSAL) {
                        Some((refusal, text)) => (
                            refusal.status,
                            reply::refusal_render(
                                refusal.status,
                                refusal.code,
                                std::str::from_utf8(text).unwrap_or_default(),
                            ),
                        ),
                        None => (reply::CALL_FAILED_STATUS, reply::call_failed(0)),
                    };
                    respond_json(out, status, &body)?;
                    out.put(t::FINISH, &[])?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn live_usage(live: &mut Live, out: &mut Out<'_>) -> Result<(), Full> {
        let Some(unit) = live.unit.as_ref() else {
            return Ok(());
        };
        let units = each!(unit, |u| u.units());
        let floored = each!(unit, |u| u.floored());
        usage(out, units, floored, live.accepted)
    }
}

impl Plane for Streaming {
    type Session = Session;

    fn request(
        &self,
        h: &Host,
        req: &p::PlaneReq<'_>,
        body: Bytes<'_>,
        out: &mut Out<'_>,
    ) -> Result<Session, Fail> {
        let door = Door::of_route(req.route).ok_or_else(|| Fail::refused(refused::R_NOT_FOUND))?;
        match door {
            Door::Mint => self.open_mint(out),
            Door::Sdp => self.open_call(h, req, body, out),
            _ => self.open_live(h, door, req, out),
        }
    }

    fn upstream(
        &self,
        _h: &Host,
        s: &mut Session,
        target: &p::Target<'_>,
        out: &mut Out<'_>,
    ) -> Result<(), Fail> {
        match &mut s.state {
            State::Live(live) => {
                if !speaks(live.door, target.dialect.get()) {
                    out.put_pod_tail(
                        t::ATTEMPT,
                        &p::AttemptRec {
                            verdict: p::ATT_DECLINE,
                            class: p::FC_NONE,
                            retry_after_s: 0,
                        },
                        b"the member does not speak this door's provider protocol",
                    )?;
                    return Ok(());
                }
                let wire = Some(target.model.get()).filter(|m| !m.is_empty());
                let locked = self.cfg.wire_session(live.locked.clone(), wire);
                live.unit = Some(Unit::open(live.door, locked));
                live.accepted = false;
                live.refused_attempt = false;
                let model = wire.or(self.cfg.session.model.as_deref());
                let path = dial_target(
                    target.base_path.get(),
                    live.door,
                    model,
                    live.attach.as_deref(),
                );
                out.put_pod(
                    t::UP_CARRIER,
                    &p::UpCarrier {
                        carrier: p::CARRIER_WEBSOCKET,
                        outbound: p::OUTBOUND_DEFAULT,
                    },
                )?;
                out.put_text(gt::H_METHOD, "GET")?;
                out.put_text(gt::H_PATH, &path)?;
                Ok(())
            }
            State::Call(call) => {
                call.base_path = crate::cold::owned(target.base_path.get());
                // Exchange 0 is the RTC leg busbar dials, mirroring the browser's accepted leg.
                out.put_pod(
                    t::UP_CARRIER,
                    &p::UpCarrier {
                        carrier: p::CARRIER_RTC,
                        outbound: p::OUTBOUND_DEFAULT,
                    },
                )?;
                out.put_pair(gt::PAIR, "mirror", CLIENT_EXCHANGE.to_string().as_bytes())?;
                Ok(())
            }
            State::Mint(_) => Err(Fail::unsupported()),
        }
    }

    fn piece(
        &self,
        h: &Host,
        s: &mut Session,
        from: u32,
        exchange: u32,
        flags: u32,
        bytes: Bytes<'_>,
        out: &mut Out<'_>,
    ) -> Result<(), Fail> {
        let bytes = bytes.get();
        match &mut s.state {
            State::Mint(m) => Self::piece_mint(m, flags, bytes, out),
            State::Call(call) => self.piece_call(call, from, exchange, flags, bytes, out),
            State::Live(live) => self.piece_live(h, live, from, flags, bytes, out),
        }
    }

    fn end(&self, _h: &Host, s: Session, out: &mut Out<'_>) -> Result<(), Fail> {
        match s.state {
            State::Mint(_) => Ok(()),
            State::Live(mut live) => {
                if let Some(unit) = live.unit.as_mut() {
                    each!(unit, |u| u.end_session());
                }
                Self::live_usage(&mut live, out).map_err(Fail::from)
            }
            State::Call(mut call) => {
                each!(&mut call.unit, |u| u.end_session());
                Self::call_usage(&mut call, out).map_err(Fail::from)
            }
        }
    }

    fn render(
        &self,
        _h: &Host,
        _req: &p::PlaneReq<'_>,
        what: u32,
        arg: Bytes<'_>,
        out: &mut Out<'_>,
    ) -> Result<(), Fail> {
        if what != p::RENDER_REFUSAL {
            return Err(Fail::unsupported());
        }
        let (refusal, text) = first::<p::RefusalRec>(arg.get(), t::REFUSAL)
            .ok_or_else(|| Fail::refused(refused::R_INVALID))?;
        let text = std::str::from_utf8(text).unwrap_or_default();
        respond_json(
            out,
            refusal.status,
            &reply::refusal_render(refusal.status, refusal.code, text),
        )?;
        Ok(())
    }
}

busbar_plugin_abi::plugin!(Plane, Streaming, former_names: "streaming");

#[cfg(test)]
#[path = "tests/plane_tests.rs"]
mod tests;
