// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! The governed splice: the one edit a same-dialect relay makes to a caller's bytes.

use std::io::Write as _;
use std::time::Duration;

use crate::spans::{self, each_element, past_ws, text_of, value_end};
use bytes::{BufMut, Bytes, BytesMut};
use serde::Serialize;

use crate::codec::ir::codec::gemini::GeminiLiveCodec;
use crate::codec::ir::codec::peek::Lite;
use crate::codec::ir::codec::{openai_wire::ITEM_TRUNCATE, OpenAiRealtimeCodec};
use crate::codec::ir::config::{self, SessionConfig};
use crate::codec::ir::media::AudioFormat;

#[cfg(test)]
use crate::codec::ir::config::{MaxOutputTokens, RuleSpec};
#[cfg(test)]
use serde_json::{Map, Value};

/// Compiled splice rule for one top-level governed JSON object.
#[derive(Debug)]
pub struct Rule {
    /// Top-level member holding the governed object.
    pub at: &'static str,
    /// If `true`, match keys under ProtoJSON camelCase/snake_case equivalence.
    pub proto_names: bool,
    /// Root splice node for the governed object.
    pub node: Node,
}

/// One JSON object level in a compiled splice [`Rule`].
#[derive(Debug, Default)]
pub struct Node {
    /// Keys stripped at this level.
    pub cut: Vec<&'static str>,
    /// Members containing deeper cuts, paired with their [`Node::children`] index.
    pub reach: Vec<(&'static str, usize)>,
    /// Locked members written in order.
    pub set: Vec<SetMember>,
    /// Objects reached by caps but not named in `set`, in key order.
    pub under: Vec<UnderMember>,
    /// Numeric caps enforced on direct members of this level.
    pub caps: Vec<CapMember>,
    /// Child nodes referenced by `reach`, `set`, and `under`.
    pub children: Vec<Node>,
}

/// Pre-encoded locked member for a [`Node`].
#[derive(Debug)]
pub struct SetMember {
    /// Member key.
    pub key: String,
    /// JSON-encoded key followed by `:`.
    pub head: Vec<u8>,
    /// Child node index when merging into a caller object; `None` replaces wholesale.
    pub merge: Option<usize>,
    /// Pre-encoded JSON value used when not merging.
    pub whole: Vec<u8>,
}

/// Child object reached by a [`Cap`] without an enclosing [`SetMember`].
#[derive(Debug)]
pub struct UnderMember {
    /// Member key.
    pub key: &'static str,
    /// JSON-encoded key followed by `:`.
    pub head: Vec<u8>,
    /// Child node index in [`Node::children`].
    pub child: usize,
    /// Whether any descendant cap emits a default when absent.
    pub when_absent: bool,
    /// Pre-encoded object written when absent or replacing a non-object caller value.
    pub fresh: Vec<u8>,
}

/// Compiled numeric cap on a direct member of a [`Node`].
#[derive(Debug)]
pub struct CapMember {
    /// Member key.
    pub key: &'static str,
    /// JSON-encoded key followed by `:`.
    pub head: Vec<u8>,
    /// Lower bound.
    pub floor: u64,
    /// Upper bound.
    pub ceiling: u64,
    /// Whether to write `ceiling` when the caller omits the key.
    pub when_absent: bool,
}

/// Numeric member clamped to `floor..=ceiling` (non-integers such as `"inf"` clamp to `ceiling`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cap {
    /// Path of enclosing objects from the governed object (`&[]` for direct members).
    pub path: &'static [&'static str],
    /// Member key.
    pub key: &'static str,
    /// Minimum numeric value.
    pub floor: u64,
    /// Maximum numeric value.
    pub ceiling: u64,
    /// Whether to emit `ceiling` if the caller omits the key.
    pub when_absent: bool,
}

