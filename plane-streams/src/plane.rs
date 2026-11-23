// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! The streaming plane as a MIN-3 `kind: plane` plugin: [`Streaming`] implements the SDK's `Open` and
//! `Plane` traits and nothing else of the host's surface.
//!
//! ## What the plane states
//!
//! `describe` declares the one root config key it owns (`D_ROOT_TERM`, `streams`); six doors
//! (`D_ROUTE`, [`Door`]): the ticket mint, the SDP offer door, and four socket doors marked
//! `ROUTE_UPGRADE` (sideband, Gemini Live, telephony, plain OpenAI Realtime), each with its caller
//! class (`D_ROUTE_CALLER`); the realtime far-end dialects it dials (`D_PROVIDER_PROTOCOL`, the provider
//! words; the telephony caller dialect is never dialled and is not one); the billable classes a
//! session counts in (`D_USAGE_CLASS`); core's `public_url` position (`D_PUBLIC_URL_PATH`); each
//! far-end protocol word's default outbound binding (`D_PROTOCOL_AUTH`: an auth style and its
//! settings), which core binds for a keyed provider that states no `auth:`. How a
//! caller is verified, and any other outbound presentation, is core configuration.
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
//! It never opens a socket, issues a credential, signs, routes, retries, prices or authenticates.
//! It states intents (`I_ISSUE_FOR_RESOURCE`, `ENTITLE`, `RENDEZVOUS`, `UP_NEW`, `FORWARD`) and
//! reports usage; core decides and runs them.

use std::sync::Mutex;

use busbar_plugin_abi::fail::{refused, Fail};
use busbar_plugin_abi::host::{level, Host, HostExt};
use busbar_plugin_abi::need::ChainBytes;
use busbar_plugin_abi::plane::{self as p, tag as t};
use busbar_plugin_abi::plugin::{Describe, Endpoints, Open};
use busbar_plugin_abi::records::{core_cfg, settled, tag as gt, Full, Out, Records, Writer};
use busbar_plugin_abi::types::Bytes;
use busbar_plugin_abi::Plane;

use crate::calls::Calls;
use crate::codec::ir::codec::gemini::GeminiLiveCodec;
use crate::codec::ir::codec::OpenAiRealtimeCodec;
use crate::codec::ir::config::{MaxOutputTokens, SessionConfig};
use crate::codec::ir::media::AudioFormat;
use crate::config::StreamsCfg;
use crate::dialect::output::{Gate, SocketOutput};
use crate::door::{sideband_call_id, Door};
use crate::meta;
use crate::reply;
use crate::session_unit::{Carry, CumulativeUnits, SessionUnit, CLASSES, TEXT_TOKENS_OUT};
use crate::settings;

/// JSON Schema for the settings document, embedded in the describe answer. It covers every shape
/// `check` accepts: the canonical section and the older ones `open` converts.
const SETTINGS_SCHEMA: &str = include_str!("settings.schema.json");

/// `D_METRIC_LABEL` (plane kind, 1.6 growth, describe): one metric word the plane owns; nested `ML_SLOT` then
/// `ML_WORD`. The pinned SDK does not expose these tags yet, so they are stated raw (as the other 1.6 growth
/// tags are by the planes that need them).
const D_METRIC_LABEL: u16 = 0x01B6;
/// `ML_SLOT`: the slot core names (TEXT).
const ML_SLOT: u16 = 0x01B7;
/// `ML_WORD`: the plane's word for it (TEXT).
const ML_WORD: u16 = 0x01B8;

/// Why a gated voice session refuses a member reached through a protocol bridge.
pub(crate) const GATED_TRANSLATION_TEXT: &str =
    "the gated voice session requires a far end that speaks the door's own protocol";

fn rendered_cut(h: &Host) {
    h.log_error(
        level::INFO,
        reply::SESSION_END_RENDERED,
        "session-end control frame rendered",
    );
}

/// The per-session fee unit: a count of 0 or 1, reported 1 once the far end first answers the session.
pub const PER_SESSION: &str = meta::CLASS_SESSION;

/// The upstream dialects the plane dials, in the order D_PROVIDER_PROTOCOL lists them: the two realtime
/// far-end dialects, which are the `protocol` words a realtime provider entry states (its own
/// `providers:` entry, owned by this plane). The telephony caller dialect (`twilio_media_streams`)
/// is an ingress dialect, never dialled, so it is no provider word and core refuses an entry
/// stating it. The model plane's words (`openai`, `gemini`) are not this plane's: one word is
/// claimed by one plane.
pub const DIALECTS: [&str; 2] = [
    crate::provider::OPENAI_REALTIME,
    crate::provider::GEMINI_LIVE,
];

/// The default outbound binding of each far-end protocol word (`D_PROTOCOL_AUTH`: word, auth style,
/// settings JSON), which core binds opaque for a keyed provider (`api_key`) that states no `auth:`:
/// an implicit outbound instance of that style with the provider's key as its credential (sealed by
/// core; the plane never sees it) and these settings verbatim. OpenAI Realtime presents the key as
/// `Authorization: Bearer`, Gemini Live in `x-goog-api-key`. The settings are byte-identical to what
/// core wrote from the retired D_DIALECT_AUTH rows, so a 1.5.5 provider binds as before. The
/// telephony dialect dials no keyed provider and states none.
pub(crate) const PROTOCOL_AUTH: [(&str, &str, &str); 2] = [
    (
        crate::provider::OPENAI_REALTIME,
        "bearer",
        r#"{"own":{},"passthrough":{},"families":[],"protocol":"openai_realtime"}"#,
    ),
    (
        crate::provider::GEMINI_LIVE,
        "api-key",
        r#"{"header":"x-goog-api-key","own":{},"passthrough":{},"families":[],"protocol":"gemini_live"}"#,
    ),
];

/// The protocol word a socket far end is dialled under (`T_PROTOCOL`): core picks the client
/// transport whose `D_PROTOCOL` is this word. A request/answer far end (the mint, the provider call)
/// states no word: `CARRIER_DEFAULT` rides the member URL's own carrier.
pub(crate) const WEBSOCKET_PROTOCOL: &str = "websocket";

/// The JSON Schema of the provider keys this plane owns in a resolved `providers:` entry
/// (D_PROVIDER_SCHEMA, IF §8.6 provider keys): none. A session reads only what core hands every
/// attempt in its own vocabulary (`Target.dialect`, `Target.model`, `Target.base_path`, from core's
/// `protocol`, the model and `base_url`/`path`), so the closed empty object admits exactly the
/// projection of a provider that names core's keys alone. Stating it is what makes core build this
/// plane a provider catalog: the configured models it serves resolve only through that catalog.
pub(crate) const PROVIDER_SCHEMA: &str =
    r#"{"type":"object","additionalProperties":false,"properties":{}}"#;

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
/// The telephony lock names no tool: the carrier speaks only media, mark and clear, so a tool call
/// would hang the turn on an answer nobody can give.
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
        base.tools = Vec::new();
        base.tool_choice = None;
    }
    with_ceilings(base, cfg)
}

/// The session over its door's codec.
#[derive(Debug)]
pub(crate) enum Unit {
    Translated(Box<crate::dialect::Bridge>),
    /// The OpenAI Realtime far end (the sideband, telephony and plain realtime sockets, and the
    /// browser's call busbar terminates, its events on the call's data channel).
    Realtime(SessionUnit<OpenAiRealtimeCodec>),
    /// The Gemini Live far end.
    Gemini(SessionUnit<GeminiLiveCodec>),
}

macro_rules! each {
    ($unit:expr, |$u:ident| $body:expr) => {
        match $unit {
            Unit::Translated($u) => $body,
            Unit::Realtime($u) => $body,
            Unit::Gemini($u) => $body,
        }
    };
}

/// The screened facts of a delivery whose frames reached the client.
fn state_output(
    delivery: &crate::dialect::output::Delivery,
    out: &mut Out<'_>,
) -> Result<(), Full> {
    if !delivery.facts.bytes().is_empty() {
        out.put(t::OUTPUT, delivery.facts.bytes())?;
    }
    if delivery.unread {
        out.put(t::OUTPUT_UNREAD, &[])?;
    }
    Ok(())
}

