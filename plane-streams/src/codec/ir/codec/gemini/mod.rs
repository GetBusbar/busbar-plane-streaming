// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! The second dialect, Google **Gemini Live** (`BidiGenerateContent`): what a session meters off each frame.

mod projection;
pub(crate) mod usage;

use usage::{Split, UsageMetadata};

use super::peek::{base64_len_any_alphabet, Head, Lite};
use super::{unread_usage, usage_object, DuplexReader, MeterOut, Metered, Unreadable};
use crate::codec::ir::media::AudioFormat;
use crate::codec::ir::usage::IrDuplexUsage;

#[cfg(test)]
use super::MeterDown;
#[cfg(test)]
use crate::codec::ir::config::{setup_from_session_config, IrVad, MaxOutputTokens, SessionConfig};
#[cfg(test)]
use serde_json::{json, Value};

/// The canonical message keys the usage conversion reads.
mod wire {
    pub(crate) const USAGE_METADATA: &str = "usageMetadata";
}

/// THE Gemini Live DIALECT CODEC — the plane's SECOND dialect. A unit struct: stateless and
/// shareable, exactly like [`super::OpenAiRealtimeCodec`].
#[derive(Debug, Default, Clone, Copy)]
pub struct GeminiLiveCodec;

/// The mime prefix of an audio blob (matched ignoring case, as [`audio_format_from_mime`] reads
/// the type): a blob of another type is not audio, and is not metered as audio.
const AUDIO_MIME_PREFIX: &str = "audio/";

/// Why a Live caller's `setup` cannot open the admitted stream model.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SetupRefusal {
    /// The frame is not a Live message.
    Unreadable,
    /// `setup.model` is present but empty.
    Empty,
    /// `setup.model` names another model: the name as sent, without its `models/` prefix.
    Other(String),
}

/// Validate the caller's selector before any lock splice can overwrite it. Other
/// message payloads are skipped, including base64 audio.
pub(crate) fn check_setup_model(frame: &[u8], entry: &str, wire: &str) -> Result<(), SetupRefusal> {
    use serde::Deserialize;
    #[derive(Deserialize, Default)]
    struct Setup {
        #[serde(default, deserialize_with = "present_name")]
        model: Option<String>,
    }
    fn present_name<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
        String::deserialize(d).map(Some)
    }
    #[derive(Deserialize)]
    struct Message {
        #[serde(default)]
        setup: Setup,
    }

    let message: Message = serde_json::from_slice(frame).map_err(|_| SetupRefusal::Unreadable)?;
    if let Some(mut name) = message.setup.model {
        // The name the frame already owns, its `models/` prefix cut in place: no second copy.
        if name.starts_with("models/") {
            name.replace_range(.."models/".len(), "");
        }
        if name.is_empty() {
            return Err(SetupRefusal::Empty);
        }
        if name != entry.strip_prefix("models/").unwrap_or(entry)
            && name != wire.strip_prefix("models/").unwrap_or(wire)
        {
            return Err(SetupRefusal::Other(name));
        }
    }
    Ok(())
}

/// Map a Gemini UPLINK audio `mimeType` to the shared [`AudioFormat`] its bytes are metered at.
/// Counts `audio/pcm` case-insensitively at 16000 or 24000 Hz. A missing rate means 16000 Hz.
/// Repeated rate parameters must agree, whether their values are tokens or quoted strings.
#[must_use]
pub fn audio_format_from_mime(mime: &str) -> Option<AudioFormat> {
    match crate::codec::ir::media::pcm_rate_parameter(mime)? {
        "16000" => Some(AudioFormat::Pcm16At16k),
        "24000" => Some(AudioFormat::Pcm16),
        _ => None,
    }
}

fn modality_split<'l, 'a>(um: &'l Lite<'a>, names: &[&str]) -> Result<Split, Unreadable<'l, 'a>> {
    let Some(details) = proto_value(um, names)? else {
        return Ok(Split::default());
    };
    let Lite::Arr(details) = details else {
        return Err(Unreadable::Said("Gemini token details is not an array"));
    };
    let mut split = Split::default();
    for d in details.iter() {
        usage_object(d, "token detail")?;
        let n = reported_count(d, "tokenCount", "token_count")?.unwrap_or_default();
        let modality = match proto_value(d, &["modality"])? {
            Some(Lite::Str(m)) => m.as_ref(),
            _ => "",
        };
        split.record(modality, n);
    }
    Ok(split)
}

