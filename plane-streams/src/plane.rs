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
//! class (`D_ROUTE_CALLER`), the SDP door alone declaring media sessions (`D_ROUTE_MEDIA`); the
//! realtime far-end dialects it dials (`D_PROVIDER_PROTOCOL`, the provider words; the telephony caller dialect is never dialled and is not one); the billable classes a
//! session counts in (`D_USAGE_CLASS`) and the `tokens` sum of its token classes (`D_UNIT_SUM`); core's `public_url` position (`D_PUBLIC_URL_PATH`); each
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

use std::time::Duration;

use std::{borrow::Cow, sync::Mutex};

use busbar_plugin_abi::fail::{refused, Fail};
use busbar_plugin_abi::host::{level, Host, HostExt};
use busbar_plugin_abi::need::ChainBytes;
use busbar_plugin_abi::plane::{self as p, tag as t};
use busbar_plugin_abi::plugin::{Describe, Endpoints, Open};
use busbar_plugin_abi::records::{tag as gt, Full, Out, Records, Writer};
use busbar_plugin_abi::types::Bytes;
use busbar_plugin_abi::Plane;

use crate::calls::{Attachment, Calls};
use crate::codec::ir::codec::gemini::GeminiLiveCodec;
use crate::codec::ir::codec::OpenAiRealtimeCodec;
use crate::codec::ir::config::{MaxOutputTokens, SessionConfig};
use crate::codec::ir::media::AudioFormat;
use crate::config::StreamsCfg;
use crate::dialect::output::{Gate, SocketOutput};
use crate::door::{sideband_call_id, Door};
use crate::meta;
use crate::reply;
use crate::session_unit::{Carry, CumulativeUnits, SessionUnit, CLASSES};
use crate::settings;

/// JSON Schema for the settings document, embedded in the describe answer. It still admits the
/// former wrapper (`streams`, `providers`) and a section `media` key, which the reader refuses: the
/// schema is describe surface, so those rows go with ABI wave 2.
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

/// The class key the per-session fee is counted under.
pub const PER_SESSION: &str = meta::CLASS_SESSION;

/// The session-duration unit (`UNIT_MILLISECONDS`): the whole milliseconds a session ran from its far end's
/// acceptance, stated as the running total. It is a class of `USAGE_CLASSES` but not of the turn counters
/// (`session_unit::CLASSES`): a session's time grows without any frame, so the plane measures it on its own
/// clock (`SessionClock`), not per turn.
pub const SESSION_MS: &str = meta::CLASS_SESSION_MS;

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
/// core wrote from the retired D_DIALECT_AUTH rows. The telephony dialect dials no keyed provider
/// and states none.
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
/// attempt in its own vocabulary (`Target.protocol`, `Target.member`, `Target.base_path`, from core's
/// `protocol`, the model and `base_url`/`path`), so the closed empty object admits exactly the
/// projection of a provider that names core's keys alone. Stating it is what makes core build this
/// plane a provider catalog: the configured models it serves resolve only through that catalog.
pub(crate) const PROVIDER_SCHEMA: &str =
    r#"{"type":"object","additionalProperties":false,"properties":{}}"#;

/// The declared classes a present rate card may leave unpriced (`UC_PRICE_OPTIONAL`): each is always
/// counted and costs nothing until an operator writes a rate for it by name. One: the tool-use prompt
/// count Google states beside the prompt (A33A-S, as busbar-plane-llm declares it). Every other
/// class is price-required (no flag, judged at config apply: fail closed), `unitemized_tokens`
/// among them (one rule per class name across planes, as busbar-plane-llm declares it, J3).
pub(crate) const PRICE_OPTIONAL_CLASSES: [&str; 1] = [meta::CLASS_TOOL_USE_PROMPT_TOKENS];

/// `UsageClassRec.flags` of a class this plane states (INTERFACE-MOVE row 10).
pub(crate) fn usage_class_flags(class: &str) -> u32 {
    if PRICE_OPTIONAL_CLASSES.contains(&class) {
        p::UC_PRICE_OPTIONAL
    } else {
        0
    }
}

/// The unit and name of each billable class a session may report.
const USAGE_CLASSES: [(&str, u32); 12] = [
    (meta::CLASS_AUDIO_TOKENS_IN, p::UNIT_COUNT),
    (meta::CLASS_AUDIO_TOKENS_OUT, p::UNIT_COUNT),
    (meta::CLASS_TEXT_TOKENS_IN, p::UNIT_COUNT),
    (meta::CLASS_TEXT_TOKENS_OUT, p::UNIT_COUNT),
    (meta::CLASS_AUDIO_SECONDS_IN, p::UNIT_COUNT),
    (meta::CLASS_TOOL_CALLS, p::UNIT_COUNT),
    (meta::CLASS_IMAGE_TOKENS_IN, p::UNIT_COUNT),
    (meta::CLASS_VIDEO_TOKENS_IN, p::UNIT_COUNT),
    (PER_SESSION, p::UNIT_COUNT),
    (SESSION_MS, p::UNIT_MILLISECONDS),
    (meta::CLASS_TOOL_USE_PROMPT_TOKENS, p::UNIT_COUNT),
    (meta::CLASS_UNITEMIZED_TOKENS, p::UNIT_COUNT),
];

/// The token classes a session reports (each a `UNIT_COUNT` class of [`USAGE_CLASSES`] named in [`TOKENS_SUM`]), in the order the plane
/// declares them: the members of the one unit sum this plane declares.
const TOKEN_CLASSES: [&str; 6] = [
    meta::CLASS_AUDIO_TOKENS_IN,
    meta::CLASS_AUDIO_TOKENS_OUT,
    meta::CLASS_TEXT_TOKENS_IN,
    meta::CLASS_TEXT_TOKENS_OUT,
    meta::CLASS_IMAGE_TOKENS_IN,
    meta::CLASS_VIDEO_TOKENS_IN,
];

/// The one unit sum this plane declares (D_UNIT_SUM): the count of its six token classes together, a
/// unit in the same list as the classes, priced, limited and budgeted under this name.
const TOKENS_SUM: &str = "tokens";

/// The body of the `D_UNIT_SUM` item: [`TOKENS_SUM`] over exactly [`TOKEN_CLASSES`].
fn tokens_sum_item() -> Vec<u8> {
    busbar_plugin_abi::unit_sum::body(TOKENS_SUM, &TOKEN_CLASSES)
        .expect("each text fits one length byte")
}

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

    /// Close with core's `code`; a draining `window` is rendered to the caller. A protocol bridge
    /// states the window in whole seconds.
    fn close_with_reason_into(&mut self, code: &str, window: Duration, to: &mut dyn Carry) {
        match self {
            Unit::Translated(b) => b.close_with_reason_into(code, window.as_secs(), to),
            Unit::Realtime(u) => u.close_with_reason_into(code, window, to),
            Unit::Gemini(u) => u.close_with_reason_into(code, window, to),
        }
    }

    /// Relay one whole far-end message; `true` when it ends the session.
    fn far_end_piece_into(&mut self, bytes: &[u8], to: &mut dyn Carry) -> bool {
        match self {
            Unit::Translated(b) => {
                b.far_end_piece_into(bytes, to);
                b.closed()
            }
            Unit::Realtime(u) => u.far_end_piece_into(bytes, to),
            Unit::Gemini(u) => u.far_end_piece_into(bytes, to),
        }
    }

    /// The input format the browser's call negotiated, for a sideband to follow (a protocol bridge
    /// negotiates none).
    fn negotiated_input(&self) -> Option<std::sync::Arc<crate::calls::CallInputFormat>> {
        match self {
            Unit::Translated(_) => None,
            Unit::Realtime(u) => u.negotiated_input(),
            Unit::Gemini(u) => u.negotiated_input(),
        }
    }

    fn follow_call_input(&mut self, input: &std::sync::Arc<crate::calls::CallInputFormat>) {
        match self {
            Unit::Translated(_) => {}
            Unit::Realtime(u) => u.follow_call_input(input),
            Unit::Gemini(u) => u.follow_call_input(input),
        }
    }
}

