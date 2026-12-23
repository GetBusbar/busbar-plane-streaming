// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! The meter's reads: what a live session reads off each frame, in each dialect.

use std::fmt;

use crate::codec::ir::media::AudioFormat;
use crate::codec::ir::usage::IrDuplexUsage;

pub mod peek;
use peek::{base64_len, Head, Lite, Spelled};

/// OpenAI Realtime wire tokens shared by its meter and the bridges that emit its events.
pub(crate) mod openai_wire {
    pub const INPUT_AUDIO_APPEND: &str = "input_audio_buffer.append";
    pub(crate) const ITEM_CREATE: &str = "conversation.item.create";
    pub(crate) const ITEM_TRUNCATE: &str = "conversation.item.truncate";
    pub(crate) const RESPONSE_CREATE: &str = "response.create";
    pub(crate) const INPUT_AUDIO_PART: &str = "input_audio";
    pub(crate) const OUTPUT_AUDIO_PART: &str = "output_audio";
    pub(crate) const OUTPUT_ITEM_ADDED: &str = "response.output_item.added";
    pub(crate) const RESPONSE_DONE: &str = "response.done";
    pub(crate) const RATE_LIMITS_UPDATED: &str = "rate_limits.updated";
    pub(crate) const ITEM_FN_CALL: &str = "function_call";
}

/// Opaque dialect-shaped JSON event bytes relayed by a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WireEvent(pub bytes::Bytes);

/// One metering fact extracted from a provider frame.
#[derive(Debug, Clone, PartialEq)]
pub enum Metered {
    /// Usage report; closes the turn if [`DuplexReader::REPORT_ENDS_TURN`] is true, otherwise updates the open turn.
    Usage(IrDuplexUsage),
    /// Present usage or tool-activity report that could not be decoded; marks the session unread with a closed reason word.
    Unread(&'static str),
    /// Signals turn completion so the pump settles the turn's last usage report.
    TurnEnd,
    /// Number of tool calls opened by this frame.
    ToolOpens(u64),
}

/// Sink for metering facts extracted from a single frame, in frame order.
pub trait MeterOut {
    /// Appends one metering fact.
    fn push(&mut self, fact: Metered);
}

impl MeterOut for Vec<Metered> {
    fn push(&mut self, fact: Metered) {
        Vec::push(self, fact);
    }
}

impl MeterOut for bumpalo::collections::Vec<'_, Metered> {
    fn push(&mut self, fact: Metered) {
        bumpalo::collections::Vec::push(self, fact);
    }
}

const SPELLED_CHARS: usize = 64;

// Closed reason words for Metered::Unread; never contain raw frame bytes.
pub(crate) const UNREAD_DECODE: &str = "decode";
pub(crate) const UNREAD_TRUNCATED: &str = "truncated";

#[derive(Clone, Copy)]
pub(crate) enum Unreadable<'l, 'a> {
    Said(&'static str),
    NotCount(&'static str, &'l Lite<'a>),
    NotObject(&'static str, &'l Lite<'a>),
}

impl fmt::Display for Unreadable<'_, '_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Unreadable::Said(words) => f.write_str(words),
            Unreadable::NotCount(key, v) => write!(
                f,
                "usage field `{key}` is present but is not a count: {}",
                Spelled(v, SPELLED_CHARS)
            ),
            Unreadable::NotObject(member, v) => write!(
                f,
                "usage `{member}` is present but is not an object: {}",
                Spelled(v, SPELLED_CHARS)
            ),
        }
    }
}

// Keeps reported 0 distinct from an absent count.
fn reported_count<'l, 'a>(
    o: Option<&'l Lite<'a>>,
    key: &'static str,
) -> Result<Option<u64>, Unreadable<'l, 'a>> {
    match o.and_then(|x| x.get(key)) {
        None | Some(Lite::Null) => Ok(None),
        Some(v) => crate::codec::ir::usage::read_count_u64(v)
            .map(Some)
            .ok_or(Unreadable::NotCount(key, v)),
    }
}

pub(crate) fn usage_object<'l, 'a>(
    u: &'l Lite<'a>,
    member: &'static str,
) -> Result<(), Unreadable<'l, 'a>> {
    if matches!(u, Lite::Obj(_)) && u.as_number().is_none() {
        return Ok(());
    }
    Err(Unreadable::NotObject(member, u))
}

pub(crate) fn unread_usage(report_len: usize, message: impl fmt::Display) -> Metered {
    crate::log_bridge::plane_debug!(
        delivered = report_len,
        "{message}: usage is unreadable; nothing is stated for this report"
    );
    Metered::Unread(UNREAD_DECODE)
}