/// Preserve scalar presence so an explicitly reported zero still establishes a direction.
fn reported_count<'l, 'a>(
    object: &'l Lite<'a>,
    camel: &'static str,
    snake: &str,
) -> Result<Option<u64>, Unreadable<'l, 'a>> {
    proto_value(object, &[camel, snake])?
        .map(|value| {
            crate::codec::ir::usage::read_gemini_count(value)
                .ok_or(Unreadable::NotCount(camel, value))
        })
        .transpose()
}

fn usage_from_metadata<'l, 'a>(um: &'l Lite<'a>) -> Result<IrDuplexUsage, Unreadable<'l, 'a>> {
    usage_object(um, wire::USAGE_METADATA)?;
    let count = |camel, snake| reported_count(um, camel, snake);
    let prompt = modality_split(um, &["promptTokensDetails", "prompt_tokens_details"])?;
    // Cached rows refine attribution. An unreadable optional breakdown leaves the
    // independently reported prompt and cached scalars usable.
    let cache =
        modality_split(um, &["cacheTokensDetails", "cache_tokens_details"]).unwrap_or_default();
    let tool = modality_split(
        um,
        &[
            "toolUsePromptTokensDetails",
            "tool_use_prompt_tokens_details",
        ],
    )?;
    let response = modality_split(um, &["responseTokensDetails", "response_tokens_details"])?;
    UsageMetadata {
        prompt_count: count("promptTokenCount", "prompt_token_count")?,
        response_count: count("responseTokenCount", "response_token_count")?,
        cached_count: count("cachedContentTokenCount", "cached_content_token_count")?,
        total_count: count("totalTokenCount", "total_token_count")?,
        prompt,
        cache,
        tool,
        tool_count: count("toolUsePromptTokenCount", "tool_use_prompt_token_count")?,
        response,
        thoughts: count("thoughtsTokenCount", "thoughts_token_count")?.unwrap_or_default(),
    }
    .classes()
    .ok_or(UNSTATABLE)
}

/// Usage metadata is independent of the message kind. A malformed tool list, or a report that
/// cannot be read, marks the session unread once (owner rule UNREADABLE USAGE: never estimated); a
/// readable report always keeps its own classes. A well-formed tool list past the bounded reader
/// beside a report is only logged: that report bills equal on both doors.
fn emit_usage_and_tools(
    usage: Result<Option<IrDuplexUsage>, Unreadable<'_, '_>>,
    tools: Result<usize, Unreadable<'_, '_>>,
    len: usize,
    out: &mut dyn MeterOut,
) {
    match tools {
        Ok(0) => {}
        Ok(count) => out.push(Metered::ToolOpens(count as u64)),
        Err(error @ Unreadable::Said(TOOL_BOUND)) if !matches!(usage, Ok(None)) => {
            crate::log_bridge::plane_warn!(
                delivered = len,
                "{error}: Gemini tool calls are unreadable"
            );
        }
        Err(error) => {
            out.push(unread_usage(len, error));
            if !matches!(usage, Ok(Some(_))) {
                return;
            }
        }
    }
    match usage {
        Ok(Some(report)) => out.push(Metered::Usage(report)),
        Ok(None) => {}
        Err(error) => out.push(unread_usage(len, error)),
    }
}

/// A report whose counts cannot stand as Google stated them (A33A-S J1/J2, see
/// [`UsageMetadata::classes`]): unread, never zeroed or estimated.
const UNSTATABLE: Unreadable<'static, 'static> = Unreadable::Said(
    "Gemini usageMetadata states inconsistent token counts (cached slice without prompt count, modality rows above their count, or total below itemized counts)",
);

/// A well-formed `functionCalls` list longer than the bounded reader counts.
const TOOL_BOUND: &str = "Gemini functionCalls exceeds the bounded tool count";

const INVALID_TOOL_ENTRY: Unreadable<'static, 'static> =
    Unreadable::Said("Gemini functionCalls contains a non-object entry");

const INVALID_KIND: Unreadable<'static, 'static> =
    Unreadable::Said("a Gemini message that is not an object, or names more than one kind");

const TURN_COMPLETE: [&str; 2] = ["turnComplete", "turn_complete"];
const FUNCTION_CALLS: [&str; 2] = ["functionCalls", "function_calls"];
const USAGE_METADATA: [&str; 2] = [wire::USAGE_METADATA, "usage_metadata"];

