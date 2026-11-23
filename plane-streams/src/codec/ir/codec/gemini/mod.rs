// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! The second dialect, Google **Gemini Live** (`BidiGenerateContent`): what a session meters off each frame.

use super::peek::{base64_len_any_alphabet, Head, Lite};
use super::{usage_floor, usage_object, DuplexReader, Metered, Unreadable};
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
    if let Some(name) = message.setup.model {
        let name = name.strip_prefix("models/").unwrap_or(&name);
        if name.is_empty() {
            return Err(SetupRefusal::Empty);
        }
        if name != entry.strip_prefix("models/").unwrap_or(entry)
            && name != wire.strip_prefix("models/").unwrap_or(wire)
        {
            return Err(SetupRefusal::Other(crate::cold::owned(name)));
        }
    }
    Ok(())
}

/// The one audio media type the meter counts: linear PCM16 (`audio/pcm`, its `rate` a parameter).
const PCM_MIME: &str = "audio/pcm";

/// Map a Gemini UPLINK audio `mimeType` to the shared [`AudioFormat`] its bytes are metered at.
/// The media type must be exactly `audio/pcm` (ignoring case; `audio/pcmu` and the like are not
/// linear PCM), and its `rate` parameter (a token or a quoted string, named at most once with one
/// value) 16000, 24000, or absent (Gemini Live's 16 kHz). Anything else is `None`: refused as
/// audio the plane cannot meter, never counted at a rate it was not sent at.
#[must_use]
pub fn audio_format_from_mime(mime: &str) -> Option<AudioFormat> {
    let mut parts = mime.split(';');
    if !parts.next()?.trim().eq_ignore_ascii_case(PCM_MIME) {
        return None;
    }
    let mut rate: Option<&str> = None;
    for param in parts {
        if param.trim().is_empty() {
            continue;
        }
        let (name, value) = param.split_once('=')?;
        if !name.trim().eq_ignore_ascii_case("rate") {
            continue;
        }
        let value = value.trim();
        let value = value
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .unwrap_or(value);
        if rate.is_some_and(|stated| stated != value) {
            return None;
        }
        rate = Some(value);
    }
    match rate {
        None | Some("16000") => Some(AudioFormat::Pcm16At16k),
        Some("24000") => Some(AudioFormat::Pcm16),
        Some(_) => None,
    }
}

/// The modality split of a Gemini `*TokensDetails` array (`[{modality, tokenCount}]`): its AUDIO,
/// IMAGE and VIDEO entries, and the sum of every entry. BILLED COUNTS, read through
/// [`billed_count_at`]: an absent array, modality or count is zero, a present but unreadable count is
/// an `Err` the caller turns into a refusal.
#[derive(Default)]
struct Split {
    audio: u64,
    image: u64,
    video: u64,
    all: u64,
}

/// The `*TokensDetails` entries of a usage report, each its `modality` and `tokenCount` (in
/// either spelling), read as a usage report's canonical form names them.
fn modality_split<'l, 'a>(details: &'l [Lite<'a>]) -> Result<Split, Unreadable<'l, 'a>> {
    let mut split = Split::default();
    for d in details {
        let n = billed_count_at(proto_field(d, &["tokenCount", "token_count"]), "tokenCount")?;
        split.all = split.all.saturating_add(n);
        let modality = match proto_field(d, &["modality", "modality"]) {
            Some(Lite::Str(m)) => m.as_ref(),
            _ => "",
        };
        let class = if modality.eq_ignore_ascii_case("AUDIO") {
            &mut split.audio
        } else if modality.eq_ignore_ascii_case("IMAGE") {
            &mut split.image
        } else if modality.eq_ignore_ascii_case("VIDEO") {
            &mut split.video
        } else {
            continue;
        };
        *class = class.saturating_add(n);
    }
    Ok(split)
}

/// A billed count read off the value a usage report's canonical form names `key` (`None`: absent).
fn billed_count_at<'l, 'a>(
    value: Option<&'l Lite<'a>>,
    key: &'static str,
) -> Result<u64, Unreadable<'l, 'a>> {
    match value {
        None | Some(Lite::Null) => Ok(0),
        Some(v) => crate::codec::ir::usage::read_count_u64(v).ok_or(Unreadable::NotCount(key, v)),
    }
}

