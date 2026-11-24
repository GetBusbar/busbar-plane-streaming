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
//! class (`D_ROUTE_CALLER`); the realtime far-end dialects it dials (`D_DIALECT`, the provider
//! words; the telephony caller dialect is never dialled and is not one); the billable classes a
//! session counts in (`D_USAGE_CLASS`); core's `public_url` position (`D_PUBLIC_URL_PATH`); each
//! far-end dialect's native outbound credential presentation in core's generic fields
//! (`D_DIALECT_AUTH`), the default core applies to a keyed provider that states no `auth:`. How a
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

use std::time::Duration;

use std::{borrow::Cow, sync::Mutex};

use busbar_plugin_abi::fail::{refused, Fail};
use busbar_plugin_abi::host::{level, Host, HostExt};
use busbar_plugin_abi::need::ChainBytes;
use busbar_plugin_abi::plane::{self as p, tag as t};
use busbar_plugin_abi::plugin::{Describe, Endpoints, Open};
use busbar_plugin_abi::records::{core_cfg, settled, tag as gt, Full, Out, Records, Writer};
use busbar_plugin_abi::types::Bytes;
use busbar_plugin_abi::Plane;

use crate::calls::{Attachment, Calls};
use crate::codec::ir::codec::gemini::GeminiLiveCodec;
use crate::codec::ir::codec::OpenAiRealtimeCodec;
use crate::codec::ir::config::{MaxOutputTokens, SessionConfig};
use crate::codec::ir::media::AudioFormat;
use crate::config::StreamsCfg;
use crate::door::{sideband_call_id, Door};
use crate::meta;
use crate::reply;
use crate::session_unit::{Carry, CumulativeUnits, SessionUnit, CLASSES, TEXT_TOKENS_OUT};
use crate::settings;

/// JSON Schema for the settings document, embedded in the describe answer. It covers every shape
/// `check` accepts: the canonical section and the older ones `open` converts.
const SETTINGS_SCHEMA: &str = include_str!("settings.schema.json");

/// Engine OUTPUT-GATE additive ABI flag, kinds/plane.rs: RQ_OUTPUT = 8.
/// Like D_SESSION_CEILING_S, read the assigned bit against the older pinned SDK.
const RQ_OUTPUT: u32 = 8;

fn rendered_cut(h: &Host) {
    h.log_error(
        level::INFO,
        reply::SESSION_END_RENDERED,
        "session-end control frame rendered",
    );
}

/// The ordinary count of accepted sessions, available in the serving member’s rate card.
pub const PER_SESSION: &str = meta::CLASS_SESSION;

/// Core's reserved plane fee marker. Its source is the provider-confirmed session, separate
/// from the ordinary usage class so that existing rate cards retain their meaning.
const SESSION_FEE_MARKER: &str = busbar_contract::plane::PER_SESSION;

/// The upstream dialects the plane dials, in the order D_DIALECT lists them: the two realtime
/// far-end dialects, which are the `protocol` words a realtime provider entry states (its own
/// `providers:` entry, owned by this plane). The telephony caller dialect (`twilio_media_streams`)
/// is an ingress dialect, never dialled, so it is no provider word and core refuses an entry
/// stating it. The model plane's words (`openai`, `gemini`) are not this plane's: one word is
/// claimed by one plane.
pub const DIALECTS: [&str; 2] = [
    crate::provider::OPENAI_REALTIME,
    crate::provider::GEMINI_LIVE,
];

/// The native outbound credential presentation of each far-end dialect (D_DIALECT_AUTH, stated in
/// core's generic fields only): OpenAI Realtime takes the key as `Authorization: Bearer` (no key
/// header), Gemini Live in `x-goog-api-key`. Core picks a keyed provider's outbound style from these
/// rows when the provider states no `auth:`; they stay until core's provider library states that
/// default itself (additive first). The telephony dialect dials no keyed provider and states none.
const DIALECT_AUTH: [(&str, Option<&str>); 2] = [
    (crate::provider::OPENAI_REALTIME, None),
    (crate::provider::GEMINI_LIVE, Some("x-goog-api-key")),
];

/// The presentation word of a header-carried key (core's `PRESENT_HEADER`).
const PRESENT_HEADER: &str = "header";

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

/// Apply the section's per-response output cap (keeping a lower session cap) and the configured
/// basis for the provider's history management threshold.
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
/// physical, so it is asserted again after any later edit), with the section's token settings.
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

/// The effective lock admitted for a new session, including an SDP ticket's recovered settings.
fn admit_lock(door: Door, cfg: &StreamsCfg, base: SessionConfig) -> Result<SessionConfig, Fail> {
    // A sealed SDP ticket retains its admitted history allowance and wire model. A tighter
    // current output cap still applies, without increasing history by the freed output reserve.
    let issued_limits = (base.context_window_tokens, base.max_output_tokens);
    let mut locked = locked_for(door, cfg, base, None);
    if let (Door::Sdp, (Some(window), Some(issued)), Some(current)) =
        (door, issued_limits, locked.max_output_tokens)
    {
        if let (MaxOutputTokens::Limit(issued), MaxOutputTokens::Limit(current)) =
            (issued.realtime(), current.realtime())
        {
            let history = window.saturating_sub(issued);
            locked.context_window_tokens = Some(
                cfg.context_window_tokens
                    .min(history.saturating_add(current)),
            );
        }
    }
    let validation = match door {
        Door::Gemini => locked.validate_gemini(),
        _ => locked.validate_openai(),
    };
    validation.map_err(|why| config_refusal(why.to_owned()))?;
    Ok(locked)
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
    /// A session of `door` locked to `locked` (the sideband's mirrors its call: `open_for`).
    fn open(door: Door, locked: SessionConfig) -> Unit {
        match door {
            Door::Gemini => Unit::Gemini(SessionUnit::open_for(GeminiLiveCodec, locked, door)),
            _ => Unit::Realtime(SessionUnit::open_for(OpenAiRealtimeCodec, locked, door)),
        }
    }
}

/// Decode core's fixed ending record without treating unknown reasons as a normal close.
fn core_ending(bytes: &[u8]) -> Option<(&'static str, Duration)> {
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
    let window = if reason == p::END_DRAINING && bytes.len() != 8 {
        Duration::from_millis(u64::from_le_bytes(bytes.get(8..16)?.try_into().ok()?))
    } else {
        Duration::ZERO
    };
    Some((code, window))
}