fn emit_boundary(boundary: Option<bool>, len: usize, out: &mut dyn MeterOut) {
    match boundary {
        Some(true) => out.push(Metered::TurnEnd),
        Some(false) => {}
        None => {
            crate::log_bridge::plane_warn!(delivered = len, "Gemini turnComplete is unreadable")
        }
    }
}

/// What a Gemini server message `top` says that a session meters, pushed onto `out`.
fn read_server(top: &Lite<'_>, len: usize, out: &mut dyn MeterOut) {
    let Ok(kind) = oneof(top, &SERVER_FIELDS[1..]) else {
        out.push(unread_usage(len, INVALID_KIND));
        return;
    };
    let tools = match kind {
        Some(("toolCall" | "tool_call", tc)) => {
            proto_value(tc, &FUNCTION_CALLS).and_then(|calls| match calls {
                Some(Lite::Arr(calls))
                    if calls.iter().all(|entry| matches!(entry, Lite::Obj(_))) =>
                {
                    Ok(calls.len())
                }
                Some(Lite::Arr(_)) => Err(INVALID_TOOL_ENTRY),
                None => Ok(0),
                Some(_) => Err(Unreadable::Said("Gemini functionCalls is not an array")),
            })
        }
        _ => Ok(0),
    };
    let usage =
        proto_value(top, &USAGE_METADATA).and_then(|um| um.map(usage_from_metadata).transpose());
    emit_usage_and_tools(usage, tools, len, out);
    // The turn ends after the usage read above: a report riding on the frame that ends the turn
    // is that turn's last. Only an explicit `true` ends it, so no turn is ever ended early and
    // billed twice.
    if let Some((_, sc)) = kind.filter(|(k, _)| matches!(*k, "serverContent" | "server_content")) {
        let boundary = match proto_value(sc, &TURN_COMPLETE) {
            Ok(Some(Lite::Bool(value))) => Some(*value),
            Ok(None) => Some(false),
            _ => None,
        };
        emit_boundary(boundary, len, out);
    }
}

impl DuplexReader for GeminiLiveCodec {
    const DIALECT: &'static str = crate::provider::GEMINI_LIVE;
    /// A frame that names usage, a tool call or server content (which may end the turn) is the
    /// one read whole.
    const METERED_MEMBERS: &'static [&'static str] = &[
        "usageMetadata",
        "usage_metadata",
        "toolCall",
        "tool_call",
        "serverContent",
        "server_content",
    ];

    /// Gemini Live's `usageMetadata` is "usage metadata about the response(s)": the reference
    /// does not say whether one turn reports once or a running total many times, so a report
    /// never closes the turn. The turn's last report is billed when `turnComplete` ends it.
    const REPORT_ENDS_TURN: bool = false;

    /// Each call a `toolCall` opens, each usage report, and the end of a turn a `serverContent`
    /// states (a frame that is a `setupComplete` opens no calls).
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
        let metered = head.is_none_or(|h| h.named);
        if !metered {
            return;
        }
        if let Some(top) = Lite::read_in(frame, arena) {
            if matches!(top, Lite::Obj(_)) && top.as_number().is_none() {
                read_server(&top, frame.len(), out);
            }
            return;
        }
        projection::meter(frame, out);
    }

    /// `realtimeInput`'s GA `audio` blob or first legacy `mediaChunks[]` blob, at its stated format.
    fn uplink_audio(
        &self,
        top: &Lite<'_>,
        admit: &mut dyn FnMut(Option<AudioFormat>, usize),
    ) -> Result<(), crate::splice::Unmeterable> {
        let Some((kind, ri)) = oneof(top, CLIENT_KINDS)? else {
            return Ok(());
        };
        if matches!(kind, "clientContent" | "client_content") {
            return client_audio(ri, admit);
        }
        if !matches!(kind, "realtimeInput" | "realtime_input") {
            return Ok(());
        }

        if let Lite::Obj(members) = top {
            for (key, value) in members.iter() {
                if matches!(key.as_ref(), "realtimeInput" | "realtime_input")
                    && !matches!(value, Lite::Null)
                    && !std::ptr::eq(value, ri)
                {
                    realtime_audio(value, &mut |_, _| {})?;
                }
            }
        }
        realtime_audio(ri, admit)
    }
}

