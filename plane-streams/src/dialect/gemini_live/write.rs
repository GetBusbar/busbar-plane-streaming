// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! Reconstruct Live frames into the session's reusable output buffer.

use super::{Fact, Frame, Piece, SourceMime};
use crate::ir::event::*;
use bytes::{BufMut, BytesMut};

/// A layout no longer matches its facts, or audio needs session-owned conversion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unrepresentable;

enum Value<'f> {
    String(&'f str),
    PcmRate { original: &'f str, rate: u32 },
    Raw(&'f [u8]),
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
fn patch<'f>(patch: &'f SessionPatch<'f>, field: Fact<'f>) -> Result<Value<'f>, Unrepresentable> {
    let text = match field {
        Fact::Model => patch.model,
        Fact::Instructions => patch.instructions,
        Fact::Voice => patch.voice,
        Fact::Modality(i) => match patch.modalities {
            Field::Value(values) => values
                .get(i)
                .map_or(Field::Absent, |value| Field::Value(*value)),
            _ => Field::Absent,
        },
        Fact::ToolName(i) | Fact::ToolDescription(i) => match patch.tools {
            Field::Value(tools) => tools.get(i).map_or(Field::Absent, |tool| match field {
                Fact::ToolName(_) => Field::Value(tool.name),
                _ => tool.description.map_or(Field::Absent, Field::Value),
            }),
            _ => Field::Absent,
        },
        Fact::MaxTokens | Fact::TurnDetection | Fact::ToolSchema(_) => {
            let raw = match field {
                Fact::MaxTokens => patch.max_output_tokens,
                Fact::TurnDetection => patch.turn_detection,
                Fact::ToolSchema(i) => match patch.tools {
                    Field::Value(tools) => tools
                        .get(i)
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
        Up::Configure(settings) => patch(settings, field),
        Up::ToolResult(response) => result(response, field),
        _ => Err(Unrepresentable),
    }
}
fn down_value<'f>(
    kind: &'f Down<'f>,
    index: usize,
    field: Fact<'f>,
) -> Result<Value<'f>, Unrepresentable> {
    let Down::Batch(events) = kind else {
        return Err(Unrepresentable);
    };
    match events.get(index).ok_or(Unrepresentable)? {
        Down::TranscriptDelta { text, .. } if matches!(field, Fact::Text) => {
            Ok(Value::String(text))
        }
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
        Down::Ready(settings) => patch(settings, field),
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
                Value::Raw(raw) => output.extend_from_slice(raw),
                Value::PcmRate { original, rate } => {
                    // Keep unrelated MIME parameters when the session changes the rate.
                    let mut parts = crate::codec::ir::media::mime_parts(original);
                    let mut mime =
                        String::from(parts.next().and_then(Result::ok).ok_or(Unrepresentable)?);
                    for parameter in parts {
                        let parameter = parameter.map_err(|()| Unrepresentable)?;
                        if !parameter
                            .split_once('=')
                            .is_some_and(|(name, _)| name.trim().eq_ignore_ascii_case("rate"))
                        {
                            mime.push(';');
                            mime.push_str(parameter);
                        }
                    }
                    mime.push_str(if rate == 16000 {
                        ";rate=16000"
                    } else {
                        ";rate=24000"
                    });
                    serde_json::to_writer((&mut *output).writer(), &mime)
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
    render(frame.pieces, output, |index, field| {
        up_value(&frame.event.kind, index, field)
    })
}

/// Write provider facts, including coexisting members, without Origin.bytes.
pub fn down(frame: &Frame<'_, Down<'_>>, output: &mut BytesMut) -> Result<(), Unrepresentable> {
    render(frame.pieces, output, |index, field| {
        down_value(&frame.event.kind, index, field)
    })
}