/// One live duplex session on a socket door.
#[derive(Debug)]
struct Live {
    messages: DuplexMessages,
    drops: crate::ir::seam::Drops,
    door: Door,
    /// The session params, locked at the open (the unit is built per attempt, over the wire model).
    locked: SessionConfig,
    unit: Option<Unit>,
    /// The provider's call a sideband attaches to.
    attach: Option<std::sync::Arc<Attachment>>,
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

impl Live {
    fn open_unit(&mut self, locked: SessionConfig) {
        let mut unit = Unit::open(self.door, locked);
        if let Some(input) = self
            .attach
            .as_ref()
            .and_then(|attachment| attachment.negotiated_input.as_ref())
        {
            each!(&mut unit, |u| u.follow_call_input(input));
        }
        self.unit = Some(unit);
    }
}

/// The SDP door's call: busbar terminates the browser's media and places its own call.
struct Call {
    messages: DuplexMessages,
    locked: SessionConfig,
    /// Core-redeemed provider credential, presented only on the matching provider leg.
    grant: Option<reply::ProviderGrant>,
    unit: Unit,
    /// The calls this instance holds: the row of this call is freed when the session is dropped,
    /// whether it ended or core cancelled it.
    calls: std::sync::Arc<Mutex<Calls>>,
    /// The selected provider leg, retained to bind sidebands to this call.
    origin: Option<reply::MintTarget>,
    /// Busbar's own call id (named in the `Location` the browser is answered with).
    id: String,
    /// The description busbar answered the browser's offer with, until the call is placed.
    answer: Option<String>,
    /// The provider call's response status and `Location`-named call id.
    status: u32,
    provider_call: Option<String>,
    /// The provider's answer description, as it arrives.
    remote: Vec<u8>,
    /// The first usable mirrored browser channel, for a final control notice.
    client_stream: Option<u64>,
    ended: bool,
    /// The usage core was last told, including whether the browser has its SDP answer.
    told: Told,
}

impl Call {
    fn member<'a>(&'a self, cfg: &'a StreamsCfg) -> Option<&'a str> {
        self.grant
            .as_ref()
            .and_then(|grant| grant.member.as_deref())
            .or(cfg.session.model.as_deref())
    }
}

impl reply::MintTarget {
    fn from_attempt(target: &p::Target<'_>) -> Self {
        Self {
            provider: crate::cold::owned(target.provider.get()),
            upstream: crate::cold::owned(target.upstream.get()),
            base_path: crate::cold::owned(target.base_path.get()),
            path: static_path(target).map(crate::cold::owned),
        }
    }

    fn matches(&self, target: &p::Target<'_>) -> bool {
        self.provider == target.provider.get()
            && self.upstream == target.upstream.get()
            && self.base_path == target.base_path.get()
            && self.path.as_deref() == static_path(target)
    }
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
    entry: Option<String>,
    /// Retained only until the member entitlement decision.
    request: Option<reply::MintRequest>,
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
    /// A provider accepted the POST but its answer was unusable. Mark that member
    /// failed and decline every later candidate so the mint is never replayed.
    FailedProvider(&'static str),
    Done,
}

impl Mint {
    fn failed_provider(&mut self, reason: &'static str, out: &mut impl Writer) -> Result<(), Full> {
        self.remote = Vec::new();
        self.stage = MintStage::FailedProvider(reason);
        out.put_pod(
            t::ATTEMPT,
            &p::AttemptRec {
                verdict: p::ATT_RETRY,
                class: p::FC_PROTOCOL,
                retry_after_s: 0,
            },
        )
    }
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
    CallGrant(Option<Box<PendingCall>>),
    Call(Box<Call>),
    Live(Box<Live>),
}

/// The named principal's offer while core decides its member grant. No call row or media peer exists.
struct PendingCall {
    subject: String,
    locked: SessionConfig,
    offer: Vec<u8>,
}

impl std::fmt::Debug for PendingCall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PendingCall").finish_non_exhaustive()
    }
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

/// Resolve the public member that core retained with an already-issued ticket. A nonempty
/// ticket record and its identity prefix are delivered together after core's verification.
fn restore_ticket_member(grant: &mut reply::ProviderGrant, identity: &[u8]) -> Result<(), Fail> {
    if grant.member.is_none() {
        let member = Records::new(identity)
            .map_while(Result::ok)
            .filter(|rec| rec.tag == gt::ID_CLAIM)
            .filter_map(|rec| rec.pair().ok())
            .find(|(name, _)| *name == "scope")
            .and_then(|(_, value)| std::str::from_utf8(value).ok())
            .and_then(|scope| scope.split_once(':'))
            .filter(|(kind, member)| *kind == settings::ROOT_TERM && !member.is_empty())
            .map(|(_, member)| crate::cold::owned(member))
            .ok_or_else(|| Fail::refused_because(refused::R_EXPIRED, reply::TICKET_UNREAD_TEXT))?;
        grant.member = Some(member);
    }
    Ok(())
}

fn forward_call(out: &mut impl Writer, member: Option<&str>) -> Result<(), Full> {
    out.put_pod(t::FORWARD, &p::Forward { flags: 0, _r: 0 })?;
    if let Some(member) = member {
        out.put_fact_text(p::W_MODEL, member)?;
    }
    Ok(())
}

/// Enough space in a default 32 MiB plane answer for one unchanged message, including the
/// 8-byte record header and the largest message prefix (16-byte EX_MSG). An answer that
/// grows during rewriting or includes additional records is still subject to the host limit.
const MESSAGE_BYTES: usize = (32 << 20) - 24;
/// WebSockets use just stream zero. RTC normally supplies complete messages. Bound metadata
/// as well as payloads if several RTC streams have unfinished messages in one direction.
const PARTIAL_STREAMS: usize = 8;
const RETAINED_FRAGMENT_BYTES: usize = 64 * 1024;

#[derive(Default)]
struct DuplexMessages {
    caller: MessageParts,
    provider: MessageParts,
}

impl DuplexMessages {
    fn replace_provider(&mut self) {
        self.provider = MessageParts::default();
    }
}

impl std::fmt::Debug for DuplexMessages {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DuplexMessages").finish_non_exhaustive()
    }
}

#[derive(Default)]
struct MessageParts {
    streams: Vec<PartialMessage>,
    spare: Vec<u8>,
}

struct PartialMessage {
    stream: u64,
    kind: u32,
    bytes: Vec<u8>,
}

impl MessageParts {
    /// Keep one ordinary fragmented frame allocation after its synchronous relay.
    fn recycle(&mut self, frame: Cow<'_, [u8]>) {
        if let Cow::Owned(mut bytes) = frame {
            if bytes.capacity() <= RETAINED_FRAGMENT_BYTES
                && bytes.capacity() > self.spare.capacity()
            {
                bytes.clear();
                self.spare = bytes;
            }
        }
    }