/// Stateless per-dialect frame meter for both directions.
pub trait DuplexReader {
    /// Provider protocol name for this codec.
    const DIALECT: &'static str;

    /// Top-level member names that [`Head::read_naming`] flags for full metering.
    const METERED_MEMBERS: &'static [&'static str] = &[];

    /// Reads the provider frame's header, including dialect-specific control classification.
    fn provider_head<'a>(frame: &'a [u8], arena: &'a bumpalo::Bump) -> Option<Head<'a>> {
        Head::read_naming_in(frame, Self::METERED_MEMBERS, arena)
    }

    /// If `true`, a usage report closes the turn immediately; if `false`, [`Metered::TurnEnd`] settles the turn's last report.
    const REPORT_ENDS_TURN: bool = true;

    /// Extracts metering facts from a provider frame; emit usage before any turn boundary.
    fn meter_head(&self, head: Option<&Head<'_>>, frame: &[u8], out: &mut dyn MeterOut);

    /// Like [`Self::meter_head`], reusing a session-owned parser arena.
    fn meter_head_in(
        &self,
        head: Option<&Head<'_>>,
        frame: &[u8],
        out: &mut dyn MeterOut,
        _arena: &bumpalo::Bump,
    ) {
        self.meter_head(head, frame, out);
    }

    /// Invokes `admit(format, decoded_bytes)` for each uplink audio blob; `None` format uses the session's ingress format.
    fn uplink_audio(
        &self,
        top: &Lite<'_>,
        admit: &mut dyn FnMut(Option<AudioFormat>, usize),
    ) -> Result<(), crate::splice::Unmeterable>;

    /// True when `frame` carries active turn content (such as Gemini `serverContent` or
    /// `toolCall`) rather than a standalone delayed usage report.
    fn carries_turn_content(&self, _frame: &[u8], _arena: &bumpalo::Bump) -> bool {
        false
    }
}

#[cfg(test)]
pub(crate) trait MeterDown {
    fn meter_down(&self, frame: &[u8]) -> Vec<Metered>;
}

#[cfg(test)]
impl<R: DuplexReader + ?Sized> MeterDown for R {
    fn meter_down(&self, frame: &[u8]) -> Vec<Metered> {
        let mut out = Vec::<Metered>::new();
        let arena = bumpalo::Bump::new();
        self.meter_head(Self::provider_head(frame, &arena).as_ref(), frame, &mut out);
        out
    }
}

/// OpenAI Realtime GA dialect meter.
#[derive(Debug, Default, Clone, Copy)]
pub struct OpenAiRealtimeCodec;

fn projected_openai_head(frame: &[u8], arena: &bumpalo::Bump) -> Option<Head<'static>> {
    let ty = projected_openai_kind(frame)?;
    if ty == openai_wire::RATE_LIMITS_UPDATED {
        // Drop protected organization data even when its contents exceed normal limits.
        let (_, close) = crate::spans::scan(frame, 0, |_| {})?;
        if crate::spans::past_ws(frame, close + 1) != frame.len() {
            return None;
        }
    } else if !valid_provider_document(frame, arena) {
        return None;
    }
    Some(Head {
        ty: Some(ty),
        named: false,
        tree: None,
    })
}

/// The recognized event kind a frame's last top-level `type` names, read by the bounded span
/// scanner alone: the frame's contents are not validated.
fn projected_openai_kind(frame: &[u8]) -> Option<&'static str> {
    // Only these provider event kinds can change state or emit carrier output.
    // Bound escape decoding by the longest recognized spelling.
    const KINDS: &[&str] = &[
        openai_wire::RATE_LIMITS_UPDATED,
        openai_wire::RESPONSE_DONE,
        openai_wire::OUTPUT_ITEM_ADDED,
        "input_audio_buffer.speech_started",
        "response.output_audio.delta",
        "response.audio.delta",
        "response.output_audio.done",
        "response.audio.done",
        "response.output_item.done",
        "session.created",
        "session.updated",
        "error",
    ];
    let raw = crate::spans::last_member(frame, "type")??;
    let longest = KINDS.iter().map(|kind| kind.len()).max()?;
    if raw.len() > longest * 6 + 2 {
        return None;
    }
    let decoded = crate::spans::text_of(raw)?;
    KINDS.iter().copied().find(|kind| *kind == decoded.as_ref())
}