/// Dialect-specific governance rules for splicing, instruction checks, and control frames.
pub trait LockedKeys {
    /// Top-level keys that require inspection or splicing; frames naming none pass unchanged.
    const GOVERNED: &'static [&'static str];
    /// Configuration key permitted only on the first client frame.
    const INITIAL_ONLY_CONFIG: Option<&'static str> = None;
    /// Allowlist of top-level client keys, if closed.
    const ALLOWED_CLIENT_KEYS: Option<&'static [&'static str]> = None;
    /// Required discriminator for native configuration frames, if any.
    const CONFIGURE_TYPE: Option<&'static str> = None;
    /// Builds the session configuration splice [`Rule`].
    fn configure_rule(&self, locked: &SessionConfig) -> Rule;
    /// Builds the per-response splice [`Rule`], if the dialect supports per-response overrides.
    fn response_rule(&self, locked: &SessionConfig) -> Option<Rule>;
    /// Encodes a standalone configuration frame carrying `locked`.
    fn locked_frame_into(&self, locked: &SessionConfig, out: &mut BytesMut) -> Option<Bytes>;
    /// Test helper returning an owned locked frame.
    #[cfg(test)]
    fn locked_frame(&self, locked: &SessionConfig) -> Option<Bytes> {
        self.locked_frame_into(locked, &mut BytesMut::new())
    }
    /// Encodes a session-end control frame (`window` is ceiling for `session_expired` or drain time for `server_draining`).
    fn ceiling_frame_into(&self, code: &str, window: Duration, out: &mut BytesMut)
        -> Option<Bytes>;
    /// Test helper returning an owned ceiling frame.
    #[cfg(test)]
    fn ceiling_frame(&self, code: &str, ceiling_secs: u64) -> Option<Bytes> {
        self.ceiling_frame_into(
            code,
            Duration::from_secs(ceiling_secs),
            &mut BytesMut::new(),
        )
    }
    /// Encodes a playback truncation frame for `item_id` at `audio_end_ms`, if supported.
    fn truncate_frame_into(
        &self,
        item_id: &str,
        audio_end_ms: u64,
        out: &mut BytesMut,
    ) -> Option<Bytes>;
    /// Returns `true` if `frame` attempts to author a `system`/`developer` item (or is unreadable).
    fn authors_instructions(&self, frame: &[u8]) -> bool;
    /// Checks an already-parsed caller frame for disallowed instruction roles.
    fn authors_instructions_in(&self, frame: &[u8], _read: &Lite<'_>) -> bool {
        self.authors_instructions(frame)
    }
    /// Reads the uplink audio format configured by `frame`; fails closed on unknown or conflicting formats.
    fn uplink_format(&self, frame: &[u8]) -> Result<Option<AudioFormat>, Unmeterable>;
    /// Reads the uplink audio format from an already-parsed frame.
    fn uplink_format_in(
        &self,
        frame: &[u8],
        _read: &Lite<'_>,
    ) -> Result<Option<AudioFormat>, Unmeterable> {
        self.uplink_format(frame)
    }
}

const INSTRUCTING_ROLES: &[&str] = &["system", "developer"];

fn members_named<'r, 'f>(
    value: &'r Lite<'f>,
    key: &'static str,
) -> impl Iterator<Item = &'r Lite<'f>> {
    let fields = match value {
        Lite::Obj(fields) => *fields,
        _ => &[],
    };
    fields
        .iter()
        .filter_map(move |(name, value)| (name == key).then_some(value))
}

fn instructing_role(role: &str) -> bool {
    INSTRUCTING_ROLES
        .iter()
        .any(|r| r.eq_ignore_ascii_case(role.trim()))
}

// OpenAI Realtime requires `event_id` on every server event.
#[derive(Serialize)]
struct ErrorEvent<'a> {
    error: ErrorBody<'a>,
    event_id: std::fmt::Arguments<'a>,
    #[serde(rename = "type")]
    kind: &'static str,
}

#[derive(Serialize)]
struct ErrorBody<'a> {
    code: &'a str,
    message: std::fmt::Arguments<'a>,
    #[serde(rename = "type")]
    kind: &'static str,
}

#[derive(Serialize)]
struct TruncateEvent<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    item_id: &'a str,
    content_index: u32,
    audio_end_ms: u64,
}