    /// Buffer through FIN. A complete unfragmented event borrows the incoming bytes.
    /// Full cancels the session at the pinned host, so no discarded prefix can ever be
    /// mistaken for a complete event. Invalid complete binary text is skipped on its own.
    fn receive<'a>(
        &mut self,
        stream: u64,
        flags: u32,
        piece: &'a [u8],
    ) -> Result<Option<Cow<'a, [u8]>>, Fail> {
        let kind = flags & (p::P_BINARY | p::P_TEXT);
        let fin = flags & p::P_FIN != 0;
        if piece.len() > MESSAGE_BYTES {
            return Err(Full.into());
        }
        let position = self.streams.iter().position(|part| part.stream == stream);
        let frame = match position {
            None if fin => Cow::Borrowed(piece),
            _ => {
                let mut part = if let Some(index) = position {
                    self.streams.swap_remove(index)
                } else {
                    if self.streams.len() == PARTIAL_STREAMS {
                        return Err(Full.into());
                    }
                    self.streams.try_reserve(1).map_err(|_| Full)?;
                    PartialMessage {
                        stream,
                        kind,
                        bytes: std::mem::take(&mut self.spare),
                    }
                };
                if part.kind != kind {
                    return Err(Fail::refused_because(
                        refused::R_INVALID,
                        "message kind changed before FIN",
                    ));
                }
                let available = self.streams.iter().fold(MESSAGE_BYTES, |remaining, other| {
                    remaining.saturating_sub(other.bytes.capacity())
                });
                let mut limit = available.saturating_sub(self.spare.capacity());
                if part.bytes.len().saturating_add(piece.len()) > limit {
                    self.spare = Vec::new();
                    limit = available;
                }
                if !append_bounded(&mut part.bytes, piece, limit) {
                    return Err(Full.into());
                }
                if !fin {
                    self.streams.push(part);
                    return Ok(None);
                }
                Cow::Owned(part.bytes)
            }
        };
        if kind & p::P_BINARY != 0 && std::str::from_utf8(&frame).is_err() {
            self.recycle(frame);
            return Ok(None);
        }
        Ok(Some(frame))
    }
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

/// A session ending was rendered if its caller frame was written.
fn to_client_rendered(h: &Host, out: &mut Out<'_>, frame: &[u8]) -> Result<(), Full> {
    to_client(out, frame)?;
    rendered_cut(h);
    Ok(())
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

/// What a session last told core of its usage: its units by class and source, and whether it owes the fee.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Told {
    units: CumulativeUnits,
    accepted: bool,
    fee_earned: bool,
}