impl Unit {
    /// A session of `door` locked to `locked` (the sideband's mirrors its call: `open_for`).
    fn open(door: Door, locked: SessionConfig) -> Unit {
        Self::for_provider(door, door, locked, Default::default())
    }
}

/// Decode core's fixed ending record without treating unknown reasons as a normal close.
fn deadline(now: u64, seconds: u32) -> u64 {
    now.saturating_add(u64::from(seconds) * 1_000_000_000)
}

fn arm(live: &Live, out: &mut impl Writer) -> Result<(), Full> {
    if let Some(mono_ns) = live.configure_at.into_iter().chain(live.ceiling_at).min() {
        out.put_pod(t::WAKE_AT, &p::WakeAt { mono_ns })?;
    }
    Ok(())
}

fn core_ending(bytes: &[u8]) -> Option<(&'static str, u64)> {
    // The original ABI record includes both reason and reserved word.
    bytes.get(..8)?;
    let reason = u32::from_le_bytes(bytes.get(..4)?.try_into().ok()?);
    let code = match reason {
        p::END_BUDGET_EXHAUSTED => "budget_exhausted",
        p::END_DRAINING => "server_draining",
        p::END_REVOKED => "credential_revoked",
        p::END_DEADLINE => "session_deadline",
        p::END_POLICY_BLOCKED => "policy_blocked",
        _ => return None,
    };
    let seconds = if reason == p::END_DRAINING && bytes.len() != 8 {
        u64::from_le_bytes(bytes.get(8..16)?.try_into().ok()?) / 1000
    } else {
        0
    };
    Some((code, seconds))
}

/// One live duplex session on a socket door.
#[derive(Debug)]
struct Live {
    output: Option<Box<SocketOutput>>,
    configure_at: Option<u64>,
    ceiling_at: Option<u64>,
    entry: String,
    drops: crate::ir::seam::Drops,
    door: Door,
    far: Door,
    /// The session params, locked at the open (the unit is built per attempt, over the wire model).
    locked: SessionConfig,
    unit: Option<Unit>,
    /// The provider's call a sideband attaches to.
    attach: Option<String>,
    /// The far end accepted the session: its fee unit is incurred, where the session owes one (a
    /// sideband's call already paid it: `SessionUnit::owes_session_fee`).
    accepted: bool,
    /// The client has its 101: the upgrade is committed and the session continues on the adopted
    /// socket. Until then every answer may still be an attempt verdict or the client's refusal.
    committed: bool,
    /// The far end refused this attempt's upgrade and the plane told core so (ATTEMPT): the rest of
    /// that attempt's exchange is not the session's, until core dials the next attempt.
    refused_attempt: bool,
    /// The session is over: no frame is relayed after it.
    ended: bool,
    /// The usage core was last told.
    told: Told,
}

/// The SDP door's call: busbar terminates the browser's media and places its own call.
struct Call {
    entry: String,
    pending_offer: Option<Vec<u8>>,
    locked: SessionConfig,
    /// Core-redeemed provider credential, presented only on the matching provider leg.
    grant: Option<reply::ProviderGrant>,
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
    /// The usage core was last told.
    told: Told,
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
struct Mint {
    locked: SessionConfig,
    /// The member the ticket's call will be routed to, when the section names a model.
    entry: String,
    /// The validated client lifetime, also enforced if the provider returns a longer expiry.
    ttl_s: u64,
    target: Option<reply::MintTarget>,
    status: u32,
    remote: Vec<u8>,
    minted: Option<reply::ProviderMint>,
    stage: MintStage,
}

#[derive(Debug, PartialEq, Eq)]
enum MintStage {
    Grant,
    Upstream,
    Issue,
    Done,
}

impl std::fmt::Debug for Mint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Mint")
            .field("stage", &self.stage)
            .finish_non_exhaustive()
    }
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

/// The check id the plane's one `ENTITLE`, `I_ISSUE_FOR_RESOURCE` or `RENDEZVOUS` intent carries.
const CHECK: u32 = 1;

/// The SDP door's client exchange (the browser's media session) and the RTC leg busbar dials.
const CLIENT_EXCHANGE: u32 = 1;
const RTC_EXCHANGE: u32 = 0;
/// The upstream HTTP exchange that carries busbar's own call form.
const CALL_EXCHANGE: u32 = 1;