impl LockedKeys for OpenAiRealtimeCodec {
    const CONFIGURE_TYPE: Option<&'static str> = Some("session.update");
    const GOVERNED: &'static [&'static str] = &["session", "response", "item"];

    /// The locked keys in the GA `session` shape the GA socket reads; each locked key's pre-GA
    /// spelling is cut, so neither spelling of it is the caller's, and so is input transcription.
    fn configure_rule(&self, locked: &SessionConfig) -> Rule {
        config::realtime_configure_rule(locked)
    }

    /// `response.create`'s `response`: a caller's own `max_output_tokens` never lifts the
    /// ceiling, and a response is spoken in the locked voice and output format (each spelling).
    fn response_rule(&self, locked: &SessionConfig) -> Option<Rule> {
        Some(config::realtime_response_rule(locked))
    }

    /// A GA `session.update` carrying the locked session ([`SessionConfig::ga_session`]).
    fn locked_frame_into(&self, locked: &SessionConfig, out: &mut BytesMut) -> Option<Bytes> {
        out.clear();
        config::realtime_locked_frame_into(locked, (&mut *out).writer())?;
        Some(out.split().freeze())
    }

    /// An `error` event naming `code` and the ceiling the session reached.
    fn ceiling_frame_into(
        &self,
        code: &str,
        window: Duration,
        out: &mut BytesMut,
    ) -> Option<Bytes> {
        out.clear();
        let ceiling_secs = window.as_secs();
        let mut write_event = |message: std::fmt::Arguments<'_>| {
            serde_json::to_writer(
                (&mut *out).writer(),
                &ErrorEvent {
                    error: ErrorBody {
                        code,
                        message,
                        kind: if code == "budget_exhausted" {
                            crate::reply::QUOTA_EXHAUSTED_TYPE
                        } else {
                            "invalid_request_error"
                        },
                    },
                    event_id: format_args!("evt_{code}"),
                    kind: "error",
                },
            )
        };
        match code {
            crate::session_pump::SESSION_CEILING_REASON => write_event(format_args!(
                "the session reached its configured ceiling of {ceiling_secs} s (streams.session_max_secs)"
            )),
            _ => write_event(format_args!("the session ends: {code}")),
        }
        .ok()?;
        Some(out.split().freeze())
    }

    /// A `conversation.item.truncate` of the item's first content part (the audio) at
    /// `audio_end_ms`.
    fn truncate_frame_into(
        &self,
        item_id: &str,
        audio_end_ms: u64,
        out: &mut BytesMut,
    ) -> Option<Bytes> {
        out.clear();
        serde_json::to_writer(
            (&mut *out).writer(),
            &TruncateEvent {
                kind: ITEM_TRUNCATE,
                item_id,
                content_index: 0,
                audio_end_ms,
            },
        )
        .ok()?;
        Some(out.split().freeze())
    }

    /// `conversation.item.create`'s `item`, and `response.create`'s `response.input` items,
    /// read wherever they sit at the top level.
    fn authors_instructions(&self, frame: &[u8]) -> bool {
        let mut instructs_model = false;
        let read = each_member(frame, past_ws(frame, 0), |key, m| {
            let verdict = match key {
                "item" => instructs(frame, m.at),
                "response" => input_instructs(frame, m.at),
                _ => Some(false),
            };
            instructs_model |= verdict != Some(false);
            Ok::<(), Unmeterable>(())
        });
        read.is_none() || instructs_model
    }

    fn authors_instructions_in(&self, _frame: &[u8], read: &Lite<'_>) -> bool {
        if !matches!(read, Lite::Obj(_)) {
            return true;
        }
        let instructs = |item: &Lite<'_>| {
            members_named(item, "role")
                .any(|role| matches!(role, Lite::Str(s) if instructing_role(s)))
        };
        members_named(read, "item").any(instructs)
            || members_named(read, "response")
                .flat_map(|response| members_named(response, "input"))
                .any(|input| matches!(input, Lite::Arr(items) if items.iter().any(instructs)))
    }

    fn uplink_format_in(
        &self,
        frame: &[u8],
        read: &Lite<'_>,
    ) -> Result<Option<AudioFormat>, Unmeterable> {
        if !matches!(read, Lite::Obj(_)) {
            return Err(Unmeterable);
        }
        let has_format = members_named(read, "session").any(|session| {
            session.get("input_audio_format").is_some()
                || members_named(session, "audio")
                    .flat_map(|audio| members_named(audio, "input"))
                    .any(|input| input.get("format").is_some())
        });
        if has_format {
            // The raw reader compares exact decimal rate spellings and all duplicate values.
            self.uplink_format(frame)
        } else {
            Ok(None)
        }
    }

    /// The legacy `session.input_audio_format` and the GA `session.audio.input.format`, every
    /// spelling of each the frame carries.
    fn uplink_format(&self, frame: &[u8]) -> Result<Option<AudioFormat>, Unmeterable> {
        let mut named = Named::default();
        each_member(frame, past_ws(frame, 0), |key, session| {
            if key != "session" || frame.get(session.at) != Some(&b'{') {
                return Ok(());
            }
            each_member(frame, session.at, |key, m| match key {
                "input_audio_format" => named.add(legacy_format(&frame[m.at..m.end])?),
                "audio" => nested(frame, m.at, "input", |input| {
                    nested(frame, input, "format", |format| {
                        named.add(ga_format(frame, format)?)
                    })
                }),
                _ => Ok(()),
            })
            .ok_or(Unmeterable)?
        })
        .ok_or(Unmeterable)??;
        Ok(named.0)
    }
}

