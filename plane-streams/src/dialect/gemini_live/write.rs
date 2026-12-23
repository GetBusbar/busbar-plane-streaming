// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! Reconstruct Live frames into the session's reusable output buffer.

use super::{Fact, Frame, Piece, SourceMime, UsageCount, UsageShape};
use crate::codec::ir::codec::gemini::usage::UsageMetadata;
use crate::codec::ir::usage::IrDuplexUsage;
use crate::ir::event::*;
use bytes::{BufMut, BytesMut};

/// A layout no longer matches its facts, or audio needs session-owned conversion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unrepresentable;

enum Value<'f> {
    String(&'f str),
    PcmRate { original: &'f str, rate: u32 },
    Raw(&'f [u8]),
    Count(i32),
}

fn audio_value<'f>(
    chunk: Chunk<'f>,
    up: bool,
    source_mime: Option<SourceMime<'f>>,
) -> Result<Value<'f>, Unrepresentable> {
    let rate = if up {
        matches!(chunk.format.rate, 16000 | 24000)
    } else {
        chunk.format.rate == 24000
    };
    if chunk.format.encoding != "pcm_s16le" || chunk.format.channels != 1 || !rate {
        return Err(Unrepresentable);
    }
    if let Some(source) = source_mime {
        if !source.has_data && !matches!(chunk.payload, Payload::Base64("")) {
            return Err(Unrepresentable);
        }
        return Ok(if source.rate == chunk.format.rate {
            Value::String(source.text)
        } else {
            Value::PcmRate {
                original: source.text,
                rate: chunk.format.rate,
            }
        });
    }
    match chunk.payload {
        Payload::Base64(text) => Ok(Value::String(text)),
        Payload::Raw(_) => Err(Unrepresentable),
    }
}
fn media_value<'f>(
    blob: &Blob<'f>,
    source_has_data: Option<bool>,
) -> Result<Value<'f>, Unrepresentable> {
    if super::is_audio(blob.mime_type) || blob.uri.is_some() {
        return Err(Unrepresentable);
    }
    if let Some(had_data) = source_has_data {
        if had_data != blob.payload.is_some() {
            return Err(Unrepresentable);
        }
        Ok(Value::String(blob.mime_type))
    } else {
        match blob.payload {
            Some(Payload::Base64(data)) => Ok(Value::String(data)),
            _ => Err(Unrepresentable),
        }
    }
}
fn part<'f>(item: &'f Item<'f>, field: Fact<'f>, up: bool) -> Result<Value<'f>, Unrepresentable> {
    match field {
        Fact::Role => item.role.map(Value::String).ok_or(Unrepresentable),
        Fact::PartId(i) => match item.parts.get(i) {
            Some(Part::ToolCall(call)) => call.call_id.map(Value::String).ok_or(Unrepresentable),
            _ => Err(Unrepresentable),
        },
        Fact::PartResultId(i) | Fact::PartResultName(i) | Fact::PartResultOutput(i) => {
            match item.parts.get(i) {
                Some(Part::ToolResult(response)) => result(
                    response,
                    match field {
                        Fact::PartResultId(_) => Fact::ResultId,
                        Fact::PartResultName(_) => Fact::ResultName,
                        _ => Fact::ResultOutput,
                    },
                ),
                _ => Err(Unrepresentable),
            }
        }
        Fact::PartText(i) => match item.parts.get(i) {
            Some(Part::Text { text, .. }) => Ok(Value::String(text)),
            _ => Err(Unrepresentable),
        },
        Fact::PartAudio(i) | Fact::PartAudioMime(i, _) => match item.parts.get(i) {
            Some(Part::Audio { chunk, .. }) => audio_value(
                *chunk,
                up,
                match field {
                    Fact::PartAudioMime(_, rate) => Some(rate),
                    _ => None,
                },
            ),
            _ => Err(Unrepresentable),
        },
        Fact::PartMedia(i) | Fact::PartMediaMime(i, _) => match item.parts.get(i) {
            Some(Part::Media(blob)) => media_value(
                blob,
                match field {
                    Fact::PartMediaMime(_, has_data) => Some(has_data),
                    _ => None,
                },
            ),
            _ => Err(Unrepresentable),
        },
        Fact::PartName(i) => match item.parts.get(i) {
            Some(Part::ToolCall(call)) => call.name.map(Value::String).ok_or(Unrepresentable),
            _ => Err(Unrepresentable),
        },
        Fact::PartArgs(i) => match item.parts.get(i) {
            Some(Part::ToolCall(call)) => call
                .structured_arguments
                .map(|raw| Value::Raw(raw.0))
                .ok_or(Unrepresentable),
            _ => Err(Unrepresentable),
        },
        _ => Err(Unrepresentable),
    }
}
fn report_total(usage: &IrDuplexUsage) -> Option<u64> {
    [
        usage.text_in,
        usage.text_out,
        usage.audio_in,
        usage.audio_out,
        usage.image_in,
        usage.video_in,
        // Google's total counts the tool-use prompt tokens and keeps any unitemized part it stated.
        usage.tool_use_prompt,
        usage.unitemized,
    ]
    .into_iter()
    .try_fold(0u64, u64::checked_add)
}

