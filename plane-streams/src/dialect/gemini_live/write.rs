// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! Reconstruct Live frames into the session's reusable output buffer.

use super::{Fact, Frame, Piece};
use crate::ir::event::*;
use bytes::{BufMut, BytesMut};

/// A layout no longer matches its facts, or audio needs session-owned conversion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unrepresentable;

enum Value<'f> {
    String(&'f str),
    Raw(&'f [u8]),
}

fn payload<'f>(chunk: Chunk<'f>, up: bool) -> Result<Value<'f>, Unrepresentable> {
    let rate = if up {
        matches!(chunk.format.rate, 16000 | 24000)
    } else {
        chunk.format.rate == 24000
    };
    if chunk.format.encoding != "pcm_s16le" || chunk.format.channels != 1 || !rate {
        return Err(Unrepresentable);
    }
    match chunk.payload {
        Payload::Base64(text) => Ok(Value::String(text)),
        Payload::Raw(_) => Err(Unrepresentable),
    }
}
fn part<'f>(item: &'f Item<'f>, field: Fact, up: bool) -> Result<Value<'f>, Unrepresentable> {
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
        Fact::PartAudio(i) => match item.parts.get(i) {
            Some(Part::Audio { chunk, .. }) => payload(*chunk, up),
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
fn patch<'f>(patch: &'f SessionPatch<'f>, field: Fact) -> Result<Value<'f>, Unrepresentable> {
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
fn call<'f>(call: &'f ToolCall<'f>, field: Fact) -> Result<Value<'f>, Unrepresentable> {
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
fn result<'f>(result: &'f ToolResult<'f>, field: Fact) -> Result<Value<'f>, Unrepresentable> {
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
fn up_value<'f>(kind: &'f Up<'f>, index: usize, field: Fact) -> Result<Value<'f>, Unrepresentable> {
    let Up::Batch(events) = kind else {
        return Err(Unrepresentable);
    };
    match events.get(index).ok_or(Unrepresentable)? {
        Up::Text(text) if matches!(field, Fact::Text) => Ok(Value::String(text)),
        Up::Audio(chunk) if matches!(field, Fact::Audio) => payload(*chunk, true),
        Up::Video(blob) if matches!(field, Fact::Video) => match blob.payload {
            Some(Payload::Base64(text)) => Ok(Value::String(text)),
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
    field: Fact,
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
    mut fact: impl FnMut(usize, Fact) -> Result<Value<'f>, Unrepresentable>,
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

/// Write one normalized Live microphone chunk to the realtime input channel.
pub fn append_audio(chunk: &Chunk<'_>, out: &mut BytesMut) -> Option<()> {
    let Payload::Base64(data) = chunk.payload else {
        return None;
    };
    if chunk.format.encoding != "pcm_s16le"
        || chunk.format.channels != 1
        || chunk.format.rate != 16_000
    {
        return None;
    }
    out.extend_from_slice(
        br#"{"realtimeInput":{"audio":{"mimeType":"audio/pcm;rate=16000","data":"#,
    );
    serde_json::to_writer((&mut *out).writer(), data).expect("a string serializes into memory");
    out.extend_from_slice(b"}}}");
    Some(())
}
