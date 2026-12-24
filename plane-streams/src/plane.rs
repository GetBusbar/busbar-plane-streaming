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

use busbar_plugin_sdk::fail::refused;
use busbar_plugin_sdk::host::{level, HostExt};
use busbar_plugin_sdk::plane as p;
use busbar_plugin_sdk::typed::plane::{
    Answer, Answers, Body, Items, Out, Piece, Plane, Req, Sink, Target,
};
use busbar_plugin_sdk::typed::{Ctx, Describe, Endpoints, Fail, Full, Plugin};

use crate::calls::{Attachment, Calls, ANONYMOUS_SUBJECT};
use crate::codec::ir::codec::gemini::GeminiLiveCodec;
use crate::codec::ir::codec::OpenAiRealtimeCodec;
use crate::codec::ir::config::{MaxOutputTokens, SessionConfig};
use crate::codec::ir::media::AudioFormat;
use crate::config::StreamsCfg;
use crate::dialect::output::{Gate, SocketOutput};
use crate::door::{sideband_call_id, Door};
use crate::ledger;
use crate::meta;
use crate::reply;
use crate::session_unit::{Carry, CumulativeUnits, SessionUnit, CLASSES};
use crate::settings;

/// JSON Schema for the streaming section passed to the lifecycle reader.
const SETTINGS_SCHEMA: &str = include_str!("settings.schema.json");

/// Why a gated voice session refuses a member reached through a protocol bridge.
pub(crate) const GATED_TRANSLATION_TEXT: &str =
    "the gated voice session requires a far end that speaks the door's own protocol";

fn rendered_cut(h: &impl HostExt) {
    h.log_error(
        level::INFO,
        reply::SESSION_END_RENDERED,
        "session-end control frame rendered",
    );
}

/// The class key the per-session fee is counted under.
pub const PER_SESSION: &str = meta::CLASS_SESSION;

/// The session-duration thing (its unit in its name): the whole milliseconds a session ran from its far end's
/// acceptance, stated as it grows. It is a thing of `LEDGER_THINGS` but not of the turn counters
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

/// The things a session may state (generic D_LEDGER, SDK rc.2), in declared order.
const LEDGER_THINGS: [&str; 12] = [
    meta::CLASS_AUDIO_TOKENS_IN,
    meta::CLASS_AUDIO_TOKENS_OUT,
    meta::CLASS_TEXT_TOKENS_IN,
    meta::CLASS_TEXT_TOKENS_OUT,
    meta::CLASS_AUDIO_SECONDS_IN,
    meta::CLASS_TOOL_CALLS,
    meta::CLASS_IMAGE_TOKENS_IN,
    meta::CLASS_VIDEO_TOKENS_IN,
    PER_SESSION,
    SESSION_MS,
    meta::CLASS_TOOL_USE_PROMPT_TOKENS,
    meta::CLASS_UNITEMIZED_TOKENS,
];

/// The token classes a session reports (each a thing of [`LEDGER_THINGS`] named in [`TOKENS_SUM`]), in the order the plane
/// declares them: the members of the one unit sum this plane declares.
const TOKEN_CLASSES: [&str; 6] = [
    meta::CLASS_AUDIO_TOKENS_IN,
    meta::CLASS_AUDIO_TOKENS_OUT,
    meta::CLASS_TEXT_TOKENS_IN,
    meta::CLASS_TEXT_TOKENS_OUT,
    meta::CLASS_IMAGE_TOKENS_IN,
    meta::CLASS_VIDEO_TOKENS_IN,
];

/// The one ledger sum this plane declares (D_LEDGER_SUM): the count of its six token classes together, a
/// unit in the same list as the classes, priced, limited and budgeted under this name.
const TOKENS_SUM: &str = "tokens";