fn deadline(now: u64, seconds: u32) -> u64 {
    now.saturating_add(u64::from(seconds) * 1_000_000_000)
}

/// The period of a live session's checkpoint wake, in seconds. Core checks a session's budgets when an
/// answer states its usage, and a quiet session (no frame, no turn) states none on its own, so without a
/// regular wake its growing `session_ms` would go unstated until it ends. Waking every 10 s states the
/// running duration that often, which bounds how far a session can run past a time budget that has
/// dried to about one period. A shorter period wakes every held session more often for little gain.
const CHECKPOINT_SECS: u32 = 10;

/// Ask core for the session's next wake: the earliest of the bridge's configure timer, the wall-clock
/// ceiling and the next checkpoint. An ended session asks for none.
fn arm(live: &Live, out: &mut impl Writer) -> Result<(), Full> {
    if live.ended {
        return Ok(());
    }
    if let Some(mono_ns) = live
        .configure_at
        .into_iter()
        .chain(live.ceiling_at)
        .chain(live.checkpoint_at)
        .min()
    {
        out.put_pod(t::WAKE_AT, &p::WakeAt { mono_ns })?;
    }
    Ok(())
}

/// The next checkpoint, a period from `now_ns`: only for a live session the far end accepted that owes
/// the session fee. A sideband's time is its call's (`SessionUnit::owes_session_fee`), and an ended
/// session keeps none, so no wake outlives the session.
fn schedule_checkpoint(live: &mut Live, now_ns: u64) {
    let owes = live
        .unit
        .as_ref()
        .is_some_and(|unit| each!(unit, |u| u.owes_session_fee()));
    live.checkpoint_at =
        (!live.ended && live.accepted && owes).then(|| deadline(now_ns, CHECKPOINT_SECS));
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
    output: Option<Box<SocketOutput>>,
    configure_at: Option<u64>,
    ceiling_at: Option<u64>,
    entry: String,
    messages: DuplexMessages,
    drops: crate::ir::seam::Drops,
    door: Door,
    far: Door,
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
    /// How long the session has run since its far end accepted it.
    clock: SessionClock,
    /// When the next checkpoint is due (`CHECKPOINT_SECS` after the last): only while a session that owes
    /// the session fee is live.
    checkpoint_at: Option<u64>,
}

impl Live {
    fn open_unit(&mut self, locked: SessionConfig) {
        let mut unit = Unit::open(self.door, locked);
        if let Some(input) = self
            .attach
            .as_ref()
            .and_then(|attachment| attachment.negotiated_input.as_ref())
        {
            unit.follow_call_input(input);
        }
        self.unit = Some(unit);
    }
}

/// The SDP door's call: busbar terminates the browser's media and places its own call.
struct Call {
    entry: String,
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
    /// The provider call's response status and `Location`-named call id.
    status: u32,
    provider_call: Option<String>,
    /// The provider's answer description, as it arrives.
    remote: Vec<u8>,
    /// The browser's leg and the provider's, as core's STREAM_KIND heads named their streams.
    client: Leg,
    far: Leg,
    /// The browser has its answer (core's RV_ACCEPT description, sent as soon as it arrived):
    /// from then on the call ends in-session, never with a second response.
    answered: bool,
    /// The deferred FORWARD was stated (in the wake after the browser's answer, never beside it).
    forwarded: bool,
    ended: bool,
    /// The usage core was last told, including whether the provider accepted the call (the fee).
    told: Told,
    /// How long the call has run since the provider accepted it.
    clock: SessionClock,
    /// When the configured wall-clock ceiling (`session_max_secs`) ends the call; none unless set.
    ceiling_at: Option<u64>,
    /// When the next checkpoint is due (`CHECKPOINT_SECS` after the last), from the provider's
    /// acceptance while the call is live: a quiet call's growing `session_ms` is stated that often.
    checkpoint_at: Option<u64>,
}

impl Call {
    /// Ask core for the call's next wake: the earlier of its ceiling and its next checkpoint (core
    /// holds one wake per session and clears it once it fires). An ended call asks for none.
    fn arm(&self, out: &mut impl Writer) -> Result<(), Full> {
        if self.ended {
            return Ok(());
        }
        if let Some(mono_ns) = self.ceiling_at.into_iter().chain(self.checkpoint_at).min() {
            out.put_pod(t::WAKE_AT, &p::WakeAt { mono_ns })?;
        }
        Ok(())
    }

    /// The selected catalog entry this call states as its member.
    fn member(&self) -> Option<&str> {
        Some(self.entry.as_str())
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

/// A session's duration on the host's monotonic clock (`Host::mono_ns`, the reading core hands each
/// entry): from the far end's acceptance to the latest reading, in whole milliseconds. The figure only
/// grows: a measurement below the one already taken keeps the earlier one, so the running total core
/// is told never decreases.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct SessionClock {
    /// The reading at which the far end accepted the session; none before it.
    accepted_at: Option<u64>,
    /// The latest reading this session was handed.
    read_ns: u64,
    /// The duration last measured, in whole milliseconds.
    ms: u64,
}

impl SessionClock {
    /// Take this entry's reading.
    fn read(&mut self, now_ns: u64) {
        self.read_ns = now_ns;
    }

    /// The far end accepted the session at the latest reading (the first acceptance counts).
    fn accept(&mut self) {
        self.accepted_at.get_or_insert(self.read_ns);
    }

    /// Measure the duration at the latest reading: 0 before the far end accepted, and never less than
    /// the last measurement.
    fn measure(&mut self) -> u64 {
        if let Some(at) = self.accepted_at {
            self.ms = self.ms.max(self.read_ns.saturating_sub(at) / 1_000_000);
        }
        self.ms
    }