/// A caller frame names an uplink audio format the plane cannot meter, or two that disagree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unmeterable;

/// The one format a frame's keys name, or none; a second that disagrees is refused.
#[derive(Default)]
struct Named(Option<AudioFormat>);

impl Named {
    fn add(&mut self, format: Option<AudioFormat>) -> Result<(), Unmeterable> {
        match (self.0, format) {
            (_, None) => Ok(()),
            (None, Some(f)) => {
                self.0 = Some(f);
                Ok(())
            }
            (Some(a), Some(b)) if a == b => Ok(()),
            _ => Err(Unmeterable),
        }
    }
}

/// Each object at a `key` member of the object at `b[open]`, where it starts, handed to `f` in
/// order (none when `b[open]` is not an object: the far end refuses that shape itself).
fn nested(
    b: &[u8],
    open: usize,
    key: &str,
    mut f: impl FnMut(usize) -> Result<(), Unmeterable>,
) -> Result<(), Unmeterable> {
    if b.get(open) != Some(&b'{') {
        return Ok(());
    }
    each_member(b, open, |k, m| if k == key { f(m.at) } else { Ok(()) }).ok_or(Unmeterable)?
}

fn whole_number(raw: &[u8]) -> Option<u64> {
    crate::codec::ir::codec::peek::decimal::Decimal::parse(std::str::from_utf8(raw).ok()?)?.as_u64()
}

/// A legacy format token (`"pcm16"`, `"g711_ulaw"`); `null` names none.
fn legacy_format(value: &[u8]) -> Result<Option<AudioFormat>, Unmeterable> {
    if value == b"null" {
        return Ok(None);
    }
    let token = text_of(value).ok_or(Unmeterable)?;
    AudioFormat::from_wire(&token)
        .filter(|format| format.session_negotiable())
        .map(Some)
        .ok_or(Unmeterable)
}

/// A GA format object (`{"type":"audio/pcm","rate":24000}`, `{"type":"audio/pcmu"}`), or a
/// legacy token where one is written in its place; `null` names none.
fn ga_format(b: &[u8], at: usize) -> Result<Option<AudioFormat>, Unmeterable> {
    let end = value_end(b, at).ok_or(Unmeterable)?;
    if b.get(at) != Some(&b'{') {
        return legacy_format(&b[at..end]);
    }
    let mut named = Named::default();
    let mut pcm = false;
    each_member(b, at, |key, m| {
        if key != "type" {
            return Ok(());
        }
        let token = text_of(&b[m.at..m.end]).ok_or(Unmeterable)?;
        match token.as_ref() {
            "audio/pcm" => pcm = true,
            "audio/pcmu" => named.add(Some(AudioFormat::G711Ulaw))?,
            "audio/pcma" => named.add(Some(AudioFormat::G711Alaw))?,
            _ => return Err(Unmeterable),
        }
        Ok(())
    })
    .ok_or(Unmeterable)??;
    if pcm {
        each_member(b, at, |key, m| {
            if key != "rate" {
                return Ok(());
            }
            if whole_number(&b[m.at..m.end]) != Some(24_000) {
                return Err(Unmeterable);
            }
            Ok(())
        })
        .ok_or(Unmeterable)??;
        named.add(Some(AudioFormat::Pcm16))?;
    }
    match named.0 {
        Some(f) => Ok(Some(f)),

        None => Err(Unmeterable),
    }
}