fn realtime_audio(
    ri: &Lite<'_>,
    admit: &mut dyn FnMut(Option<AudioFormat>, usize),
) -> Result<(), crate::splice::Unmeterable> {
    use crate::splice::Unmeterable;
    let Lite::Obj(members) = ri else {
        return Err(Unmeterable);
    };
    // The last chunk list and `audio` blob are the ones the far end sees.
    let chunks = match proto_member(ri, &["mediaChunks", "media_chunks"])? {
        Some((_, Lite::Arr(chunks))) => *chunks,
        Some(_) => return Err(Unmeterable),
        None => &[],
    };
    let audio = proto_member(ri, &["audio"])?.map(|(_, blob)| blob);
    // Every blob written is validated, the ones a later alias replaces included. The selected
    // list is validated below, so each blob's data is walked once.
    let mut audio_len = None;
    for (key, value) in members.iter() {
        match (key.as_ref(), value) {
            ("audio", Lite::Null) | ("mediaChunks" | "media_chunks", Lite::Null) => {}
            ("audio", value) => {
                let len = validate_blob(value)?;
                if audio.is_some_and(|read| std::ptr::eq(read, value)) {
                    audio_len = len;
                }
            }
            ("mediaChunks" | "media_chunks", Lite::Arr(written)) => {
                if !std::ptr::eq(*written, chunks) {
                    for chunk in written.iter() {
                        validate_blob(chunk)?;
                    }
                }
            }
            ("mediaChunks" | "media_chunks", _) => return Err(Unmeterable),
            _ => {}
        }
    }
    for (index, chunk) in chunks.iter().enumerate() {
        let len = validate_blob(chunk)?;
        // The provider consumes only the first legacy element, so only it is counted. Every
        // later audio element must still state a format the plane can meter: audio it cannot
        // meter is refused whole, never relayed unmetered (Reviewer 1 money, FINAL-REPIN (a)).
        if is_audio(chunk)? {
            if index == 0 {
                if audio.is_some() {
                    return Err(Unmeterable);
                }
                count_blob(chunk, len, admit)?;
            } else {
                count_blob(chunk, len, &mut |_, _| {})?;
            }
        }
    }
    if let Some(audio) = audio {
        count_blob(audio, audio_len, admit)?;
    }
    Ok(())
}

/// Whether the Blob `b` is audio: its mime type is `audio/...`, ignoring case.
fn is_audio(b: &Lite<'_>) -> Result<bool, crate::splice::Unmeterable> {
    let mime = proto_text(b, &["mimeType", "mime_type"])?;
    let trimmed = mime.trim_start();
    Ok(trimmed
        .get(..AUDIO_MIME_PREFIX.len())
        .is_some_and(|p| p.eq_ignore_ascii_case(AUDIO_MIME_PREFIX)))
}

/// Count the audio Blob `b` at the format its mime type states: `Err` for a format the plane
/// cannot meter. `data_len` is what [`validate_blob`] answered for this blob: the decoded length
/// of its data (`None`: it states none, which is no audio at all).
fn count_blob(
    b: &Lite<'_>,
    data_len: Option<usize>,
    admit: &mut dyn FnMut(Option<AudioFormat>, usize),
) -> Result<(), crate::splice::Unmeterable> {
    let format = audio_format_from_mime(proto_text(b, &["mimeType", "mime_type"])?)
        .ok_or(crate::splice::Unmeterable)?;
    admit(Some(format), data_len.unwrap_or(0));
    Ok(())
}

/// The audio a `clientContent` message carries in its turns: every part's `inlineData` Blob that
/// is audio, counted as a `realtimeInput` blob is (the model hears both alike). A turn list or a
/// part list that is not a list is `Err`.
fn client_audio(
    content: &Lite<'_>,
    admit: &mut dyn FnMut(Option<AudioFormat>, usize),
) -> Result<(), crate::splice::Unmeterable> {
    use crate::splice::Unmeterable;
    let turns = match proto_member(content, &["turns"])? {
        Some((_, Lite::Arr(turns))) => *turns,
        Some(_) => return Err(Unmeterable),
        None => &[],
    };
    for turn in turns {
        let parts = match proto_member(turn, &["parts"])? {
            Some((_, Lite::Arr(parts))) => *parts,
            Some(_) => return Err(Unmeterable),
            None => &[],
        };
        for part in parts {
            if let Some((_, blob)) = proto_member(part, &["inlineData", "inline_data"])? {
                let len = validate_blob(blob)?;
                if is_audio(blob)? {
                    count_blob(blob, len, admit)?;
                }
            }
        }
    }
    Ok(())
}

