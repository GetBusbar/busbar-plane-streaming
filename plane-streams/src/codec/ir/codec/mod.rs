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
    pub(crate) const OUTPUT_ITEM_ADDED: &str = "response.output_item.added";
    pub(crate) const RESPONSE_DONE: &str = "response.done";
    pub(crate) const RATE_LIMITS_UPDATED: &str = "rate_limits.updated";
    pub(crate) const ITEM_FN_CALL: &str = "function_call";
}

/// ONE WIRE EVENT — the opaque, dialect-shaped message a session relays: the JSON bytes of one
/// event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WireEvent(pub bytes::Bytes);

/// One metering fact reported by a provider frame.
#[derive(Debug, Clone, PartialEq)]
pub enum Metered {
    /// A usage report. Where the dialect's report closes its turn
    /// ([`DuplexReader::REPORT_ENDS_TURN`]) the turn closes with it; else it is the open turn's
    /// usage as reported so far, a later report of the same turn replaces it, and the turn's end
    /// ([`Metered::TurnEnd`]) settles the last one.
    Usage(IrDuplexUsage),
    /// A usage report (or the tool activity a turn bills) that is present but cannot be read, named
    /// by its reason (a closed word, `decode`). Owner rule UNREADABLE USAGE: nothing is stated for it,
    /// never an estimate; the session is marked unread, once, and the turn it rides on still ends.
    Unread(&'static str),
    /// The far end ended its turn: the turn closes with its last usage report.
    TurnEnd,
    /// The number of tool calls opened by this frame.
    ToolOpens(u64),
}

/// Where a meter reads a frame's facts into, in frame order: a session's reused list, or the frame
/// arena's own list for a reader that holds only the frame's arena.
pub trait MeterOut {
    /// Record one fact after the ones already recorded.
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

/// The most characters of an unreadable value a log line repeats.
const SPELLED_CHARS: usize = 64;

/// The reason an unread usage report is marked with ([`Metered::Unread`]): the dialect's reader
/// could not read it (a count that is no count, a member that is no object, a frame the reader
/// cannot take whole and no projection reads). A closed word: no byte of the frame reaches the mark.
pub(crate) const UNREAD_DECODE: &str = "decode";

/// The reason a session cut before its final usage report arrived is marked with (INTERFACE-MOVE row
/// 11, LU_TRUNCATED): it ended with a turn open whose report never came. A closed word.
pub(crate) const UNREAD_TRUNCATED: &str = "truncated";

/// Why a usage report is unreadable, in the words the meter's log line says, the unreadable
/// value named by its spelling (its first [`SPELLED_CHARS`] characters).
#[derive(Clone, Copy)]
pub(crate) enum Unreadable<'l, 'a> {
    /// Words of the reader's own.
    Said(&'static str),
    /// A billed count that is present but is no count.
    NotCount(&'static str, &'l Lite<'a>),
    /// A usage member that is present but is no object.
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

/// Keep a reported zero distinct from a missing count when attributing aggregate usage.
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

/// A present usage report `u` that is not an object: unreadable, never an all-zero report. The caller
/// marks it unread ([`unread_usage`]).
pub(crate) fn usage_object<'l, 'a>(
    u: &'l Lite<'a>,
    member: &'static str,
) -> Result<(), Unreadable<'l, 'a>> {
    if matches!(u, Lite::Obj(_)) && u.as_number().is_none() {
        return Ok(());
    }
    Err(Unreadable::NotObject(member, u))
}

/// An unreadable report (owner rule UNREADABLE USAGE): nothing is stated for it, never an estimate,
/// and the session is marked unread. Logged here at debug with the reader's words; the plane warns
/// once per (dialect, reason) when it writes the session's mark.
pub(crate) fn unread_usage(report_len: usize, message: impl fmt::Display) -> Metered {
    crate::log_bridge::plane_debug!(
        delivered = report_len,
        "{message}: usage is unreadable; nothing is stated for this report"
    );
    Metered::Unread(UNREAD_DECODE)
}

/// THE METER'S READS of one dialect, both directions. Stateless: nothing a frame says changes how another frame is interpreted.
pub trait DuplexReader {
    /// The provider protocol represented by this codec.
    const DIALECT: &'static str;

    /// The top-level member names a far-end frame's head is read for ([`Head::read_naming`]):
    /// a frame that names one is one [`Self::meter_head`] may meter.
    const METERED_MEMBERS: &'static [&'static str] = &[];

    /// Read the provider frame's header, including any dialect-specific control classification.
    fn provider_head<'a>(frame: &'a [u8], arena: &'a bumpalo::Bump) -> Option<Head<'a>> {
        Head::read_naming_in(frame, Self::METERED_MEMBERS, arena)
    }

    /// Whether a usage report closes its turn (OpenAI's `response.done` reports one response,
    /// once). `false`: a report states the open turn's usage so far, and the turn closes on the
    /// far end's [`Metered::TurnEnd`], billing the turn's last report.
    const REPORT_ENDS_TURN: bool = true;

    /// What a far-end frame whose head the caller already read as `head` (`None`: it is not a
    /// JSON object) reports. Push usage before its turn boundary so the pump
    /// settles the report on the correct turn. A frame can report no facts.
    fn meter_head(&self, head: Option<&Head<'_>>, frame: &[u8], out: &mut dyn MeterOut);

    /// Meter a frame using session-owned parser storage when the dialect needs it.
    fn meter_head_in(
        &self,
        head: Option<&Head<'_>>,
        frame: &[u8],
        out: &mut dyn MeterOut,
        _arena: &bumpalo::Bump,
    ) {
        self.meter_head(head, frame, out);
    }

    /// For each uplink audio blob in the caller frame, pass its stated format and decoded byte
    /// count to `admit`. A missing format uses the session's current ingress format.
    fn uplink_audio(
        &self,
        top: &Lite<'_>,
        admit: &mut dyn FnMut(Option<AudioFormat>, usize),
    ) -> Result<(), crate::splice::Unmeterable>;
}

/// What a far-end frame says that a session meters, as a list of its own: the tests' reading.
#[cfg(test)]
pub(crate) trait MeterDown {
    /// [`DuplexReader::meter_head`] of a frame read here, into a list of its own.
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

/// THE OpenAI Realtime GA DIALECT CODEC. A unit struct: stateless and shareable.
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
        Some(raw) => {
            let arena = bumpalo::Bump::new();
            extract_usage(&Lite::read_in(raw, &arena)?).ok()
        }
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
        let metered = head.is_none_or(|h| {
            matches!(
                h.ty,
                Some(openai_wire::RESPONSE_DONE | openai_wire::OUTPUT_ITEM_ADDED)
            )
        });
        if !metered {
            return;
        }
        let arena = bumpalo::Bump::new();
        let Some(v) = Lite::read_in(frame, &arena) else {
            if head.is_some_and(|h| h.ty == Some(openai_wire::RESPONSE_DONE)) {
                // The response still ends its turn when its usage cannot be read.
                match projected_usage(frame, &arena) {
                    Some(usage) => out.push(Metered::Usage(usage)),
                    None => {
                        out.push(unread_usage(
                            frame.len(),
                            "the completion usage exceeds the bounded JSON reader or cannot be read",
                        ));
                        out.push(Metered::TurnEnd);
                    }
                }
            } else if head.map_or_else(
                || projected_openai_kind(frame) == Some(openai_wire::OUTPUT_ITEM_ADDED),
                |h| h.ty == Some(openai_wire::OUTPUT_ITEM_ADDED),
            ) {
                // A tool item past the bounded reader still bills its call; an added item whose
                // frame or type cannot be read is marked unread, even where only the event's own
                // type could be recovered.
                match projected_tool_open(frame, &arena) {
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
    let audio_bearing = |v: &Lite<'_>| matches!(v, Lite::Str(t) if matches!(t.as_ref(), openai_wire::INPUT_AUDIO_APPEND | openai_wire::ITEM_CREATE | openai_wire::RESPONSE_CREATE | openai_wire::INPUT_AUDIO_PART));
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

/// Each `input_audio` content part of `item`.
fn item_audio(
    item: Option<&Lite<'_>>,
    admit: &mut dyn FnMut(Option<AudioFormat>, usize),
) -> Result<(), crate::splice::Unmeterable> {
    let Some(item) = item else {
        return Ok(());
    };
    if let Some(Lite::Arr(parts)) = only(item, "content")? {
        for part in parts.iter() {
            if frame_type(part)? == openai_wire::INPUT_AUDIO_PART {
                admit(None, audio_len(part)?.unwrap_or_default());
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
    // Owner rule LEDGER-PLANE-DECIDES (A33A-R, as A33A-S does for Gemini Live): every count is the
    // one OpenAI reported, used verbatim, never the larger of two related counts, never clamped,
    // and never a count OpenAI did not state. A direction is stated by its scalar
    // (`input_tokens` / `output_tokens`) or by a breakdown row; an unstated one, or rows above the
    // count they itemize, is unreadable (owner rule UNREADABLE USAGE), never read as 0.
    let over = Unreadable::Said("usage breakdown rows exceed the count they itemize");
    /// Whether `rows` sum above the stated `count` (an overflowing sum is above any count).
    fn exceeds(rows: &[u64], count: Option<u64>) -> bool {
        count.is_some_and(|n| {
            rows.iter()
                .try_fold(0u64, |sum, row| sum.checked_add(*row))
                .is_none_or(|sum| sum > n)
        })
    }
    // Cached input is a slice of input: a cached row names the modality of input tokens only where
    // `input_token_details` states no row for it, and it never exceeds a stated input row.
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
    // The reported scalar is the direction's count, as 1.5.5's OpenAI readers billed
    // `input_tokens` / `output_tokens`: text is what it leaves after the stated audio and image
    // rows. With no scalar, the breakdown's text row is the text count.
    let text_in = reported_input.map_or(text_row_in, |input| input - audio_in - image_in);
    let text_out = reported_output.map_or(text_row_out_n, |output| output - audio_out);
    let input = [audio_in, image_in, text_in]
        .into_iter()
        .fold(0, u64::saturating_add);
    let cached = reported_count(ind, "cached_tokens")?;
    if exceeds(&[cached.unwrap_or_default()], Some(input)) || exceeds(&cached_rows, cached) {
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
        cached: cached.unwrap_or_default(),
        // A stated total above the itemized counts: counted as its own class, never attributed to
        // input or output.
        unitemized: total.map_or(0, |total| {
            total - itemized.into_iter().fold(0, u64::saturating_add)
        }),
        ..IrDuplexUsage::default()
    })
}

/// The second dialect, Gemini Live (`BidiGenerateContent`). See [`gemini::GeminiLiveCodec`].
pub mod gemini;

#[cfg(test)]
mod tests;

#[cfg(test)]
#[path = "usage_refusal_tests.rs"]
mod usage_refusal_tests;

#[cfg(test)]
#[path = "peek_tests.rs"]
mod peek_tests;