fn valid_provider_document(frame: &[u8], arena: &bumpalo::Bump) -> bool {
    if busbar_plugin_sdk::json::exceeds_max_depth(frame, busbar_plugin_sdk::json::MAX_JSON_DEPTH) {
        crate::spans::valid_deep_document(frame, arena)
    } else {
        crate::spans::valid_document(frame)
    }
}

fn projected_usage(frame: &[u8], arena: &bumpalo::Bump) -> Option<IrDuplexUsage> {
    if !valid_provider_document(frame, arena) {
        return None;
    }
    let response = crate::spans::last_member(frame, "response")??;
    match crate::spans::last_member(response, "usage")? {
        None | Some(b"null") => Some(IrDuplexUsage::default()),
        Some(raw) => extract_usage(&Lite::read_in(raw, arena)?).ok(),
    }
}

/// Whether a `response.output_item.added` past the bounded reader opens a function call: its item's
/// type alone, read by the selected-field projection. `None` when the frame cannot be read or its
/// item names no type string: whether it opened a call is unknown.
fn projected_tool_open(frame: &[u8], arena: &bumpalo::Bump) -> Option<bool> {
    if !valid_provider_document(frame, arena) {
        return None;
    }
    let item = crate::spans::last_member(frame, "item")??;
    if item.first() != Some(&b'{') {
        return None;
    }
    let kind = crate::spans::last_member(item, "type")??;
    if kind.first() != Some(&b'"') {
        return None;
    }
    // No spelling longer than this can decode to the discriminator: another item type.
    if kind.len() > openai_wire::ITEM_FN_CALL.len() * 6 + 2 {
        return Some(false);
    }
    let kind = crate::spans::text_of(kind)?;
    Some(kind == openai_wire::ITEM_FN_CALL)
}

impl DuplexReader for OpenAiRealtimeCodec {
    const DIALECT: &'static str = crate::provider::OPENAI_REALTIME;

    fn provider_head<'a>(frame: &'a [u8], arena: &'a bumpalo::Bump) -> Option<Head<'a>> {
        Head::read_naming_in(frame, Self::METERED_MEMBERS, arena)
            .or_else(|| projected_openai_head(frame, arena))
    }

    /// A `response.done` (its usage) and a `response.output_item.added` that adds a function call are the billable events.
    fn meter_head(&self, head: Option<&Head<'_>>, frame: &[u8], out: &mut dyn MeterOut) {
        self.meter_head_in(head, frame, out, &bumpalo::Bump::new());
    }

    fn meter_head_in(
        &self,
        head: Option<&Head<'_>>,
        frame: &[u8],
        out: &mut dyn MeterOut,
        arena: &bumpalo::Bump,
    ) {
        let metered = head.is_none_or(|h| {
            matches!(
                h.ty,
                Some(openai_wire::RESPONSE_DONE | openai_wire::OUTPUT_ITEM_ADDED)
            )
        });
        if !metered {
            return;
        }
        let Some(v) = Lite::read_in(frame, arena) else {
            let ty = head.map_or_else(|| projected_openai_kind(frame), |h| h.ty);
            if ty == Some(openai_wire::RESPONSE_DONE) {
                // The response still ends its turn when its usage cannot be read.
                match projected_usage(frame, arena) {
                    Some(usage) => out.push(Metered::Usage(usage)),
                    None => {
                        out.push(unread_usage(
                            frame.len(),
                            "the completion usage exceeds the bounded JSON reader or cannot be read",
                        ));
                        out.push(Metered::TurnEnd);
                    }
                }
            } else if ty == Some(openai_wire::OUTPUT_ITEM_ADDED) {
                // A tool item past the bounded reader still bills its call; an added item whose
                // frame or type cannot be read is marked unread, even where only the event's own
                // type could be recovered.
                match projected_tool_open(frame, arena) {
                    Some(true) => out.push(Metered::ToolOpens(1)),
                    Some(false) => {}
                    None => out.push(unread_usage(
                        frame.len(),
                        "the added item exceeds the bounded JSON reader or cannot be read",
                    )),
                }
            }
            return;
        };
        match v.str_at("type") {
            openai_wire::OUTPUT_ITEM_ADDED => {
                match v.get("item").and_then(|item| item.get("type")) {
                    Some(Lite::Str(kind)) if kind.as_ref() == openai_wire::ITEM_FN_CALL => {
                        out.push(Metered::ToolOpens(1));
                    }
                    Some(Lite::Str(_)) => {}
                    _ => out.push(unread_usage(
                        frame.len(),
                        "the added item has no type string",
                    )),
                }
            }

            openai_wire::RESPONSE_DONE => match response_usage(&v) {
                Ok(usage) => out.push(Metered::Usage(usage)),
                // The response still ends its turn when its usage cannot be read.
                Err(error) => {
                    out.push(unread_usage(frame.len(), error));
                    out.push(Metered::TurnEnd);
                }
            },
            _ => {}
        }
    }