/// Whether the item at `b[at]` is in an instructing role: `Some(true)` when any `role` it
/// carries is one, `Some(false)` when none is (or it is not an object), `None` when it cannot
/// be read.
fn instructs(b: &[u8], at: usize) -> Option<bool> {
    if b.get(at) != Some(&b'{') {
        return Some(false);
    }
    let mut instructing = false;
    each_member(b, at, |key, m| {
        if key == "role" {
            if let Some(role) = text_of(&b[m.at..m.end]) {
                instructing |= instructing_role(&role);
            }
        }
        Ok::<(), Unmeterable>(())
    })?
    .ok()?;
    Some(instructing)
}

/// Whether the response object at `b[at]` carries, in any `input` array, an item in an
/// instructing role.
fn input_instructs(b: &[u8], at: usize) -> Option<bool> {
    if b.get(at) != Some(&b'{') {
        return Some(false);
    }
    // `Err(Some(true))`: an item in an instructing role; `Err(None)`: an `input` array or an item
    // in it that cannot be read. Either ends the read, in the order the items are written.
    let read = each_member(b, at, |key, m| {
        if key != "input" {
            return Ok(());
        }
        // The array is read whole before any item in it is judged.
        if each_element(b, m.at, |_| Ok::<(), ()>(())).is_err() {
            return Err(None);
        }
        let judged = each_element(b, m.at, |item| match instructs(b, item) {
            Some(false) => Ok(()),
            Some(true) => Err(true),
            None => Err(false),
        });
        match judged {
            Ok(()) => Ok(()),
            Err(Some(true)) => Err(Some(true)),
            Err(_) => Err(None),
        }
    })?;
    match read {
        Ok(()) => Some(false),
        Err(verdict) => verdict,
    }
}

impl LockedKeys for GeminiLiveCodec {
    const INITIAL_ONLY_CONFIG: Option<&'static str> = Some("setup");
    const ALLOWED_CLIENT_KEYS: Option<&'static [&'static str]> = Some(&[
        "setup",
        "clientContent",
        "client_content",
        "realtimeInput",
        "realtime_input",
        "toolResponse",
        "tool_response",
    ]);
    const GOVERNED: &'static [&'static str] = &["setup", "clientContent", "client_content"];

    /// `setup`, locked to `locked`.
    fn configure_rule(&self, locked: &SessionConfig) -> Rule {
        config::gemini_configure_rule(locked)
    }

    fn response_rule(&self, _locked: &SessionConfig) -> Option<Rule> {
        None
    }

    /// A `setup` carrying the locked session.
    fn locked_frame_into(&self, locked: &SessionConfig, out: &mut BytesMut) -> Option<Bytes> {
        out.clear();
        config::gemini_locked_frame_into(locked, (&mut *out).writer())?;
        Some(out.split().freeze())
    }

    /// A Gemini `goAway` carries the remaining drain window for a draining server,
    /// and zero time for an immediate session ending.
    fn ceiling_frame_into(
        &self,
        code: &str,
        window: Duration,
        out: &mut BytesMut,
    ) -> Option<Bytes> {
        out.clear();
        let remaining = if code == "server_draining" {
            window
        } else {
            Duration::ZERO
        };
        #[derive(Serialize)]
        struct GoAway<'a> {
            #[serde(rename = "timeLeft")]
            time_left: std::fmt::Arguments<'a>,
        }
        #[derive(Serialize)]
        struct Event<'a> {
            #[serde(rename = "goAway")]
            go_away: GoAway<'a>,
        }
        let seconds = remaining.as_secs();
        let millis = remaining.subsec_millis();
        let mut write = |time_left: std::fmt::Arguments<'_>| {
            serde_json::to_writer(
                (&mut *out).writer(),
                &Event {
                    go_away: GoAway { time_left },
                },
            )
        };
        if millis == 0 {
            write(format_args!("{seconds}s"))
        } else {
            write(format_args!("{seconds}.{millis:03}s"))
        }
        .ok()?;
        Some(out.split().freeze())
    }

    /// Gemini Live's client messages have no way to cut a model turn at the audio the caller
    /// heard: the server cuts its own turn when its activity detection hears the caller.
    fn truncate_frame_into(
        &self,
        _item_id: &str,
        _audio_end_ms: u64,
        _out: &mut BytesMut,
    ) -> Option<Bytes> {
        None
    }

    /// A `clientContent` turn, in either spelling of the member: its role is the caller's to write,
    /// so one in an instructing role is an instruction.
    fn authors_instructions(&self, frame: &[u8]) -> bool {
        let arena = bumpalo::Bump::new();
        Lite::read_in(frame, &arena).is_none_or(|read| self.authors_instructions_in(frame, &read))
    }

    fn authors_instructions_in(&self, _frame: &[u8], read: &Lite<'_>) -> bool {
        let instructs = |turn: &Lite<'_>| {
            members_named(turn, "role")
                .any(|role| matches!(role, Lite::Str(s) if instructing_role(s)))
        };
        members_named(read, "clientContent")
            .chain(members_named(read, "client_content"))
            .flat_map(|content| members_named(content, "turns"))
            .any(|turns| match turns {
                Lite::Arr(turns) => turns.iter().any(instructs),
                turn => instructs(turn),
            })
    }

    /// Gemini Live states each uplink blob's format on the blob itself (its `mimeType`), and
    /// each blob is metered at the format it states: `setup` configures none.
    fn uplink_format(&self, _frame: &[u8]) -> Result<Option<AudioFormat>, Unmeterable> {
        Ok(None)
    }
}