/// Usage metadata is independent. Every subsequent group belongs to the server message oneof.
const SERVER_FIELDS: [[&str; 2]; 7] = [
    USAGE_METADATA,
    ["setupComplete", "setup_complete"],
    ["serverContent", "server_content"],
    ["toolCall", "tool_call"],
    ["toolCallCancellation", "tool_call_cancellation"],
    ["goAway", "go_away"],
    ["sessionResumptionUpdate", "session_resumption_update"],
];

/// The `BidiGenerateContentClientMessage` oneof's members, each with its snake_case alias.
const CLIENT_KINDS: &[[&str; 2]] = &[
    ["setup", "setup"],
    ["clientContent", "client_content"],
    ["realtimeInput", "realtime_input"],
    ["toolResponse", "tool_response"],
];

/// The one member of the oneof `kinds` that `top` sets: `Err` where it sets more than one (a
/// reader that took either would read another message), or where `top` is not an object.
fn oneof<'a, 'frame>(
    top: &'a Lite<'frame>,
    kinds: &[[&str; 2]],
) -> Result<Option<(&'a str, &'a Lite<'frame>)>, crate::splice::Unmeterable> {
    let mut found = None;
    for names in kinds {
        if let Some(kind) = proto_member(top, names)? {
            if found.is_some() {
                return Err(crate::splice::Unmeterable);
            }
            found = Some(kind);
        }
    }
    Ok(found)
}

/// A Blob's known scalar fields must be well-typed even when a later alias replaces them: every
/// `data` it writes is base64. Answers the decoded length of the `data` the far end reads (the
/// one written last), `None` where it states none.
fn validate_blob(blob: &Lite<'_>) -> Result<Option<usize>, crate::splice::Unmeterable> {
    use crate::splice::Unmeterable;
    proto_text(blob, &["mimeType", "mime_type"])?;
    proto_text(blob, &["data"])?;
    let Lite::Obj(members) = blob else {
        return Err(Unmeterable);
    };
    let mut len = None;
    for (key, value) in members.iter() {
        if key == "data" {
            if let Lite::Str(data) = value {
                len = Some(base64_len_any_alphabet(data).ok_or(Unmeterable)?);
            }
        }
    }
    Ok(len)
}

/// A known field's value, resolved as [`proto_member`] resolves it; `Err` in the meter's words.
fn proto_value<'l, 'a>(
    top: &'l Lite<'a>,
    names: &[&str],
) -> Result<Option<&'l Lite<'a>>, Unreadable<'l, 'a>> {
    proto_member(top, names)
        .map(|found| found.map(|(_, value)| value))
        .map_err(|_| {
            Unreadable::Said("a Gemini field set to null and to a value, or read off a non-object")
        })
}

/// A known ProtoJSON field (or oneof), resolved in original wire order across its known camelCase and snake_case aliases.
fn proto_member<'a, 'frame>(
    top: &'a Lite<'frame>,
    names: &[&str],
) -> Result<Option<(&'a str, &'a Lite<'frame>)>, crate::splice::Unmeterable> {
    use crate::splice::Unmeterable;
    let Lite::Obj(members) = top else {
        return Err(Unmeterable);
    };
    let mut selected = None;
    let mut saw_null = false;
    for (key, value) in members.iter().filter(|(k, _)| names.contains(&k.as_ref())) {
        let null = matches!(value, Lite::Null);
        if selected.is_some() && (saw_null || null) {
            return Err(Unmeterable);
        }
        saw_null |= null;
        selected = Some((key.as_ref(), value));
    }
    Ok(selected.filter(|(_, value)| !matches!(value, Lite::Null)))
}

/// A known string field; absent/null is its protobuf default, an empty string. A malformed scalar is refused.
fn proto_text<'a, 'frame>(
    top: &'a Lite<'frame>,
    names: &[&str],
) -> Result<&'a str, crate::splice::Unmeterable> {
    if let Lite::Obj(members) = top {
        for (key, value) in members.iter() {
            if names.contains(&key.as_ref()) && !matches!(value, Lite::Str(_) | Lite::Null) {
                return Err(crate::splice::Unmeterable);
            }
        }
    }
    match proto_member(top, names)? {
        Some((_, Lite::Str(text))) => Ok(text),
        Some(_) => Err(crate::splice::Unmeterable),
        None => Ok(""),
    }
}

#[cfg(test)]
mod tests;