    /// An `input_audio_buffer.append`'s `audio`, each `input_audio` content part of a
    /// `conversation.item.create`'s item, and of every item a `response.create` carries in its
    /// `response.input`. Audio that cannot be counted (not a string, not base64, or a member the
    /// frame names twice) is `Err`: the frame is refused, never relayed uncounted.
    fn uplink_audio(
        &self,
        top: &Lite<'_>,
        admit: &mut dyn FnMut(Option<AudioFormat>, usize),
    ) -> Result<(), crate::splice::Unmeterable> {
        match frame_type(top)? {
            openai_wire::INPUT_AUDIO_APPEND => {
                admit(None, audio_len(top)?.ok_or(crate::splice::Unmeterable)?)
            }
            openai_wire::ITEM_CREATE => item_audio(only(top, "item")?, admit)?,
            openai_wire::RESPONSE_CREATE => {
                let input = only(top, "response")?
                    .map(|response| only(response, "input"))
                    .transpose()?
                    .flatten();
                if let Some(Lite::Arr(items)) = input {
                    for item in items.iter() {
                        item_audio(Some(item), admit)?;
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }
}

/// The member `key` of `holder`, named at most once.
fn only<'l, 'a>(
    holder: &'l Lite<'a>,
    key: &str,
) -> Result<Option<&'l Lite<'a>>, crate::splice::Unmeterable> {
    holder.only(key).map_err(|_| crate::splice::Unmeterable)
}

/// The frame's `type`, the last one written. A frame naming more than one `type` where any of
/// them carries uplink audio is `Err`: a far end that reads the first would read another frame.
fn frame_type<'l>(top: &'l Lite<'_>) -> Result<&'l str, crate::splice::Unmeterable> {
    let Lite::Obj(members) = top else {
        return Ok("");
    };
    let mut types = members.iter().filter(|(k, _)| k == "type").map(|(_, v)| v);
    let audio_bearing = |v: &Lite<'_>| matches!(v, Lite::Str(t) if matches!(t.as_ref(), openai_wire::INPUT_AUDIO_APPEND | openai_wire::ITEM_CREATE | openai_wire::RESPONSE_CREATE | openai_wire::INPUT_AUDIO_PART | openai_wire::OUTPUT_AUDIO_PART));
    if types.clone().nth(1).is_some() && types.any(audio_bearing) {
        return Err(crate::splice::Unmeterable);
    }
    Ok(top.str_at("type"))
}

/// The length of one base64 audio string. Omitted or null audio is allowed on item parts.
fn audio_len(holder: &Lite<'_>) -> Result<Option<usize>, crate::splice::Unmeterable> {
    match only(holder, "audio")? {
        None | Some(Lite::Null) => Ok(None),
        Some(Lite::Str(audio)) => base64_len(audio)
            .map(Some)
            .ok_or(crate::splice::Unmeterable),
        Some(_) => Err(crate::splice::Unmeterable),
    }
}

/// Each content part of `item` that carries audio: the caller's, or the assistant's replayed.
fn item_audio(
    item: Option<&Lite<'_>>,
    admit: &mut dyn FnMut(Option<AudioFormat>, usize),
) -> Result<(), crate::splice::Unmeterable> {
    let Some(item) = item else {
        return Ok(());
    };
    if let Some(Lite::Arr(parts)) = only(item, "content")? {
        for part in parts.iter() {
            match frame_type(part)? {
                openai_wire::INPUT_AUDIO_PART => admit(None, audio_len(part)?.unwrap_or_default()),
                openai_wire::OUTPUT_AUDIO_PART => {
                    if let Some(len) = audio_len(part)? {
                        admit(None, len);
                    }
                }
                _ => {}
            }
        }
    }
    Ok(())
}

/// A completed response always carries its response object. Its usage report is optional.
fn response_usage<'l, 'a>(event: &'l Lite<'a>) -> Result<IrDuplexUsage, Unreadable<'l, 'a>> {
    let response = event.get("response").ok_or(Unreadable::Said(
        "response.done is missing its response object",
    ))?;
    usage_object(response, "response")?;
    match response.get("usage") {
        None | Some(Lite::Null) => Ok(IrDuplexUsage::default()),
        Some(usage) => extract_usage(usage),
    }
}

/// Extract the split token classes from a `response.done.usage` object (audio vs text are attributed separately).
fn extract_usage<'l, 'a>(u: &'l Lite<'a>) -> Result<IrDuplexUsage, Unreadable<'l, 'a>> {
    usage_object(u, "usage")?;
    let ind = u.get("input_token_details");
    let outd = u.get("output_token_details");
    for (member, details) in [("input_token_details", ind), ("output_token_details", outd)] {
        if let Some(details) = details.filter(|v| !matches!(v, Lite::Null)) {
            usage_object(details, member)?;
        }
    }
    // Counts are used verbatim (never clamped or fabricated). Unstated directions or
    // breakdown sums exceeding their scalar fail closed as unreadable.
    let over = Unreadable::Said("usage breakdown rows exceed the count they itemize");
    fn exceeds(rows: &[u64], count: Option<u64>) -> bool {
        count.is_some_and(|n| {
            rows.iter()
                .try_fold(0u64, |sum, row| sum.checked_add(*row))
                .is_none_or(|sum| sum > n)
        })
    }
    // Cached rows attribute input modality only when input_token_details omits it, and cannot exceed stated input rows.
    let cached_details = ind.and_then(|details| details.get("cached_tokens_details"));
    let mut input_stated = false;
    let mut rows_in = [0u64; 3];
    let mut cached_rows = [0u64; 3];
    for (i, name) in ["audio_tokens", "image_tokens", "text_tokens"]
        .into_iter()
        .enumerate()
    {
        let row = reported_count(ind, name)?;
        let cached = reported_count(cached_details, name)?;
        if row.is_some_and(|row| cached.is_some_and(|cached| cached > row)) {
            return Err(over);
        }
        input_stated |= row.is_some();
        rows_in[i] = row.or(cached).unwrap_or_default();
        cached_rows[i] = cached.unwrap_or_default();
    }
    let [audio_in, image_in, text_row_in] = rows_in;
    let audio_row_out = reported_count(outd, "audio_tokens")?;
    let text_row_out = reported_count(outd, "text_tokens")?;
    let rows_out = [
        audio_row_out.unwrap_or_default(),
        text_row_out.unwrap_or_default(),
    ];
    let [audio_out, text_row_out_n] = rows_out;
    let reported_input = reported_count(Some(u), "input_tokens")?;
    let reported_output = reported_count(Some(u), "output_tokens")?;
    let output_stated = audio_row_out.is_some() || text_row_out.is_some();
    if !(input_stated || reported_input.is_some()) || !(output_stated || reported_output.is_some())
    {
        return Err(Unreadable::Said("usage states no input or no output count"));
    }
    if exceeds(&rows_in, reported_input) || exceeds(&rows_out, reported_output) {
        return Err(over);
    }
    // When a direction scalar is present, text gets the remainder after explicit non-text rows.
    let text_in = reported_input.map_or(text_row_in, |input| input - audio_in - image_in);
    let text_out = reported_output.map_or(text_row_out_n, |output| output - audio_out);
    let input = [audio_in, image_in, text_in]
        .into_iter()
        .fold(0, u64::saturating_add);
    let cached_row_sum = cached_rows
        .iter()
        .try_fold(0u64, |sum, row| sum.checked_add(*row));
    let cached_reported = reported_count(ind, "cached_tokens")?;
    let cached = match cached_reported {
        Some(n) => n,
        None => cached_row_sum.ok_or(over)?,
    };
    if exceeds(&[cached], Some(input)) || exceeds(&cached_rows, cached_reported) {
        return Err(over);
    }
    let itemized = [audio_in, image_in, text_in, audio_out, text_out];
    let total = reported_count(Some(u), "total_tokens")?;
    if exceeds(&itemized, total) {
        return Err(over);
    }
    Ok(IrDuplexUsage {
        audio_in,
        audio_out,
        text_in,
        text_out,
        image_in,
        video_in: 0,
        cached,
        // Any excess in total_tokens over itemized counts goes to `unitemized`, not input/output.
        unitemized: total.map_or(0, |total| {
            total - itemized.into_iter().fold(0, u64::saturating_add)
        }),
        ..IrDuplexUsage::default()
    })
}

/// Gemini Live (`BidiGenerateContent`) dialect meter.
pub mod gemini;

#[cfg(test)]
mod tests;

#[cfg(test)]
#[path = "usage_refusal_tests.rs"]
mod usage_refusal_tests;

#[cfg(test)]
#[path = "peek_tests.rs"]
mod peek_tests;