impl UsageShape {
    /// Replace only native scalars that can encode an edit. Reproject them with the
    /// retained modality rows so a change to one scalar cannot silently change another class.
    fn edited(&self, usage: &IrDuplexUsage) -> Result<UsageMetadata, Unrepresentable> {
        let mut native = self.native;
        if usage == &self.original {
            return Ok(native);
        }
        let input_changed = usage.text_in != self.original.text_in;
        let output_changed = usage.text_out != self.original.text_out;
        let cached_changed = usage.cached != self.original.cached;
        let input = [usage.audio_in, usage.image_in, usage.video_in]
            .into_iter()
            .try_fold(usage.text_in, u64::checked_add)
            .ok_or(Unrepresentable)?;
        let new_prompt = input_changed && self.editable_input;
        if input_changed || cached_changed {
            let limit = if new_prompt { input } else { self.prompt_limit };
            if usage
                .cached
                .max(self.cache_detail_count.ok_or(Unrepresentable)?)
                > limit
            {
                return Err(Unrepresentable);
            }
        }
        if cached_changed {
            if !self.editable_cached {
                return Err(Unrepresentable);
            }
            native.cached_count = Some(usage.cached);
        }
        if new_prompt && native.prompt_count.is_some() {
            native.prompt_count = Some(input);
        }
        if input_changed && !new_prompt && !cached_changed {
            return Err(Unrepresentable);
        }
        if output_changed {
            if !self.editable_output {
                return Err(Unrepresentable);
            }
            if native.response_count.is_some() {
                native.response_count = Some(usage.text_out);
            }
        }
        if native.total_count.is_some() && (input_changed || output_changed) {
            native.total_count = Some(report_total(usage).ok_or(Unrepresentable)?);
        }
        if native.classes() != Some(*usage) {
            return Err(Unrepresentable);
        }
        Ok(native)
    }
}

fn usage_value<'f>(usage: &IrDuplexUsage, field: Fact<'f>) -> Result<Value<'f>, Unrepresentable> {
    match field {
        Fact::UsageObject(shape) => shape.edited(usage).map(|_| Value::Raw(b"{")),
        Fact::UsageCount(shape, field, raw) => {
            let edited = shape.edited(usage)?;
            let count = |native: &UsageMetadata| match field {
                UsageCount::Prompt => native.prompt_count,
                UsageCount::Response => native.response_count,
                UsageCount::Cached => native.cached_count,
                UsageCount::Total => native.total_count,
            };
            let after = count(&edited);
            if count(&shape.native) == after {
                Ok(Value::Raw(raw))
            } else {
                let n =
                    i32::try_from(after.ok_or(Unrepresentable)?).map_err(|_| Unrepresentable)?;
                Ok(Value::Count(n))
            }
        }
        Fact::UsageSource(raw) => Ok(Value::Raw(raw)),
        _ => Err(Unrepresentable),
    }
}