/// The body of the `D_LEDGER_SUM` item: [`TOKENS_SUM`] over exactly [`TOKEN_CLASSES`] (the tests read it back with
/// the engine's loader rule; describe writes it with `Describe::ledger_sum`).
#[cfg(test)]
fn tokens_sum_item() -> Vec<u8> {
    busbar_plugin_sdk::unit_sum::body(TOKENS_SUM, &TOKEN_CLASSES)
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
    validation.map_err(|why| config_refusal(crate::cold::words(format_args!("{why}"))))?;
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

/// The facts an answer gathered from every delivery it sent, stated once (one OUTPUT and at most
/// one OUTPUT_UNREAD), after its client records. `always`: stated even with no facts (the answer
/// sends frames whose screening found none, as a last word may).
fn state_answer(
    answer: &mut crate::dialect::output::Answer,
    out: &mut impl Sink,
    always: bool,
) -> Result<(), Full> {
    if always || !answer.facts().is_empty() {
        out.output(answer.facts())?;
    }
    if answer.unread() {
        out.output_unread()?;
    }
    answer.clear();
    Ok(())
}

/// The screened facts of a delivery whose frames reached the client.
fn state_output(
    delivery: &crate::dialect::output::Delivery,
    out: &mut impl Sink,
) -> Result<(), Full> {
    if !delivery.facts.bytes().is_empty() {
        out.output(delivery.facts.bytes())?;
    }
    if delivery.unread {
        out.output_unread()?;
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
/// ceiling, the provider's disconnect and the next checkpoint. An ended session asks for none.
fn arm(live: &Live, out: &mut impl Sink) -> Result<(), Full> {
    if live.ended {
        return Ok(());
    }
    if let Some(mono_ns) = live
        .configure_at
        .into_iter()
        .chain(live.ceiling_at)
        .chain(live.provider_end_at)
        .chain(live.checkpoint_at)
        .min()
    {
        out.wake_at(mono_ns)?;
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
    provider_end_at: Option<u64>,
    entry: String,
    /// The path each attempt dials, written anew per attempt into this one buffer.
    dial: String,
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
    /// The path each placement posts to, written anew per placement into this one buffer.
    dial: String,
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
    fn arm(&self, out: &mut impl Sink) -> Result<(), Full> {
        if self.ended {
            return Ok(());
        }
        let next = match (self.ceiling_at, self.checkpoint_at) {
            (Some(ceiling), Some(checkpoint)) => Some(ceiling.min(checkpoint)),
            (ceiling, checkpoint) => ceiling.or(checkpoint),
        };
        if let Some(mono_ns) = next {
            out.wake_at(mono_ns)?;
        }
        Ok(())
    }

    /// The selected catalog entry this call states as its member.
    fn member(&self) -> Option<&str> {
        Some(self.entry.as_str())
    }
}

impl reply::MintTarget {
    /// Record `target` as the attempt's leg, written into this record's own text (kept across redials).
    fn record(&mut self, target: &Target<'_>) {
        for (slot, value) in [
            (&mut self.provider, target.provider()),
            (&mut self.upstream, target.upstream()),
            (&mut self.base_path, target.base_path()),
        ] {
            slot.clear();
            slot.push_str(value);
        }
        match static_path(target) {
            Some(path) => {
                let slot = self.path.get_or_insert_with(String::new);
                slot.clear();
                slot.push_str(path);
            }
            None => self.path = None,
        }
    }

    fn matches(&self, target: &Target<'_>) -> bool {
        self.provider == target.provider()
            && self.upstream == target.upstream()
            && self.base_path == target.base_path()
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
    /// The path the provider mint posts to, written per attempt into this one buffer.
    dial: String,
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
    fn failed_provider(&mut self, reason: &'static str, out: &mut impl Sink) -> Result<(), Full> {
        self.remote = Vec::new();
        self.stage = MintStage::FailedProvider(reason);
        out.attempt(p::ATT_RETRY, p::FC_PROTOCOL, 0, "")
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

/// The fixed head of a RENDEZVOUS record (its exchange and flags words), before its description.
const RENDEZVOUS_HEAD: usize = 8;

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

/// Whether `identity` is no verified caller: the anonymous principal, or no subject at all.
fn is_anonymous(identity: &[u8]) -> bool {
    let subject = subject_of(identity);
    subject.is_empty() || subject == ANONYMOUS_SUBJECT
}

/// `slot` holding `text`: written into the text it already holds, where it holds one.
fn keep_text(slot: &mut Option<String>, text: &str) {
    let held = slot.get_or_insert_with(String::new);
    held.clear();
    held.push_str(text);
}

/// `slot` naming the voice `name`: written into the name it already holds, where it holds one.
fn keep_voice(slot: &mut Option<crate::codec::ir::config::Voice>, name: &str) {
    use crate::codec::ir::config::Voice;
    if !matches!(slot, Some(Voice::Name(_))) {
        *slot = Some(Voice::Name(String::new()));
    }
    if let Some(Voice::Name(held)) = slot {
        held.clear();
        held.push_str(name);
    }
}

/// The verified subject of a request (the identity's `ID_SUBJECT`), empty for a public request.
fn subject_of(identity: &[u8]) -> &str {
    Answers::new(identity)
        .flatten()
        .find_map(|answer| match answer {
            Answer::IdSubject(subject) => Some(subject),
            _ => None,
        })
        .unwrap_or_default()
}

fn forward_call(out: &mut impl Sink, member: Option<&str>) -> Result<(), Full> {
    out.forward(0)?;
    if let Some(member) = member {
        out.fact_text(p::W_MEMBER, member)?;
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
    /// The unfinished message of each stream, in at most [`PARTIAL_STREAMS`] slots.
    streams: [Option<PartialMessage>; PARTIAL_STREAMS],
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

    /// Whether a message is still unfinished on any stream.
    fn pending(&self) -> bool {
        self.streams.iter().any(Option::is_some)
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
        let position = self
            .streams
            .iter()
            .position(|slot| slot.as_ref().is_some_and(|part| part.stream == stream));
        let frame = match position {
            None if fin => Cow::Borrowed(piece),
            _ => {
                let held = position.and_then(|index| self.streams.get_mut(index)?.take());
                let mut part = match held {
                    Some(part) => part,
                    None => {
                        if !self.streams.iter().any(Option::is_none) {
                            return Err(Full.into());
                        }
                        PartialMessage {
                            stream,
                            kind,
                            bytes: std::mem::take(&mut self.spare),
                        }
                    }
                };
                if part.kind != kind {
                    return Err(Fail::refused_because(
                        refused::R_INVALID,
                        "message kind changed before FIN",
                    ));
                }
                let available = self
                    .streams
                    .iter()
                    .flatten()
                    .fold(MESSAGE_BYTES, |remaining, other| {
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
                    // The part was taken from its slot (or is new with a slot free): one is free.
                    let free = self.streams.iter_mut().find(|slot| slot.is_none());
                    let Some(free) = free else {
                        return Err(Full.into());
                    };
                    *free = Some(part);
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
fn respond(out: &mut impl Sink, status: u32, content_type: &str, body: &[u8]) -> Result<(), Full> {
    out.respond(status, 0)?;
    out.pair("content-type", content_type.as_bytes())?;
    if !body.is_empty() {
        out.body(body)?;
    }
    out.end()
}

/// One JSON answer.
fn respond_json(out: &mut impl Sink, status: u32, body: &[u8]) -> Result<(), Full> {
    respond(out, status, reply::JSON_CONTENT_TYPE, body)
}

/// One message to the client (core writes it as the dialect's one frame): every frame the session
/// emits is one TEXT message.
fn to_client(out: &mut impl Sink, frame: &[u8]) -> Result<(), Full> {
    out.msg(p::MSG_TEXT | p::MSG_FIN, frame)
}

/// A session ending was rendered if its caller frame was written.
fn to_client_rendered(h: &impl HostExt, out: &mut impl Sink, frame: &[u8]) -> Result<(), Full> {
    to_client(out, frame)?;
    rendered_cut(h);
    Ok(())
}

/// One message to the upstream on exchange 0.
fn to_far(out: &mut impl Sink, frame: &[u8]) -> Result<(), Full> {
    out.up_msg(p::MSG_TEXT | p::MSG_FIN, frame)
}

/// One message on a data channel of `exchange`, `stream` its channel.
fn on_exchange(out: &mut impl Sink, exchange: u32, stream: u64, frame: &[u8]) -> Result<(), Full> {
    out.ex_msg(exchange, p::MSG_TEXT | p::MSG_FIN, stream, frame)
}

/// The session is over: close the upstream and the client, then ask core to end it.
fn finish(out: &mut impl Sink) -> Result<(), Full> {
    out.up_end()?;
    out.end()?;
    out.finish()
}

/// At most this many distinct (dialect, reason) pairs are remembered for the unread-usage WARN; both
/// sets are closed and far smaller, so the bound only keeps the set finite.
const UNREAD_WARN_KEYS: usize = 64;

/// The session's one LEDGER_UNREAD record (INTERFACE-MOVE row 11: THE one form of "this usage could
/// not be read"; it replaces the interim `usage.unread` audit row), and its log line: WARN the first
/// time this process sees the (dialect, reason) pair, debug after, so a provider format change across
/// many sessions writes one WARN line per pair. A report present but not readable (`decode`) is
/// LU_UNREADABLE on the wire; a session cut before its report came (`truncated`) is LU_TRUNCATED; the
/// dialect stays in the log only.
fn unread_usage(out: &mut impl Sink, mark: crate::session_unit::UsageUnread) -> Result<(), Full> {
    let (dialect, reason) = (mark.dialect, mark.reason);
    if unread_warn_fresh(dialect, reason) {
        tracing::warn!(
            dialect,
            reason,
            "a far-end usage report could not be read or never came; nothing is stated for it \
             (never an estimate), the session states LEDGER_UNREAD; later cases of this dialect \
             and reason log at debug"
        );
    } else {
        tracing::debug!(
            dialect,
            reason,
            "a far-end usage report could not be read or never came"
        );
    }
    // A session cut before its report came is LU_TRUNCATED (the CUT RULE); every other reason the
    // readers mark is LU_UNREADABLE.
    let wire = if reason == crate::codec::ir::codec::UNREAD_TRUNCATED {
        ledger::LU_TRUNCATED
    } else {
        ledger::LU_UNREADABLE
    };
    out.ledger_unread(wire)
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

/// What a session last told core of its usage: its units by class, whether it owes the fee, and its duration.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Told {
    units: CumulativeUnits,
    accepted: bool,
    /// The session's duration in whole milliseconds ([`SESSION_MS`]), 0 = none stated.
    session_ms: u64,
}

/// Each LEDGER row is the session's total so far for its thing, in millionths (SDK rc.2): core keeps the
/// latest per thing, so an answer states each total that moved since core was last told (`told`) and nothing
/// when none did. The accepted session's fee is one unit ([`PER_SESSION`]); the session's duration
/// ([`SESSION_MS`]) is its whole milliseconds. A total that reads lower is stated as it is (a correction).
/// `told` moves only once every row is written, so an answer that fills partway leaves the rest to the next
/// one, which restates what it must (restating a total is harmless).
fn usage(out: &mut impl Sink, told: &mut Told, now: Told) -> Result<(), Full> {
    if *told == now {
        return Ok(());
    }
    for ((class, said), total) in CLASSES.iter().zip(told.units.totals).zip(now.units.totals) {
        // INTERFACE-MOVE row 20: usage the plane read is stated as read, never floored or estimated; usage it
        // could not read is marked with LEDGER_UNREAD below.
        if total != said {
            out.ledger(class, total.saturating_mul(ledger::MICROS))?;
        }
    }
    if now.accepted != told.accepted {
        out.ledger(PER_SESSION, u64::from(now.accepted) * ledger::MICROS)?;
    }
    if now.session_ms != told.session_ms {
        out.ledger(SESSION_MS, now.session_ms.saturating_mul(ledger::MICROS))?;
    }
    // MONEY, owner rule UNREADABLE USAGE (INTERFACE-MOVE rows 11, 20): the session's first unreadable
    // report is marked once, with LEDGER_UNREAD in the answer that first sees it.
    if let (None, Some(mark)) = (told.units.unread, now.units.unread) {
        unread_usage(out, mark)?;
    }
    *told = now;
    Ok(())
}
/// A piece's frames written straight into the ABI buffer as the session lends them: `far` is how a
/// frame bound for the far end is written, `near` how one bound for the client is. Keep the first
/// output failure so the session finishes processing the piece before the driver returns it.
struct PieceWriter<'a, S, F, N> {
    out: &'a mut S,
    far: F,
    near: N,
    result: Result<(), Full>,
}

impl<'a, S, F, N> PieceWriter<'a, S, F, N>
where
    S: Sink,
    F: FnMut(&mut S, &[u8]) -> Result<(), Full>,
    N: FnMut(&mut S, &[u8]) -> Result<(), Full>,
{
    fn new(out: &'a mut S, far: F, near: N) -> Self {
        Self {
            out,
            far,
            near,
            result: Ok(()),
        }
    }
}

impl<S, F, N> Carry for PieceWriter<'_, S, F, N>
where
    S: Sink,
    F: FnMut(&mut S, &[u8]) -> Result<(), Full>,
    N: FnMut(&mut S, &[u8]) -> Result<(), Full>,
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
    for answer in Answers::new(bytes).flatten() {
        match answer {
            Answer::HeadStatus(value) => status = value,
            Answer::Pair(name, value) if name.eq_ignore_ascii_case("location") => {
                location = std::str::from_utf8(value).ok();
            }
            _ => {}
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

fn decline(out: &mut impl Sink, reason: &str) -> Result<(), Full> {
    out.attempt(p::ATT_DECLINE, p::FC_NONE, 0, reason)
}

fn static_path<'a>(target: &'a Target<'_>) -> Option<&'a str> {
    target
        .params()
        .find(|(name, _)| *name == "path")
        .and_then(|(_, value)| std::str::from_utf8(value).ok())
}

/// The provider path `into`, written into the session's own dial buffer: the fixed path
/// percent-encoded where the member names one, else `base` then `default`.
fn provider_path_into(base: &str, fixed: Option<&str>, default: &str, into: &mut String) {
    into.clear();
    match fixed {
        Some(path) => {
            let bytes = path.as_bytes();
            const HEX: &[u8; 16] = b"0123456789ABCDEF";
            for (at, &byte) in bytes.iter().enumerate() {
                let escape = byte == b'%'
                    && bytes
                        .get(at + 1..at + 3)
                        .is_some_and(|digits| digits.iter().all(u8::is_ascii_hexdigit));
                if byte.is_ascii_alphanumeric() || b"-._~!$&'()*+,;=:@/?".contains(&byte) || escape
                {
                    into.push(char::from(byte));
                } else {
                    into.push('%');
                    into.push(char::from(HEX[usize::from(byte >> 4)]));
                    into.push(char::from(HEX[usize::from(byte & 15)]));
                }
            }
        }
        None => {
            into.push_str(base.trim_end_matches('/'));
            into.push_str(default);
        }
    }
}

/// Use the configured endpoint and preserve its unrelated query fields byte-for-byte, written
/// `into` the session's own dial buffer. OpenAI's model and sideband call selection come from the
/// current governed session.
fn dial_target_into(
    base: &str,
    fixed: Option<&str>,
    door: Door,
    model: Option<&str>,
    attach: Option<&str>,
    into: &mut String,
) {
    provider_path_into(base, fixed, door.dial_path(), into);
    if door == Door::Gemini {
        return;
    }
    let binding = attach.map(|call| ("call_id", call)).or_else(|| {
        model
            .filter(|v| !v.is_empty())
            .map(|value| ("model", value))
    });
    let mut configured = String::new();
    if let Some(at) = into.find('?') {
        configured = into.split_off(at);
    }
    let mut separator = "?";
    if let Some(query) = configured.strip_prefix('?') {
        into.push('?');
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
            into.push_str(separator);
            into.push_str(field);
            separator = "&";
        }
    }
    if let Some((name, value)) = binding {
        into.push_str(separator);
        into.push_str(name);
        into.push('=');
        into.extend(url::form_urlencoded::byte_serialize(value.as_bytes()));
    }
}

impl Plugin for Streaming {
    const SCHEMA: &'static str = SETTINGS_SCHEMA;

    fn open(cx: Ctx<'static>, settings: &[u8]) -> Result<Self, Fail> {
        let read = settings::read(settings).map_err(config_refusal)?;
        Ok(Self {
            log: crate::log_bridge::LogBridge::dispatch(cx.host()),
            cfg: read.cfg,
            selection: read.selection,
            calls: std::sync::Arc::default(),
        })
    }

    /// The call registry is host I/O: the instance joins the calls its configured name already shares.
    async fn opened(self, cx: Ctx<'static>) -> Result<Self, Fail> {
        Ok(Self {
            calls: crate::call_registry::open(cx).await,
            ..self
        })
    }

    fn check(_: Ctx<'static>, settings: &[u8], _: &mut Endpoints<'_>) -> Result<(), Fail> {
        settings::read(settings).map(|_| ()).map_err(config_refusal)
    }

    fn describe(d: &mut Describe<'_>) {
        d.public_url_path("/public_url");
        d.ending();
        d.output_content_type(crate::dialect::output::CONTENT_TYPE);
        d.root_term(settings::ROOT_TERM);
        d.errors(reply::ERRORS);
        for door in Door::ALL {
            d.route_decl(door.route(), door.methods(), door.flags(), door.pattern());
        }
        // Every door states its record, so none can be mounted unadmitted, and who it admits; how
        // that caller is verified is core's binding of the route.
        for door in Door::ALL {
            door.admission().describe(d, door.route());
            d.route_caller(door.route(), door.caller());
            // Sidebands mirror a primary session. RTC placement on this ABI has no
            // positive remote-application receipt. Both keep their original ledger things.
            if matches!(door, Door::Sideband | Door::Sdp) {
                d.route_charges(door.route(), &LEDGER_THINGS);
            }
        }
        // The doors whose units issue a credential (the mint door's ticket): stated, so core judges the caller
        // and reserves the ticket-quota place before money and before the provider is dialled.
        for door in Door::ALL {
            if door.issues() {
                d.route_issues(door.route());
            }
        }
        // Media sessions are a declared capability of the SDP door alone: one accepted offer per
        // session (the browser's offer, on the client exchange), and a dialled leg that opens by `mirror`
        // only (MS_MIRROR_ONLY) and takes the provider's answer (MS_REMOTE).
        d.route_media(Door::Sdp.route(), 1, p::MS_REMOTE | p::MS_MIRROR_ONLY);
        for dialect in DIALECTS {
            d.provider_protocol(dialect);
        }
        d.provider_schema(PROVIDER_SCHEMA);
        // Where this plane's members sit in its block: every `streams.models` entry is one member,
        // read by core with its member grammar and served on this plane alone (ROOT-TERM-CUT G4).
        // A session dials the member its model names; with no member path no model reaches here.
        d.upstream_path(settings::MEMBER_PATH);
        // The words core publishes its series under and names its members by. No member-set path: no member
        // set sits in the `streams:` block.
        for &(slot, word) in settings::METRIC_WORDS {
            d.metric_label(slot, word);
        }
        for (word, style, bound) in PROTOCOL_AUTH {
            d.protocol_auth(word, style, bound);
        }
        d.session_ceiling_s(u64::from(crate::config::SESSION_CEILING_SECS));
        for thing in LEDGER_THINGS {
            d.ledger(thing);
        }
        d.ledger_sum(TOKENS_SUM, &TOKEN_CLASSES);
    }
}

/// What the core-written head of a rendezvous stream states: the stream id (the 8-byte LE prefix every
/// piece of the stream carries) and its STREAM_KIND (`SK_MEDIA` or `SK_CHANNEL`), read from the first
/// record after the id and nowhere else (the transport's own pairs after it are not read). A head
/// whose first record is not STREAM_KIND states no kind.
/// Answered as (stream, kind, line): `line` is the stream's index in the opening's order.
fn stream_kind(bytes: &[u8]) -> Option<(u64, u32, u32)> {
    let (stream, records) = split_stream(bytes)?;
    match Answers::new(records).next()?.ok()? {
        Answer::StreamKind { kind, line, .. } => Some((stream, kind, line)),
        _ => None,
    }
}

/// The most events held for a leg whose channel has not been named yet, and (with [`MESSAGE_BYTES`])
/// the most bytes they hold in all; a later event that would pass either fails with [`Full`].
const HELD_EVENTS: usize = 8;

/// The most media lines, and the most event channels, a leg's heads may name; later ones are not
/// relayed.
const MEDIA_LINES_MAX: usize = 16;

/// The line of `stream` among a leg's named `lines` (at most [`MEDIA_LINES_MAX`]).
fn line_of_stream(lines: &[(u32, u64)], stream: u64) -> Option<u32> {
    lines
        .iter()
        .find(|&&(_, s)| s == stream)
        .map(|&(line, _)| line)
}

/// The stream of `line` among a leg's named `lines` (at most [`MEDIA_LINES_MAX`]).
fn stream_of_line(lines: &[(u32, u64)], line: u32) -> Option<u64> {
    lines
        .iter()
        .find(|&&(l, _)| l == line)
        .map(|&(_, stream)| stream)
}

/// One leg of an SDP call's media session, as core's STREAM_KIND heads named its streams.
#[derive(Debug, Default)]
struct Leg {
    /// The leg's event channels, (STREAM_KIND line, stream), in the order their heads arrived: the
    /// first `channel_count`, at most [`MEDIA_LINES_MAX`]. The dialled leg mirrors the browser's, so
    /// a channel's events reach the other leg's channel of the same line (the mirrored channel
    /// identity).
    channels: [(u32, u64); MEDIA_LINES_MAX],
    /// How many of `channels` are named.
    channel_count: usize,
    /// Its media lines, (STREAM_KIND line, stream): the first `media_count`, at most
    /// [`MEDIA_LINES_MAX`].
    media: [(u32, u64); MEDIA_LINES_MAX],
    /// How many of `media` are named.
    media_count: usize,
    /// Events bound for this leg's channel of a line not named yet, (line, frame), oldest first, at
    /// most [`HELD_EVENTS`] and [`MESSAGE_BYTES`] bytes in all.
    held: Vec<(u32, Vec<u8>)>,
    /// The bytes of the frames in `held`, kept up to date as frames are held and sent.
    held_bytes: usize,
}

impl Leg {
    /// Take one stream head of this leg (on `exchange`): a channel sends the events held for its line.
    fn head(&mut self, out: &mut impl Sink, exchange: u32, bytes: &[u8]) -> Result<(), Full> {
        let Some((stream, kind, line)) = stream_kind(bytes) else {
            return Ok(());
        };
        let named = |lines: &[(u32, u64)]| lines.iter().any(|&(l, s)| l == line || s == stream);
        if named(self.channels()) || named(self.media()) {
            return Ok(());
        }
        if kind == p::SK_CHANNEL && self.channel_count < MEDIA_LINES_MAX {
            if let Some(slot) = self.channels.get_mut(self.channel_count) {
                *slot = (line, stream);
                self.channel_count += 1;
            }
            let held = std::mem::take(&mut self.held);
            self.held_bytes = 0;
            for (for_line, frame) in held {
                if for_line == line {
                    on_exchange(out, exchange, stream, &frame)?;
                } else {
                    self.held_bytes = self.held_bytes.saturating_add(frame.len());
                    self.held.push((for_line, frame));
                }
            }
        } else if kind == p::SK_MEDIA && self.media_count < MEDIA_LINES_MAX {
            if let Some(slot) = self.media.get_mut(self.media_count) {
                *slot = (line, stream);
                self.media_count += 1;
            }
        }
        Ok(())
    }

    /// The named event channels, in the order their heads arrived.
    fn channels(&self) -> &[(u32, u64)] {
        self.channels.get(..self.channel_count).unwrap_or_default()
    }

    /// The named media lines, in the order their heads arrived.
    fn media(&self) -> &[(u32, u64)] {
        self.media.get(..self.media_count).unwrap_or_default()
    }

    /// The STREAM_KIND line of `stream` when it is one of this leg's named event channels.
    fn channel_line(&self, stream: u64) -> Option<u32> {
        line_of_stream(self.channels(), stream)
    }

    /// The leg's first named event channel (where a final notice to it goes).
    fn first_channel(&self) -> Option<u64> {
        self.channels().first().map(|&(_, stream)| stream)
    }

    /// One event for this leg's channel of `line` (on `exchange`): sent on it, or held until its
    /// head arrives. Never sent on a stream the leg did not name a channel.
    fn event(
        &mut self,
        out: &mut impl Sink,
        exchange: u32,
        line: u32,
        frame: &[u8],
    ) -> Result<(), Full> {
        match stream_of_line(self.channels(), line) {
            Some(stream) => on_exchange(out, exchange, stream, frame),
            None => {
                let held_bytes = self.held_bytes.saturating_add(frame.len());
                if self.held.len() < HELD_EVENTS && held_bytes <= MESSAGE_BYTES {
                    self.held_bytes = held_bytes;
                    self.held.push((line, Vec::from(frame)));
                    Ok(())
                } else {
                    Err(Full)
                }
            }
        }
    }

    /// The far end is dialled anew: its streams are named again; events held for it stay held.
    fn redial(&mut self) {
        self.channel_count = 0;
        self.media_count = 0;
    }
}

/// A piece of `from` (its stream id, then the frame): when the stream is one of `from`'s media lines,
/// the frame is relayed to `to`'s media stream of the same line on `exchange` (MSG_BINARY or
/// MSG_TEXT and MSG_FIN as the piece said) or, when `to` has not named that line, dropped; then
/// `true`. Any other stream: `false`, nothing written.
fn relay_media(
    out: &mut impl Sink,
    from: &Leg,
    to: &Leg,
    exchange: u32,
    flags: u32,
    bytes: &[u8],
) -> Result<bool, Full> {
    let Some((stream, frame)) = split_stream(bytes) else {
        return Ok(false);
    };
    let Some(&(line, _)) = from.media().iter().find(|&&(_, s)| s == stream) else {
        return Ok(false);
    };
    let peer = to
        .media()
        .iter()
        .find(|&&(l, _)| l == line)
        .map(|&(_, s)| s);
    if let (Some(peer), false) = (peer, frame.is_empty()) {
        let mut msg = if flags & p::P_BINARY != 0 {
            p::MSG_BINARY
        } else {
            p::MSG_TEXT
        };
        if flags & p::P_FIN != 0 {
            msg |= p::MSG_FIN;
        }
        out.ex_msg(exchange, msg, peer, frame)?;
    }
    Ok(true)
}

/// `render(RENDER_REFUSAL)`: core's REFUSAL record in `arg` answered as one JSON refusal in the
/// realtime dialects' terms.
fn refusal_answer(door: Option<Door>, out: &mut impl Sink, arg: &[u8]) -> Result<(), Fail> {
    let (status, code, text) =
        core_refusal(arg).ok_or_else(|| Fail::refused(refused::R_INVALID))?;
    write_refusal(door, out, status, code, text)?;
    Ok(())
}

/// The first REFUSAL record of core's answer: its status, code and text.
fn core_refusal(bytes: &[u8]) -> Option<(u32, u32, &[u8])> {
    Answers::new(bytes)
        .flatten()
        .find_map(|answer| match answer {
            Answer::Refusal { status, code, text } => Some((status, code, text)),
            _ => None,
        })
}

/// Write a decoded core refusal with the dialect's status and error body.
fn write_refusal(
    door: Option<Door>,
    out: &mut impl Sink,
    refusal_status: u32,
    code: u32,
    text: &[u8],
) -> Result<(), Full> {
    let text = std::str::from_utf8(text).unwrap_or_default();
    let status = reply::refusal_status(refusal_status, code);
    respond_json(
        out,
        status,
        &crate::dialect::refusal(door, status, code, text),
    )
}

/// Render the host's pre-commit walk or media refusal, then finish the request.
fn finish_refused(door: Option<Door>, out: &mut impl Sink, bytes: &[u8]) -> Result<(), Full> {
    if let Some((status, code, text)) = core_refusal(bytes) {
        write_refusal(door, out, status, code, text)?;
    } else {
        respond_json(out, reply::CALL_FAILED_STATUS, &reply::call_failed(0))?;
    }
    out.finish()
}

/// The failure of an `Out` that is full, or of a host that cannot draw randomness.
fn internal() -> Fail {
    Fail::failed(busbar_plugin_sdk::fail::failed::F_INTERNAL)
}

/// The intent that asks core to issue the browser's ticket: one single-use credential good only
/// for `entry` (the member the ticket's call is routed to, under the root term: [`reply::entry_resource`]), with `locked`
/// as the record core keeps with it and hands back once with the request that presents it. Core
/// issues, seals, stores and verifies the credential; the plane names only the resource. Where it
/// cannot be asked (no member to bind it to, a record that does not serialize or exceeds
/// `MAX_ISSUED_RECORD`), the caller is answered instead.
fn ask_issue(
    out: &mut impl Sink,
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
    out.issue_for_resource(CHECK, p::ISSUE_ONCE, ttl_s, &resource, &record)
}

/// Ask core whether the presenting principal may use this public session member. Minting a
/// ticket and reserving a direct SDP call use the same root grant as the socket walk.
fn ask_entitle(out: &mut impl Sink, entry: &str) -> Result<(), Full> {
    out.entitle(CHECK, &reply::entry_resource(entry))
}

/// Core's answer to the issue intent (`I_ISSUED`): the credential and its expiry as the dialect's
/// ephemeral secret, or the dialect's mint failure when core refused or answered nothing readable.
fn answer_issued(
    out: &mut impl Sink,
    minted: &reply::ProviderMint,
    bytes: &[u8],
    now_s: u64,
) -> Result<(), Full> {
    let issued = Answers::new(bytes)
        .flatten()
        .find_map(|answer| match answer {
            Answer::Issued {
                check,
                status,
                expires_at_s,
                credential,
            } => Some((check, status, expires_at_s, credential)),
            _ => None,
        });
    match issued {
        Some((check, 0, expires_at_s, credential)) if check == CHECK && !credential.is_empty() => {
            let expires_at = expires_at_s.min(minted.expires_at);
            if expires_at <= now_s {
                return respond_json(
                    out,
                    reply::MINT_FAILED_STATUS,
                    &reply::mint_failed("issued ticket expired"),
                );
            }
            match std::str::from_utf8(&credential) {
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
    Answers::new(bytes)
        .flatten()
        .find_map(|answer| match answer {
            Answer::EntitleAns { check, granted } => Some(check == CHECK && granted == 1),
            _ => None,
        })
        .unwrap_or(false)
}

impl Streaming {
    /// The host's monotonic clock in milliseconds: the broker's age.
    fn now_ms(h: &impl HostExt) -> u64 {
        h.mono_ns() / 1_000_000
    }

    /// The lock a selected catalog entry opens with on `door`: the section's session, the entry's
    /// wire model and the door's voice, admitted (and validated) for the door.
    fn selected_lock(&self, door: Door, entry: &str) -> Result<SessionConfig, Fail> {
        let mut base = self.cfg.session.clone();
        keep_text(&mut base.model, self.selection.wire_name(entry));
        if let Some(voice) = self.selection.voice(door) {
            keep_voice(&mut base.voice, voice);
        }
        admit_lock(door, &self.cfg, base)
    }

    fn open_mint(&self, body: &[u8], out: &mut impl Sink) -> Result<Session, Fail> {
        let invalid = |reason| Fail::refused_because(refused::R_INVALID, reason);
        let mut ask = reply::MintAsk::read(body).map_err(invalid)?;
        let model = ask.take_model().map_err(invalid)?;
        let request = ask.request().map_err(invalid)?;
        let entry = self.selection.requested(Door::Mint, model.as_deref())?;
        let locked = self.selected_lock(Door::Mint, entry)?;
        // Nothing is dialled or issued until the caller's grant has been checked; the body's
        // session constraints are judged after that grant.
        ask_entitle(out, entry)?;
        let mut mint = Box::new(Mint {
            locked,
            entry: String::new(),
            dial: String::new(),
            ttl_s: request.ttl_s,
            request: Some(request),
            target: None,
            status: 0,
            remote: Vec::new(),
            minted: None,
            stage: MintStage::Grant,
        });
        // The entry is kept in the mint's own record (once per mint).
        mint.entry.push_str(entry);
        Ok(Session {
            state: State::Mint(mint),
        })
    }

    fn open_call(
        &self,
        h: &impl HostExt,
        req: &Req<'_>,
        body: Body<'_>,
        out: &mut impl Sink,
    ) -> Result<Session, Fail> {
        // The SDP media path is separate from the socket pump. Until it can state
        // screened output, refuse before allocating a call or opening either peer.
        if req.flags() & p::RQ_OUTPUT != 0 {
            return Err(Fail::refused_because(
                refused::R_POLICY,
                reply::OUTPUT_GATE_SDP_UNSUPPORTED_TEXT,
            ));
        }
        let subject = subject_of(req.identity());
        let (base, grant) =
            session_base(req.ticket_record(), &self.cfg.session).inspect_err(|_| {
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
                // The entry is the catalog's own name (borrowed from the selection, not the grant,
                // which the call takes over).
                let entry = match grant.entry.as_deref() {
                    Some(named) => self
                        .selection
                        .resolve(Door::Sdp, named)
                        .filter(|&resolved| resolved == named)
                        .ok_or_else(|| {
                            Fail::refused_because(refused::R_EXPIRED, reply::TICKET_UNREAD_TEXT)
                        })?,
                    None => base
                        .model
                        .as_deref()
                        .and_then(|model| self.selection.resolve(Door::Sdp, model))
                        .ok_or_else(|| {
                            Fail::refused_because(refused::R_EXPIRED, reply::TICKET_UNREAD_TEXT)
                        })?,
                };
                (entry, admit_lock(Door::Sdp, &self.cfg, base)?)
            }
            // No ticket record: a key holder's own call. A ticket is known by its record alone
            // (`PlaneReq.ticket_record`, never the caller class): the mint door issues every
            // credential with a non-empty IR_RECORD, so a ticket core admitted always arrives
            // with one, and an unreadable one was refused by `session_base` above.
            None => {
                let model = crate::selection::query_model(req.query())?;
                let entry = self.selection.requested(Door::Sdp, model.as_deref())?;
                (entry, self.selected_lock(Door::Sdp, entry)?)
            }
        };
        locked.output_transcription = req.flags() & p::RQ_OUTPUT != 0;
        let offer = std::str::from_utf8(body.get())
            .map_err(|_| Fail::refused_because(refused::R_INVALID, "the SDP offer is not text"))?;
        if grant.is_none() {
            // The key holder's grant for the selected member is checked before any call capacity
            // is reserved or media peer opened. Core has already bounded this body by the
            // configured request limit; it must also fit the u32 body length of the eventual
            // rendezvous record.
            if offer.len() > u32::MAX as usize - RENDEZVOUS_HEAD {
                return Err(Full.into());
            }
            ask_entitle(out, entry)?;
            // The pending call keeps its subject, entry and offer in its own record until the grant.
            let mut pending = Box::new(PendingCall {
                subject: String::new(),
                entry: String::new(),
                locked,
                offer: Vec::new(),
            });
            pending
                .offer
                .try_reserve_exact(offer.len())
                .map_err(|_| Full)?;
            pending.offer.extend_from_slice(offer.as_bytes());
            pending.subject.push_str(subject);
            pending.entry.push_str(entry);
            return Ok(Session {
                state: State::CallGrant(Some(pending)),
            });
        }
        self.start_call(h, subject, (entry, locked, grant), offer.as_bytes(), out)
    }

    fn start_call(
        &self,
        h: &impl HostExt,
        subject: &str,
        chosen: (&str, SessionConfig, Option<reply::ProviderGrant>),
        offer: &[u8],
        out: &mut impl Sink,
    ) -> Result<Session, Fail> {
        let random = h.random::<16>().map_err(|_| internal())?;
        Self::accept_call(
            &self.calls,
            reply::call_id(&random),
            subject,
            Self::now_ms(h),
            chosen,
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
        (entry, locked, grant): (&str, SessionConfig, Option<reply::ProviderGrant>),
        offer: &[u8],
        out: &mut impl Sink,
    ) -> Result<Session, Fail> {
        let recorded = lock(calls).record(&id, subject, now_ms);
        if !recorded {
            return Err(Fail::refused_because(
                refused::R_RATE_LIMITED,
                reply::CALLS_FULL_TEXT,
            ));
        }
        // The session owns the reservation before the fallible rendezvous write.
        let mut call = Box::new(Call {
            entry: String::new(),
            dial: String::new(),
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
        });
        // The call keeps its entry in its own record (once per call).
        call.entry.push_str(entry);
        let session = Session {
            state: State::Call(call),
        };
        out.rendezvous(CLIENT_EXCHANGE, p::RV_ACCEPT, offer)?;
        // MEDIA-ANSWER-FIRST (INTERFACE-MOVE row 25): the walk the call forwards after its answer is
        // stated once, right after the one RV_ACCEPT of this answer, so core admits it (grant, money,
        // an issued ticket's member) with the request; a ticketed call with no W_MEMBER here is refused.
        // The one want is W_MEMBER = the entry; the deferred FORWARD (`forward_call`, `Call::member`)
        // restates exactly this walk, nothing more.
        out.fact_text(p::W_MEMBER, entry)?;
        Ok(session)
    }

    fn open_live(
        &self,
        h: &impl HostExt,
        door: Door,
        req: &Req<'_>,
        out: &mut impl Sink,
    ) -> Result<Session, Fail> {
        // Resolve ownership before reading the sideband's session settings.
        let attach = if door == Door::Sideband {
            let call =
                sideband_call_id(req.path()).ok_or_else(|| Fail::refused(refused::R_NOT_FOUND))?;
            let subject = subject_of(req.identity());
            let provider = lock(&self.calls).attach(call, subject, Self::now_ms(h));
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
            crate::selection::query_model(req.query())?
        } else {
            None
        };
        // A sideband inherits the accepted call's member and session policy.
        let (mut locked, entry) = match &attach {
            Some(attachment) => {
                let entry = attachment
                    .member
                    .as_deref()
                    .ok_or_else(|| Fail::refused(refused::R_NOT_FOUND))?;
                (attachment.locked.clone(), entry)
            }
            None => {
                let entry = self.selection.requested(door, model.as_deref())?;
                (self.selected_lock(door, entry)?, entry)
            }
        };
        locked.output_transcription = req.flags() & p::RQ_OUTPUT != 0;
        // FORWARD: core picks the member and calls `upstream`. The upgrade route's commit, RESPOND(101),
        // is the answer to the far end's acceptance (the attempt rule): a request answer never carries
        // both a FORWARD and a to-client record (IF §8.6, FAULT BadRecords naming FORWARD).
        out.forward(p::FWD_STREAM)?;
        out.fact_text(p::W_MEMBER, entry)?;
        out.fact(p::W_STREAM, 1)?;
        let mut live = Box::new(Live {
            output: locked
                .output_transcription
                .then(|| Box::new(SocketOutput::new(door))),
            configure_at: None,
            ceiling_at: None,
            provider_end_at: None,
            entry: String::new(),
            dial: String::new(),
            messages: DuplexMessages::default(),
            drops: crate::ir::seam::Drops::default(),
            door,
            far: door,
            locked,
            unit: None,
            attach: None,
            accepted: false,
            committed: false,
            refused_attempt: false,
            ended: false,
            told: Told::default(),
            clock: SessionClock::default(),
            checkpoint_at: None,
        });
        // The session keeps its entry in its own record (once per session); the attachment the
        // entry was read from moves in after it.
        live.entry.push_str(entry);
        live.attach = attach;
        Ok(Session {
            state: State::Live(live),
        })
    }

    /// Grant, provider mint, then core-sealed issuance. Provider bytes never go to the client.
    fn piece_mint(
        m: &mut Mint,
        from: u32,
        flags: u32,
        bytes: &[u8],
        now_s: u64,
        out: &mut impl Sink,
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
                out.forward(0)?;
                out.fact_text(p::W_MEMBER, &m.entry)?;
            } else {
                m.stage = MintStage::Done;
                let entry = &m.entry;
                let resource = reply::entry_resource(entry);
                out.audit(p::AUDIT_REJECTED, reply::MINT_AUDIT_ACTION, &resource)?;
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
            // Before upstream() selects a target, this is core's admission/routing refusal,
            // not a failed provider mint. Keep its status (and thus core's Retry-After policy).
            // Once a target was selected, preserve the mint's existing failure semantics.
            if m.stage == MintStage::Upstream && m.target.is_none() {
                if let Some((status, code, text)) = core_refusal(bytes) {
                    m.stage = MintStage::Done;
                    write_refusal(Some(Door::Mint), out, status, code, text)?;
                    return Ok(());
                }
            }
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
        h: &impl HostExt,
        call: &mut Call,
        source: (u32, u32),
        flags: u32,
        bytes: &[u8],
        out: &mut impl Sink,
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
                // Only close for the wall-clock ceiling once `ceiling_at` has actually elapsed;
                // an early or stale wake re-arms the earliest remaining deadline instead of
                // prematurely terminating the live call.
                let now = h.mono_ns();
                let ceiling_due = call.ceiling_at.is_some_and(|at| at <= now);
                let checkpoint_due = call.checkpoint_at.is_some_and(|at| at <= now);
                if ceiling_due {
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
                } else if checkpoint_due {
                    // A checkpoint: the call's duration grew, measured on this timer.
                    Self::call_checkpoint(call, now, out)?;
                } else {
                    call.arm(out)?;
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
                    out.wake_at(h.mono_ns())?;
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
                out.up_new(
                    CALL_EXCHANGE,
                    p::CARRIER_DEFAULT,
                    if call.grant.is_some() {
                        p::OUTBOUND_NONE
                    } else {
                        p::OUTBOUND_DEFAULT
                    },
                )?;
                out.method("POST")?;
                provider_path_into(
                    &origin.base_path,
                    origin.path.as_deref(),
                    crate::door::CALLS_PATH,
                    &mut call.dial,
                );
                out.path(&call.dial)?;
                if let Some(grant) = &call.grant {
                    let bearer =
                        crate::cold::words(format_args!("Bearer {}", grant.provider_secret));
                    out.pair("authorization", bearer.as_bytes())?;
                }
                out.pair("content-type", reply::CALL_FORM_TYPE.as_bytes())?;
                out.up_body(&form)?;
                out.up_end()?;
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
        h: &impl HostExt,
        call: &mut Call,
        reason: Option<(&str, Duration)>,
        out: &mut impl Sink,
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
        out.finish()?;
        Ok(())
    }

    /// End a call that failed before the provider accepted it: a browser not yet answered is told
    /// why; one that already has its answer ends in-session (core closes both legs) and the fee was
    /// never incurred.
    fn fail_call(call: &mut Call, status: u32, out: &mut impl Sink) -> Result<(), Fail> {
        if !call.answered {
            respond_json(out, reply::CALL_FAILED_STATUS, &reply::call_failed(status))?;
        }
        out.finish()?;
        call.ended = true;
        Ok(())
    }

    /// The provider's answer to busbar's call is whole: handed to the dialled leg as RV_REMOTE, or
    /// the session ends.
    fn call_placed(
        &self,
        h: &impl HostExt,
        call: &mut Call,
        out: &mut impl Sink,
    ) -> Result<(), Fail> {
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
        out.rendezvous(RTC_EXCHANGE, p::RV_REMOTE, remote.as_bytes())?;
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
    fn answer_browser(call: &mut Call, out: &mut impl Sink, answer: &str) -> Result<(), Full> {
        if call.answered {
            return Ok(());
        }
        call.answered = true;
        out.respond(201, 0)?;
        out.pair("content-type", reply::SDP_CONTENT_TYPE.as_bytes())?;
        out.pair("location", reply::call_location(&call.id).as_bytes())?;
        out.body(answer.as_bytes())?;
        out.end()
    }

    fn call_totals(call: &Call) -> Told {
        Told {
            units: each!(&call.unit, |u| u.units()),
            accepted: call.told.accepted,
            session_ms: call.clock.ms,
        }
    }

    fn call_usage(call: &mut Call, out: &mut impl Sink) -> Result<(), Full> {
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
    fn call_checkpoint(call: &mut Call, now_ns: u64, out: &mut impl Sink) -> Result<(), Full> {
        call.checkpoint_at = Some(deadline(now_ns, CHECKPOINT_SECS));
        call.arm(out)?;
        Self::call_usage(call, out)
    }

    /// A socket door's piece.
    fn piece_live(
        &self,
        h: &impl HostExt,
        live: &mut Live,
        from: u32,
        flags: u32,
        bytes: &[u8],
        out: &mut impl Sink,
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
                    // A gated caller frame is screened whole: the message is already reassembled,
                    // and one past a delivery's bound is refused.
                    if live.output.is_some() && frame.len() > crate::dialect::output::LIMIT {
                        return Self::end_live(
                            h,
                            live,
                            Some(("policy_blocked", Duration::ZERO)),
                            out,
                        );
                    }
                    let screened: &[u8] = &frame;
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
                    out.attempt(
                        verdict,
                        class,
                        0,
                        &crate::cold::words(format_args!(
                            "the far end refused the upgrade (status {status})"
                        )),
                    )?;
                    return Ok(());
                }
                // The far end accepted: the client's upgrade commits now (ATT_OK implied), and the
                // same session continues on the adopted socket.
                if !live.committed {
                    out.respond(101, 0)?;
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
                // Only close for the wall-clock ceiling once `ceiling_at` has actually elapsed;
                // an early or stale wake (e.g. a configure wake cleared by `session.update`, or
                // sub-millisecond jitter before a checkpoint) re-arms the earliest remaining
                // deadline instead of prematurely killing the live session.
                let now = h.mono_ns();
                let ceiling_due = live.ceiling_at.is_some_and(|at| at <= now);
                let configure_due = live.configure_at.is_some_and(|at| at <= now);
                let checkpoint_due = live.checkpoint_at.is_some_and(|at| at <= now);
                if live.provider_end_at.is_some_and(|at| at <= now) {
                    if let Some(unit) = live.unit.as_mut() {
                        each!(unit, |u| u.end_session());
                    }
                    Self::live_usage(live, out)?;
                    live.ended = true;
                    finish(out)?;
                } else if ceiling_due {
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
                } else if configure_due || checkpoint_due {
                    if configure_due {
                        live.configure_at = None;
                        if let Some(Unit::Translated(b)) = live.unit.as_mut() {
                            let mut writer = PieceWriter::new(out, to_far, to_client);
                            b.configure(&mut writer);
                            writer.result?;
                        }
                    }
                    if checkpoint_due {
                        // A checkpoint: the session's duration grew without any frame.
                        Self::checkpoint(live, now, out)?;
                    } else {
                        arm(live, out)?;
                    }
                } else {
                    arm(live, out)?;
                }
            }
            p::FROM_UPSTREAM
                if flags & (p::P_END | p::P_ERROR) != 0
                    && live.output.as_deref().is_some_and(|output| {
                        output.incomplete() || live.messages.provider.pending()
                    }) =>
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
        // Both screened and direct carrier deliveries may have received a goAway.
        if from == p::FROM_UPSTREAM && message && !live.ended {
            if let Some(left) = live
                .unit
                .as_mut()
                .and_then(|unit| each!(unit, |u| u.take_carrier_notice()))
            {
                let at = live.clock.read_ns.saturating_add(left);
                live.provider_end_at = Some(live.provider_end_at.map_or(at, |old| old.min(at)));
                arm(live, out)?;
            }
        }
        Ok(())
    }

    // A false result refuses the session. No bytes of a malformed or incomplete
    // item are written, even on a route that explicitly allows unread media.
    fn screen_piece(
        live: &mut Live,
        flags: u32,
        bytes: &[u8],
        out: &mut impl Sink,
    ) -> Result<bool, Fail> {
        let unit = live.unit.as_mut().ok_or_else(internal)?;
        let output = live.output.as_mut().ok_or_else(internal)?;
        // The far end's message, reassembled as an ungated session's is.
        let Some(frame) = live.messages.provider.receive(0, flags, bytes)? else {
            return Ok(true);
        };
        if frame.len() > crate::dialect::output::LIMIT {
            return Ok(false);
        }
        if let Unit::Translated(bridge) = unit {
            // The bridge meters the far end's frame on arrival; the gate screens what it
            // renders for the caller, in the caller's dialect, before any of it is sent.
            // Each rendered frame is screened as the bridge writes it: none is kept. The
            // answer states all their facts once, after their frames.
            let SocketOutput { gate, answer, .. } = &mut **output;
            let mut refused = false;
            {
                let mut writer = PieceWriter::new(out, to_far, |o: &mut _, frame: &[u8]| {
                    if refused {
                        return Ok(());
                    }
                    let Some(delivery) = gate.read(frame) else {
                        refused = true;
                        return Ok(());
                    };
                    if answer.note(delivery).is_none() {
                        refused = true;
                        return Ok(());
                    }
                    for piece in delivery.each(frame) {
                        to_client(o, piece)?;
                    }
                    Ok(())
                });
                bridge.far_end_piece_into(&frame, &mut writer);
                writer.result?;
            }
            live.messages.provider.recycle(frame);
            if refused {
                // The facts so far ride with the last words, in the same answer.
                return Ok(false);
            }
            state_answer(answer, out, false)?;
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
            for piece in delivery.each(&frame) {
                ended |= unit.deliver_output(piece, &mut writer);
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
            state_output(delivery, out)?;
        }
        live.messages.provider.recycle(frame);
        if ended {
            live.ended = true;
        }
        Ok(true)
    }

    /// A rejected in-session selector (a Gemini caller's `setup` naming a model the session was not
    /// admitted to) refuses the committed session: the unit ends with nothing sent to the far end and
    /// no session fee owed, and the REFUSED answer has core end the caller's side refused in its own
    /// words (transport-ws: close 1008 with the reason), not as a failure.
    fn refuse_live(h: &impl HostExt, unit: &mut Unit, ended: &mut bool, refusal: Fail) -> Fail {
        h.log(level::WARN, refusal.text());
        each!(unit, |u| u.end_session());
        *ended = true;
        refusal
    }

    fn end_live(
        h: &impl HostExt,
        live: &mut Live,
        reason: Option<(&str, Duration)>,
        out: &mut impl Sink,
    ) -> Result<(), Fail> {
        let mut gated = live.output.take();
        live.ended = true;
        let door = live.door;
        if let Some(unit) = live.unit.as_mut() {
            if let Some((code, window)) = reason {
                match gated.as_deref_mut() {
                    Some(SocketOutput {
                        answer, last_words, ..
                    }) => {
                        // Core screens last words independently of the refused window: each is
                        // read by a gate of its own. They are held until the answer's facts (theirs
                        // among them) are stated as its one OUTPUT, then sent.
                        {
                            let mut writer =
                                PieceWriter::new(out, to_far, |_: &mut _, frame: &[u8]| {
                                    let mut gate = Gate::new(door);
                                    let Some(last) = gate.read(frame) else {
                                        return Ok(());
                                    };
                                    if answer.note_facts(&last.facts).is_some() {
                                        last_words.hold(frame);
                                    }
                                    Ok(())
                                });
                            unit.close_with_reason_into(code, window, &mut writer);
                            writer.result?;
                        }
                        state_answer(answer, out, !last_words.is_empty())?;
                        for frame in last_words.each() {
                            to_client(out, frame)?;
                            rendered_cut(h);
                        }
                        last_words.clear();
                    }
                    None => {
                        let mut writer = PieceWriter::new(out, to_far, |o, frame| {
                            to_client(o, frame)?;
                            rendered_cut(h);
                            Ok(())
                        });
                        unit.close_with_reason_into(code, window, &mut writer);
                        writer.result?;
                    }
                }
            } else {
                each!(unit, |u| u.end_session());
            }
        }
        if let Some(output) = gated.as_deref_mut() {
            // Facts gathered before an end with no last words still ride in this answer.
            state_answer(&mut output.answer, out, false)?;
        }
        // This piece's reading was taken but a message piece is not measured: the session ends here.
        live.clock.measure();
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
                    "server_draining"
                        | "credential_revoked"
                        | "budget_exhausted"
                        | "policy_blocked"
                        | crate::session_pump::SESSION_CEILING_REASON,
                    _
                ))
            )
        {
            out.end()?;
        }
        out.finish()?;
        Ok(())
    }

    fn live_usage(live: &mut Live, out: &mut impl Sink) -> Result<(), Full> {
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
    fn checkpoint(live: &mut Live, now_ns: u64, out: &mut impl Sink) -> Result<(), Full> {
        live.clock.read(now_ns);
        live.clock.measure();
        schedule_checkpoint(live, now_ns);
        arm(live, out)?;
        Self::live_usage(live, out)
    }

    /// A socket session's last word (`end`): the totals that moved since core was last told (the latest
    /// row per thing stands), its duration measured at `now_ns` unless it already ended at a piece
    /// ([`SessionClock::last`]).
    fn live_final_usage(live: &mut Live, now_ns: u64, out: &mut impl Sink) -> Result<(), Full> {
        if let Some(unit) = live.unit.as_mut() {
            each!(unit, |u| u.end_session());
            live.clock.last(now_ns, live.ended);
            Self::live_usage(live, out)
        } else {
            // P_ENDING released the unit after settling and stating its final counters (its duration measured
            // on that piece): nothing is left to state.
            Ok(())
        }
    }
}

impl Plane for Streaming {
    type Session = Session;
    const METHODS: u64 = p::REQUIRED | p::M_RENDER;

    fn request(
        &self,
        cx: Ctx<'_>,
        req: &Req<'_>,
        body: Body<'_>,
        out: &mut Out<'_, '_>,
    ) -> Result<Session, Fail> {
        let h = cx.services();
        let door =
            Door::of_route(req.route()).ok_or_else(|| Fail::refused(refused::R_NOT_FOUND))?;
        self.selection.requested(door, None)?;
        match door {
            Door::Mint => {
                // A client secret is a credential core issues only to a verified caller, never to
                // the anonymous principal. Refuse that caller here, before the grant is asked and
                // before anything dials the provider: no outbound mint, no provider-side session,
                // no cost. Core's own ISSUE refusal stays the backstop.
                if is_anonymous(req.identity()) {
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
        cx: Ctx<'_>,
        s: &mut Session,
        target: &Target<'_>,
        out: &mut Out<'_, '_>,
    ) -> Result<(), Fail> {
        let h = cx.services();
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
        if session_lock.output_transcription && !crate::dialect::speaks(door, target.protocol()) {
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
        if session_lock.output_transcription && crate::dialect::translated(door, target.protocol())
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
        require_protocol(door, target.protocol())?;
        if session_lock.model.as_deref() != Some(target.member()) {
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
                let far = crate::dialect::far_door(live.door, target.protocol());
                live.far = far;
                let mut lock = live.locked.clone();
                // A sideband keeps the voice of the call it attaches to, as that call locked it,
                // whatever the selection says since.
                if live.attach.is_none() {
                    match self.selection.voice(far) {
                        Some(voice) => keep_voice(&mut lock.voice, voice),
                        None => lock.voice = None,
                    }
                }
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
                dial_target_into(
                    target.base_path(),
                    static_path(target),
                    far,
                    model,
                    live.attach
                        .as_ref()
                        .map(|attachment| attachment.call_id.as_str()),
                    &mut live.dial,
                );
                out.up_carrier(p::CARRIER_DEFAULT, p::OUTBOUND_DEFAULT)?;
                // The far end is a socket: the exchange names the protocol word, and core dials it
                // on the transport that declares that word (T_PROTOCOL, right after its opener).
                out.t_protocol(WEBSOCKET_PROTOCOL)?;
                out.method("GET")?;
                out.path(&live.dial)?;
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
                call.origin
                    .get_or_insert_with(reply::MintTarget::default)
                    .record(target);
                // Exchange 0 is the RTC leg busbar dials, mirroring the browser's accepted leg.
                out.up_carrier(p::CARRIER_DATAGRAM, p::OUTBOUND_DEFAULT)?;
                out.pair(
                    "mirror",
                    crate::cold::words(format_args!("{CLIENT_EXCHANGE}")).as_bytes(),
                )?;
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
                m.target
                    .get_or_insert_with(reply::MintTarget::default)
                    .record(target);
                m.status = 0;
                m.remote.clear();
                out.up_carrier(p::CARRIER_DEFAULT, p::OUTBOUND_DEFAULT)?;
                out.method("POST")?;
                provider_path_into(
                    target.base_path(),
                    static_path(target),
                    Door::Mint.pattern(),
                    &mut m.dial,
                );
                out.path(&m.dial)?;
                out.pair("content-type", reply::JSON_CONTENT_TYPE.as_bytes())?;
                out.up_body(&reply::mint_request(&m.locked, m.ttl_s))?;
                out.up_end()?;
                Ok(())
            }
        }
    }

    fn piece(
        &self,
        cx: Ctx<'_>,
        s: &mut Session,
        piece: Piece<'_>,
        out: &mut Out<'_, '_>,
    ) -> Result<(), Fail> {
        let h = cx.services();
        let Piece {
            from,
            exchange,
            flags,
            bytes,
        } = piece;
        crate::log_bridge::within(&self.log, || match &mut s.state {
            State::CallGrant(pending) => {
                if flags & p::P_CLIENT_GONE != 0
                    || (from == p::FROM_CORE && flags & (p::P_ENDING | p::P_EXHAUSTED) != 0)
                {
                    // The browser left (or core ended the request) before the grant: no call was
                    // reserved, so nothing is released.
                    if pending.take().is_some() {
                        out.finish()?;
                    }
                    return Ok(());
                }
                if from != p::FROM_CORE || exchange != 0 || flags & p::P_ENTITLE == 0 {
                    return Ok(());
                }
                let Some(pending) = pending.take() else {
                    return Ok(());
                };
                let mut answers = Answers::new(bytes);
                let granted = matches!(
                    answers.next(),
                    Some(Ok(Answer::EntitleAns {
                        check: CHECK,
                        granted: 1
                    }))
                ) && answers.next().is_none();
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
                *s = self.start_call(h, &subject, (entry.as_str(), locked, None), &offer, out)?;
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

    fn end(&self, cx: Ctx<'_>, s: Session, out: &mut Out<'_, '_>) -> Result<(), Fail> {
        let h = cx.services();
        crate::log_bridge::within(&self.log, || match s.state {
            State::Mint(_) | State::CallGrant(_) => Ok(()),
            // The session's last word states the totals that moved since core was last told, its duration measured where
            // it ended ([`SessionClock::last`]).
            State::Live(mut live) => {
                Self::live_final_usage(&mut live, h.mono_ns(), out).map_err(Fail::from)
            }
            State::Call(mut call) => {
                each!(&mut call.unit, |u| u.end_session());
                call.clock.last(h.mono_ns(), call.ended);
                let now = Self::call_totals(&call);
                usage(out, &mut call.told, now).map_err(Fail::from)
            }
        })
    }

    fn render(
        &self,
        _: Ctx<'_>,
        req: &Req<'_>,
        what: u32,
        arg: &[u8],
        out: &mut Out<'_, '_>,
    ) -> Result<(), Fail> {
        if what != p::RENDER_REFUSAL {
            return Err(Fail::unsupported());
        }
        refusal_answer(Door::of_route(req.route()), out, arg)
    }
}

// The declared root term (PLANE-RENAME-NOUNS-S2-S2).
pub(crate) const ROOT_TERM: &str = "streams";
// Alias first, then the 1.6-dev alias and identity this plane had before the noun rename: a
// plugins: row naming either still loads (the "sqlite,busbar-store-sqlite-plugin" pattern).
busbar_plugin_sdk::typed_plugin!(Plane, Streaming, former_names: "streams,streaming,busbar-plane-streaming");

#[cfg(test)]
#[path = "tests/plane_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "tests/ticket_by_core.rs"]
mod ticket_by_core;

#[cfg(test)]
#[path = "tests/own_members.rs"]
mod own_members;

#[cfg(test)]
#[path = "tests/root_term.rs"]
mod root_term;