/// The usage report's members the meter reads, each in its lowerCamelCase and its snake_case
/// spelling: the counts, then the three `*TokensDetails` arrays.
const USAGE_FIELDS: [(&str, &str); 9] = [
    ("promptTokenCount", "prompt_token_count"),
    ("responseTokenCount", "response_token_count"),
    ("totalTokenCount", "total_token_count"),
    ("cachedContentTokenCount", "cached_content_token_count"),
    ("toolUsePromptTokenCount", "tool_use_prompt_token_count"),
    ("thoughtsTokenCount", "thoughts_token_count"),
    ("promptTokensDetails", "prompt_tokens_details"),
    ("responseTokensDetails", "response_tokens_details"),
    (
        "toolUsePromptTokensDetails",
        "tool_use_prompt_tokens_details",
    ),
];

/// Only schema fields the usage meter consumes are judged here: each named once (in either
/// spelling, never set both to null and to a value), each `*TokensDetails` an array of objects.
/// Arbitrary caller/tool payloads remain opaque.
fn check_usage<'l, 'a>(um: &'l Lite<'a>) -> Result<(), Unreadable<'l, 'a>> {
    if !matches!(um, Lite::Obj(_)) || um.as_number().is_some() {
        return Err(Unreadable::Said("Gemini usageMetadata is not an object"));
    }
    for (camel, snake) in USAGE_FIELDS {
        let Some(value) = proto_value(um, &[camel, snake])? else {
            continue;
        };
        if !camel.ends_with("Details") {
            continue;
        }
        let Lite::Arr(items) = value else {
            return Err(Unreadable::Said("Gemini token details is not an array"));
        };
        for item in items.iter() {
            if !matches!(item, Lite::Obj(_)) || item.as_number().is_some() {
                return Err(Unreadable::Said("Gemini token detail is not an object"));
            }
            for (name, alias) in [("modality", "modality"), ("tokenCount", "token_count")] {
                proto_value(item, &[name, alias])?;
            }
        }
    }
    Ok(())
}

/// The member `camel` (or its snake_case `snake`) of a usage report [`check_usage`] judged.
fn proto_field<'l, 'a>(top: &'l Lite<'a>, names: &[&str]) -> Option<&'l Lite<'a>> {
    proto_member(top, names)
        .ok()
        .flatten()
        .map(|(_, value)| value)
}

/// The `*TokensDetails` array `names` names in a usage report [`check_usage`] judged.
fn details<'l, 'a>(um: &'l Lite<'a>, names: &[&str]) -> &'l [Lite<'a>] {
    match proto_field(um, names) {
        Some(Lite::Arr(items)) => items,
        _ => &[],
    }
}

/// Extract the split token classes from a Gemini `usageMetadata` object (audio vs text are attributed separately).
fn usage_from_metadata<'l, 'a>(um: &'l Lite<'a>) -> Result<IrDuplexUsage, Unreadable<'l, 'a>> {
    check_usage(um)?;
    usage_object(um, wire::USAGE_METADATA)?;
    let count =
        |camel: &'static str, snake: &str| billed_count_at(proto_field(um, &[camel, snake]), camel);
    let prompt = modality_split(details(
        um,
        &["promptTokensDetails", "prompt_tokens_details"],
    ))?;
    let tool = modality_split(details(
        um,
        &[
            "toolUsePromptTokensDetails",
            "tool_use_prompt_tokens_details",
        ],
    ))?;
    let response = modality_split(details(
        um,
        &["responseTokensDetails", "response_tokens_details"],
    ))?;
    let audio_in = prompt.audio.saturating_add(tool.audio);
    let image_in = prompt.image.saturating_add(tool.image);
    let video_in = prompt.video.saturating_add(tool.video);
    let input = count("promptTokenCount", "prompt_token_count")?
        .max(prompt.all)
        .saturating_add(
            count("toolUsePromptTokenCount", "tool_use_prompt_token_count")?.max(tool.all),
        );
    let output = count("responseTokenCount", "response_token_count")?
        .max(response.all)
        .saturating_add(count("thoughtsTokenCount", "thoughts_token_count")?);
    let input = input.max(count("totalTokenCount", "total_token_count")?.saturating_sub(output));
    Ok(IrDuplexUsage {
        audio_in,
        text_in: input
            .saturating_sub(audio_in)
            .saturating_sub(image_in)
            .saturating_sub(video_in),
        audio_out: response.audio,
        text_out: output.saturating_sub(response.audio),
        image_in,
        video_in,
        cached: count("cachedContentTokenCount", "cached_content_token_count")?,
        floor: false,
    })
}