// Both render passes visit every paragraph in its original order.
#[derive(Default)]
struct InstructionText<'f> {
    remaining: &'f str,
    unchanged: bool,
}

fn patch<'f>(
    patch: &'f SessionPatch<'f>,
    field: Fact<'f>,
    instructions: &mut InstructionText<'f>,
) -> Result<Value<'f>, Unrepresentable> {
    let text = match field {
        Fact::Model => patch.model,
        Fact::AbsentInstructions if matches!(patch.instructions, Field::Absent) => {
            return Ok(Value::Raw(b"{"))
        }
        Fact::Instructions {
            joined,
            raw,
            first,
            last,
        } => {
            let Field::Value(text) = patch.instructions else {
                return Err(Unrepresentable);
            };
            if first {
                instructions.unchanged = text == joined;
                instructions.remaining = text;
            }
            if instructions.unchanged {
                return Ok(Value::Raw(raw));
            }
            if last {
                // More than one split fits these native parts. Guessing could
                // attach an edited paragraph to the wrong part's extensions.
                if !first && instructions.remaining.contains("\n\n") {
                    return Err(Unrepresentable);
                }
                return Ok(Value::String(instructions.remaining));
            }
            let (paragraph, rest) = instructions
                .remaining
                .split_once("\n\n")
                .ok_or(Unrepresentable)?;
            instructions.remaining = rest;
            return Ok(Value::String(paragraph));
        }
        Fact::Voice => patch.voice,
        Fact::Modality(i) => match patch.modalities {
            Field::Value(values) => values
                .get(i)
                .map_or(Field::Absent, |value| Field::Value(*value)),
            _ => Field::Absent,
        },
        Fact::ToolName(i) | Fact::ToolDescription(i) => match patch.tools {
            Field::Value(tools) => {
                tools
                    .get(i)
                    .and_then(ToolDeclaration::function)
                    .map_or(Field::Absent, |tool| match field {
                        Fact::ToolName(_) => Field::Value(tool.name),
                        _ => tool.description.map_or(Field::Absent, Field::Value),
                    })
            }
            _ => Field::Absent,
        },
        Fact::MaxTokens | Fact::TurnDetection | Fact::ToolSchema(_) => {
            let raw = match field {
                Fact::MaxTokens => patch.max_output_tokens,
                Fact::TurnDetection => patch.turn_detection,
                Fact::ToolSchema(i) => match patch.tools {
                    Field::Value(tools) => tools
                        .get(i)
                        .and_then(ToolDeclaration::function)
                        .and_then(|tool| tool.parameters)
                        .map_or(Field::Absent, Field::Value),
                    _ => Field::Absent,
                },
                _ => return Err(Unrepresentable),
            };
            return match raw {
                Field::Value(raw) => Ok(Value::Raw(raw.0)),
                _ => Err(Unrepresentable),
            };
        }
        _ => return Err(Unrepresentable),
    };
    match text {
        Field::Value(text) => Ok(Value::String(text)),
        _ => Err(Unrepresentable),
    }
}
fn call<'f>(call: &'f ToolCall<'f>, field: Fact<'f>) -> Result<Value<'f>, Unrepresentable> {
    match field {
        Fact::CallId => call.call_id.map(Value::String).ok_or(Unrepresentable),
        Fact::CallName => call.name.map(Value::String).ok_or(Unrepresentable),
        Fact::CallArgs => call
            .structured_arguments
            .map(|raw| Value::Raw(raw.0))
            .ok_or(Unrepresentable),
        _ => Err(Unrepresentable),
    }
}
fn result<'f>(result: &'f ToolResult<'f>, field: Fact<'f>) -> Result<Value<'f>, Unrepresentable> {
    match field {
        Fact::ResultId => Ok(Value::String(result.call_id)),
        Fact::ResultName => result.name.map(Value::String).ok_or(Unrepresentable),
        Fact::ResultOutput => result
            .structured_output
            .map(|raw| Value::Raw(raw.0))
            .ok_or(Unrepresentable),
        _ => Err(Unrepresentable),
    }
}
fn up_value<'f>(
    kind: &'f Up<'f>,
    index: usize,
    field: Fact<'f>,
    instructions: &mut InstructionText<'f>,
) -> Result<Value<'f>, Unrepresentable> {
    let Up::Batch(events) = kind else {
        return Err(Unrepresentable);
    };
    match events.get(index).ok_or(Unrepresentable)? {
        Up::Text(text) if matches!(field, Fact::Text) => Ok(Value::String(text)),
        Up::Audio(chunk) => match field {
            Fact::Audio => audio_value(*chunk, true, None),
            Fact::AudioMime(rate) => audio_value(*chunk, true, Some(rate)),
            _ => Err(Unrepresentable),
        },
        Up::Video(blob) => match field {
            Fact::Video => media_value(blob, None),
            Fact::VideoMime { has_data } => media_value(blob, Some(has_data)),
            _ => Err(Unrepresentable),
        },
        Up::AudioStreamEnd | Up::Respond(_) if matches!(field, Fact::Flag) => {
            Ok(Value::Raw(b"true"))
        }
        Up::Item(item) => part(item, field, true),
        Up::Configure(settings) => patch(settings, field, instructions),
        Up::ToolResult(response) => result(response, field),
        _ => Err(Unrepresentable),
    }
}
fn down_value<'f>(
    kind: &'f Down<'f>,
    index: usize,
    field: Fact<'f>,
    instructions: &mut InstructionText<'f>,
) -> Result<Value<'f>, Unrepresentable> {
    let Down::Batch(events) = kind else {
        return Err(Unrepresentable);
    };
    match events.get(index).ok_or(Unrepresentable)? {
        Down::TranscriptDelta {
            text: Some(text), ..
        } if matches!(field, Fact::Text) => Ok(Value::String(text)),
        Down::Interrupted | Down::GenerationComplete | Down::TurnComplete
            if matches!(field, Fact::Flag) =>
        {
            Ok(Value::Raw(b"true"))
        }
        Down::SpeechStarted { .. } if matches!(field, Fact::Vad) => {
            Ok(Value::String("ACTIVITY_START"))
        }
        Down::SpeechStopped { .. } if matches!(field, Fact::Vad) => {
            Ok(Value::String("ACTIVITY_END"))
        }
        Down::ItemAdded(item) => part(item, field, false),
        Down::Usage(usage) => usage_value(usage, field),
        Down::Ready(settings) => patch(settings, field, instructions),
        Down::ToolCall { call: function, .. } => call(function, field),
        Down::GoAway { time_left } if matches!(field, Fact::GoAway) => Ok(Value::String(time_left)),
        Down::ToolCancel(ids) => match field {
            Fact::CancelId(i) => ids
                .get(i)
                .map(|id| Value::String(id))
                .ok_or(Unrepresentable),
            _ => Err(Unrepresentable),
        },
        _ => Err(Unrepresentable),
    }
}
fn render<'f>(
    pieces: &'f [Piece<'f>],
    output: &mut BytesMut,
    mut fact: impl FnMut(usize, Fact<'f>) -> Result<Value<'f>, Unrepresentable>,
) -> Result<(), Unrepresentable> {
    // Validate before writing: refusal leaves the reused output untouched.
    for piece in pieces {
        if let Piece::Fact { event, field } = piece {
            fact(*event, *field)?;
        }
    }
    for piece in pieces {
        match piece {
            Piece::Raw(raw) => output.extend_from_slice(raw),
            Piece::Fact { event, field } => match fact(*event, *field)? {
                Value::String(text) => serde_json::to_writer((&mut *output).writer(), text)
                    .map_err(|_| Unrepresentable)?,
                Value::Count(count) => serde_json::to_writer((&mut *output).writer(), &count)
                    .map_err(|_| Unrepresentable)?,
                Value::Raw(raw) => output.extend_from_slice(raw),
                Value::PcmRate { original, rate } => {
                    // Keep unrelated MIME parameters when the session changes the rate. Checked
                    // whole first, then written once as one JSON string straight into the output.
                    let mut parts = crate::codec::ir::media::mime_parts(original);
                    let base = parts.next().and_then(Result::ok).ok_or(Unrepresentable)?;
                    for parameter in parts {
                        parameter.map_err(|()| Unrepresentable)?;
                    }
                    let mime = RatedMime {
                        original,
                        base,
                        rate,
                    };
                    serde_json::to_writer((&mut *output).writer(), &format_args!("{mime}"))
                        .map_err(|_| Unrepresentable)?;
                }
            },
        }
    }
    Ok(())
}