/// Core keeps the last amount for each (class, source) pair. Whenever the session's totals
/// change, restate all nonzero subtotals. The accepted session's fee is one unit.
fn usage(out: &mut impl Writer, told: &mut Told, now: Told) -> Result<(), Full> {
    if *told == now {
        return Ok(());
    }
    let Told {
        units,
        accepted,
        fee_earned,
    } = now;
    for (index, amount) in units.reported_counts() {
        let Some(class) = usize::try_from(index).ok().and_then(|i| CLASSES.get(i)) else {
            continue;
        };
        let floor = if index == TEXT_TOKENS_OUT {
            units.floor_text_out
        } else {
            0
        };
        for (source, subtotal) in [(p::SRC_REPORTED, amount - floor), (p::SRC_FLOOR, floor)] {
            if subtotal != 0 {
                out.put_pod_tail(
                    t::USAGE,
                    &p::UsageRec {
                        amount: subtotal,
                        scale: 0,
                        source,
                    },
                    class.as_bytes(),
                )?;
            }
        }
    }
    for (earned, class) in [(accepted, PER_SESSION), (fee_earned, SESSION_FEE_MARKER)] {
        if earned {
            out.put_pod_tail(
                t::USAGE,
                &p::UsageRec {
                    amount: 1,
                    scale: 0,
                    source: p::SRC_REPORTED,
                },
                class.as_bytes(),
            )?;
        }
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

/// The provider switched the WebSocket carrier to its upgraded protocol.
fn upgrade_accepted(status: u32) -> bool {
    status == 101
}

/// A final HTTP success for a provider SDP call.
fn sdp_accepted(status: u32) -> bool {
    (200..300).contains(&status)
}

/// Maximum aggregate size of a provider mint envelope or SDP answer. Matches the host's
/// default HTTP body allowance.
const CONTROL_BODY_MAX: usize = 32 * 1024 * 1024;

fn append_bounded(buffer: &mut Vec<u8>, piece: &[u8], limit: usize) -> bool {
    if piece.len() > limit.saturating_sub(buffer.len()) {
        return false;
    }
    let end = buffer.len() + piece.len();
    if end > buffer.capacity() {
        let capacity = end.max(buffer.capacity().saturating_mul(2)).min(limit);
        if buffer.try_reserve_exact(capacity - buffer.len()).is_err() {
            return false;
        }
    }
    buffer.extend_from_slice(piece);
    true
}

/// A usable description envelope. The RTC transport checks the SDP grammar.
fn description(bytes: &[u8]) -> Option<&str> {
    std::str::from_utf8(bytes)
        .ok()
        .filter(|s| !s.trim().is_empty())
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

/// A dialect word core states for a member that `door` can dial: the door's own realtime dialect,
/// or none stated.
fn speaks(door: Door, dialect: &str) -> bool {
    door.provider()
        .is_none_or(|provider| dialect.is_empty() || dialect == provider)
}

/// Decline the attempt, before any dial, when the member core chose speaks a dialect `door` cannot
/// dial (a Gemini Live member on an OpenAI Realtime door, or the reverse): core moves to the next
/// member. `true` when declined.
fn decline_foreign(door: Door, dialect: &str, out: &mut impl Writer) -> Result<bool, Full> {
    if speaks(door, dialect) {
        return Ok(false);
    }
    decline(
        out,
        "the member does not speak this door's provider protocol",
    )?;
    Ok(true)
}

fn decline(out: &mut impl Writer, reason: &str) -> Result<(), Full> {
    out.put_pod_tail(
        t::ATTEMPT,
        &p::AttemptRec {
            verdict: p::ATT_DECLINE,
            class: p::FC_NONE,
            retry_after_s: 0,
        },
        reason.as_bytes(),
    )
}

fn static_path<'a>(target: &'a p::Target<'_>) -> Option<&'a str> {
    target
        .params
        .get()
        .iter()
        .find(|param| param.name.get() == "path")
        .and_then(|param| std::str::from_utf8(param.value.get()).ok())
}

fn provider_path(base: &str, fixed: Option<&str>, default: &str) -> String {
    match fixed {
        Some(path) => {
            let bytes = path.as_bytes();
            let mut encoded = String::with_capacity(bytes.len());
            const HEX: &[u8; 16] = b"0123456789ABCDEF";
            for (at, &byte) in bytes.iter().enumerate() {
                let escape = byte == b'%'
                    && bytes
                        .get(at + 1..at + 3)
                        .is_some_and(|digits| digits.iter().all(u8::is_ascii_hexdigit));
                if byte.is_ascii_alphanumeric() || b"-._~!$&'()*+,;=:@/?".contains(&byte) || escape
                {
                    encoded.push(char::from(byte));
                } else {
                    encoded.push('%');
                    encoded.push(char::from(HEX[usize::from(byte >> 4)]));
                    encoded.push(char::from(HEX[usize::from(byte & 15)]));
                }
            }
            encoded
        }
        None => crate::cold::words(format_args!("{}{default}", base.trim_end_matches('/'))),
    }
}

/// Use the configured endpoint and preserve its unrelated query fields byte-for-byte.
/// OpenAI's model and sideband call selection come from the current governed session.
fn dial_target(
    base: &str,
    fixed: Option<&str>,
    door: Door,
    model: Option<&str>,
    attach: Option<&str>,
) -> String {
    let path = provider_path(base, fixed, door.dial_path());
    if door == Door::Gemini {
        return path;
    }
    let binding = attach.map(|call| ("call_id", call)).or_else(|| {
        model
            .filter(|v| !v.is_empty())
            .map(|value| ("model", value))
    });
    let mut result = path;
    let mut configured = String::new();
    if let Some(at) = result.find('?') {
        configured = result.split_off(at);
    }
    let mut separator = "?";
    if let Some(query) = configured.strip_prefix('?') {
        result.push('?');
        separator = "";
        for field in query.split('&').filter(|_| !query.is_empty()) {
            let name = url::form_urlencoded::parse(field.as_bytes())
                .next()
                .map(|(name, _)| name);
            if name.as_deref() == Some("call_id")
                || (binding.is_some() && name.as_deref() == Some("model"))
            {
                continue;
            }
            result.push_str(separator);
            result.push_str(field);
            separator = "&";
        }
    }
    if let Some((name, value)) = binding {
        result.push_str(separator);
        result.push_str(name);
        result.push('=');
        result.extend(url::form_urlencoded::byte_serialize(value.as_bytes()));
    }
    result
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
            calls: crate::call_registry::open(h).await,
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
            d.item(
                crate::route_record::D_ROUTE_ADMISSION,
                &door.admission().item(door.route()),
            );
            d.item(t::D_ROUTE_CALLER, &caller_item(door));
            // Sidebands mirror a primary session. RTC placement on this ABI has no
            // positive remote-application receipt. Both keep their original usage classes.
            if matches!(door, Door::Sideband | Door::Sdp) {
                let names = USAGE_CLASSES.map(|(class, _)| class);
                if let Some(body) =
                    busbar_plugin_abi::vocab::route1::charges_body(door.route(), &names)
                {
                    d.item(t::D_ROUTE_CHARGES, &body);
                }
            }
        }
        for dialect in DIALECTS {
            d.item_text(t::D_DIALECT, dialect);
        }
        d.item_text(t::D_PROVIDER_SCHEMA, PROVIDER_SCHEMA);
        // Where this plane's members sit in its block: every `streams.models` entry is one member,
        // read by core with its member grammar and served on this plane alone (ROOT-TERM-CUT G4).
        // A session dials the member its model names; with no member path no model reaches here.
        d.upstream_path(settings::MEMBER_PATH);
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
        d.item(D_SESSION_CEILING_S, &session_ceiling_item());
        for (class, unit) in USAGE_CLASSES
            .into_iter()
            .chain([(SESSION_FEE_MARKER, p::UNIT_COUNT)])
        {
            // No class states an expected amount: NaN leaves it out of candidate cost recipes.
            let mut body = pod_tail(&[unit, 0], &[]);
            body.extend_from_slice(&f64::NAN.to_le_bytes());
            body.extend_from_slice(class.as_bytes());
            d.item(t::D_USAGE_CLASS, &body);
        }
    }
}

/// `D_SESSION_CEILING_S` (plane 2.0, additive, at most once): the plane's session ceiling, a `U64Rec`
/// of whole seconds. The number is the contract's (`busbar-plugin-abi` `kinds/plane.rs` on the engine
/// line, 0x019C); written here as the route record's tags are, so the plane states it against an
/// engine copy that does not name it yet.
const D_SESSION_CEILING_S: u16 = 0x019C;

/// OUTPUT-GATE's additive PlaneReq flag, as defined by the engine's plane contract.
/// Like D_SESSION_CEILING_S, this names the existing ABI value while the pinned SDK
/// predates its symbolic name. It does not declare output projection support.
const RQ_OUTPUT: u32 = 8;

/// The body of the plane's `D_SESSION_CEILING_S` item: [`crate::config::SESSION_CEILING_SECS`] as
/// one little-endian `u64`.
fn session_ceiling_item() -> [u8; 8] {
    u64::from(crate::config::SESSION_CEILING_SECS).to_le_bytes()
}

/// The words of `door`'s `RouteRec`: route, methods, flags, and the auth word (who may call is the
/// door's `D_ROUTE_CALLER`; the word is 0 except where [`Door::ticket_mask`] states one).
fn route_words(door: Door) -> [u32; 4] {
    [
        door.route(),
        door.methods(),
        door.flags(),
        door.ticket_mask(),
    ]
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
fn refusal_answer(out: &mut impl Writer, arg: &[u8]) -> Result<(), Fail> {
    let (refusal, text) =
        first::<p::RefusalRec>(arg, t::REFUSAL).ok_or_else(|| Fail::refused(refused::R_INVALID))?;
    write_refusal(out, refusal, text)?;
    Ok(())
}

/// Write a decoded core refusal with the dialect's status and error body.
fn write_refusal(out: &mut impl Writer, refusal: p::RefusalRec, text: &[u8]) -> Result<(), Full> {
    let text = std::str::from_utf8(text).unwrap_or_default();
    let status = reply::refusal_status(refusal.status, refusal.code);
    respond_json(
        out,
        status,
        &reply::refusal_render(status, refusal.code, text),
    )
}

/// Render the host's pre-commit walk or media refusal, then finish the request.
fn finish_refused(out: &mut impl Writer, bytes: &[u8]) -> Result<(), Full> {
    if let Some((refusal, text)) = first::<p::RefusalRec>(bytes, t::REFUSAL) {
        write_refusal(out, refusal, text)?;
    } else {
        respond_json(out, reply::CALL_FAILED_STATUS, &reply::call_failed(0))?;
    }
    out.put(t::FINISH, &[])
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
    let record = match reply::ticket_record(locked, entry, minted, target) {
        Ok(record) => record,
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

/// Ask core whether the presenting principal may use this public session member. Minting a
/// ticket and reserving a direct SDP call use the same root grant as the socket walk.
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
    now_s: u64,
) -> Result<(), Full> {
    match first::<p::IssuedRec>(bytes, t::I_ISSUED) {
        Some((issued, credential))
            if issued.status == 0 && issued.check == CHECK && !credential.is_empty() =>
        {
            let expires_at = issued.expires_at_s.min(minted.expires_at);
            if expires_at <= now_s {
                return respond_json(
                    out,
                    reply::MINT_FAILED_STATUS,
                    &reply::mint_failed("issued ticket expired"),
                );
            }
            match std::str::from_utf8(credential) {
                Ok(credential) => respond_json(
                    out,
                    200,
                    &reply::minted_body(credential, expires_at, &minted.session),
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

impl Streaming {
    /// The host's monotonic clock in milliseconds: the broker's age.
    fn now_ms(h: &Host) -> u64 {
        h.mono_ns() / 1_000_000
    }

    fn open_mint(&self, body: &[u8], out: &mut Out<'_>) -> Result<Session, Fail> {
        let locked = admit_lock(Door::Mint, &self.cfg, self.cfg.session.clone())?;
        let request = reply::MintRequest::parse(body)
            .map_err(|reason| Fail::refused_because(refused::R_INVALID, reason))?;
        let entry = self.cfg.session.model.clone();
        let stage = match &entry {
            Some(entry) => {
                ask_entitle(out, entry)?;
                MintStage::Grant
            }
            None => {
                respond_json(
                    out,
                    reply::MINT_FAILED_STATUS,
                    &reply::mint_failed(reply::NO_SESSION_MEMBER_TEXT),
                )?;
                MintStage::Done
            }
        };
        Ok(Session {
            state: State::Mint(Box::new(Mint {
                locked,
                entry,
                ttl_s: request.ttl_s,
                request: (stage == MintStage::Grant).then_some(request),
                target: None,
                status: 0,
                remote: Vec::new(),
                minted: None,
                stage,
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
        if req.flags & RQ_OUTPUT != 0 {
            return Err(Fail::refused_because(
                refused::R_POLICY,
                reply::OUTPUT_GATE_SDP_UNSUPPORTED_TEXT,
            ));
        }
        let subject = subject_of(req.identity);
        let (base, mut grant) = session_base(req.ticket_record.get(), &self.cfg.session)
            .inspect_err(|_| {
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
        let locked = admit_lock(Door::Sdp, &self.cfg, base)?;
        if let Some(grant) = &mut grant {
            restore_ticket_member(grant, req.identity.get())?;
        }
        let offer = std::str::from_utf8(body.get())
            .map_err(|_| Fail::refused_because(refused::R_INVALID, "the SDP offer is not text"))?;
        if req.auth == p::AUTH_PRINCIPAL && grant.is_none() {
            if let Some(member) = self.cfg.session.model.as_deref() {
                // Core has already bounded this body by the configured request limit. It must
                // also fit the u32 body length of the eventual rendezvous record.
                if offer.len() > u32::MAX as usize - std::mem::size_of::<p::RendezvousRec>() {
                    return Err(Full.into());
                }
                ask_entitle(out, member)?;
                let mut held = Vec::new();
                held.try_reserve_exact(offer.len()).map_err(|_| Full)?;
                held.extend_from_slice(offer.as_bytes());
                return Ok(Session {
                    state: State::CallGrant(Some(Box::new(PendingCall {
                        subject,
                        locked,
                        offer: held,
                    }))),
                });
            }
        }
        self.start_call(h, &subject, locked, grant, offer.as_bytes(), out)
    }

    fn start_call(
        &self,
        h: &Host,
        subject: &str,
        locked: SessionConfig,
        grant: Option<reply::ProviderGrant>,
        offer: &[u8],
        out: &mut Out<'_>,
    ) -> Result<Session, Fail> {
        let random = h.random::<16>().map_err(|_| internal())?;
        Self::accept_call(
            &self.calls,
            reply::call_id(&random),
            subject,
            Self::now_ms(h),
            (locked, grant),
            offer,
            out,
        )
    }

    /// Reserve a call and accept its media offer through the output writer.
    fn accept_call(
        calls: &std::sync::Arc<Mutex<Calls>>,
        id: String,
        subject: &str,
        now_ms: u64,
        (locked, grant): (SessionConfig, Option<reply::ProviderGrant>),
        offer: &[u8],
        out: &mut impl Writer,
    ) -> Result<Session, Fail> {
        let recorded = lock(calls).record(&id, subject, now_ms);
        if !recorded {
            return Err(Fail::refused_because(
                refused::R_RATE_LIMITED,
                reply::CALLS_FULL_TEXT,
            ));
        }
        // The session owns the reservation before the fallible rendezvous write.
        let session = Session {
            state: State::Call(Box::new(Call {
                messages: DuplexMessages::default(),
                unit: Unit::open(Door::Sdp, locked.clone()),
                locked,
                grant,
                id,
                calls: std::sync::Arc::clone(calls),
                origin: None,
                answer: None,
                status: 0,
                provider_call: None,
                remote: Vec::new(),
                client_stream: None,
                ended: false,
                told: Told::default(),
            })),
        };
        out.put_pod_tail(
            t::RENDEZVOUS,
            &p::RendezvousRec {
                exchange: CLIENT_EXCHANGE,
                flags: p::RV_ACCEPT,
            },
            offer,
        )?;
        Ok(session)
    }

    fn open_live(
        &self,
        h: &Host,
        door: Door,
        req: &p::PlaneReq<'_>,
        out: &mut Out<'_>,
    ) -> Result<Session, Fail> {
        // Resolve ownership before reading the sideband's session settings.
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
        let (mut locked, member) = match &attach {
            Some(attachment) => (attachment.locked.clone(), attachment.member.as_deref()),
            None => (
                admit_lock(door, &self.cfg, self.cfg.session.clone())?,
                self.cfg.session.model.as_deref(),
            ),
        };
        locked.output_transcription = req.flags & RQ_OUTPUT != 0;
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
        if let Some(model) = member {
            out.put_fact_text(p::W_MODEL, model)?;
        }
        out.put_fact(p::W_STREAM, 1)?;
        Ok(Session {
            state: State::Live(Box::new(Live {
                messages: DuplexMessages::default(),
                drops: crate::ir::seam::Drops::default(),
                door,
                locked,
                unit: None,
                attach,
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
            let granted = first::<p::EntitleAns>(bytes, t::ENTITLE_ANS)
                .is_some_and(|(ans, _)| ans.check == CHECK && ans.granted == 1);
            let request = m.request.take().ok_or_else(internal)?;
            if granted {
                if let Err(reason) = request.validate_session(&m.locked) {
                    m.stage = MintStage::Done;
                    respond_json(
                        out,
                        400,
                        &reply::refusal_render(400, refused::R_INVALID, reason),
                    )?;
                    return Ok(());
                }
                m.stage = MintStage::Upstream;
                out.put_pod(t::FORWARD, &p::Forward { flags: 0, _r: 0 })?;
                if let Some(entry) = &m.entry {
                    out.put_fact_text(p::W_MODEL, entry)?;
                }
            } else {
                m.stage = MintStage::Done;
                let entry = m.entry.as_deref().unwrap_or_default();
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
                answer_issued(out, &minted, bytes, now_s)?;
            }
        } else if from == p::FROM_UPSTREAM && m.stage == MintStage::Upstream {
            if flags & p::P_HEAD != 0 {
                m.status = read_head(bytes).0;
            }
            if flags & p::P_BODY != 0
                && (200..300).contains(&m.status)
                && !append_bounded(&mut m.remote, bytes, CONTROL_BODY_MAX)
            {
                m.failed_provider("provider mint response exceeds available space", out)?;
                return Ok(());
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
                            m.entry.as_deref(),
                            &minted,
                            target,
                            now_s,
                            m.ttl_s,
                        )?;
                        m.minted = Some(minted);
                        m.stage = MintStage::Issue;
                    }
                    Err(reason) if flags & p::P_ERROR == 0 && (200..300).contains(&m.status) => {
                        m.failed_provider(reason, out)?;
                    }
                    Err(reason) => {
                        respond_json(out, reply::MINT_FAILED_STATUS, &reply::mint_failed(reason))?
                    }
                }
            }
        } else if from == p::FROM_CORE && flags & p::P_EXHAUSTED != 0 {
            let reason = match m.stage {
                MintStage::Upstream if (200..300).contains(&m.status) => {
                    "provider mint response was interrupted"
                }
                MintStage::Upstream => "no provider accepted the mint",
                MintStage::FailedProvider(reason) => reason,
                _ => return Ok(()),
            };
            m.stage = MintStage::Done;
            respond_json(out, reply::MINT_FAILED_STATUS, &reply::mint_failed(reason))?;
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
        match from {
            p::FROM_CORE if flags & p::P_ENDING != 0 => {
                Self::finish_call(h, call, core_ending(bytes), out)?;
            }
            p::FROM_CORE if flags & p::P_TIMER != 0 && call.told.accepted => {
                if let Some(secs) = self.cfg.session_max_secs {
                    Self::finish_call(
                        h,
                        call,
                        Some((
                            crate::session_pump::SESSION_CEILING_REASON,
                            Duration::from_secs(u64::from(secs.get())),
                        )),
                        out,
                    )?;
                }
            }
            // No vendor dialect defines a monetary warning event. Core already owns the
            // once-crossing observations; leave the unsettled turn and its usage untouched.
            p::FROM_CORE if flags & p::P_LOW_BALANCE != 0 => {}
            p::FROM_CORE
                if flags & (p::P_RV_FAILED | p::P_EXHAUSTED) != 0
                    || (flags & p::P_ERROR != 0
                        && matches!(exchange, CLIENT_EXCHANGE | RTC_EXCHANGE)) =>
            {
                if call.told.accepted {
                    Self::finish_call(h, call, None, out)?;
                } else {
                    finish_refused(out, bytes)?;
                    call.ended = true;
                }
            }
            p::FROM_CORE
                if flags & p::P_RENDEZVOUS != 0
                    && exchange == CLIENT_EXCHANGE
                    && !call.told.accepted =>
            {
                // Busbar's answer to the browser's offer is held until the provider's call is up.
                let Some(answer) = description(bytes) else {
                    return Self::fail_call(call, 0, out);
                };
                call.answer = Some(crate::cold::owned(answer));
                forward_call(out, call.member(&self.cfg))?;
            }
            p::FROM_CORE
                if flags & p::P_RENDEZVOUS != 0
                    && exchange == RTC_EXCHANGE
                    && !call.told.accepted =>
            {
                // The RTC leg's local offer: placed as busbar's own call to the provider.
                if description(bytes).is_none() {
                    return Self::fail_call(call, 0, out);
                }
                let origin = call.origin.as_ref().ok_or_else(internal)?;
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
                        outbound: if call.grant.is_some() {
                            p::OUTBOUND_NONE
                        } else {
                            p::OUTBOUND_DEFAULT
                        },
                        _r: 0,
                    },
                )?;
                out.put_text(gt::H_METHOD, "POST")?;
                let path = provider_path(
                    &origin.base_path,
                    origin.path.as_deref(),
                    crate::door::CALLS_PATH,
                );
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
            p::FROM_UPSTREAM if exchange == CALL_EXCHANGE && !call.told.accepted => {
                if flags & p::P_HEAD != 0 {
                    let (status, location) = read_head(bytes);
                    call.status = status;
                    call.provider_call = location.and_then(reply::call_id_of);
                }
                if flags & p::P_BODY != 0
                    && sdp_accepted(call.status)
                    && !append_bounded(&mut call.remote, bytes, CONTROL_BODY_MAX)
                {
                    call.remote = Vec::new();
                    return Self::fail_call(call, 0, out);
                }
                if flags & p::P_ERROR != 0 {
                    call.status = 0;
                }
                if flags & (p::P_END | p::P_ERROR) != 0 {
                    self.call_placed(h, call, out)?;
                }
            }
            p::FROM_CLIENT if exchange == CLIENT_EXCHANGE => {
                if flags & (p::P_TEXT | p::P_BINARY) != 0 {
                    if let Some((stream, piece)) = split_stream(bytes) {
                        let Some(frame) = call.messages.caller.receive(stream, flags, piece)?
                        else {
                            return Ok(());
                        };
                        call.client_stream.get_or_insert(stream);
                        let mut writer = PieceWriter::new(
                            out,
                            |o, f| on_exchange(o, RTC_EXCHANGE, stream, f),
                            |o, f| on_exchange(o, CLIENT_EXCHANGE, stream, f),
                        );
                        let ended =
                            each!(&mut call.unit, |u| u.caller_piece_into(&frame, &mut writer));
                        call.messages.caller.recycle(frame);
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
                    if let Some((stream, piece)) = split_stream(bytes) {
                        let Some(frame) = call.messages.provider.receive(stream, flags, piece)?
                        else {
                            return Ok(());
                        };
                        let mut writer = PieceWriter::new(
                            out,
                            |o, f| on_exchange(o, RTC_EXCHANGE, stream, f),
                            |o, f| {
                                on_exchange(o, CLIENT_EXCHANGE, stream, f)?;
                                call.client_stream.get_or_insert(stream);
                                Ok(())
                            },
                        );
                        let ended = each!(&mut call.unit, |u| u
                            .far_end_piece_into(&frame, &mut writer));
                        call.messages.provider.recycle(frame);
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

    /// Settle the call and let core close the transports after any final browser frame.
    fn finish_call(
        h: &Host,
        call: &mut Call,
        reason: Option<(&str, Duration)>,
        out: &mut Out<'_>,
    ) -> Result<(), Fail> {
        if let Some((code, window)) = reason {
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
                window,
                &mut writer
            ));
            writer.result?;
        } else {
            each!(&mut call.unit, |u| u.end_session());
        }
        Self::call_usage(call, out)?;
        call.ended = true;
        out.put(t::FINISH, &[])?;
        Ok(())
    }

    /// Answer a call whose browser response has yet to be committed.
    fn fail_call(call: &mut Call, status: u32, out: &mut Out<'_>) -> Result<(), Fail> {
        respond_json(out, reply::CALL_FAILED_STATUS, &reply::call_failed(status))?;
        out.put(t::FINISH, &[])?;
        call.ended = true;
        Ok(())
    }

    /// The provider's answer to busbar's call is whole: the browser is answered, or told why not.
    fn call_placed(&self, h: &Host, call: &mut Call, out: &mut Out<'_>) -> Result<(), Fail> {
        if call.told.accepted {
            return Ok(());
        }
        if !sdp_accepted(call.status) {
            let status = call.status;
            return Self::fail_call(call, status, out);
        }
        let remote = std::mem::take(&mut call.remote);
        let (Some(answer), Some(remote)) = (call.answer.as_deref(), description(&remote)) else {
            return Self::fail_call(call, 0, out);
        };
        let now_ms = Self::now_ms(h);
        if !lock(&call.calls).activate(&call.id, now_ms) {
            return Self::fail_call(call, 0, out);
        }
        out.put_pod_tail(
            t::RENDEZVOUS,
            &p::RendezvousRec {
                exchange: RTC_EXCHANGE,
                flags: p::RV_REMOTE,
            },
            remote.as_bytes(),
        )?;
        let sideband = match (call.provider_call.take(), call.origin.take()) {
            (Some(call_id), Some(origin)) => {
                let attachment = Attachment {
                    call_id,
                    origin,
                    member: call.member(&self.cfg).map(crate::cold::owned),
                    locked: call.locked.clone(),
                    negotiated_input: each!(&call.unit, |u| u.negotiated_input()),
                };
                lock(&call.calls).named(&call.id, attachment, now_ms)
            }
            _ => false,
        };
        out.put_pod(
            t::RESPOND,
            &p::Respond {
                status: if sideband { 201 } else { 200 },
                flags: 0,
            },
        )?;
        out.put_pair(gt::PAIR, "content-type", reply::SDP_CONTENT_TYPE.as_bytes())?;
        if sideband {
            out.put_pair(
                gt::PAIR,
                "location",
                reply::call_location(&call.id).as_bytes(),
            )?;
        }
        out.put(t::BODY, answer.as_bytes())?;
        out.put(t::END, &[])?;
        self.schedule_session_ceiling(h, out)?;
        let now = Told {
            accepted: true,
            ..Self::call_totals(call)
        };
        usage(out, &mut call.told, now)?;
        call.answer = None;
        Ok(())
    }

    fn call_totals(call: &Call) -> Told {
        Told {
            units: each!(&call.unit, |u| u.units()),
            accepted: call.told.accepted,
            fee_earned: false,
        }
    }

    fn call_usage(call: &mut Call, out: &mut Out<'_>) -> Result<(), Full> {
        let now = Self::call_totals(call);
        usage(out, &mut call.told, now)
    }

    /// Ask core to wake an accepted session at its configured monotonic deadline.
    fn schedule_session_ceiling(&self, h: &Host, out: &mut Out<'_>) -> Result<(), Full> {
        if let Some(secs) = self.cfg.session_max_secs {
            let duration_ns = u64::from(secs.get()).saturating_mul(1_000_000_000);
            out.put_pod(
                t::WAKE_AT,
                &p::WakeAt {
                    mono_ns: h.mono_ns().saturating_add(duration_ns),
                },
            )?;
        }
        Ok(())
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
                if let Some(unit) = live.unit.as_mut() {
                    if let Some((code, window)) = core_ending(bytes) {
                        let mut writer = PieceWriter::new(out, to_far, |o, frame| {
                            to_client_rendered(h, o, frame)
                        });
                        each!(unit, |u| u.close_with_reason_into(
                            code,
                            window,
                            &mut writer
                        ));
                        writer.result?;
                    } else {
                        each!(unit, |u| u.end_session());
                    }
                }
                Self::live_usage(live, out)?;
                live.ended = true;
                // Core owns transport close after the final messages and settlement.
                out.put(t::FINISH, &[])?;
            }
            // Request/token rate limits cannot represent money. Do not settle the turn or
            // duplicate core's audit, metric and export observations on this notice.
            p::FROM_CORE if flags & p::P_LOW_BALANCE != 0 => {}
            p::FROM_CLIENT if message => {
                let Some(frame) = live.messages.caller.receive(0, flags, bytes)? else {
                    return Ok(());
                };
                // The locked session is copied only where no attempt has opened the unit yet.
                if live.unit.is_none() {
                    live.open_unit(live.locked.clone());
                }
                let Some(unit) = live.unit.as_mut() else {
                    return Ok(());
                };
                let mut writer = PieceWriter::new(out, to_far, to_client);
                let ended = each!(unit, |u| u.caller_piece_into(&frame, &mut writer));
                live.messages.caller.recycle(frame);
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
                if !upgrade_accepted(status) {
                    if live.committed {
                        live.ended = true;
                        return finish(out).map_err(Fail::from);
                    }
                    // Before the commit a refusal is this attempt's, not the client's: core dials the
                    // next member or answers P_EXHAUSTED, and nothing reaches the client until then.
                    live.refused_attempt = true;
                    live.messages.replace_provider();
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
                crate::dialect::note_locked(
                    live.door,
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
                self.schedule_session_ceiling(h, out)?;
                Self::live_usage(live, out)?;
            }
            p::FROM_UPSTREAM if message => {
                let Some(frame) = live.messages.provider.receive(0, flags, bytes)? else {
                    return Ok(());
                };
                let Some(unit) = live.unit.as_mut() else {
                    return Ok(());
                };
                let mut writer = PieceWriter::new(out, to_far, to_client);
                let ended = each!(unit, |u| u.far_end_piece_into(&frame, &mut writer));
                live.messages.provider.recycle(frame);
                writer.result?;
                Self::live_usage(live, out)?;
                if ended {
                    live.ended = true;
                    finish(out)?;
                }
            }
            p::FROM_CORE if flags & p::P_TIMER != 0 => {
                if let (Some(secs), Some(unit)) = (self.cfg.session_max_secs, live.unit.as_mut()) {
                    let mut writer =
                        PieceWriter::new(out, to_far, |o, frame| to_client_rendered(h, o, frame));
                    each!(unit, |u| u
                        .close_at_ceiling_into(u64::from(secs.get()), &mut writer));
                    writer.result?;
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
                    finish_refused(out, bytes)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn live_usage(live: &mut Live, out: &mut impl Writer) -> Result<(), Full> {
        let Some(unit) = live.unit.as_ref() else {
            return Ok(());
        };
        let primary = each!(unit, |u| u.owes_session_fee());
        let now = Told {
            units: each!(unit, |u| u.units()),
            accepted: primary && live.accepted,
            // The first accepted upstream upgrade commits this logical session.
            // Subsequent transport state cannot undo an already-earned marker.
            fee_earned: primary && live.committed,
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
        match door {
            Door::Mint => self.open_mint(body.get(), out),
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
        let door = match &s.state {
            State::Live(live) => live.door,
            State::CallGrant(_) | State::Call(_) => Door::Sdp,
            State::Mint(_) => Door::Mint,
        };
        if let State::Live(live) = &s.state {
            if live
                .attach
                .as_ref()
                .is_some_and(|attachment| !attachment.origin.matches(target))
            {
                decline(out, "the member did not place this realtime call")?;
                return Ok(());
            }
        }
        let gated = matches!(&s.state, State::Live(live) if live.locked.output_transcription);
        // An unstated dialect establishes no transcription capability. Both supported
        // dialects supply output transcripts: OpenAI intrinsically, Gemini by the forced
        // setup setting. A provider unable to honor that setup must refuse the session.
        if gated && door.provider() != Some(target.dialect.get()) {
            decline(
                out,
                "the gated voice session requires a far end with output transcription",
            )?;
            return Ok(());
        }
        if decline_foreign(door, target.dialect.get(), out)? {
            return Ok(());
        }
        match &mut s.state {
            State::CallGrant(_) => Err(Fail::refused(refused::R_DENIED)),
            State::Live(live) => {
                let wire = Some(target.model.get()).filter(|m| !m.is_empty());
                let locked = if live.attach.is_some() {
                    live.locked.clone()
                } else {
                    self.cfg.wire_session(live.locked.clone(), wire)
                };
                // The caller socket survives a provider retry. Drop just that provider's partial message.
                live.messages.replace_provider();
                live.open_unit(locked);
                live.accepted = false;
                live.refused_attempt = false;
                let model = wire.or(self.cfg.session.model.as_deref());
                let path = dial_target(
                    target.base_path.get(),
                    static_path(target),
                    live.door,
                    model,
                    live.attach
                        .as_ref()
                        .map(|attachment| attachment.call_id.as_str()),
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
                if let Some(grant) = &call.grant {
                    if grant.expires_at <= h.now_s() || !grant.target.matches(target) {
                        return Err(Fail::refused_because(
                            refused::R_EXPIRED,
                            reply::TICKET_UNREAD_TEXT,
                        ));
                    }
                }
                // A member can fail partway through placement before the browser sees any reply.
                call.messages.replace_provider();
                call.remote.clear();
                call.status = 0;
                call.provider_call = None;
                if call.grant.is_none() {
                    call.locked.model.clone_from(&self.cfg.session.model);
                    call.locked = self
                        .cfg
                        .wire_session(std::mem::take(&mut call.locked), Some(target.model.get()));
                }
                call.origin = Some(reply::MintTarget::from_attempt(target));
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
            State::Mint(m) => {
                // A broken response body can advance the host walk without a final
                // piece. A successful head already means the POST may have minted.
                if m.stage == MintStage::Upstream && (200..300).contains(&m.status) {
                    m.remote = Vec::new();
                    m.stage = MintStage::FailedProvider("provider mint response was interrupted");
                }
                if matches!(m.stage, MintStage::FailedProvider(_)) {
                    decline(out, "the provider mint was already attempted")?;
                    return Ok(());
                }
                if m.stage != MintStage::Upstream {
                    return Err(internal());
                }
                // Resolve each attempt from the mint's original catalog entry.
                m.locked.model.clone_from(&m.entry);
                m.locked = self
                    .cfg
                    .wire_session(std::mem::take(&mut m.locked), Some(target.model.get()));
                m.target = Some(reply::MintTarget::from_attempt(target));
                m.status = 0;
                m.remote.clear();
                out.put_pod(
                    t::UP_CARRIER,
                    &p::UpCarrier {
                        carrier: p::CARRIER_HTTP,
                        outbound: p::OUTBOUND_DEFAULT,
                    },
                )?;
                out.put_text(gt::H_METHOD, "POST")?;
                let path = provider_path(
                    target.base_path.get(),
                    static_path(target),
                    Door::Mint.pattern(),
                );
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
        tracing::dispatcher::with_default(&self.log, || match &mut s.state {
            State::CallGrant(pending) => {
                if from != p::FROM_CORE || exchange != 0 || flags & p::P_ENTITLE == 0 {
                    return Ok(());
                }
                let Some(pending) = pending.take() else {
                    return Ok(());
                };
                let mut records = Records::new(bytes);
                let granted = records
                    .next()
                    .and_then(Result::ok)
                    .filter(|record| record.tag == t::ENTITLE_ANS)
                    .and_then(|record| record.pod_tail::<p::EntitleAns>().ok())
                    .is_some_and(|(answer, tail)| {
                        answer.check == CHECK && answer.granted == 1 && tail.is_empty()
                    })
                    && records.next().is_none();
                if !granted {
                    return Err(Fail::refused_because(
                        refused::R_DENIED,
                        "the key is not granted the session's member",
                    ));
                }
                *s = self.start_call(
                    h,
                    &pending.subject,
                    pending.locked,
                    None,
                    &pending.offer,
                    out,
                )?;
                Ok(())
            }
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
                let result = self.piece_call(h, call, (from, exchange), flags, bytes, out);
                if call.ended || result.is_err() {
                    call.messages = DuplexMessages::default();
                }
                result
            }
            State::Live(live) => {
                // The socket relay has only exchange zero. Other exchanges cannot contribute
                // fragments to either direction of this WebSocket.
                if exchange != 0 && flags & (p::P_TEXT | p::P_BINARY) != 0 {
                    return Ok(());
                }
                let result = self.piece_live(h, live, from, flags, bytes, out);
                if live.ended || result.is_err() {
                    live.messages = DuplexMessages::default();
                }
                result
            }
        })
    }

    fn end(&self, _h: &Host, s: Session, out: &mut Out<'_>) -> Result<(), Fail> {
        tracing::dispatcher::with_default(&self.log, || match s.state {
            State::Mint(_) | State::CallGrant(_) => Ok(()),
            // The session's last word states its totals whole, whatever core was told before.
            State::Live(mut live) => {
                if let Some(unit) = live.unit.as_mut() {
                    each!(unit, |u| u.end_session());
                }
                live.told = Told::default();
                Self::live_usage(&mut live, out).map_err(Fail::from)
            }
            State::Call(mut call) => {
                each!(&mut call.unit, |u| u.end_session());
                usage(out, &mut Told::default(), Self::call_totals(&call)).map_err(Fail::from)
            }
        })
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
        refusal_answer(out, arg.get())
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
            path: None,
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