/// Apply the rule to a previously validated JSON object. The caller supplies an
/// empty output buffer. Return true when a governed object was rewritten, false
/// when absent, and None for ambiguous members or an unreadable governed shape.
#[must_use]
pub fn splice_into(frame: &[u8], rule: &Rule, out: &mut Vec<u8>) -> Option<bool> {
    let open = past_ws(frame, 0);
    let mut governed = 0_usize;
    let mut at = None;
    let (read, close) = members_to_close(frame, open, |key, m| {
        if key == rule.at {
            governed += 1;
            if frame.get(m.at) == Some(&b'{') {
                at = Some((m.at, m.end));
            }
        }
        Ok::<(), Unmeterable>(())
    })?;
    read.ok()?;
    if past_ws(frame, close + 1) != frame.len() || governed > 1 {
        return None;
    }
    let Some((start, end)) = at else {
        return Some(false);
    };
    #[cfg(test)]
    crate::counts::bump(&crate::counts::SPLICE_COPIES);
    // Only the bytes outside the governed object are certain to survive this rewrite.
    out.reserve(frame.len() - (end - start));
    out.extend_from_slice(&frame[..start]);
    object(frame, start, &rule.node, rule.proto_names, out)?;
    out.extend_from_slice(&frame[end..]);
    Some(true)
}

/// `frame` with `rule` applied, as a frame of its own: the tests' reading of [`splice_into`].
#[cfg(test)]
#[must_use]
pub fn splice(frame: &[u8], rule: &Rule) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    if splice_into(frame, rule, &mut out)? {
        Some(out)
    } else {
        Some(frame.to_vec())
    }
}

fn named(key: &str, proto: bool, name: &str) -> bool {
    if proto {
        crate::codec::ir::codec::peek::proto_field_matches(key, name)
    } else {
        key == name
    }
}

fn sep(out: &mut Vec<u8>, first: &mut bool) {
    if !std::mem::take(first) {
        out.push(b',');
    }
}