    /// The session's last measurement, at its `end`. A session that already `ended` at a piece (the
    /// caller's close, the far end's, a failure, its ceiling) was read at that piece: core's reading for
    /// `end` comes after the far end was let go and the unit booked, time the caller never had, so it is
    /// not taken. A session still live ends at `now_ns`.
    fn last(&mut self, now_ns: u64, ended: bool) {
        if !ended {
            self.read(now_ns);
        }
        self.measure();
    }
}

/// The pieces a session's duration is measured on: core's timer and every way a session ends. An
/// ordinary frame is not one (measuring there would restate every total on every frame); the duration
/// also rides along whenever another total moves ([`Streaming::live_usage`]).
const MEASURED_ON: u32 =
    p::P_TIMER | p::P_ENDING | p::P_END | p::P_ERROR | p::P_CLIENT_GONE | p::P_EXHAUSTED;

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
    entry: String,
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
    selection: crate::selection::Selection,
    calls: std::sync::Arc<Mutex<Calls>>,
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

/// Resolve the public member that core retained with an already-issued ticket. A nonempty
/// ticket record and its identity prefix are delivered together after core's verification.
/// The SDP door names a ticket's member by its recorded `entry` (or its locked wire model); this
/// recovery from the verified scope claim is kept for the ticket fixtures that exercise it.
#[cfg_attr(not(test), allow(dead_code))]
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
        out.put_fact_text(p::W_MEMBER, member)?;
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

/// At most this many distinct (dialect, reason) pairs are remembered for the unread-usage WARN; both
/// sets are closed and far smaller, so the bound only keeps the set finite.
const UNREAD_WARN_KEYS: usize = 64;

/// The session's one USAGE_UNREAD record (INTERFACE-MOVE row 11: THE one form of "this usage could
/// not be read"; it replaces the interim `usage.unread` audit row), and its log line: WARN the first
/// time this process sees the (dialect, reason) pair, debug after, so a provider format change across
/// many sessions writes one WARN line per pair. A report present but not readable (`decode`) is
/// UR_UNREADABLE on the wire; a session cut before its report came (`truncated`) is UR_TRUNCATED; the
/// dialect stays in the log only.
fn unread_usage(out: &mut impl Writer, mark: crate::session_unit::UsageUnread) -> Result<(), Full> {
    let (dialect, reason) = (mark.dialect, mark.reason);
    if unread_warn_fresh(dialect, reason) {
        tracing::warn!(
            dialect,
            reason,
            "a far-end usage report could not be read or never came; nothing is stated for it \
             (never an estimate), the session states USAGE_UNREAD; later cases of this dialect \
             and reason log at debug"
        );
    } else {
        tracing::debug!(
            dialect,
            reason,
            "a far-end usage report could not be read or never came"
        );
    }
    // A session cut before its report came is UR_TRUNCATED (the CUT RULE); every other reason the
    // readers mark is UR_UNREADABLE.
    let wire = if reason == crate::codec::ir::codec::UNREAD_TRUNCATED {
        p::UR_TRUNCATED
    } else {
        p::UR_UNREADABLE
    };
    out.put(t::USAGE_UNREAD, &[wire])
}

/// Whether the unread-usage pair is the first this process saw. Memory only: one short list of
/// `&'static` pairs behind a lock, no store, no wait.
fn unread_warn_fresh(dialect: &'static str, reason: &'static str) -> bool {
    use std::sync::OnceLock;
    static SEEN: OnceLock<Mutex<Vec<(&'static str, &'static str)>>> = OnceLock::new();
    let mut seen = SEEN
        .get_or_init(|| Mutex::new(Vec::new()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if seen.len() >= UNREAD_WARN_KEYS || seen.contains(&(dialect, reason)) {
        return false;
    }
    seen.push((dialect, reason));
    true
}

/// What a session last told core of its usage: its units by class and source, and whether it owes the fee.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Told {
    units: CumulativeUnits,
    accepted: bool,
    /// The session's duration in whole milliseconds ([`SESSION_MS`]), 0 = none stated.
    session_ms: u64,
}

/// Core keeps the last amount for each (class, source) pair. Whenever the session's totals
/// change, restate all nonzero subtotals. The accepted session's fee is one unit; the session's
/// duration ([`SESSION_MS`]) is its running total in milliseconds, stated once it is above 0.
fn usage(out: &mut impl Writer, told: &mut Told, now: Told) -> Result<(), Full> {
    if *told == now {
        return Ok(());
    }
    let Told {
        units,
        accepted,
        session_ms,
    } = now;
    for (index, amount) in units.reported_counts() {
        let Some(class) = usize::try_from(index).ok().and_then(|i| CLASSES.get(i)) else {
            continue;
        };
        // INTERFACE-MOVE row 20: usage the plane read is SRC_REPORTED, its one source; usage it could
        // not read is never floored or estimated, it is marked with USAGE_UNREAD below.
        out.put_pod_tail(
            t::USAGE,
            &p::UsageRec {
                amount,
                scale: 0,
                source: p::SRC_REPORTED,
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
    if session_ms != 0 {
        out.put_pod_tail(
            t::USAGE,
            &p::UsageRec {
                amount: session_ms,
                scale: 0,
                source: p::SRC_REPORTED,
            },
            SESSION_MS.as_bytes(),
        )?;
    }
    // MONEY, owner rule UNREADABLE USAGE (INTERFACE-MOVE rows 11, 20): the session's first unreadable
    // report is marked once, with USAGE_UNREAD in the answer that first sees it.
    if let (None, Some(mark)) = (told.units.unread, units.unread) {
        unread_usage(out, mark)?;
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
        Ok(Self {
            log: crate::log_bridge::LogBridge::dispatch(h),
            cfg: read.cfg,
            selection: read.selection,
            calls: crate::call_registry::open(h).await,
        })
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
        // The doors whose units issue a credential (the mint door's ticket): stated, so core judges the caller
        // and reserves the ticket-quota place before money and before the provider is dialled.
        for door in Door::ALL {
            if door.issues() {
                p::route_issues(d, door.route());
            }
        }
        // Media sessions are a declared capability of the SDP door alone: one accepted offer per
        // session, and a dialled leg that opens by `mirror` only and takes the provider's answer.
        d.item_pod_nested(t::D_ROUTE_MEDIA, &route_media_item(), |_| Ok(()));
        for dialect in DIALECTS {
            d.item_text(t::D_PROVIDER_PROTOCOL, dialect);
        }
        d.item_text(t::D_PROVIDER_SCHEMA, PROVIDER_SCHEMA);
        // Where this plane's members sit in its block: every `streams.models` entry is one member,
        // read by core with its member grammar and served on this plane alone (ROOT-TERM-CUT G4).
        // A session dials the member its model names; with no member path no model reaches here.
        d.upstream_path(settings::MEMBER_PATH);
        // The words core publishes its series under and names its members by. No member-set path: no member
        // set sits in the `streams:` block.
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
            // No class states an expected amount: NaN leaves it out of candidate cost recipes. The
            // UsageClassRec flags word (INTERFACE-MOVE row 10) is 0 for every class but the
            // price-optional ones (`PRICE_OPTIONAL_CLASSES`): a lane whose rate card leaves a
            // price-required class unpriced is refused at config apply (fail closed).
            let mut body = pod_tail(&[unit, usage_class_flags(class)], &[]);
            body.extend_from_slice(&f64::NAN.to_le_bytes());
            body.extend_from_slice(class.as_bytes());
            d.item(t::D_USAGE_CLASS, &body);
        }
        d.item(t::D_UNIT_SUM, &tokens_sum_item());
        for name in HEAD_READ {
            p::head_read(d, name);
        }
        for name in UPSTREAM_CARRIERS {
            p::upstream_carrier(d, name);
        }
    }
}

/// The client head fields this plane reads (D_HEAD_READ): none. No door reads a request head field: a media
/// session is opened from the body and the route, the signature of a telephony door is verified by core's
/// binding, and the plane writes its own upstream head (`content-type`, the credential core seals). A plane
/// that states none is lent no client head field (fail closed), which is exactly what this plane needs.
pub const HEAD_READ: &[&str] = &[];

/// The head fields this plane's upstream protocols carry a credential in (D_UPSTREAM_CARRIER): Gemini Live's
/// `x-goog-api-key` (the `header` of its PROTOCOL_AUTH binding; OpenAI Realtime presents `authorization`, core's
/// own carrier). Core adds them to its declared carrier set: never lent, never labelled, never seen by a hook.
pub const UPSTREAM_CARRIERS: &[&str] = &["x-goog-api-key"];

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

/// The plane's one `D_ROUTE_MEDIA` item: the SDP door opens media sessions, states RV_ACCEPT at most
/// once per session (the browser's offer, on the client exchange), and its dialled leg opens by
/// `mirror` only (MS_MIRROR_ONLY) and takes the provider's answer as RV_REMOTE (MS_REMOTE).
fn route_media_item() -> p::RouteMediaRec {
    p::RouteMediaRec {
        route: Door::Sdp.route(),
        accepts: 1,
        flags: p::MS_REMOTE | p::MS_MIRROR_ONLY,
        _r: 0,
    }
}

/// What the core-written head of a rendezvous stream states: the stream id (the 8-byte LE prefix every
/// piece of the stream carries) and its STREAM_KIND (`SK_MEDIA` or `SK_CHANNEL`), read from the first
/// record after the id and nowhere else (the transport's own pairs after it are not read). A head
/// whose first record is not STREAM_KIND states no kind.
/// Answered as (stream, kind, line): `line` is the stream's index in the opening's order.
fn stream_kind(bytes: &[u8]) -> Option<(u64, u32, u32)> {
    let (stream, records) = split_stream(bytes)?;
    let rec = Records::new(records).next()?.ok()?;
    if rec.tag != t::STREAM_KIND {
        return None;
    }
    let (kind, _word) = rec.pod_tail::<p::StreamKindRec>().ok()?;
    Some((stream, kind.kind, kind.line))
}

/// The most events held for a leg whose channel has not been named yet; later ones are dropped.
const HELD_EVENTS: usize = 8;

/// The most media lines, and the most event channels, a leg's heads may name; later ones are not
/// relayed.
const MEDIA_LINES_MAX: usize = 16;

/// One leg of an SDP call's media session, as core's STREAM_KIND heads named its streams.
#[derive(Debug, Default)]
struct Leg {
    /// The leg's event channels, (STREAM_KIND line, stream), in the order their heads arrived, at
    /// most [`MEDIA_LINES_MAX`]. The dialled leg mirrors the browser's, so a channel's events reach
    /// the other leg's channel of the same line (the mirrored channel identity).
    channels: Vec<(u32, u64)>,
    /// Its media lines, (STREAM_KIND line, stream), at most [`MEDIA_LINES_MAX`].
    media: Vec<(u32, u64)>,
    /// Events bound for this leg's channel of a line not named yet, (line, frame), oldest first, at
    /// most [`HELD_EVENTS`].
    held: Vec<(u32, Vec<u8>)>,
}

impl Leg {
    /// Take one stream head of this leg (on `exchange`): a channel sends the events held for its line.
    fn head(&mut self, out: &mut Out<'_>, exchange: u32, bytes: &[u8]) -> Result<(), Full> {
        let Some((stream, kind, line)) = stream_kind(bytes) else {
            return Ok(());
        };
        let named = |lines: &[(u32, u64)]| lines.iter().any(|&(l, s)| l == line || s == stream);
        if named(&self.channels) || named(&self.media) {
            return Ok(());
        }
        if kind == p::SK_CHANNEL && self.channels.len() < MEDIA_LINES_MAX {
            self.channels.push((line, stream));
            let held = std::mem::take(&mut self.held);
            for (for_line, frame) in held {
                if for_line == line {
                    on_exchange(out, exchange, stream, &frame)?;
                } else {
                    self.held.push((for_line, frame));
                }
            }
        } else if kind == p::SK_MEDIA && self.media.len() < MEDIA_LINES_MAX {
            self.media.push((line, stream));
        }
        Ok(())
    }

    /// The STREAM_KIND line of `stream` when it is one of this leg's named event channels.
    fn channel_line(&self, stream: u64) -> Option<u32> {
        self.channels
            .iter()
            .find(|&&(_, s)| s == stream)
            .map(|&(line, _)| line)
    }

    /// The leg's first named event channel (where a final notice to it goes).
    fn first_channel(&self) -> Option<u64> {
        self.channels.first().map(|&(_, stream)| stream)
    }

    /// One event for this leg's channel of `line` (on `exchange`): sent on it, or held until its
    /// head arrives. Never sent on a stream the leg did not name a channel.
    fn event(
        &mut self,
        out: &mut Out<'_>,
        exchange: u32,
        line: u32,
        frame: &[u8],
    ) -> Result<(), Full> {
        match self.channels.iter().find(|&&(l, _)| l == line) {
            Some(&(_, stream)) => on_exchange(out, exchange, stream, frame),
            None => {
                if self.held.len() < HELD_EVENTS {
                    self.held.push((line, frame.to_vec()));
                }
                Ok(())
            }
        }
    }

    /// The far end is dialled anew: its streams are named again; events held for it stay held.
    fn redial(&mut self) {
        self.channels.clear();
        self.media.clear();
    }
}

/// A piece of `from` (its stream id, then the frame): when the stream is one of `from`'s media lines,
/// the frame is relayed to `to`'s media stream of the same line on `exchange` (MSG_BINARY or
/// MSG_TEXT and MSG_FIN as the piece said) or, when `to` has not named that line, dropped; then
/// `true`. Any other stream: `false`, nothing written.
fn relay_media(
    out: &mut Out<'_>,
    from: &Leg,
    to: &Leg,
    exchange: u32,
    flags: u32,
    bytes: &[u8],
) -> Result<bool, Full> {
    let Some((stream, frame)) = split_stream(bytes) else {
        return Ok(false);
    };
    let Some(&(line, _)) = from.media.iter().find(|&&(_, s)| s == stream) else {
        return Ok(false);
    };
    let peer = to.media.iter().find(|&&(l, _)| l == line).map(|&(_, s)| s);
    if let (Some(peer), false) = (peer, frame.is_empty()) {
        let mut msg = if flags & p::P_BINARY != 0 {
            p::MSG_BINARY
        } else {
            p::MSG_TEXT
        };
        if flags & p::P_FIN != 0 {
            msg |= p::MSG_FIN;
        }
        out.put_pod_tail(
            t::EX_MSG,
            &p::ExMsg {
                exchange,
                flags: msg,
                stream: peer,
            },
            frame,
        )?;
    }
    Ok(true)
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
    write_refusal(door, out, refusal, text)?;
    Ok(())
}

/// Write a decoded core refusal with the dialect's status and error body.
fn write_refusal(
    door: Option<Door>,
    out: &mut impl Writer,
    refusal: p::RefusalRec,
    text: &[u8],
) -> Result<(), Full> {
    let text = std::str::from_utf8(text).unwrap_or_default();
    let status = reply::refusal_status(refusal.status, refusal.code);
    respond_json(
        out,
        status,
        &crate::dialect::refusal(door, status, refusal.code, text),
    )
}

/// Render the host's pre-commit walk or media refusal, then finish the request.
fn finish_refused(door: Option<Door>, out: &mut impl Writer, bytes: &[u8]) -> Result<(), Full> {
    if let Some((refusal, text)) = first::<p::RefusalRec>(bytes, t::REFUSAL) {
        write_refusal(door, out, refusal, text)?;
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
    let record = match reply::ticket_record(entry, locked, entry, minted, target) {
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

fn granted(bytes: &[u8]) -> bool {
    first::<p::EntitleAns>(bytes, t::ENTITLE_ANS)
        .is_some_and(|(ans, _)| ans.check == CHECK && ans.granted == 1)
}

impl Streaming {
    /// The host's monotonic clock in milliseconds: the broker's age.
    fn now_ms(h: &Host) -> u64 {
        h.mono_ns() / 1_000_000
    }

    /// The lock a selected catalog entry opens with on `door`: the section's session, the entry's
    /// wire model and the door's voice, admitted (and validated) for the door.
    fn selected_lock(&self, door: Door, entry: &str) -> Result<SessionConfig, Fail> {
        let mut base = self.cfg.session.clone();
        base.model = Some(crate::cold::owned(self.selection.wire_name(entry)));
        if let Some(voice) = self.selection.voice(door) {
            base.voice = Some(crate::cold::owned(voice).into());
        }
        admit_lock(door, &self.cfg, base)
    }

    fn open_mint(&self, body: &[u8], out: &mut Out<'_>) -> Result<Session, Fail> {
        let invalid = |reason| Fail::refused_because(refused::R_INVALID, reason);
        let mut ask = reply::MintAsk::read(body).map_err(invalid)?;
        let model = ask.take_model().map_err(invalid)?;
        let request = ask.request().map_err(invalid)?;
        let entry = self.selection.requested(Door::Mint, model.as_deref())?;
        let locked = self.selected_lock(Door::Mint, entry)?;
        // Nothing is dialled or issued until the caller's grant has been checked; the body's
        // session constraints are judged after that grant.
        ask_entitle(out, entry)?;
        Ok(Session {
            state: State::Mint(Box::new(Mint {
                locked,
                entry: crate::cold::owned(entry),
                ttl_s: request.ttl_s,
                request: Some(request),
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
                (
                    crate::cold::owned(entry),
                    admit_lock(Door::Sdp, &self.cfg, base)?,
                )
            }
            // No ticket record: a key holder's own call. A ticket is known by its record alone
            // (`PlaneReq.ticket_record`, never the caller class): the mint door issues every
            // credential with a non-empty IR_RECORD, so a ticket core admitted always arrives
            // with one, and an unreadable one was refused by `session_base` above.
            None => {
                let model = crate::selection::query_model(req.query.get())?;
                let entry = self.selection.requested(Door::Sdp, model.as_deref())?;
                (
                    crate::cold::owned(entry),
                    self.selected_lock(Door::Sdp, entry)?,
                )
            }
        };
        locked.output_transcription = req.flags & p::RQ_OUTPUT != 0;
        let offer = std::str::from_utf8(body.get())
            .map_err(|_| Fail::refused_because(refused::R_INVALID, "the SDP offer is not text"))?;
        if grant.is_none() {
            // The key holder's grant for the selected member is checked before any call capacity
            // is reserved or media peer opened. Core has already bounded this body by the
            // configured request limit; it must also fit the u32 body length of the eventual
            // rendezvous record.
            if offer.len() > u32::MAX as usize - std::mem::size_of::<p::RendezvousRec>() {
                return Err(Full.into());
            }
            ask_entitle(out, &entry)?;
            let mut held = Vec::new();
            held.try_reserve_exact(offer.len()).map_err(|_| Full)?;
            held.extend_from_slice(offer.as_bytes());
            return Ok(Session {
                state: State::CallGrant(Some(Box::new(PendingCall {
                    subject,
                    entry,
                    locked,
                    offer: held,
                }))),
            });
        }
        self.start_call(h, &subject, entry, locked, grant, offer.as_bytes(), out)
    }

    #[allow(clippy::too_many_arguments)]
    fn start_call(
        &self,
        h: &Host,
        subject: &str,
        entry: String,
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
            (entry, locked, grant),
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
        (entry, locked, grant): (String, SessionConfig, Option<reply::ProviderGrant>),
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
        // The walk's member, stated beside the accept (MEDIA-ANSWER-FIRST): kept before the session takes the entry.
        let member = entry.clone();
        // The session owns the reservation before the fallible rendezvous write.
        let session = Session {
            state: State::Call(Box::new(Call {
                entry,
                messages: DuplexMessages::default(),
                unit: Unit::open(Door::Sdp, locked.clone()),
                locked,
                grant,
                id,
                calls: std::sync::Arc::clone(calls),
                origin: None,
                status: 0,
                provider_call: None,
                remote: Vec::new(),
                client: Leg::default(),
                far: Leg::default(),
                answered: false,
                forwarded: false,
                ended: false,
                told: Told::default(),
                clock: SessionClock::default(),
                ceiling_at: None,
                checkpoint_at: None,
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
        // MEDIA-ANSWER-FIRST (INTERFACE-MOVE row 25): the walk the call forwards after its answer is
        // stated once, right after the one RV_ACCEPT of this answer, so core admits it (grant, money,
        // an issued ticket's member) with the request; a ticketed call with no W_MEMBER here is refused.
        // The one want is W_MEMBER = the entry; the deferred FORWARD (`forward_call`, `Call::member`)
        // restates exactly this walk, nothing more.
        out.put_fact_text(p::W_MEMBER, &member)?;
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
        let model = if door == Door::Realtime {
            crate::selection::query_model(req.query.get())?
        } else {
            None
        };
        // A sideband inherits the accepted call's member and session policy.
        let (mut locked, entry) = match &attach {
            Some(attachment) => {
                let entry = attachment
                    .member
                    .clone()
                    .ok_or_else(|| Fail::refused(refused::R_NOT_FOUND))?;
                (attachment.locked.clone(), entry)
            }
            None => {
                let entry = self.selection.requested(door, model.as_deref())?;
                (self.selected_lock(door, entry)?, crate::cold::owned(entry))
            }
        };
        locked.output_transcription = req.flags & p::RQ_OUTPUT != 0;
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
        out.put_fact_text(p::W_MEMBER, &entry)?;
        out.put_fact(p::W_STREAM, 1)?;
        Ok(Session {
            state: State::Live(Box::new(Live {
                output: locked
                    .output_transcription
                    .then(|| Box::new(SocketOutput::new(door))),
                configure_at: None,
                ceiling_at: None,
                entry,
                messages: DuplexMessages::default(),
                drops: crate::ir::seam::Drops::default(),
                door,
                far: door,
                locked,
                unit: None,
                attach,
                accepted: false,
                committed: false,
                refused_attempt: false,
                ended: false,
                told: Told::default(),
                clock: SessionClock::default(),
                checkpoint_at: None,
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
            let request = m.request.take().ok_or_else(internal)?;
            if granted(bytes) {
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
                out.put_fact_text(p::W_MEMBER, &m.entry)?;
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
                            Some(&m.entry),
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
        call.clock.read(h.mono_ns());
        if flags & MEASURED_ON != 0 {
            call.clock.measure();
        }
        match from {
            p::FROM_CORE if flags & p::P_ENDING != 0 => {
                Self::finish_call(h, call, core_ending(bytes), out)?;
            }
            // The wake asked beside the browser's answer: the deferred FORWARD, alone, once.
            p::FROM_CORE if flags & p::P_TIMER != 0 && call.answered && !call.forwarded => {
                call.forwarded = true;
                forward_call(out, call.member())?;
            }
            p::FROM_CORE if flags & p::P_TIMER != 0 && call.told.accepted => {
                // The wake is the ceiling's unless it is a due checkpoint short of the ceiling
                // (core fires only the wake the call asked for, the earlier of the two).
                let now = h.mono_ns();
                let ceiling_due = call.ceiling_at.is_some_and(|at| at <= now);
                let checkpoint_due = call.checkpoint_at.is_some_and(|at| at <= now);
                if let Some(secs) = self
                    .cfg
                    .session_max_secs
                    .filter(|_| ceiling_due || !checkpoint_due)
                {
                    Self::finish_call(
                        h,
                        call,
                        Some((
                            crate::session_pump::SESSION_CEILING_REASON,
                            Duration::from_secs(u64::from(secs.get())),
                        )),
                        out,
                    )?;
                } else {
                    // A checkpoint: the call's duration grew, measured on this timer.
                    Self::call_checkpoint(call, now, out)?;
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
                // Once the browser has its answer the session ends in-session: no second response.
                if call.told.accepted || call.answered {
                    Self::finish_call(h, call, None, out)?;
                } else {
                    finish_refused(Some(Door::Sdp), out, bytes)?;
                    call.ended = true;
                }
            }
            p::FROM_CORE
                if flags & p::P_RENDEZVOUS != 0
                    && exchange == CLIENT_EXCHANGE
                    && !call.told.accepted =>
            {
                // The browser is answered at once: core dials the mirrored leg only once the
                // browser's lines settle, and it opens them only with this answer in hand. The
                // session stays held; busbar's own call is placed after it.
                let Some(answer) = description(bytes) else {
                    return Self::fail_call(call, 0, out);
                };
                Self::answer_browser(call, out, answer)?;
                // The one deferred FORWARD never rides beside a to-client record (IF `piece`,
                // MEDIA-ANSWER-FIRST: FAULT, the call refused 502): core is asked to wake the
                // session now, and the FORWARD is stated alone in that FROM_CORE P_TIMER answer.
                if !call.forwarded {
                    out.put_pod(
                        t::WAKE_AT,
                        &p::WakeAt {
                            mono_ns: h.mono_ns(),
                        },
                    )?;
                }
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
                if flags & p::P_HEAD != 0 {
                    // Core names each stream once, before its first message (STREAM_KIND).
                    call.client.head(out, CLIENT_EXCHANGE, bytes)?;
                } else if flags & (p::P_TEXT | p::P_BINARY) != 0 {
                    // Only a named channel carries session events (to the other leg's channel of
                    // the same line); a media line's frame is relayed to the other leg's same line,
                    // never read (or reassembled) as one.
                    let event =
                        if relay_media(out, &call.client, &call.far, RTC_EXCHANGE, flags, bytes)? {
                            None
                        } else {
                            split_stream(bytes).and_then(|(stream, piece)| {
                                let line = call.client.channel_line(stream)?;
                                Some((stream, line, piece))
                            })
                        };
                    if let Some((stream, line, piece)) = event {
                        let Some(frame) = call.messages.caller.receive(stream, flags, piece)?
                        else {
                            return Ok(());
                        };
                        let far = &mut call.far;
                        let mut writer = PieceWriter::new(
                            out,
                            |o, f| far.event(o, RTC_EXCHANGE, line, f),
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
                if flags & p::P_HEAD != 0 {
                    call.far.head(out, RTC_EXCHANGE, bytes)?;
                } else if flags & (p::P_TEXT | p::P_BINARY) != 0 {
                    let event = if relay_media(
                        out,
                        &call.far,
                        &call.client,
                        CLIENT_EXCHANGE,
                        flags,
                        bytes,
                    )? {
                        None
                    } else {
                        split_stream(bytes).and_then(|(stream, piece)| {
                            let line = call.far.channel_line(stream)?;
                            Some((stream, line, piece))
                        })
                    };
                    if let Some((stream, line, piece)) = event {
                        let Some(frame) = call.messages.provider.receive(stream, flags, piece)?
                        else {
                            return Ok(());
                        };
                        let near = &mut call.client;
                        let mut writer = PieceWriter::new(
                            out,
                            |o, f| on_exchange(o, RTC_EXCHANGE, stream, f),
                            |o, f| near.event(o, CLIENT_EXCHANGE, line, f),
                        );
                        let ended = call.unit.far_end_piece_into(&frame, &mut writer);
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
            let near = call.client.first_channel();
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
            call.unit.close_with_reason_into(code, window, &mut writer);
            writer.result?;
        } else {
            each!(&mut call.unit, |u| u.end_session());
        }
        Self::call_usage(call, out)?;
        call.ended = true;
        out.put(t::FINISH, &[])?;
        Ok(())
    }

    /// End a call that failed before the provider accepted it: a browser not yet answered is told
    /// why; one that already has its answer ends in-session (core closes both legs) and the fee was
    /// never incurred.
    fn fail_call(call: &mut Call, status: u32, out: &mut Out<'_>) -> Result<(), Fail> {
        if !call.answered {
            respond_json(out, reply::CALL_FAILED_STATUS, &reply::call_failed(status))?;
        }
        out.put(t::FINISH, &[])?;
        call.ended = true;
        Ok(())
    }

    /// The provider's answer to busbar's call is whole: handed to the dialled leg as RV_REMOTE, or
    /// the session ends.
    fn call_placed(&self, h: &Host, call: &mut Call, out: &mut Out<'_>) -> Result<(), Fail> {
        if call.told.accepted {
            return Ok(());
        }
        if !sdp_accepted(call.status) {
            let status = call.status;
            return Self::fail_call(call, status, out);
        }
        let remote = std::mem::take(&mut call.remote);
        let Some(remote) = description(&remote) else {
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
        // The provider's call id binds sidebands to the call the browser's `Location` named.
        if let (Some(call_id), Some(origin)) = (call.provider_call.take(), call.origin.take()) {
            let attachment = Attachment {
                call_id,
                origin,
                member: Some(call.entry.clone()),
                locked: call.locked.clone(),
                negotiated_input: call.unit.negotiated_input(),
            };
            lock(&call.calls).named(&call.id, attachment, now_ms);
        }
        call.clock.accept();
        let now = Told {
            accepted: true,
            ..Self::call_totals(call)
        };
        usage(out, &mut call.told, now)?;
        // The accepted call is woken at its ceiling, if one is set, and at each checkpoint, so a
        // quiet call's running duration reaches core's budget checks while it lasts.
        let at = h.mono_ns();
        call.ceiling_at = self.cfg.session_max_secs.map(|s| deadline(at, s.get()));
        call.checkpoint_at = Some(deadline(at, CHECKPOINT_SECS));
        call.arm(out)?;
        Ok(())
    }

    /// Core's answer to the browser's offer (its RV_ACCEPT description): the browser is answered
    /// 201 `application/sdp` with it, `Location` naming busbar's own call, once.
    fn answer_browser(call: &mut Call, out: &mut Out<'_>, answer: &str) -> Result<(), Full> {
        if call.answered {
            return Ok(());
        }
        call.answered = true;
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
        out.put(t::END, &[])
    }

    fn call_totals(call: &Call) -> Told {
        Told {
            units: each!(&call.unit, |u| u.units()),
            accepted: call.told.accepted,
            session_ms: call.clock.ms,
        }
    }

    fn call_usage(call: &mut Call, out: &mut Out<'_>) -> Result<(), Full> {
        let mut now = Self::call_totals(call);
        // Another total moved, so the totals are stated: the duration rides along, measured now.
        if now != call.told {
            now.session_ms = call.clock.measure();
        }
        usage(out, &mut call.told, now)
    }

    /// Core's timer fired at a due checkpoint short of the ceiling (the clock already measured on
    /// this `P_TIMER`): the next checkpoint is a period from now, the next wake is asked for (the
    /// earlier of it and the ceiling), and the totals are stated with the running duration. Core
    /// clears a wake once it fires, so this is what keeps a quiet call's checkpoints coming.
    fn call_checkpoint(call: &mut Call, now_ns: u64, out: &mut Out<'_>) -> Result<(), Full> {
        call.checkpoint_at = Some(deadline(now_ns, CHECKPOINT_SECS));
        call.arm(out)?;
        Self::call_usage(call, out)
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
        live.clock.read(h.mono_ns());
        if flags & MEASURED_ON != 0 {
            live.clock.measure();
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
                let ended = {
                    // A gated caller frame is screened whole: the message is already reassembled.
                    let gated;
                    let screened: &[u8] = match &mut live.output {
                        Some(output) => match output.caller_message(&frame, true) {
                            Some(Some(whole)) => {
                                gated = whole;
                                &*gated
                            }
                            Some(None) => return Ok(()),
                            None => {
                                return Self::end_live(
                                    h,
                                    live,
                                    Some(("policy_blocked", Duration::ZERO)),
                                    out,
                                )
                            }
                        },
                        None => &frame,
                    };
                    let wire = live.locked.model.as_deref().unwrap_or(&live.entry);
                    // Only the initial message configures a Live session: a later `setup` is
                    // dropped and never reaches the far end (a75afe1), so its selector is moot.
                    let selected = if each!(unit, |u| u.lock_sent()) {
                        Ok(())
                    } else {
                        crate::dialect::check_selection(
                            &self.selection,
                            live.door,
                            screened,
                            &live.entry,
                            wire,
                        )
                    };
                    if let Err(refusal) = selected {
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
                    let ended = each!(unit, |u| u.caller_piece_into(screened, &mut writer));
                    writer.result?;
                    if sent {
                        if let Some(output) = &mut live.output {
                            output.gate.caller(screened);
                        }
                    }
                    ended
                };
                live.messages.caller.recycle(frame);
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
                    if let Some(Unit::Translated(bridge)) = live.unit.as_mut() {
                        let mut writer = PieceWriter::new(out, to_far, to_client);
                        bridge.opened(&mut writer);
                        writer.result?;
                        crate::dialect::translation(live.door, live.far, out)?;
                    }
                    live.committed = true;
                }
                live.accepted = true;
                // The session's duration counts from here, on the same reading as its ceiling.
                live.clock.accept();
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
                schedule_checkpoint(live, now);
                arm(live, out)?;
                Self::live_usage(live, out)?;
            }
            p::FROM_UPSTREAM if message && live.output.is_some() => {
                if !Self::screen_piece(live, flags, bytes, out)? {
                    Self::end_live(h, live, Some(("policy_blocked", Duration::ZERO)), out)?;
                } else {
                    Self::live_usage(live, out)?;
                    if live.ended
                        || live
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
                let Some(frame) = live.messages.provider.receive(0, flags, bytes)? else {
                    return Ok(());
                };
                let Some(unit) = live.unit.as_mut() else {
                    return Ok(());
                };
                let mut writer = PieceWriter::new(out, to_far, to_client);
                let ended = unit.far_end_piece_into(&frame, &mut writer);
                live.messages.provider.recycle(frame);
                writer.result?;
                let ended = ended || each!(unit, |u| u.closed());
                Self::live_usage(live, out)?;
                if ended {
                    live.ended = true;
                    finish(out)?;
                }
            }
            p::FROM_CORE if flags & p::P_TIMER != 0 => {
                // The wake is the ceiling's unless it is a due configure or checkpoint wake short
                // of the ceiling: core fires only the wake the session asked for, the earliest of
                // the three (`arm`), so a wake none of them is due at is the ceiling's (as a
                // placed call's, `piece_call`).
                let now = h.mono_ns();
                let ceiling_due = live.ceiling_at.is_some_and(|at| at <= now);
                let other_due = live
                    .configure_at
                    .into_iter()
                    .chain(live.checkpoint_at)
                    .any(|at| at <= now);
                if live.ceiling_at.is_some() && (ceiling_due || !other_due) {
                    if let Some(seconds) =
                        self.cfg.session_max_secs.filter(|_| live.output.is_some())
                    {
                        // A gated session's last words are screened like any other output.
                        return Self::end_live(
                            h,
                            live,
                            Some((
                                crate::session_pump::SESSION_CEILING_REASON,
                                Duration::from_secs(u64::from(seconds.get())),
                            )),
                            out,
                        );
                    }
                    if let (Some(seconds), Some(unit)) =
                        (self.cfg.session_max_secs, live.unit.as_mut())
                    {
                        let mut writer = PieceWriter::new(out, to_far, |o, frame| {
                            to_client_rendered(h, o, frame)
                        });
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
                    // A checkpoint: the session's duration grew without any frame.
                    Self::checkpoint(live, now, out)?;
                }
            }
            p::FROM_UPSTREAM
                if flags & (p::P_END | p::P_ERROR) != 0
                    && live.output.as_deref().is_some_and(SocketOutput::incomplete) =>
            {
                Self::end_live(h, live, Some(("policy_blocked", Duration::ZERO)), out)?;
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
                    finish_refused(Some(live.door), out, bytes)?;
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
        // A unit whose metering or delivery ends the session (a counter or playback ledger past
        // its bound) is marked ended; the caller finishes it once usage is stated.
        let mut ended = unit.meter_output(&frame);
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
                ended |= unit.deliver_output(frame, &mut writer);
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
        if ended {
            live.ended = true;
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
        reason: Option<(&str, Duration)>,
        out: &mut Out<'_>,
    ) -> Result<(), Fail> {
        let gated = live.output.take().is_some();
        live.ended = true;
        if let Some(unit) = live.unit.as_mut() {
            if let Some((code, window)) = reason {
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
                unit.close_with_reason_into(code, window, &mut writer);
                writer.result?;
            } else {
                each!(unit, |u| u.end_session());
            }
        }
        Self::live_usage(live, out)?;
        live.unit = None;
        // For a core-requested close the registered response needs a real producer END. Core
        // retains the socket through delivery and settlement. Without it the answer ends in a
        // body failure and core drops what the caller was still owed (a budget cut's crossing
        // report and its error). A deadline's close is the supervisor's (CR_TIMEOUT), not END.
        if live.committed
            && matches!(
                reason,
                Some((
                    "server_draining" | "credential_revoked" | "budget_exhausted",
                    _
                ))
            )
        {
            out.put(t::END, &[])?;
        }
        out.put(t::FINISH, &[])?;
        Ok(())
    }

    fn live_usage(live: &mut Live, out: &mut impl Writer) -> Result<(), Full> {
        let Some(unit) = live.unit.as_ref() else {
            return Ok(());
        };
        // A sideband's call already paid the session fee: one call, one fee.
        let accepted = live.accepted
            && each!(unit, |u| u.owes_session_fee())
            && (!crate::dialect::selects_in_setup(live.door) || each!(unit, |u| u.lock_sent()));
        let mut now = Told {
            units: each!(unit, |u| u.units()),
            accepted,
            // The session's time is counted where its fee is: a sideband's time is its call's, already
            // counted on the call, and a session whose fee is not owed has no time to bill either.
            session_ms: if accepted { live.clock.ms } else { 0 },
        };
        // Another total moved, so the totals are stated: the duration rides along, measured now.
        if accepted && now != live.told {
            now.session_ms = live.clock.measure();
        }
        usage(out, &mut live.told, now)
    }

    /// Core's timer fired short of the ceiling (`P_TIMER`, after any due configure): the duration is measured
    /// at `now_ns`, the next checkpoint is a period from now, the next wake is asked for (the earliest
    /// pending), and the totals are stated. Core clears a wake once it fires, so this is what keeps a quiet
    /// session's checkpoints coming.
    fn checkpoint(live: &mut Live, now_ns: u64, out: &mut impl Writer) -> Result<(), Full> {
        live.clock.read(now_ns);
        live.clock.measure();
        schedule_checkpoint(live, now_ns);
        arm(live, out)?;
        Self::live_usage(live, out)
    }

    /// A socket session's last word (`end`): its totals whole, whatever core was told before, its
    /// duration measured at `now_ns` unless it already ended at a piece ([`SessionClock::last`]).
    fn live_final_usage(live: &mut Live, now_ns: u64, out: &mut impl Writer) -> Result<(), Full> {
        if let Some(unit) = live.unit.as_mut() {
            each!(unit, |u| u.end_session());
            live.clock.last(now_ns, live.ended);
            live.told = Told {
                units: live.told.units.mark_only(),
                ..Told::default()
            };
            Self::live_usage(live, out)
        } else {
            // P_ENDING released the unit after settling its final counters (its duration measured
            // on that piece).
            let mut said = Told {
                units: live.told.units.mark_only(),
                ..Told::default()
            };
            usage(out, &mut said, live.told)
        }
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
            // No attempt is dialled before the member grant is answered.
            State::CallGrant(_) => return Err(Fail::refused(refused::R_DENIED)),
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
        // An unstated dialect establishes no transcription capability. Both supported
        // dialects supply output transcripts: OpenAI intrinsically, Gemini by the forced
        // setup setting. A provider unable to honor that setup must refuse the session.
        if session_lock.output_transcription && !crate::dialect::speaks(door, target.protocol.get())
        {
            decline(
                out,
                "the gated voice session requires a far end with output transcription",
            )?;
            return Ok(());
        }
        // The output gate screens the far end's frames in the caller's own dialect, so a gated
        // session is never bridged to a far end of another dialect. Where the caller selected a
        // model of another dialect than its door's (`?model=` naming a bridged entry), no
        // candidate can serve it and the session is refused (31d8441); on the door's own model,
        // an off-protocol candidate is declined so core walks on (audit 6f81f08).
        if session_lock.output_transcription
            && crate::dialect::translated(door, target.protocol.get())
        {
            let bridged_selection = match &s.state {
                State::Live(live) => {
                    self.selection.default_entry(door) != Some(live.entry.as_str())
                }
                _ => true,
            };
            if bridged_selection {
                return Err(Fail::refused_because(
                    refused::R_UNSUPPORTED,
                    GATED_TRANSLATION_TEXT,
                ));
            }
            decline(out, GATED_TRANSLATION_TEXT)?;
            return Ok(());
        }
        require_protocol(door, target.protocol.get())?;
        if session_lock.model.as_deref() != Some(target.member.get()) {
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
            State::CallGrant(_) => Err(Fail::refused(refused::R_DENIED)),
            State::Live(live) => {
                let far = crate::dialect::far_door(live.door, target.protocol.get());
                live.far = far;
                let mut lock = live.locked.clone();
                lock.voice = self
                    .selection
                    .voice(far)
                    .map(|voice| crate::cold::owned(voice).into());
                if far != live.door {
                    crate::dialect::project_lock(&mut lock, live.door, far)?;
                }
                // The caller socket survives a provider retry. Drop just that provider's partial message.
                live.messages.replace_provider();
                let mut unit = Unit::for_provider(live.door, far, lock, self.cfg.bridge);
                if let Some(input) = live
                    .attach
                    .as_ref()
                    .and_then(|attachment| attachment.negotiated_input.as_ref())
                {
                    unit.follow_call_input(input);
                }
                live.unit = Some(unit);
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
                let path = dial_target(
                    target.base_path.get(),
                    static_path(target),
                    far,
                    model,
                    live.attach
                        .as_ref()
                        .map(|attachment| attachment.call_id.as_str()),
                );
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
                if call.ended {
                    return Err(internal());
                }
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
                // The new leg names its own streams; events held for the far end stay held.
                call.far.redial();
                call.remote.clear();
                call.status = 0;
                call.provider_call = None;
                call.origin = Some(reply::MintTarget::from_attempt(target));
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
                m.target = Some(reply::MintTarget::from_attempt(target));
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
        crate::log_bridge::within(&self.log, || match &mut s.state {
            State::CallGrant(pending) => {
                if flags & p::P_CLIENT_GONE != 0
                    || (from == p::FROM_CORE && flags & (p::P_ENDING | p::P_EXHAUSTED) != 0)
                {
                    // The browser left (or core ended the request) before the grant: no call was
                    // reserved, so nothing is released.
                    if pending.take().is_some() {
                        out.put(t::FINISH, &[])?;
                    }
                    return Ok(());
                }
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
                // A denied member grant is core's REFUSED answer, with no intent and no call
                // reserved (audit 6513365, lost in merge 20cdd17).
                if !granted {
                    return Err(Fail::refused_because(
                        refused::R_DENIED,
                        "the key is not granted the session's member",
                    ));
                }
                let PendingCall {
                    subject,
                    entry,
                    locked,
                    offer,
                } = *pending;
                *s = self.start_call(h, &subject, entry, locked, None, &offer, out)?;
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

    fn end(&self, h: &Host, s: Session, out: &mut Out<'_>) -> Result<(), Fail> {
        tracing::dispatcher::with_default(&self.log, || match s.state {
            State::Mint(_) | State::CallGrant(_) => Ok(()),
            // The session's last word states its totals whole, whatever core was told before, its
            // duration measured where it ended ([`SessionClock::last`]).
            State::Live(mut live) => {
                Self::live_final_usage(&mut live, h.mono_ns(), out).map_err(Fail::from)
            }
            State::Call(mut call) => {
                each!(&mut call.unit, |u| u.end_session());
                call.clock.last(h.mono_ns(), call.ended);
                let mut said = Told {
                    units: call.told.units.mark_only(),
                    ..Told::default()
                };
                usage(out, &mut said, Self::call_totals(&call)).map_err(Fail::from)
            }
        })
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
                // The one exception: the member-set metric label key core publishes is 1.5.5's
                // word, kept byte-identical (D_METRIC_LABEL, settings::METRIC_WORDS); it is a
                // label name, not a plane kind or grant.
                let label = code.starts_with(concat!("(\"member_set_", "label\", "));
                for bad in foreign {
                    assert!(label || !code.contains(bad), "{file}:{}: {bad}", at + 1);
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