/// The plugin: the section it runs on, and the live calls it brokered.
pub struct Streaming {
    log: tracing::Dispatch,
    cfg: StreamsCfg,
    selection: crate::selection::Selection,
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

/// The principal core admits a caller of an open chain as when it presents no credential: one
/// subject every such caller shares (core matches it by this text, fail-closed).
const ANONYMOUS_SUBJECT: &str = "anonymous";

/// Whether `identity` is no verified caller: the anonymous principal, or no subject at all.
fn is_anonymous(identity: Bytes<'_>) -> bool {
    let subject = subject_of(identity);
    subject.is_empty() || subject == ANONYMOUS_SUBJECT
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
fn respond(
    out: &mut impl Writer,
    status: u32,
    content_type: &str,
    body: &[u8],
) -> Result<(), Full> {
    out.put_pod(t::RESPOND, &p::Respond { status, flags: 0 })?;
    out.put_pair(gt::PAIR, "content-type", content_type.as_bytes())?;
    if !body.is_empty() {
        out.put(t::BODY, body)?;
    }
    out.put(t::END, &[])
}

/// One JSON answer.
fn respond_json(out: &mut impl Writer, status: u32, body: &[u8]) -> Result<(), Full> {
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

/// What a session last told core of its usage: its cumulative units, whether a turn billed the
/// floor, and whether the fee unit is incurred.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Told {
    units: CumulativeUnits,
    floored: bool,
    accepted: bool,
}

/// The session's cumulative units, as `USAGE` records. Core keeps the last amount stated for a
/// class, so the running total is stated only when it moved from what the session last `told`: a
/// frame that closes no turn, opens no tool call and completes no second of audio states nothing.
/// The fee unit is 1 once the far end first answered the session.
fn usage(out: &mut impl Writer, told: &mut Told, now: Told) -> Result<(), Full> {
    if *told == now {
        return Ok(());
    }
    let Told {
        units,
        floored,
        accepted,
    } = now;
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
    *told = now;
    Ok(())
}

/// A piece's frames written straight into the ABI buffer as the session lends them: `far` is how a
/// frame bound for the far end is written, `near` how one bound for the client is. Keep the first
/// output failure so the session finishes processing the piece before the driver returns it.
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

impl<F, N> Carry for PieceWriter<'_, '_, F, N>
where
    F: FnMut(&mut Out<'_>, &[u8]) -> Result<(), Full>,
    N: FnMut(&mut Out<'_>, &[u8]) -> Result<(), Full>,
{
    fn degraded(&mut self, dropped: crate::ir::seam::Dropped) {
        if self.result.is_ok() {
            self.result = dropped.audit(self.out);
        }
    }

    fn far_end(&mut self, frame: &[u8]) {
        if self.result.is_ok() {
            self.result = (self.far)(self.out, frame);
        }
    }

    fn caller(&mut self, frame: &[u8]) {
        if self.result.is_ok() {
            self.result = (self.near)(self.out, frame);
        }
    }
}

/// The first eight bytes of a rendezvous exchange's piece are the stream id (a `U64Rec`).
fn split_stream(bytes: &[u8]) -> Option<(u64, &[u8])> {
    let (head, rest) = bytes.split_first_chunk::<8>()?;
    Some((u64::from_le_bytes(*head), rest))
}

/// H_STATUS and the named fields of a FROM_UPSTREAM `P_HEAD`.
fn read_head(bytes: &[u8]) -> (u32, Option<&str>) {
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
                    location = std::str::from_utf8(value).ok();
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

/// The resolved provider protocol must match the selected door before any dial.
fn require_protocol(door: Door, dialect: &str) -> Result<(), Fail> {
    if crate::dialect::speaks(door, dialect) {
        Ok(())
    } else {
        Err(Fail::refused_because(
            refused::R_INVALID,
            "the member does not speak this door's provider protocol",
        ))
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
    async fn open(h: &'static Host, config: ChainBytes) -> Result<Self, Fail> {
        let read = config.with(settings::read).map_err(config_refusal)?;
        let media = read
            .media
            .as_ref()
            .and_then(crate::cold::json)
            .map(|json| String::from_utf8_lossy(&json).into_owned());
        Ok(Self {
            log: crate::log_bridge::LogBridge::dispatch(h),
            cfg: read.cfg,
            selection: read.selection,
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
        d.item(t::D_ENDING, &[]);
        d.item_text(
            t::D_OUTPUT_CONTENT_TYPE,
            crate::dialect::output::CONTENT_TYPE,
        );
        d.item_text(t::D_ROOT_TERM, settings::ROOT_TERM);
        d.errors(reply::ERRORS);
        for door in Door::ALL {
            d.item(
                t::D_ROUTE,
                &pod_tail(&route_words(door), door.pattern().as_bytes()),
            );
        }
        // Every door states its record, so none can be mounted unadmitted, and who it admits; how
        // that caller is verified is core's binding of the route.
        for door in Door::ALL {
            d.item(t::D_ROUTE_ADMISSION, &door.admission().item(door.route()));
            d.item(t::D_ROUTE_CALLER, &caller_item(door));
        }
        for dialect in DIALECTS {
            d.item_text(t::D_PROVIDER_PROTOCOL, dialect);
        }
        d.item_text(t::D_PROVIDER_SCHEMA, PROVIDER_SCHEMA);
        // Where this plane's members sit in its block: every `streams.models` entry is one member,
        // read by core with its member grammar and served on this plane alone (ROOT-TERM-CUT G4).
        // A session dials the member its model names; with no member path no model reaches here.
        d.upstream_path(settings::MEMBER_PATH);
        // Where this plane's member sets sit in its block (`streams.pools.<name>.members`), and the words it
        // names them and its members by. Disjoint from the member path above.
        d.item_text(t::D_GROUP_PATH, settings::GROUP_PATH);
        for &(slot, word) in settings::METRIC_WORDS {
            d.item_nested(D_METRIC_LABEL, |n| {
                n.put_text(ML_SLOT, slot)?;
                n.put_text(ML_WORD, word)
            });
        }
        for (word, style, bound) in PROTOCOL_AUTH {
            d.item_nested(t::D_PROTOCOL_AUTH, |n| {
                n.put_text(gt::TEXT, word)?;
                n.put_text(gt::TEXT, style)?;
                n.put_text(gt::TEXT, bound)
            });
        }
        d.item(t::D_SESSION_CEILING_S, &session_ceiling_item());
        for (class, unit) in USAGE_CLASSES {
            // No class states an expected amount: NaN leaves it out of candidate cost recipes.
            let mut body = pod_tail(&[unit, 0], &[]);
            body.extend_from_slice(&f64::NAN.to_le_bytes());
            body.extend_from_slice(class.as_bytes());
            d.item(t::D_USAGE_CLASS, &body);
        }
    }
}

/// The body of the plane's `D_SESSION_CEILING_S` item: [`crate::config::SESSION_CEILING_SECS`] as
/// one little-endian `u64`.
fn session_ceiling_item() -> [u8; 8] {
    u64::from(crate::config::SESSION_CEILING_SECS).to_le_bytes()
}

/// The words of `door`'s `RouteRec`: route, methods, flags, and the auth word (who may call is the
/// door's `D_ROUTE_CALLER`; the retired AUTH_* mask word is always 0: a holder route admits the
/// credentials core issued for it by its class alone).
fn route_words(door: Door) -> [u32; 4] {
    [door.route(), door.methods(), door.flags(), 0]
}

/// The body of `door`'s `D_ROUTE_CALLER` item: a `RouteCallerRec` (route, class), no tail.
fn caller_item(door: Door) -> Vec<u8> {
    pod_tail(&[door.route(), door.caller()], &[])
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

/// `render(RENDER_REFUSAL)`: core's REFUSAL record in `arg` answered as one JSON refusal in the
/// realtime dialects' terms.
fn refusal_answer(door: Option<Door>, out: &mut impl Writer, arg: &[u8]) -> Result<(), Fail> {
    let (refusal, text) =
        first::<p::RefusalRec>(arg, t::REFUSAL).ok_or_else(|| Fail::refused(refused::R_INVALID))?;
    let text = std::str::from_utf8(text).unwrap_or_default();
    let status = reply::refusal_status(refusal.status, refusal.code);
    respond_json(
        out,
        status,
        &crate::dialect::refusal(door, status, refusal.code, text),
    )?;
    Ok(())
}

/// The failure of an `Out` that is full, or of a host that cannot draw randomness.
fn internal() -> Fail {
    Fail::failed(busbar_plugin_abi::fail::failed::F_INTERNAL)
}

/// The intent that asks core to issue the browser's ticket: one single-use credential good only
/// for `entry` (the member the ticket's call is routed to, under the root term: [`reply::entry_resource`]), with `locked`
/// as the record core keeps with it and hands back once with the request that presents it. Core
/// issues, seals, stores and verifies the credential; the plane names only the resource. Where it
/// cannot be asked (no member to bind it to, a record that does not serialize or exceeds
/// `MAX_ISSUED_RECORD`), the caller is answered instead.
fn ask_issue(
    out: &mut impl Writer,
    locked: &SessionConfig,
    entry: Option<&str>,
    minted: &reply::ProviderMint,
    target: &reply::MintTarget,
    now_s: u64,
    requested_ttl_s: u64,
) -> Result<(), Full> {
    let Some(entry) = entry.filter(|entry| !entry.is_empty()) else {
        return respond_json(
            out,
            reply::MINT_FAILED_STATUS,
            &reply::mint_failed(reply::NO_SESSION_MEMBER_TEXT),
        );
    };
    let ttl_s = minted.expires_at.saturating_sub(now_s).min(requested_ttl_s);
    if ttl_s == 0 {
        return respond_json(
            out,
            reply::MINT_FAILED_STATUS,
            &reply::mint_failed("provider mint expired"),
        );
    }
    let record = match reply::ticket_record(entry, locked, minted, target) {
        Ok(record) if u64::try_from(record.len()).is_ok_and(|len| len <= p::MAX_ISSUED_RECORD) => {
            record
        }
        Ok(_) => {
            return respond_json(
                out,
                reply::MINT_FAILED_STATUS,
                &reply::mint_failed(reply::RECORD_TOO_LARGE_TEXT),
            );
        }
        Err(reason) => {
            return respond_json(out, reply::MINT_FAILED_STATUS, &reply::mint_failed(&reason));
        }
    };
    let resource = reply::entry_resource(entry);
    out.put_pod_nested(
        t::I_ISSUE_FOR_RESOURCE,
        &p::IssueRec {
            check: CHECK,
            flags: p::ISSUE_ONCE,
            ttl_s,
        },
        |n| {
            n.put_text(t::IR_RESOURCE, &resource)?;
            n.put(t::IR_RECORD, &record)
        },
    )
}

/// The intent that asks core whether the presenting key is granted `entry`, the member the mint's
/// ticket will be bound to, under the plane's one grant kind (its root term): the same grant the
/// session the ticket sells is walked under.
fn ask_entitle(out: &mut impl Writer, entry: &str) -> Result<(), Full> {
    out.put_pod_tail(
        t::ENTITLE,
        &p::EntitleRec {
            check: CHECK,
            _r: 0,
        },
        reply::entry_resource(entry).as_bytes(),
    )
}

/// Core's answer to the issue intent (`I_ISSUED`): the credential and its expiry as the dialect's
/// ephemeral secret, or the dialect's mint failure when core refused or answered nothing readable.
fn answer_issued(
    out: &mut impl Writer,
    minted: &reply::ProviderMint,
    bytes: &[u8],
) -> Result<(), Full> {
    match first::<p::IssuedRec>(bytes, t::I_ISSUED) {
        Some((issued, credential))
            if issued.status == 0 && issued.check == CHECK && !credential.is_empty() =>
        {
            match std::str::from_utf8(credential) {
                Ok(credential) => respond_json(
                    out,
                    200,
                    &reply::minted_body(
                        credential,
                        issued.expires_at_s.min(minted.expires_at),
                        &minted.session,
                    ),
                ),
                Err(_) => respond_json(
                    out,
                    reply::MINT_FAILED_STATUS,
                    &reply::mint_failed("the issued ticket is not text"),
                ),
            }
        }
        _ => respond_json(
            out,
            reply::MINT_FAILED_STATUS,
            &reply::mint_failed("the host refused the ticket"),
        ),
    }
}

/// The session the SDP door's call starts from: the record core handed back with the request (the
/// one the mint door asked core to keep with the ticket) when there is one, else the section's
/// session. Old-format or unreadable records have no redeemable provider credential (D9105).
fn session_base(
    record: &[u8],
    section: &SessionConfig,
) -> Result<(SessionConfig, Option<reply::ProviderGrant>), Fail> {
    if record.is_empty() {
        return Ok((section.clone(), None));
    }
    reply::TicketRecord::read(record)
        .map(|record| (record.locked, Some(record.grant)))
        .map_err(|_| Fail::refused_because(refused::R_EXPIRED, reply::TICKET_UNREAD_TEXT))
}

fn accept_offer(out: &mut Out<'_>, offer: &[u8]) -> Result<(), Full> {
    out.put_pod_tail(
        t::RENDEZVOUS,
        &p::RendezvousRec {
            exchange: CLIENT_EXCHANGE,
            flags: p::RV_ACCEPT,
        },
        offer,
    )
}

fn granted(bytes: &[u8]) -> bool {
    first::<p::EntitleAns>(bytes, t::ENTITLE_ANS)
        .is_some_and(|(ans, _)| ans.check == CHECK && ans.granted == 1)
}

impl Streaming {
    /// The host's monotonic clock in milliseconds: the broker's age.
    fn now_ms(h: &Host) -> u64 {
        h.mono_ns() / 1_000_000
    }

    fn selected_lock(&self, door: Door, entry: &str) -> SessionConfig {
        let mut base = self.cfg.session.clone();
        base.model = Some(crate::cold::owned(self.selection.wire_name(entry)));
        if let Some(voice) = self.selection.voice(door) {
            base.voice = Some(crate::cold::owned(voice));
        }
        locked_for(door, &self.cfg, base, None)
    }

    fn open_mint(&self, body: &[u8], out: &mut Out<'_>) -> Result<Session, Fail> {
        let invalid = |reason| Fail::refused_because(refused::R_INVALID, reason);
        let mut ask = reply::MintAsk::read(body).map_err(invalid)?;
        let model = ask.take_model().map_err(invalid)?;
        let entry = self.selection.requested(Door::Mint, model.as_deref())?;
        let locked = self.selected_lock(Door::Mint, entry);
        let ttl_s = ask.ttl(&locked).map_err(invalid)?;
        ask_entitle(out, entry)?;
        Ok(Session {
            state: State::Mint(Box::new(Mint {
                locked,
                entry: crate::cold::owned(entry),
                ttl_s,
                target: None,
                status: 0,
                remote: Vec::new(),
                minted: None,
                stage: MintStage::Grant,
            })),
        })
    }

    fn open_call(
        &self,
        h: &Host,
        req: &p::PlaneReq<'_>,
        body: Bytes<'_>,
        out: &mut Out<'_>,
    ) -> Result<Session, Fail> {
        // The SDP media path is separate from the socket pump. Until it can state
        // screened output, refuse before allocating a call or opening either peer.
        if req.flags & p::RQ_OUTPUT != 0 {
            return Err(Fail::refused_because(
                refused::R_POLICY,
                reply::OUTPUT_GATE_SDP_UNSUPPORTED_TEXT,
            ));
        }
        let subject = subject_of(req.identity);
        let (base, grant) =
            session_base(req.ticket_record.get(), &self.cfg.session).inspect_err(|_| {
                h.log(
                    level::WARN,
                    "the realtime call's ticket could not be redeemed",
                );
            })?;
        if grant
            .as_ref()
            .is_some_and(|grant| grant.expires_at <= h.now_s())
        {
            return Err(Fail::refused_because(
                refused::R_EXPIRED,
                reply::TICKET_UNREAD_TEXT,
            ));
        }
        let (entry, mut locked) = match &grant {
            Some(grant) => {
                let entry = match grant.entry.as_deref() {
                    Some(entry) if self.selection.resolve(Door::Sdp, entry) == Some(entry) => entry,
                    None => base
                        .model
                        .as_deref()
                        .and_then(|model| self.selection.resolve(Door::Sdp, model))
                        .ok_or_else(|| {
                            Fail::refused_because(refused::R_EXPIRED, reply::TICKET_UNREAD_TEXT)
                        })?,
                    _ => {
                        return Err(Fail::refused_because(
                            refused::R_EXPIRED,
                            reply::TICKET_UNREAD_TEXT,
                        ))
                    }
                };
                (entry, locked_for(Door::Sdp, &self.cfg, base, None))
            }
            // No ticket record: a key holder's own call. A ticket is known by its record alone
            // (`PlaneReq.ticket_record`, never the caller class): the mint door issues every
            // credential with a non-empty IR_RECORD, so a ticket core admitted always arrives
            // with one, and an unreadable one was refused by `session_base` above.
            None => {
                let model = crate::selection::query_model(req.query.get())?;
                let entry = self.selection.requested(Door::Sdp, model.as_deref())?;
                (entry, self.selected_lock(Door::Sdp, entry))
            }
        };
        locked.output_transcription = req.flags & p::RQ_OUTPUT != 0;
        let offer = std::str::from_utf8(body.get())
            .map_err(|_| Fail::refused_because(refused::R_INVALID, "the SDP offer is not text"))?;
        let random = h.random::<16>().map_err(|_| internal())?;
        let id = reply::call_id(&random);
        let pending_offer = if grant.is_none() {
            ask_entitle(out, entry)?;
            Some(offer.as_bytes().to_vec())
        } else {
            accept_offer(out, offer.as_bytes())?;
            None
        };
        if !lock(&self.calls).record(&id, &subject, Self::now_ms(h)) {
            return Err(Fail::refused_because(
                refused::R_RATE_LIMITED,
                reply::CALLS_FULL_TEXT,
            ));
        }
        Ok(Session {
            state: State::Call(Box::new(Call {
                entry: crate::cold::owned(entry),
                pending_offer,
                unit: Unit::open(Door::Sdp, locked.clone()),
                locked,
                grant,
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
                told: Told::default(),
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
        let model = if door == Door::Realtime {
            crate::selection::query_model(req.query.get())?
        } else {
            None
        };
        let entry = match &attach {
            Some((_, entry)) => entry.as_str(),
            None => self.selection.requested(door, model.as_deref())?,
        };
        let mut locked = self.selected_lock(door, entry);
        locked.output_transcription = req.flags & p::RQ_OUTPUT != 0;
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
        out.put_fact_text(p::W_MODEL, entry)?;
        out.put_fact(p::W_STREAM, 1)?;
        Ok(Session {
            state: State::Live(Box::new(Live {
                output: locked
                    .output_transcription
                    .then(|| Box::new(SocketOutput::new(door))),
                configure_at: None,
                ceiling_at: None,
                entry: crate::cold::owned(entry),
                drops: crate::ir::seam::Drops::default(),
                door,
                far: door,
                locked,
                unit: None,
                attach: attach.map(|(call, _)| call),
                accepted: false,
                committed: false,
                refused_attempt: false,
                ended: false,
                told: Told::default(),
            })),
        })
    }

    /// Grant, provider mint, then core-sealed issuance. Provider bytes never go to the client.
    fn piece_mint(
        m: &mut Mint,
        from: u32,
        flags: u32,
        bytes: &[u8],
        now_s: u64,
        out: &mut Out<'_>,
    ) -> Result<(), Fail> {
        if from == p::FROM_CORE && flags & p::P_ENTITLE != 0 && m.stage == MintStage::Grant {
            if granted(bytes) {
                m.stage = MintStage::Upstream;
                out.put_pod(t::FORWARD, &p::Forward { flags: 0, _r: 0 })?;
                out.put_fact_text(p::W_MODEL, &m.entry)?;
            } else {
                m.stage = MintStage::Done;
                let entry = &m.entry;
                let resource = reply::entry_resource(entry);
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
        } else if from == p::FROM_CORE && flags & p::P_ISSUED != 0 && m.stage == MintStage::Issue {
            m.stage = MintStage::Done;
            let minted = m.minted.take().ok_or_else(internal)?;
            if minted.expires_at <= now_s {
                respond_json(
                    out,
                    reply::MINT_FAILED_STATUS,
                    &reply::mint_failed("provider mint expired"),
                )?;
            } else {
                answer_issued(out, &minted, bytes)?;
            }
        } else if from == p::FROM_UPSTREAM && m.stage == MintStage::Upstream {
            if flags & p::P_HEAD != 0 {
                m.status = read_head(bytes).0;
            }
            if flags & p::P_BODY != 0 && (200..300).contains(&m.status) {
                m.remote.extend_from_slice(bytes);
            }
            if flags & (p::P_END | p::P_ERROR) != 0 {
                m.stage = MintStage::Done;
                let body = std::mem::take(&mut m.remote);
                let minted = if flags & p::P_ERROR == 0 && (200..300).contains(&m.status) {
                    reply::ProviderMint::read(&body, now_s)
                } else {
                    Err("the provider did not accept the mint")
                };
                match minted {
                    Ok(minted) => {
                        let target = m.target.as_ref().ok_or_else(internal)?;
                        ask_issue(
                            out,
                            &m.locked,
                            Some(&m.entry),
                            &minted,
                            target,
                            now_s,
                            m.ttl_s,
                        )?;
                        m.minted = Some(minted);
                        m.stage = MintStage::Issue;
                    }
                    Err(reason) => {
                        respond_json(out, reply::MINT_FAILED_STATUS, &reply::mint_failed(reason))?
                    }
                }
            }
        } else if from == p::FROM_CORE
            && flags & p::P_EXHAUSTED != 0
            && m.stage == MintStage::Upstream
        {
            m.stage = MintStage::Done;
            respond_json(
                out,
                reply::MINT_FAILED_STATUS,
                &reply::mint_failed("no provider accepted the mint"),
            )?;
        }
        Ok(())
    }

    /// The SDP door's piece.
    fn piece_call(
        &self,
        h: &Host,
        call: &mut Call,
        source: (u32, u32),
        flags: u32,
        bytes: &[u8],
        out: &mut Out<'_>,
    ) -> Result<(), Fail> {
        let (from, exchange) = source;
        if call.ended {
            return Ok(());
        }
        if call.pending_offer.is_some() {
            if flags & p::P_CLIENT_GONE != 0
                || (from == p::FROM_CORE && flags & (p::P_ENDING | p::P_EXHAUSTED) != 0)
            {
                call.pending_offer = None;
                call.ended = true;
                out.put(t::FINISH, &[])?;
            } else if from == p::FROM_CORE && flags & p::P_ENTITLE != 0 {
                let offer = call.pending_offer.take().ok_or_else(internal)?;
                if granted(bytes) {
                    accept_offer(out, &offer)?;
                } else {
                    call.ended = true;
                    respond_json(
                        out,
                        403,
                        &reply::refusal_render(
                            403,
                            refused::R_POLICY,
                            "the caller is not granted the selected stream model",
                        ),
                    )?;
                    out.put(t::FINISH, &[])?;
                }
            }
            return Ok(());
        }
        match from {
            p::FROM_CORE if flags & p::P_ENDING != 0 => {
                if let Some((code, seconds)) = core_ending(bytes) {
                    let near = call.client_stream;
                    let mut writer = PieceWriter::new(
                        out,
                        |_, _| Ok(()),
                        |o, frame| match near {
                            Some(stream) => {
                                on_exchange(o, CLIENT_EXCHANGE, stream, frame)?;
                                rendered_cut(h);
                                Ok(())
                            }
                            None => Ok(()),
                        },
                    );
                    each!(&mut call.unit, |u| u.close_with_reason_into(
                        code,
                        seconds,
                        &mut writer
                    ));
                    writer.result?;
                } else {
                    each!(&mut call.unit, |u| u.end_session());
                }
                Self::call_usage(call, out)?;
                call.ended = true;
                out.put(t::FINISH, &[])?;
            }
            // No vendor dialect defines a monetary warning event. Core already owns the
            // once-crossing observations; leave the unsettled turn and its usage untouched.
            p::FROM_CORE if flags & p::P_LOW_BALANCE != 0 => {}
            p::FROM_CORE if flags & p::P_RV_FAILED != 0 || flags & p::P_EXHAUSTED != 0 => {
                call.ended = true;
                respond_json(out, reply::CALL_FAILED_STATUS, &reply::call_failed(0))?;
                out.put(t::FINISH, &[])?;
            }
            p::FROM_CORE if flags & p::P_RENDEZVOUS != 0 && exchange == CLIENT_EXCHANGE => {
                // Busbar's answer to the browser's offer is held until the provider's call is up.
                call.answer = std::str::from_utf8(bytes).ok().map(crate::cold::owned);
                out.put_pod(t::FORWARD, &p::Forward { flags: 0, _r: 0 })?;
                out.put_fact_text(p::W_MODEL, &call.entry)?;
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
                        carrier: p::CARRIER_DEFAULT,
                        outbound: if call.grant.is_some() {
                            p::OUTBOUND_NONE
                        } else {
                            p::OUTBOUND_DEFAULT
                        },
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
                if let Some(grant) = &call.grant {
                    let bearer =
                        crate::cold::words(format_args!("Bearer {}", grant.provider_secret));
                    out.put_pair(gt::PAIR, "authorization", bearer.as_bytes())?;
                }
                out.put_pair(gt::PAIR, "content-type", reply::CALL_FORM_TYPE.as_bytes())?;
                out.put(t::UP_BODY, &form)?;
                out.put(t::UP_END, &[])?;
            }
            p::FROM_UPSTREAM if exchange == CALL_EXCHANGE => {
                if flags & p::P_HEAD != 0 {
                    let (status, location) = read_head(bytes);
                    call.status = status;
                    call.provider_call = location.and_then(reply::call_id_of);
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
                        each!(&mut call.unit, |u| u.far_end_piece_into(frame, &mut writer));
                        writer.result?;
                        Self::call_usage(call, out)?;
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
        let remote = String::from_utf8_lossy(&call.remote);
        out.put_pod_tail(
            t::RENDEZVOUS,
            &p::RendezvousRec {
                exchange: RTC_EXCHANGE,
                flags: p::RV_REMOTE,
            },
            remote.as_bytes(),
        )?;
        if let Some(provider) = call.provider_call.as_deref() {
            lock(&call.calls).named(&call.id, provider, &call.entry);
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
        let now = Told {
            units: each!(&call.unit, |u| u.units()),
            floored: each!(&call.unit, |u| u.floored()),
            accepted: call.accepted,
        };
        usage(out, &mut call.told, now)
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
            p::FROM_CORE if flags & p::P_ENDING != 0 => {
                Self::end_live(h, live, core_ending(bytes), out)?;
            }
            // Request/token rate limits cannot represent money. Do not settle the turn or
            // duplicate core's audit, metric and export observations on this notice.
            p::FROM_CORE if flags & p::P_LOW_BALANCE != 0 => {}
            p::FROM_CLIENT if message => {
                // The locked session is copied only where no attempt has opened the unit yet.
                if live.unit.is_none() {
                    live.unit = Some(Unit::open(live.door, live.locked.clone()));
                }
                let Some(unit) = live.unit.as_mut() else {
                    return Ok(());
                };
                // A gated caller frame is screened whole: its fragments are held until the last.
                let gated;
                let frame: &[u8] = match &mut live.output {
                    Some(output) => match output.caller_message(bytes, flags & p::P_FIN != 0) {
                        Some(Some(frame)) => {
                            gated = frame;
                            &*gated
                        }
                        Some(None) => return Ok(()),
                        None => return Self::end_live(h, live, Some(("policy_blocked", 0)), out),
                    },
                    None => bytes,
                };
                let wire = live.locked.model.as_deref().unwrap_or(&live.entry);
                if let Err(refusal) = crate::dialect::check_selection(
                    &self.selection,
                    live.door,
                    frame,
                    &live.entry,
                    wire,
                ) {
                    return Err(Self::refuse_live(h, unit, &mut live.ended, refusal));
                }
                let mut sent = false;
                let mut writer = PieceWriter::new(
                    out,
                    |o, frame: &[u8]| {
                        sent = true;
                        to_far(o, frame)
                    },
                    to_client,
                );
                let ended = each!(unit, |u| u.caller_piece_into(frame, &mut writer));
                writer.result?;
                if sent {
                    if let Some(output) = &mut live.output {
                        output.gate.caller(frame);
                    }
                }
                if live.configure_at.is_some()
                    && matches!(unit,Unit::Translated(b) if !b.needs_configure())
                {
                    live.configure_at = None;
                    if !ended {
                        arm(live, out)?;
                    }
                }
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
                    if let Some(Unit::Translated(bridge)) = live.unit.as_mut() {
                        let mut writer = PieceWriter::new(out, to_far, to_client);
                        bridge.opened(&mut writer);
                        writer.result?;
                        crate::dialect::translation(live.door, live.far, out)?;
                    }
                    live.committed = true;
                }
                live.accepted = true;
                crate::dialect::note_locked(
                    live.door,
                    live.far.provider().expect("a socket has a provider"),
                    &self.cfg.session,
                    &live.locked,
                    &mut live.drops,
                    out,
                )?;
                // The native sockets owe the far end the locked session from its acceptance: it
                // rides the caller's own configuration where that is the caller's first frame, and
                // goes ahead of any other (`SessionUnit::owe_lock`), so the far end sees one client
                // configuration in the protocol's order and nothing of the caller's before the lock.
                // The telephony carrier's is told at its `start`, the sideband's call is already
                // locked.
                if matches!(live.door, Door::Realtime | Door::Gemini) {
                    if let Some(unit) = live.unit.as_mut() {
                        each!(unit, |u| u.owe_lock());
                    }
                }
                let now = h.mono_ns();
                live.ceiling_at = self.cfg.session_max_secs.map(|s| deadline(now, s.get()));
                live.configure_at =
                    matches!(&live.unit,Some(Unit::Translated(b)) if b.needs_configure())
                        .then(|| deadline(now, self.cfg.bridge.configure_secs));
                arm(live, out)?;
                Self::live_usage(live, out)?;
            }
            p::FROM_UPSTREAM if message && live.output.is_some() => {
                if !Self::screen_piece(live, flags, bytes, out)? {
                    Self::end_live(h, live, Some(("policy_blocked", 0)), out)?;
                } else {
                    Self::live_usage(live, out)?;
                    if live
                        .unit
                        .as_ref()
                        .is_some_and(|unit| each!(unit, |u| u.closed()))
                    {
                        live.ended = true;
                        finish(out)?;
                    }
                }
            }
            p::FROM_UPSTREAM if message => {
                let Some(unit) = live.unit.as_mut() else {
                    return Ok(());
                };
                let mut writer = PieceWriter::new(out, to_far, to_client);
                each!(unit, |u| u.far_end_piece_into(bytes, &mut writer));
                writer.result?;
                let ended = each!(unit, |u| u.closed());
                Self::live_usage(live, out)?;
                if ended {
                    live.ended = true;
                    finish(out)?;
                }
            }
            p::FROM_CORE if flags & p::P_TIMER != 0 => {
                let now = h.mono_ns();
                if live.ceiling_at.is_some_and(|at| at <= now) {
                    if let Some(seconds) =
                        self.cfg.session_max_secs.filter(|_| live.output.is_some())
                    {
                        // A gated session's last words are screened like any other output.
                        return Self::end_live(
                            h,
                            live,
                            Some((
                                crate::session_pump::SESSION_CEILING_REASON,
                                u64::from(seconds.get()),
                            )),
                            out,
                        );
                    }
                    if let (Some(seconds), Some(unit)) =
                        (self.cfg.session_max_secs, live.unit.as_mut())
                    {
                        let mut writer = PieceWriter::new(out, to_far, to_client);
                        each!(unit, |u| u
                            .close_at_ceiling_into(u64::from(seconds.get()), &mut writer));
                        writer.result?;
                    }
                    Self::live_usage(live, out)?;
                    live.ended = true;
                    finish(out)?;
                } else {
                    if live.configure_at.is_some_and(|at| at <= now) {
                        live.configure_at = None;
                        if let Some(Unit::Translated(b)) = live.unit.as_mut() {
                            let mut writer = PieceWriter::new(out, to_far, to_client);
                            b.configure(&mut writer);
                            writer.result?;
                        }
                    }
                    arm(live, out)?;
                }
            }
            p::FROM_UPSTREAM
                if flags & (p::P_END | p::P_ERROR) != 0
                    && live.output.as_deref().is_some_and(SocketOutput::incomplete) =>
            {
                Self::end_live(h, live, Some(("policy_blocked", 0)), out)?;
            }
            _ if flags & (p::P_END | p::P_ERROR | p::P_CLIENT_GONE | p::P_EXHAUSTED) != 0 => {
                if let Some(unit) = live.unit.as_mut() {
                    if from == p::FROM_UPSTREAM && live.committed {
                        if let Unit::Translated(b) = unit {
                            let mut writer = PieceWriter::new(out, to_far, to_client);
                            b.far_closed(&mut writer);
                            writer.result?;
                        }
                    }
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
                            crate::dialect::refusal(
                                Some(live.door),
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

    // A false result refuses the session. No bytes of a malformed or incomplete
    // item are written, even on a route that explicitly allows unread media.
    fn screen_piece(
        live: &mut Live,
        flags: u32,
        bytes: &[u8],
        out: &mut Out<'_>,
    ) -> Result<bool, Fail> {
        let unit = live.unit.as_mut().ok_or_else(internal)?;
        let output = live.output.as_mut().ok_or_else(internal)?;
        let Some(message) = output.message(bytes, flags & p::P_FIN != 0) else {
            return Ok(false);
        };
        let Some(frame) = message else {
            return Ok(true);
        };
        if let Unit::Translated(bridge) = unit {
            // The bridge meters the far end's frame on arrival; the gate screens what it
            // renders for the caller, in the caller's dialect, before any of it is sent.
            let mut rendered = Vec::new();
            let mut writer = PieceWriter::new(out, to_far, |_: &mut Out<'_>, frame: &[u8]| {
                rendered.push(frame.to_vec());
                Ok(())
            });
            bridge.far_end_piece_into(&frame, &mut writer);
            writer.result?;
            for frame in &rendered {
                let Some(delivery) = output.gate.read(frame) else {
                    return Ok(false);
                };
                for frame in &delivery.frames {
                    to_client(out, frame)?;
                }
                if !delivery.frames.is_empty() {
                    state_output(&delivery, out)?;
                }
            }
            return Ok(true);
        }
        unit.meter_output(&frame);
        let Some(delivery) = output.gate.read(&frame) else {
            return Ok(false);
        };
        let mut sent = false;
        {
            let mut writer = PieceWriter::new(out, to_far, |o, frame| {
                sent = true;
                to_client(o, frame)
            });
            for frame in &delivery.frames {
                unit.deliver_output(frame, &mut writer);
            }
            writer.result?;
        }
        if !sent && delivery.checkpoint {
            // The media-only caller has no transcript event. Screen at a carrier
            // playback checkpoint without exposing the transcript.
            let mut writer = PieceWriter::new(out, to_far, |o, frame| {
                sent = true;
                to_client(o, frame)
            });
            unit.output_mark(&mut writer);
            writer.result?;
            if !sent {
                return Ok(false);
            }
        }
        if sent {
            state_output(&delivery, out)?;
        }
        Ok(true)
    }

    /// A rejected in-session selector (a Gemini caller's `setup` naming a model the session was not
    /// admitted to) refuses the committed session: the unit ends with nothing sent to the far end and
    /// no session fee owed, and the REFUSED answer has core end the caller's side refused in its own
    /// words (transport-ws: close 1008 with the reason), not as a failure.
    fn refuse_live(h: &Host, unit: &mut Unit, ended: &mut bool, refusal: Fail) -> Fail {
        h.log(level::WARN, refusal.text());
        each!(unit, |u| u.end_session());
        *ended = true;
        refusal
    }

    fn end_live(
        h: &Host,
        live: &mut Live,
        reason: Option<(&str, u64)>,
        out: &mut Out<'_>,
    ) -> Result<(), Fail> {
        let gated = live.output.take().is_some();
        live.ended = true;
        if let Some(unit) = live.unit.as_mut() {
            if let Some((code, seconds)) = reason {
                let mut writer = PieceWriter::new(out, to_far, |o, frame| {
                    // Core screens last words independently of the refused window.
                    if gated {
                        let Some(last) = Gate::new(live.door).read(frame) else {
                            return Ok(());
                        };
                        o.put(t::OUTPUT, last.facts.bytes())?;
                    }
                    to_client(o, frame)?;
                    rendered_cut(h);
                    Ok(())
                });
                each!(unit, |u| u.close_with_reason_into(
                    code,
                    seconds,
                    &mut writer
                ));
                writer.result?;
            } else {
                each!(unit, |u| u.end_session());
            }
        }
        Self::live_usage(live, out)?;
        live.unit = None;
        // For a core-requested close the registered response needs a real producer END. Core
        // retains the socket through delivery and settlement.
        if live.committed && matches!(reason, Some(("server_draining" | "credential_revoked", _))) {
            out.put(t::END, &[])?;
        }
        out.put(t::FINISH, &[])?;
        Ok(())
    }

    fn live_usage(live: &mut Live, out: &mut impl Writer) -> Result<(), Full> {
        let Some(unit) = live.unit.as_ref() else {
            return Ok(());
        };
        let now = Told {
            units: each!(unit, |u| u.units()),
            floored: each!(unit, |u| u.floored()),
            // A sideband's call already paid the session fee: one call, one fee.
            accepted: live.accepted
                && each!(unit, |u| u.owes_session_fee())
                && (!crate::dialect::selects_in_setup(live.door) || each!(unit, |u| u.lock_sent())),
        };
        usage(out, &mut live.told, now)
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
        self.selection.requested(door, None)?;
        match door {
            Door::Mint => {
                // A client secret is a credential core issues only to a verified caller, never to
                // the anonymous principal. Refuse that caller here, before the grant is asked and
                // before anything dials the provider: no outbound mint, no provider-side session,
                // no cost. Core's own ISSUE refusal stays the backstop.
                if is_anonymous(req.identity) {
                    return Err(Fail::refused_because(
                        refused::R_POLICY,
                        reply::MINT_ANONYMOUS_TEXT,
                    ));
                }
                self.open_mint(body.get(), out)
            }
            Door::Sdp => self.open_call(h, req, body, out),
            _ => self.open_live(h, door, req, out),
        }
    }

    fn upstream(
        &self,
        h: &Host,
        s: &mut Session,
        target: &p::Target<'_>,
        out: &mut Out<'_>,
    ) -> Result<(), Fail> {
        let (door, session_lock) = match &s.state {
            State::Live(live) => (live.door, &live.locked),
            State::Call(call) => (Door::Sdp, &call.locked),
            State::Mint(mint) => (Door::Mint, &mint.locked),
        };
        // An unstated dialect establishes no transcription capability. Both supported
        // dialects supply output transcripts: OpenAI intrinsically, Gemini by the forced
        // setup setting. A provider unable to honor that setup must refuse the session.
        if session_lock.output_transcription && !crate::dialect::speaks(door, target.dialect.get())
        {
            return Err(Fail::refused_because(
                refused::R_UNSUPPORTED,
                "the gated voice session requires a far end with output transcription",
            ));
        }
        // The output gate screens the far end's frames in the caller's own dialect, so a gated
        // session is never bridged to a far end of another dialect.
        if session_lock.output_transcription
            && crate::dialect::translated(door, target.dialect.get())
        {
            return Err(Fail::refused_because(
                refused::R_UNSUPPORTED,
                GATED_TRANSLATION_TEXT,
            ));
        }
        require_protocol(door, target.dialect.get())?;
        if session_lock.model.as_deref() != Some(target.model.get()) {
            if matches!(&s.state, State::Call(call) if call.grant.is_some()) {
                return Err(Fail::refused_because(
                    refused::R_EXPIRED,
                    reply::TICKET_UNREAD_TEXT,
                ));
            }
            return Err(Fail::refused_because(
                refused::R_INVALID,
                "the upstream attempt does not match the selected model",
            ));
        }
        match &mut s.state {
            State::Live(live) => {
                let far = crate::dialect::far_door(live.door, target.dialect.get());
                live.far = far;
                let mut lock = live.locked.clone();
                lock.voice = self.selection.voice(far).map(crate::cold::owned);
                if far != live.door {
                    crate::dialect::project_lock(&mut lock, far)?;
                }
                live.unit = Some(Unit::for_provider(live.door, far, lock, self.cfg.bridge));
                // Each attempt screens its own far end's output: a translated unit hands the
                // gate frames already in the caller's dialect, any other its far end's own.
                if live.locked.output_transcription {
                    let screened = match &live.unit {
                        Some(Unit::Translated(_)) => live.door,
                        _ => far,
                    };
                    live.output = Some(Box::new(SocketOutput::new(screened)));
                }
                live.accepted = false;
                live.refused_attempt = false;
                let model = live.locked.model.as_deref();
                let path = dial_target(target.base_path.get(), far, model, live.attach.as_deref());
                out.put_pod(
                    t::UP_CARRIER,
                    &p::UpCarrier {
                        carrier: p::CARRIER_DEFAULT,
                        outbound: p::OUTBOUND_DEFAULT,
                    },
                )?;
                // The far end is a socket: the exchange names the protocol word, and core dials it
                // on the transport that declares that word (T_PROTOCOL, right after its opener).
                out.put_text(t::T_PROTOCOL, WEBSOCKET_PROTOCOL)?;
                out.put_text(gt::H_METHOD, "GET")?;
                out.put_text(gt::H_PATH, &path)?;
                Ok(())
            }
            State::Call(call) => {
                if call.pending_offer.is_some() || call.ended {
                    return Err(internal());
                }
                if let Some(grant) = &call.grant {
                    if grant.expires_at <= h.now_s()
                        || grant.target.provider != target.provider.get()
                        || grant.target.upstream != target.upstream.get()
                        || grant.target.base_path != target.base_path.get()
                    {
                        return Err(Fail::refused_because(
                            refused::R_EXPIRED,
                            reply::TICKET_UNREAD_TEXT,
                        ));
                    }
                }
                call.base_path = crate::cold::owned(target.base_path.get());
                // Exchange 0 is the RTC leg busbar dials, mirroring the browser's accepted leg.
                out.put_pod(
                    t::UP_CARRIER,
                    &p::UpCarrier {
                        carrier: p::CARRIER_DATAGRAM,
                        outbound: p::OUTBOUND_DEFAULT,
                    },
                )?;
                out.put_pair(gt::PAIR, "mirror", CLIENT_EXCHANGE.to_string().as_bytes())?;
                Ok(())
            }
            State::Mint(m) => {
                if m.stage != MintStage::Upstream {
                    return Err(internal());
                }
                m.target = Some(reply::MintTarget {
                    provider: crate::cold::owned(target.provider.get()),
                    upstream: crate::cold::owned(target.upstream.get()),
                    base_path: crate::cold::owned(target.base_path.get()),
                });
                m.status = 0;
                m.remote.clear();
                out.put_pod(
                    t::UP_CARRIER,
                    &p::UpCarrier {
                        carrier: p::CARRIER_DEFAULT,
                        outbound: p::OUTBOUND_DEFAULT,
                    },
                )?;
                out.put_text(gt::H_METHOD, "POST")?;
                let path = crate::cold::words(format_args!(
                    "{}{}",
                    target.base_path.get().trim_end_matches('/'),
                    Door::Mint.pattern()
                ));
                out.put_text(gt::H_PATH, &path)?;
                out.put_pair(
                    gt::PAIR,
                    "content-type",
                    reply::JSON_CONTENT_TYPE.as_bytes(),
                )?;
                out.put(t::UP_BODY, &reply::mint_request(&m.locked, m.ttl_s))?;
                out.put(t::UP_END, &[])?;
                Ok(())
            }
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
        crate::log_bridge::within(&self.log, || match &mut s.state {
            State::Mint(m) => Self::piece_mint(m, from, flags, bytes, h.now_s(), out),
            State::Call(call) => {
                if from == p::FROM_CORE
                    && exchange == RTC_EXCHANGE
                    && flags & p::P_RENDEZVOUS != 0
                    && call
                        .grant
                        .as_ref()
                        .is_some_and(|grant| grant.expires_at <= h.now_s())
                {
                    return Err(Fail::refused_because(
                        refused::R_EXPIRED,
                        reply::TICKET_UNREAD_TEXT,
                    ));
                }
                self.piece_call(h, call, (from, exchange), flags, bytes, out)
            }
            State::Live(live) => self.piece_live(h, live, from, flags, bytes, out),
        })
    }

    fn end(&self, _h: &Host, s: Session, out: &mut Out<'_>) -> Result<(), Fail> {
        match s.state {
            State::Mint(_) => Ok(()),
            // The session's last word states its totals whole, whatever core was told before.
            State::Live(mut live) => {
                if let Some(unit) = live.unit.as_mut() {
                    each!(unit, |u| u.end_session());
                    live.told = Told::default();
                    Self::live_usage(&mut live, out).map_err(Fail::from)
                } else {
                    // P_ENDING released the unit after settling its final counters.
                    usage(out, &mut Told::default(), live.told).map_err(Fail::from)
                }
            }
            State::Call(mut call) => {
                each!(&mut call.unit, |u| u.end_session());
                call.told = Told::default();
                Self::call_usage(&mut call, out).map_err(Fail::from)
            }
        }
    }

    fn render(
        &self,
        _h: &Host,
        req: &p::PlaneReq<'_>,
        what: u32,
        arg: Bytes<'_>,
        out: &mut Out<'_>,
    ) -> Result<(), Fail> {
        if what != p::RENDER_REFUSAL {
            return Err(Fail::unsupported());
        }
        refusal_answer(Door::of_route(req.route), out, arg.get())
    }
}

// The declared root term (PLANE-RENAME-NOUNS-S2-S2).
pub(crate) const ROOT_TERM: &str = "streams";
// Alias first, then the 1.6-dev alias and identity this plane had before the noun rename: a
// plugins: row naming either still loads (the "sqlite,busbar-store-sqlite-plugin" pattern).
busbar_plugin_abi::plugin!(Plane, Streaming, former_names: "streams,streaming,busbar-plane-streaming");

#[cfg(test)]
#[path = "tests/plane_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "tests/ticket_by_core.rs"]
mod ticket_by_core;

#[cfg(test)]
#[path = "tests/own_members.rs"]
mod own_members;

/// The plane has one grant kind, its root term (ARCH-DECISIONS 7): the walk of its socket doors,
/// the mint's grant ask, the refused mint's audit resource and the ticket's resource all name it.
#[cfg(test)]
mod root_term {
    use super::*;
    use busbar_plugin_abi::records::Reply;

    /// The mint asks core one question, under the root term `describe` states and the member the
    /// ticket will be bound to: never under another plane's kind.
    #[test]
    fn the_mint_asks_under_the_root_term() {
        let mut out = Reply::new();
        assert!(ask_entitle(&mut out, "voice-eu").is_ok());
        let records: Vec<_> = Records::new(out.as_bytes())
            .filter_map(Result::ok)
            .collect();
        assert_eq!(records.len(), 1, "one ask and nothing else");
        assert_eq!(records[0].tag, t::ENTITLE);
        let (head, tail) = records[0].pod_tail::<p::EntitleRec>().expect("the head");
        assert_eq!(head.check, CHECK);
        assert_eq!(tail, format!("{}:voice-eu", settings::ROOT_TERM).as_bytes());
        assert_eq!(tail, b"streams:voice-eu");
    }

    /// The refused mint's audit resource and the ticket's resource name the same grant the mint
    /// asked under.
    #[test]
    fn the_audit_and_the_ticket_name_the_root_term() {
        assert_eq!(reply::entry_resource("voice-eu"), "streams:voice-eu");
        let mut cfg = StreamsCfg::default();
        cfg.session.model = Some("voice-eu".to_owned());
        let locked = locked_for(Door::Mint, &cfg, cfg.session.clone(), None);
        let mut out = Reply::new();
        let minted = reply::ProviderMint {
            value: "ek_provider_fixture".to_owned(),
            expires_at: 1_800_000_000,
            session: locked.ga_session(),
        };
        let target = reply::MintTarget {
            provider: "rt".to_owned(),
            upstream: "rt-upstream".to_owned(),
            base_path: String::new(),
        };
        assert!(ask_issue(
            &mut out,
            &locked,
            Some("voice-eu"),
            &minted,
            &target,
            1_799_999_400,
            reply::TTL_SECS
        )
        .is_ok());

        let intent = Records::new(out.as_bytes())
            .filter_map(Result::ok)
            .find(|rec| rec.tag == t::I_ISSUE_FOR_RESOURCE)
            .expect("the issue intent");
        let (_, tail) = intent.pod_tail::<p::IssueRec>().expect("the head");
        let resource = Records::new(tail)
            .filter_map(Result::ok)
            .find(|rec| rec.tag == t::IR_RESOURCE)
            .and_then(|rec| rec.text().ok().map(str::to_owned))
            .expect("the resource");
        assert_eq!(resource, reply::entry_resource("voice-eu"));
    }

    /// The plane's non-codec source spells its grant kind once, as the root term; it names no
    /// other plane's kind and writes no wire grant name (forming `allowed_<term>` is core's).
    #[test]
    fn the_root_term_is_the_one_kind_text_in_source() {
        let sources = [
            ("calls.rs", include_str!("calls.rs")),
            ("cold.rs", include_str!("cold.rs")),
            ("config.rs", include_str!("config.rs")),
            ("counts.rs", include_str!("counts.rs")),
            ("door.rs", include_str!("door.rs")),
            ("lib.rs", include_str!("lib.rs")),
            ("media.rs", include_str!("media.rs")),
            ("meta.rs", include_str!("meta.rs")),
            ("plane.rs", include_str!("plane.rs")),
            ("provider.rs", include_str!("provider.rs")),
            ("reply.rs", include_str!("reply.rs")),
            ("route_record.rs", include_str!("route_record.rs")),
            ("session.rs", include_str!("session.rs")),
            ("session_pump.rs", include_str!("session_pump.rs")),
            ("session_unit.rs", include_str!("session_unit.rs")),
            ("settings.rs", include_str!("settings.rs")),
            ("spans.rs", include_str!("spans.rs")),
            ("splice.rs", include_str!("splice.rs")),
        ];
        let term = format!("\"{}\"", settings::ROOT_TERM);
        let foreign = [
            concat!("\"po", "ol\""),
            concat!("\"po", "ol:"),
            concat!("\"strea", "ming:"),
            concat!("KIND_", "STREAMING"),
        ];
        // A wire grant name starts a word (`disallowed_macros` is a lint, not a grant).
        let grant = concat!("allo", "wed_");
        let mut definitions = 0;
        for (file, text) in sources {
            for (at, line) in text.lines().enumerate() {
                let code = line.trim_start();
                if code.starts_with("//") {
                    continue;
                }
                definitions += code.matches(term.as_str()).count();
                for bad in foreign {
                    assert!(!code.contains(bad), "{file}:{}: {bad}", at + 1);
                }
                for (start, _) in code.match_indices(grant) {
                    let word_start = code[..start]
                        .chars()
                        .next_back()
                        .is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '_'));
                    assert!(!word_start, "{file}:{}: {grant}", at + 1);
                }
            }
        }
        assert_eq!(
            definitions, 1,
            "the kind text is defined once: settings::ROOT_TERM"
        );
    }
}