// Rebuilds the object at `b[open]` into `out`: preserving un-governed caller keys verbatim,
// then applying `set` (merging objects), `under` (capped child objects), and direct `caps`.
fn object(b: &[u8], open: usize, node: &Node, proto: bool, out: &mut Vec<u8>) -> Option<()> {
    out.push(b'{');
    let mut first = true;
    each_member(b, open, |key, m| {
        let skip = node.cut.iter().any(|c| named(key, proto, c))
            || node.set.iter().any(|s| named(key, proto, &s.key))
            || node.caps.iter().any(|c| named(key, proto, c.key))
            || node.under.iter().any(|u| named(key, proto, u.key));
        if skip {
            return Ok(());
        }
        sep(out, &mut first);
        let reached = node
            .reach
            .iter()
            .find(|(name, _)| named(key, proto, name))
            .map(|&(_, child)| child);
        match reached {
            Some(child) if b.get(m.at) == Some(&b'{') => {
                // A key is cut deeper down: the member is rebuilt where the caller wrote it.
                out.extend_from_slice(&b[m.key_start..m.at]);
                object(b, m.at, node.children.get(child).ok_or(())?, proto, out).ok_or(())
            }
            _ => {
                out.extend_from_slice(&b[m.key_start..m.end]);
                Ok(())
            }
        }
    })?
    .ok()?;

    for s in &node.set {
        sep(out, &mut first);
        out.extend_from_slice(&s.head);
        let merged = s
            .merge
            .and_then(|child| Some((last_object(b, open, &s.key, proto)?, child)));
        match merged {
            Some((at, child)) => object(b, at, node.children.get(child)?, proto, out)?,
            None => out.extend_from_slice(&s.whole),
        }
    }
    for u in &node.under {
        match last_object(b, open, u.key, proto) {
            Some(at) => {
                sep(out, &mut first);
                out.extend_from_slice(&u.head);
                object(b, at, node.children.get(u.child)?, proto, out)?;
            }
            None if u.when_absent || names(b, open, u.key, proto) => {
                sep(out, &mut first);
                out.extend_from_slice(&u.head);
                out.extend_from_slice(&u.fresh);
            }
            None => {}
        }
    }
    for c in &node.caps {
        let mut written = false;
        let mut asked = c.ceiling;
        each_member(b, open, |key, m| {
            if named(key, proto, c.key) {
                written = true;
                let cap = whole_number(&b[m.at..m.end]);
                asked = asked.min(cap.unwrap_or(c.ceiling));
            }
            Ok::<(), Unmeterable>(())
        })?
        .ok()?;
        if c.when_absent || written {
            sep(out, &mut first);
            out.extend_from_slice(&c.head);
            write!(out, "{}", asked.max(c.floor)).ok()?;
        }
    }
    out.push(b'}');
    Some(())
}

/// Where the value of the last member of the object at `b[open]` named `key` starts, when it is
/// an object.
fn last_object(b: &[u8], open: usize, key: &str, proto: bool) -> Option<usize> {
    let mut last = None;
    each_member(b, open, |k, m| {
        if named(k, proto, key) {
            last = (b.get(m.at) == Some(&b'{')).then_some(m.at);
        }
        Ok::<(), Unmeterable>(())
    })?
    .ok()?;
    last
}

/// Whether the object at `b[open]` names `key` at all.
fn names(b: &[u8], open: usize, key: &str, proto: bool) -> bool {
    let mut found = false;
    let _ = each_member(b, open, |k, _| {
        found |= named(k, proto, key);
        Ok::<(), Unmeterable>(())
    });
    found
}

/// Where one member of an object sits: its key's opening quote, and its value's span.
#[derive(Clone, Copy)]
struct Member {
    key_start: usize,
    at: usize,
    end: usize,
}

/// Each member of the object at `b[open]` (the contract's scanner, each key read as JSON), its
/// key and where it sits handed to `f` in order until `f` answers `Err`. `None` when `b[open]` is
/// not one object whose every key reads as JSON: nothing is handed `f` then.
fn each_member<E>(
    b: &[u8],
    open: usize,
    f: impl FnMut(&str, Member) -> Result<(), E>,
) -> Option<Result<(), E>> {
    members_to_close(b, open, f).map(|(read, _)| read)
}

/// [`each_member`], answering with it where the object's closing brace sits.
fn members_to_close<E>(
    b: &[u8],
    open: usize,
    mut f: impl FnMut(&str, Member) -> Result<(), E>,
) -> Option<(Result<(), E>, usize)> {
    if b.get(open) != Some(&b'{') {
        return None;
    }
    #[cfg(test)]
    crate::counts::bump(&crate::counts::GOVERNED_OBJECT_SCANS);
    let mut keys = true;
    spans::scan(b, open, |m| keys &= text_of(m.raw_key).is_some())?;
    if !keys {
        return None;
    }
    let mut read = Ok(());
    let (_, close) = spans::scan(b, open, |m| {
        if read.is_ok() {
            if let Some(key) = text_of(m.raw_key) {
                read = f(
                    &key,
                    Member {
                        key_start: m.key_start,
                        at: m.value_start,
                        end: m.value_end,
                    },
                );
            }
        }
    })?;
    Some((read, close))
}

#[cfg(test)]
#[path = "tests/splice_tests.rs"]
mod tests;