/// What a Gemini server message `top` says that a session meters, pushed onto `out`.
fn read_server<'l, 'a>(
    top: &'l Lite<'a>,
    len: usize,
    out: &mut Vec<Metered>,
) -> Result<(), Unreadable<'l, 'a>> {
    let kind = oneof(top, SERVER_KINDS).map_err(|_| {
        Unreadable::Said("a Gemini message that is not an object, or names more than one kind")
    })?;
    if kind.is_some_and(|(k, _)| matches!(k, "setupComplete" | "setup_complete")) {
        return Ok(());
    }
    if let Some((_, tc)) = kind.filter(|(k, _)| matches!(*k, "toolCall" | "tool_call")) {
        if let Some(calls) = proto_value(tc, &["functionCalls", "function_calls"])? {
            let Lite::Arr(calls) = calls else {
                return Err(Unreadable::Said("Gemini functionCalls is not an array"));
            };
            out.resize(out.len() + calls.len(), Metered::ToolOpen);
        }
    }
    // Usage metadata is read separately so a malformed report does not discard tool-open
    // entries already accumulated above: the floor covers only the usage, not the tools.
    let usage = proto_value(top, &["usageMetadata", "usage_metadata"])
        .and_then(|um| um.map(usage_from_metadata).transpose());
    match usage {
        Ok(Some(u)) => out.push(Metered::Usage(u)),
        Ok(None) => {}
        Err(message) => out.push(Metered::Usage(usage_floor(len, message))),
    }
    // The turn ends after the usage read above: a report riding on the frame that ends the turn
    // is that turn's last. Only an explicit `true` ends it, so no turn is ever ended early and
    // billed twice.
    let ends_turn = kind.is_some_and(|(k, sc)| {
        matches!(k, "serverContent" | "server_content")
            && matches!(
                proto_member(sc, &["turnComplete", "turn_complete"]),
                Ok(Some((_, Lite::Bool(true))))
            )
    });
    if ends_turn {
        out.push(Metered::TurnEnd);
    }
    Ok(())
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
    fn meter_head(&self, head: Option<&Head<'_>>, frame: &[u8], out: &mut Vec<Metered>) {
        let metered = head.is_none_or(|h| h.named);
        if !metered {
            return;
        }
        let arena = bumpalo::Bump::new();
        let Some(top) = Lite::read_in(frame, &arena) else {
            // Valid JSON the meter will not read whole (more values than it reads) may carry a
            // usage report: it bills the floor. Bytes that are not JSON at all are said, once each.
            if busbar_contract::json::parse_foreign::<serde::de::IgnoredAny>(frame).is_ok() {
                out.push(Metered::Usage(usage_floor(
                    frame.len(),
                    "a Gemini frame holds more values than the meter reads",
                )));
                return;
            }
            tracing::warn!(
                delivered = frame.len(),
                "a Gemini frame is not JSON: nothing in it is metered"
            );
            return;
        };
        // A server message is an object: anything else carries nothing the meter reads.
        if !matches!(top, Lite::Obj(_)) || top.as_number().is_some() {
            return;
        }
        let start = out.len();
        if let Err(message) = read_server(&top, frame.len(), out) {
            out.truncate(start);
            out.push(Metered::Usage(usage_floor(frame.len(), message)));
        }
    }

    /// `realtimeInput`'s GA `audio` blob, else each legacy `mediaChunks[]` blob, at the format its MIME type states.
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
    // The blobs the far end reads: the chunk list and the `audio` blob written last.
    let chunks = match proto_member(ri, &["mediaChunks", "media_chunks"])? {
        Some((_, Lite::Arr(chunks))) => *chunks,
        Some(_) => return Err(Unmeterable),
        None => &[],
    };
    let audio = proto_member(ri, &["audio"])?.map(|(_, blob)| blob);
    // Every blob written is judged, the ones a later alias replaces included. A blob the far end
    // reads is judged where it is counted, so its data is walked once.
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
    for chunk in chunks.iter() {
        let len = validate_blob(chunk)?;
        if is_audio(chunk)? {
            if audio.is_some() {
                return Err(Unmeterable);
            }
            count_blob(chunk, len, admit)?;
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

/// The `BidiGenerateContentServerMessage` oneof's members, each with its snake_case alias.
const SERVER_KINDS: &[[&str; 2]] = &[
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