/// Write caller facts using the original shape and borrowed unknown members.
/// The session converts formats before calling the writer; no transcoding here.
pub fn up(frame: &Frame<'_, Up<'_>>, output: &mut BytesMut) -> Result<(), Unrepresentable> {
    if frame.pieces.is_empty() || frame.event.event_id.is_some() || frame.event.wire_kind != "batch"
    {
        return Err(Unrepresentable);
    }
    let Up::Batch(events) = &frame.event.kind else {
        return Err(Unrepresentable);
    };
    let mut instructions = InstructionText::default();
    let start = output.len();
    let rendered = render(frame.pieces, output, |index, field| {
        up_value(&frame.event.kind, index, field, &mut instructions)
    });
    if rendered.is_err()
        || (!std::ptr::eq(*events, frame.original_events) && {
            let arena = bumpalo::Bump::new();
            !super::read::up(&output[start..], &arena)
                .is_some_and(|decoded| decoded.event.kind == frame.event.kind)
        })
    {
        output.truncate(start);
        return Err(Unrepresentable);
    }
    Ok(())
}

/// Write provider facts, including coexisting members, without Origin.bytes.
pub fn down(frame: &Frame<'_, Down<'_>>, output: &mut BytesMut) -> Result<(), Unrepresentable> {
    if frame.pieces.is_empty() || frame.event.event_id.is_some() || frame.event.wire_kind != "batch"
    {
        return Err(Unrepresentable);
    }
    let Down::Batch(events) = &frame.event.kind else {
        return Err(Unrepresentable);
    };
    let mut instructions = InstructionText::default();
    let start = output.len();
    let rendered = render(frame.pieces, output, |index, field| {
        down_value(&frame.event.kind, index, field, &mut instructions)
    });
    // Pieces can only replace existing native fields. Re-read a modified batch to catch
    // absent slots, flags sharing the same wire value and unrepresented nested facts.
    if rendered.is_err()
        || (!std::ptr::eq(*events, frame.original_events) && {
            let arena = bumpalo::Bump::new();
            !super::read::whole(&output[start..], &arena)
                .is_some_and(|decoded| decoded.event.kind == frame.event.kind)
        })
    {
        output.truncate(start);
        return Err(Unrepresentable);
    }
    Ok(())
}

/// A MIME type at a session rate: `base`, each parameter of `original` but its rate, then the rate.
/// Displayed straight into the writer that escapes it (no owned copy of the type).
struct RatedMime<'a> {
    original: &'a str,
    base: &'a str,
    rate: u32,
}

impl std::fmt::Display for RatedMime<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.base)?;
        for parameter in crate::codec::ir::media::mime_parts(self.original)
            .skip(1)
            .flatten()
        {
            if !parameter
                .split_once('=')
                .is_some_and(|(name, _)| name.trim().eq_ignore_ascii_case("rate"))
            {
                f.write_str(";")?;
                f.write_str(parameter)?;
            }
        }
        f.write_str(if self.rate == 16000 {
            ";rate=16000"
        } else {
            ";rate=24000"
        })
    }
}
