// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! Borrowed OpenAI event facts; protocol members outside the model retain raw spans.

use crate::codec::ir::codec::peek::{decimal::Decimal, Lite, Num};
use crate::ir::event::*;
use bumpalo::{collections::Vec as ArenaVec, Bump};

/// One frame, where its facts live, and whether its unmodeled members are kept beside them. A frame
/// that is never written back needs none of them, only the refusals an ambiguous member earns.
#[derive(Clone, Copy)]
struct Source<'f> {
    frame: &'f [u8],
    arena: &'f Bump,
    layout: bool,
}

/// Read a caller event. The caller supplies the negotiated input audio format.
pub fn up<'f>(
    frame: &'f [u8],
    arena: &'f Bump,
    format: AudioFormat<'f>,
) -> Option<Event<'f, Up<'f>>> {
    caller(
        Source {
            frame,
            arena,
            layout: true,
        },
        format,
    )
}

/// [`up`] for a frame that is never written back: only a session's unmodeled members are kept.
pub(crate) fn up_facts<'f>(
    frame: &'f [u8],
    arena: &'f Bump,
    format: AudioFormat<'f>,
) -> Option<Event<'f, Up<'f>>> {
    caller(
        Source {
            frame,
            arena,
            layout: false,
        },
        format,
    )
}

fn caller<'f>(source: Source<'f>, format: AudioFormat<'f>) -> Option<Event<'f, Up<'f>>> {
    let Source { frame, arena, .. } = source;
    let value = arena.alloc(Lite::read_in(frame, arena)?);
    let kind = string(value, "type")?;
    let (event, modeled): (Up<'f>, &[&str]) = match kind {
        "response.create" => {
            let mut response = ResponseCreate {
                out_of_band: false,
                overrides: None,
                input: None,
                metadata: Field::Absent,
            };
            if let Some(body) = value.only("response").ok()? {
                let mut span = None;
                members(frame, arena, value, |name, _, raw| {
                    if name == "response" {
                        span = Some(raw)
                    }
                    Some(())
                })?;
                members(span?, arena, body, |name, field, raw| {
                    match name {
                        "conversation" => response.out_of_band |= text(field) == Some("none"),
                        "input" => response.out_of_band = true,
                        "metadata" => response.metadata = supplied(field, || Some(RawJson(raw)))?,
                        _ => response.overrides = Some(SessionPatch::default()),
                    }
                    Some(())
                })?;
            }
            (Up::Respond(response), &["response"])
        }
        "conversation.item.create" => {
            let item = value.only("item").ok()??;
            let previous_id = match value.only("previous_item_id").ok()? {
                None => Field::Absent,
                Some(field) => supplied(field, || text(field))?,
            };
            let mut parts = ArenaVec::new_in(arena);
            match string(item, "type")? {
                "function_call_output" => {
                    let result = ToolResult {
                        call_id: string(item, "call_id")?,
                        name: None,
                        output: Some(string(item, "output")?),
                        structured_output: None,
                    };
                    if matches!(previous_id, Field::Absent) {
                        return envelope(source, value, Up::ToolResult(result), &["item"], false);
                    }
                    parts.push(Part::ToolResult(result));
                }
                "function_call" => parts.push(Part::ToolCall(ToolCall {
                    call_id: string(item, "call_id"),
                    name: Some(string(item, "name")?),
                    arguments: Some(string(item, "arguments")?),
                    structured_arguments: None,
                    done: true,
                })),
                "message" => {
                    let Lite::Arr(content) = item.only("content").ok()?? else {
                        return None;
                    };
                    for part in *content {
                        let kind = string(part, "type")?;
                        parts.push(match kind {
                            "input_text" | "output_text" | "text" => Part::Text {
                                text: string(part, "text")?,
                                kind,
                            },
                            // Replayed history: the words the assistant spoke.
                            "output_audio" | "audio" => Part::Text {
                                text: string(part, "transcript")?,
                                kind,
                            },
                            "input_audio" => Part::Audio {
                                chunk: Chunk {
                                    format,
                                    payload: Payload::Base64(string(part, "audio")?),
                                },
                                transcript: string(part, "transcript"),
                            },
                            "input_image" => {
                                let uri = string(part, "image_url")?;
                                let inline = uri
                                    .strip_prefix("data:")
                                    .and_then(|v| v.split_once(";base64,"));
                                Part::Media(Blob {
                                    mime_type: inline.map_or("", |m| m.0),
                                    payload: inline.map(|m| Payload::Base64(m.1)),
                                    uri: Some(uri),
                                })
                            }
                            _ => return None,
                        });
                    }
                }
                _ => return None,
            }
            (
                Up::Item(Item {
                    id: optional_string(item, "id")?,
                    role: optional_string(item, "role")?,
                    parts: parts.into_bump_slice(),
                    previous_id,
                }),
                &["item", "previous_item_id"],
            )
        }
        "session.update" => return session_event(frame, arena, value, Up::Configure),
        "input_audio_buffer.append" => (
            Up::Audio(Chunk {
                format,
                payload: Payload::Base64(string(value, "audio")?),
            }),
            &["audio"],
        ),
        "conversation.item.retrieve" => (Up::Retrieve(string(value, "item_id")?), &["item_id"]),
        "conversation.item.delete" => (Up::Delete(string(value, "item_id")?), &["item_id"]),
        "conversation.item.truncate" => (
            Up::Truncate {
                item_id: string(value, "item_id")?,
                content_index: number(value, "content_index")?,
                end_ms: number(value, "audio_end_ms")?,
            },
            &["item_id", "content_index", "audio_end_ms"],
        ),
        "response.cancel" => (
            Up::Cancel(optional_string(value, "response_id")?),
            &["response_id"],
        ),
        "input_audio_buffer.commit" => (Up::Commit, &[]),
        "input_audio_buffer.clear" => (Up::Clear, &[]),
        _ if native("Up", kind) => (Up::Native(kind), &[]),
        _ => return None,
    };

    envelope(source, value, event, modeled, false)
}

/// Read a provider event. Audio uses the actual negotiated output format.
pub fn down<'f>(
    frame: &'f [u8],
    arena: &'f Bump,
    format: AudioFormat<'f>,
) -> Option<Event<'f, Down<'f>>> {
    server(
        Source {
            frame,
            arena,
            layout: true,
        },
        format,
    )
}

/// [`down`] for a frame that is never written back: only a session's unmodeled members are kept.
pub(crate) fn down_facts<'f>(
    frame: &'f [u8],
    arena: &'f Bump,
    format: AudioFormat<'f>,
) -> Option<Event<'f, Down<'f>>> {
    server(
        Source {
            frame,
            arena,
            layout: false,
        },
        format,
    )
}

fn server<'f>(source: Source<'f>, format: AudioFormat<'f>) -> Option<Event<'f, Down<'f>>> {
    let Source { frame, arena, .. } = source;
    let value = arena.alloc(Lite::read_in(frame, arena)?);
    let kind = string(value, "type")?;
    let position = position(value);
    let (event, modeled): (Down<'f>, &[&str]) = match kind {
        "session.created" | "session.updated" => {
            return session_event(frame, arena, value, Down::Ready)
        }
        "error" => {
            let error = value.only("error").ok()??;
            return nested_envelope(
                source,
                value,
                Down::Error {
                    class: Some(string(error, "type")?),
                    code: string(error, "code"),
                    message: string(error, "message")?,
                    client_event_id: string(error, "event_id"),
                },
                "error",
                &["type", "message"],
                &["code", "event_id"],
            );
        }
        "response.created" => {
            let response = value.only("response").ok()??;
            return nested_envelope(
                source,
                value,
                Down::RespStart {
                    id: string(response, "id"),
                },
                "response",
                &[],
                &["id"],
            );
        }
        "response.output_item.added" => (
            Down::ItemAdded(output_item(value.only("item").ok()??, arena, false)?),
            &["item"],
        ),
        "response.output_item.done" => (
            Down::ItemDone(output_item(value.only("item").ok()??, arena, true)?),
            &["item"],
        ),
        "response.output_text.delta" | "response.output_text.done" => text_or_call(value, kind)?,
        "response.output_audio.delta" | "response.audio.delta" => (
            Down::AudioDelta {
                position,
                chunk: Chunk {
                    format,
                    payload: Payload::Base64(string(value, "delta")?),
                },
            },
            &["delta"],
        ),
        "response.output_audio.done" | "response.audio.done" => (Down::AudioDone(position), &[]),
        "response.output_audio_transcript.delta"
        | "response.output_audio_transcript.done"
        | "conversation.item.input_audio_transcription.completed"
        | "conversation.item.input_audio_transcription.delta"
        | "response.function_call_arguments.delta"
        | "response.function_call_arguments.done" => text_or_call(value, kind)?,
        "input_audio_buffer.speech_started" => (
            Down::SpeechStarted {
                ms: number(value, "audio_start_ms"),
            },
            &["audio_start_ms"],
        ),
        "input_audio_buffer.speech_stopped" => (
            Down::SpeechStopped {
                ms: number(value, "audio_end_ms"),
            },
            &["audio_end_ms"],
        ),
        "input_audio_buffer.committed" => (
            Down::Committed {
                item_id: string(value, "item_id"),
                previous_id: string(value, "previous_item_id"),
            },
            if string(value, "previous_item_id").is_some() {
                &["item_id", "previous_item_id"]
            } else {
                &["item_id"]
            },
        ),
        _ if native("Down", kind) => (Down::Native(kind), &[]),
        _ => return None,
    };

    let positioned = matches!(
        &event,
        Down::TextDelta { .. }
            | Down::TextDone { .. }
            | Down::TranscriptDelta { .. }
            | Down::TranscriptDone { .. }
            | Down::AudioDelta { .. }
            | Down::AudioDone(_)
            | Down::ToolCall { .. }
    );
    envelope(source, value, event, modeled, positioned)
}

/// The borrowed facts used by both reconstruction and gated item assembly.
pub(crate) fn text_or_call<'f>(
    value: &'f Lite<'f>,
    kind: &str,
) -> Option<(Down<'f>, &'static [&'static str])> {
    let position = position(value);
    let input = kind.starts_with("conversation.");
    let delta = kind.ends_with(".delta");
    let result: (Down<'f>, &'static [&'static str]) = if kind.contains("function_call_arguments") {
        let key = if delta { "delta" } else { "arguments" };
        (
            Down::ToolCall {
                position,
                call: ToolCall {
                    call_id: string(value, "call_id"),
                    name: string(value, "name"),
                    arguments: string(value, key),
                    structured_arguments: None,
                    done: !delta,
                },
            },
            if delta {
                &["call_id", "name", "delta"]
            } else {
                &["call_id", "name", "arguments"]
            },
        )
    } else if kind.contains("transcript") {
        if delta {
            let text = string(value, "delta");
            if !input && text.is_none() {
                return None;
            }
            (
                Down::TranscriptDelta {
                    position,
                    text,
                    input,
                },
                &["delta"],
            )
        } else {
            (
                Down::TranscriptDone {
                    position,
                    text: string(value, "transcript")?,
                    input,
                },
                &["transcript"],
            )
        }
    } else if delta {
        (
            Down::TextDelta {
                position,
                text: string(value, "delta")?,
            },
            &["delta"],
        )
    } else {
        let key = if kind.contains("refusal") {
            "refusal"
        } else {
            "text"
        };
        (
            Down::TextDone {
                position,
                text: string(value, key)?,
            },
            if key == "refusal" {
                &["refusal"]
            } else {
                &["text"]
            },
        )
    };
    Some(result)
}

// A completed item is authoritative: never rebuild its tool arguments from a
// possibly missing delta. Unsupported or ambiguous content is unreadable, so a
// gated caller must refuse it rather than project only the readable subset.
pub(crate) fn output_item<'f>(
    value: &'f Lite<'f>,
    arena: &'f Bump,
    done: bool,
) -> Option<Item<'f>> {
    let Lite::Obj(members) = value else {
        return None;
    };
    // Callers outside the envelope read (selective socket delivery) reach this item directly.
    if !unique_members(members, arena) {
        return None;
    }
    let mut parts = ArenaVec::new_in(arena);
    match string(value, "type")? {
        "function_call" => parts.push(Part::ToolCall(ToolCall {
            call_id: Some(string(value, "call_id")?),
            name: Some(string(value, "name")?),
            arguments: match value.only("arguments").ok()? {
                Some(Lite::Str(arguments)) => Some(arguments.as_ref()),
                None if !done => None,
                _ => return None,
            },
            structured_arguments: None,
            done,
        })),
        "message" => {
            let Lite::Arr(content) = value.only("content").ok()?? else {
                return None;
            };
            for part in *content {
                let kind = string(part, "type")?;
                let text = match kind {
                    "text" | "output_text" => string(part, "text")?,
                    // Item audio carries its transcript, not the audio payload
                    // emitted separately through AudioDelta. This is text for
                    // screening, retaining its source kind for the projection.
                    "audio" | "output_audio" => string(part, "transcript")?,
                    "refusal" => string(part, "refusal")?,
                    _ => return None,
                };
                parts.push(Part::Text { text, kind });
            }
        }
        _ => return None,
    }
    Some(Item {
        id: optional_string(value, "id")?,
        role: optional_string(value, "role")?,
        parts: parts.into_bump_slice(),
        previous_id: Field::Absent,
    })
}

fn optional_string<'f>(value: &'f Lite<'f>, name: &str) -> Option<Option<&'f str>> {
    match value.only(name).ok()? {
        None => Some(None),
        Some(Lite::Str(text)) => Some(Some(text.as_ref())),
        _ => None,
    }
}

fn native(direction: &str, kind: &str) -> bool {
    matches!(
        (direction, kind),
        ("Down", "conversation.created")
            | ("Down", "conversation.item.deleted")
            | ("Down", "conversation.item.input_audio_transcription.failed")
            | (
                "Down",
                "conversation.item.input_audio_transcription.segment"
            )
            | ("Down", "conversation.item.retrieved")
            | ("Down", "conversation.item.truncated")
            | ("Down", "input_audio_buffer.cleared")
            | ("Down", "input_audio_buffer.dtmf_event_received")
            | ("Down", "input_audio_buffer.timeout_triggered")
            | ("Down", "mcp_list_tools.completed")
            | ("Down", "mcp_list_tools.failed")
            | ("Down", "mcp_list_tools.in_progress")
            | ("Down", "output_audio_buffer.cleared")
            | ("Down", "output_audio_buffer.started")
            | ("Down", "output_audio_buffer.stopped")
            | ("Down", "rate_limits.updated")
            | ("Down", "response.mcp_call.completed")
            | ("Down", "response.mcp_call.failed")
            | ("Down", "response.mcp_call.in_progress")
            | ("Down", "response.mcp_call_arguments.delta")
            | ("Down", "response.mcp_call_arguments.done")
            | ("Down", "session.closed")
            | ("Down", "session.input_transcript.delta")
            | ("Down", "session.output_audio.delta")
            | ("Down", "session.output_transcript.delta")
            | ("Down", "transcription_session.created")
            | ("Down", "transcription_session.updated")
            | ("Up", "output_audio_buffer.clear")
            | ("Up", "session.close")
            | ("Up", "session.input_audio_buffer.append")
            | ("Up", "transcription_session.update")
    )
}

fn string<'f>(value: &'f Lite<'f>, name: &str) -> Option<&'f str> {
    match value.only(name).ok()?? {
        Lite::Str(s) => Some(s.as_ref()),
        _ => None,
    }
}

fn number(value: &Lite<'_>, name: &str) -> Option<u64> {
    let value = value.only(name).ok()??;
    match value {
        Lite::Num(Num::Decimal(raw)) => Decimal::parse(raw)?.as_u64(),
        _ => value.as_number()?.0,
    }
}

fn position<'f>(value: &'f Lite<'f>) -> Position<'f> {
    Position {
        response_id: string(value, "response_id"),
        item_id: string(value, "item_id"),
        output_index: number(value, "output_index"),
        content_index: number(value, "content_index"),
    }
}

fn envelope<'f, T>(
    source: Source<'f>,
    value: &'f Lite<'f>,
    kind: T,
    modeled: &[&str],
    positioned: bool,
) -> Option<Event<'f, T>> {
    build_envelope(
        source,
        value,
        kind,
        Projection {
            modeled,
            optional: &[],
            positioned,
            nested: None,
        },
    )
}

#[derive(Clone, Copy)]
struct Projection<'a> {
    modeled: &'a [&'a str],
    optional: &'a [&'a str],
    positioned: bool,
    nested: Option<(&'static str, &'a [&'a str], &'a [&'a str])>,
}

fn build_envelope<'f, T>(
    source: Source<'f>,
    value: &'f Lite<'f>,
    kind: T,
    projection: Projection<'_>,
) -> Option<Event<'f, T>> {
    let Source {
        frame,
        arena,
        layout,
    } = source;
    let mut raw = ArenaVec::new_in(arena);
    if layout {
        collect_raw(frame, arena, value, &mut raw, &[], projection)?;
    } else {
        unambiguous(value, arena, projection)?;
    }
    Some(Event {
        origin: Origin {
            dialect: Dialect("openai_realtime"),
            bytes: frame,
        },
        wire_kind: string(value, "type")?,
        event_id: string(value, "event_id"),
        kind,
        unmodeled: raw.into_bump_slice(),
    })
}

/// Reject ambiguous keys once per modeled object, including extension names.
fn unique_members(members: &[(std::borrow::Cow<'_, str>, Lite<'_>)], arena: &Bump) -> bool {
    if members.len() <= 8 {
        return members
            .iter()
            .enumerate()
            .all(|(index, (key, _))| members[..index].iter().all(|(other, _)| other != key));
    }
    let mut names = ArenaVec::with_capacity_in(members.len(), arena);
    names.extend(members.iter().map(|(name, _)| name.as_ref()));
    names.sort_unstable();
    names.windows(2).all(|pair| pair[0] != pair[1])
}

/// The refusals of [`collect_raw`] for a read that keeps no spans: every object it would walk names
/// each member once and has the shape its facts were read under.
fn unambiguous(value: &Lite<'_>, arena: &Bump, projection: Projection<'_>) -> Option<()> {
    let Lite::Obj(members) = value else {
        return None;
    };
    if !unique_members(members, arena) {
        return None;
    }
    if projection.modeled.contains(&"item") {
        if let Some(item) = value.get("item") {
            typed(item, arena)?;
            if string(item, "type") == Some("message") {
                match item.get("content") {
                    Some(Lite::Arr(parts)) => {
                        for part in *parts {
                            typed(part, arena)?;
                        }
                    }
                    Some(_) => return None,
                    None => {}
                }
            }
        }
    }
    let nested = projection.nested.and_then(|(name, ..)| value.get(name));
    match nested {
        Some(Lite::Obj(members)) => unique_members(members, arena).then_some(()),
        Some(_) => None,
        None => Some(()),
    }
}

/// An object that names each member once and states its type.
fn typed(value: &Lite<'_>, arena: &Bump) -> Option<()> {
    let Lite::Obj(members) = value else {
        return None;
    };
    (unique_members(members, arena) && string(value, "type").is_some()).then_some(())
}

// Locate each original value once. Only the modeled object's children need a
// deeper pass; unknown subtrees remain one borrowed raw span.
fn collect_raw<'f>(
    frame: &'f [u8],
    arena: &'f Bump,
    value: &'f Lite<'f>,
    raw: &mut ArenaVec<'f, RawMember<'f>>,
    path: &'f [PathPart<'f>],
    projection: Projection<'_>,
) -> Option<()> {
    members(frame, arena, value, |name, field, span| {
        if path.is_empty() && name == "item" && projection.modeled.contains(&"item") {
            item_extensions(field, span, arena, &[PathPart::Member("item")], raw)?;
        }
        if let Some((nested, required, optional)) = projection.nested {
            if name == nested {
                let nested_path = arena.alloc_slice_copy(&[PathPart::Member(nested)]);
                collect_raw(
                    span,
                    arena,
                    field,
                    raw,
                    nested_path,
                    Projection {
                        modeled: required,
                        optional,
                        positioned: false,
                        nested: None,
                    },
                )?;
                return Some(());
            }
        }
        if !(path.is_empty() && matches!(name, "type" | "event_id"))
            && !projection.modeled.contains(&name)
            && !(projection.optional.contains(&name) && matches!(field, Lite::Str(_)))
            && !(projection.positioned
                && matches!(
                    name,
                    "response_id" | "item_id" | "output_index" | "content_index"
                ))
        {
            raw.push(RawMember {
                path,
                name,
                value: RawJson(span),
            });
        }
        Some(())
    })
}

// Keep only extensions as raw spans. Modeled item text/name/arguments are
// rendered from the borrowed facts, even when Origin.bytes is unavailable.
fn item_extensions<'f>(
    value: &'f Lite<'f>,
    frame: &'f [u8],
    arena: &'f Bump,
    path: &[PathPart<'f>],
    raw: &mut ArenaVec<'f, RawMember<'f>>,
) -> Option<()> {
    let Lite::Obj(members) = value else {
        return None;
    };
    if !unique_members(members, arena) {
        return None;
    }
    let mut cursor = frame.iter().position(|b| !b.is_ascii_whitespace())? + 1;
    let ty = string(value, "type")?;
    for (name, member) in *members {
        while frame
            .get(cursor)
            .is_some_and(|b| b.is_ascii_whitespace() || *b == b',')
        {
            cursor += 1;
        }
        cursor = span_end(frame, cursor)?;
        while frame
            .get(cursor)
            .is_some_and(|b| b.is_ascii_whitespace() || *b == b':')
        {
            cursor += 1;
        }
        let start = cursor;
        cursor = span_end(frame, start)?;
        // A caller-authored member is modeled only as text: any other value stays raw.
        let text = matches!(member, Lite::Str(_));
        let known = if path.len() == 1 {
            matches!(name.as_ref(), "type" | "id" | "role")
                || (ty == "message" && name == "content")
                || (ty == "function_call"
                    && matches!(name.as_ref(), "call_id" | "name" | "arguments"))
                || (ty == "function_call_output"
                    && text
                    && matches!(name.as_ref(), "call_id" | "output"))
        } else {
            name == "type"
                || match ty {
                    "text" | "output_text" => name == "text",
                    "audio" | "output_audio" => name == "transcript",
                    "refusal" => name == "refusal",
                    "input_text" => text && name == "text",
                    "input_audio" => text && matches!(name.as_ref(), "audio" | "transcript"),
                    "input_image" => text && name == "image_url",
                    _ => false,
                }
        };
        if path.len() == 1 && ty == "message" && name == "content" {
            let Lite::Arr(parts) = member else {
                return None;
            };
            let bytes = &frame[start..cursor];
            let mut at = bytes.iter().position(|b| *b == b'[')? + 1;
            for (index, part) in parts.iter().enumerate() {
                while bytes
                    .get(at)
                    .is_some_and(|b| b.is_ascii_whitespace() || *b == b',')
                {
                    at += 1;
                }
                let end = span_end(bytes, at)?;
                item_extensions(
                    part,
                    &bytes[at..end],
                    arena,
                    &[
                        PathPart::Member("item"),
                        PathPart::Member("content"),
                        PathPart::Index(index),
                    ],
                    raw,
                )?;
                at = end;
            }
        } else if !known {
            raw.push(RawMember {
                path: arena.alloc_slice_copy(path),
                name: name.as_ref(),
                value: RawJson(&frame[start..cursor]),
            });
        }
    }
    Some(())
}

fn span_end(frame: &[u8], start: usize) -> Option<usize> {
    let mut values = serde_json::Deserializer::from_slice(frame.get(start..)?)
        .into_iter::<serde::de::IgnoredAny>();
    values.next()?.ok()?;
    Some(start + values.byte_offset())
}

// Null and future non-string optional fields stay raw: None must not erase them.
fn nested_envelope<'f, T>(
    source: Source<'f>,
    value: &'f Lite<'f>,
    kind: T,
    name: &'static str,
    required: &[&str],
    optional: &[&str],
) -> Option<Event<'f, T>> {
    build_envelope(
        source,
        value,
        kind,
        Projection {
            modeled: &[],
            optional: &[],
            positioned: false,
            nested: Some((name, required, optional)),
        },
    )
}

/// Where the next name or value of `rest` (the frame not yet walked) starts: past the whitespace
/// and the separators before it. A scan of the current input, never of held state.
fn next_member(rest: &[u8]) -> Option<usize> {
    rest.iter()
        .position(|b| !b.is_ascii_whitespace() && !matches!(b, b',' | b':'))
}

// Lite has already validated the JSON. Walk its members in source order,
// locating each value without allocating another tree or reserializing it.
struct Spans<'f>(&'f [u8]);

impl<'f> Spans<'f> {
    fn inside(frame: &'f [u8]) -> Option<Self> {
        let opening = frame.iter().position(|b| !b.is_ascii_whitespace())?;
        Some(Self(&frame[opening + 1..]))
    }

    fn next(&mut self) -> Option<&'f [u8]> {
        let start = next_member(self.0)?;
        let end = span_end(self.0, start)?;
        let span = &self.0[start..end];
        self.0 = &self.0[end..];
        Some(span)
    }
}

fn members<'f>(
    frame: &'f [u8],
    arena: &Bump,
    value: &'f Lite<'f>,
    mut visit: impl FnMut(&'f str, &'f Lite<'f>, &'f [u8]) -> Option<()>,
) -> Option<()> {
    let Lite::Obj(fields) = value else {
        return None;
    };
    // Reject duplicates even for unknown members: no first/last ambiguity.
    if !unique_members(fields, arena) {
        return None;
    }
    let mut spans = Spans::inside(frame)?;
    for (name, field) in *fields {
        spans.next()?; // member name
        visit(name, field, spans.next()?)?;
    }
    Some(())
}

fn supplied<T>(value: &Lite<'_>, read: impl FnOnce() -> Option<T>) -> Option<Field<T>> {
    if matches!(value, Lite::Null) {
        Some(Field::Null)
    } else {
        read().map(Field::Value)
    }
}

fn text<'f>(value: &'f Lite<'f>) -> Option<&'f str> {
    if let Lite::Str(value) = value {
        Some(value.as_ref())
    } else {
        None
    }
}

struct SessionReader<'f> {
    arena: &'f Bump,
    patch: SessionPatch<'f>,
    raw: ArenaVec<'f, RawMember<'f>>,
    paths: ArenaVec<'f, &'f [PathPart<'f>]>,
}

impl<'f> SessionReader<'f> {
    fn extension(&mut self, path: &'f [PathPart<'f>], name: &'f str, span: &'f [u8]) {
        self.raw.push(RawMember {
            path,
            name,
            value: RawJson(span),
        });
    }

    fn session(&mut self, frame: &'f [u8], value: &'f Lite<'f>) -> Option<()> {
        members(frame, self.arena, value, |name, field, span| {
            match name {
                "model" => self.patch.model = supplied(field, || text(field))?,
                "instructions" => self.patch.instructions = supplied(field, || text(field))?,
                "output_modalities" => {
                    self.patch.modalities = supplied(field, || {
                        let Lite::Arr(entries) = field else {
                            return None;
                        };
                        let mut modalities = ArenaVec::new_in(self.arena);
                        for entry in *entries {
                            modalities.push(text(entry)?);
                        }
                        Some(modalities.into_bump_slice())
                    })?
                }
                "tools" => self.patch.tools = supplied(field, || self.tools(span, field))?,
                "tool_choice" => self.patch.tool_choice = supplied(field, || Some(RawJson(span)))?,
                "max_output_tokens" => {
                    self.patch.max_output_tokens = supplied(field, || Some(RawJson(span)))?
                }
                "audio" => self.audio(span, field)?,
                _ => self.extension(super::SESSION, name, span),
            }
            Some(())
        })
    }

    fn audio(&mut self, frame: &'f [u8], value: &'f Lite<'f>) -> Option<()> {
        self.paths.push(super::AUDIO);
        members(frame, self.arena, value, |name, field, span| {
            match name {
                "input" => self.audio_side(span, field, true)?,
                "output" => self.audio_side(span, field, false)?,
                _ => self.extension(super::AUDIO, name, span),
            }
            Some(())
        })
    }

    fn audio_side(&mut self, frame: &'f [u8], value: &'f Lite<'f>, input: bool) -> Option<()> {
        let path = if input { super::INPUT } else { super::OUTPUT };
        self.paths.push(path);
        members(frame, self.arena, value, |name, field, span| {
            match (input, name) {
                (_, "format") => {
                    let format_path = if input {
                        super::INPUT_FORMAT
                    } else {
                        super::OUTPUT_FORMAT
                    };
                    let Lite::Obj(fields) = field else {
                        // A null clears the format; no other value states one.
                        supplied::<()>(field, || None)?;
                        self.set_format(input, Field::Null);
                        return Some(());
                    };
                    if !unique_members(fields, self.arena) {
                        return None;
                    }
                    let (paths, raw) = (self.paths.len(), self.raw.len());
                    let format = match self.format(span, field, format_path) {
                        Some(format) => Field::Value(format),
                        // A format outside the model is reported like any other extension, and
                        // the rest of the update still applies.
                        None => {
                            self.paths.truncate(paths);
                            self.raw.truncate(raw);
                            self.extension(path, name, span);
                            Field::Absent
                        }
                    };
                    self.set_format(input, format);
                }
                (true, "turn_detection") => {
                    self.patch.turn_detection = supplied(field, || Some(RawJson(span)))?
                }
                (false, "voice") => {
                    self.patch.voice = supplied(field, || {
                        if matches!(field, Lite::Obj(_)) {
                            self.paths.push(super::VOICE);
                            members(span, self.arena, field, |key, _, raw| {
                                if key != "id" {
                                    self.extension(super::VOICE, key, raw);
                                }
                                Some(())
                            })?;
                            string(field, "id")
                        } else {
                            text(field)
                        }
                    })?
                }
                _ => self.extension(path, name, span),
            }
            Some(())
        })
    }

    fn set_format(&mut self, input: bool, format: Field<AudioFormat<'f>>) {
        if input {
            self.patch.input_audio = format
        } else {
            self.patch.output_audio = format
        }
    }

    fn format(
        &mut self,
        frame: &'f [u8],
        value: &'f Lite<'f>,
        path: &'f [PathPart<'f>],
    ) -> Option<AudioFormat<'f>> {
        let format = match string(value, "type")? {
            "audio/pcm" => super::PCM,
            "audio/pcmu" => super::PCMU,
            "audio/pcma" => super::PCMA,
            _ => return None,
        };
        // Only PCM declares a rate. Remember whether that optional member
        // was supplied so a synthesized PCM format can still state its rate.
        if format == super::PCM {
            self.paths.push(path);
        }
        members(frame, self.arena, value, |name, field, span| {
            match name {
                "type" => {}
                "rate" if format == super::PCM => {
                    if !span.first()?.is_ascii_digit()
                        || field.as_number()?.0? != u64::from(format.rate)
                    {
                        return None;
                    }
                    self.paths
                        .push(child_path(self.arena, path, PathPart::Member("rate")));
                }
                _ => self.extension(path, name, span),
            }
            Some(())
        })?;
        Some(format)
    }

    fn tools(&mut self, frame: &'f [u8], value: &'f Lite<'f>) -> Option<&'f [ToolDeclaration<'f>]> {
        let Lite::Arr(entries) = value else {
            return None;
        };
        let mut spans = Spans::inside(frame)?;
        let mut tools = ArenaVec::new_in(self.arena);
        for (index, entry) in entries.iter().enumerate() {
            let span = spans.next()?;
            let Lite::Obj(fields) = entry else {
                return None;
            };
            if !span.starts_with(b"{") {
                return None;
            }
            let kind = optional_string(entry, "type")?;
            let name = match kind {
                Some("function") | None => optional_string(entry, "name")?,
                _ => None,
            };
            let declaration = match name {
                Some(name) => {
                    let path = self.arena.alloc_slice_copy(&[
                        PathPart::Member("session"),
                        PathPart::Member("tools"),
                        PathPart::Index(index),
                    ]);
                    let mut tool = Tool {
                        name,
                        description: None,
                        parameters: None,
                        source_path: path,
                    };
                    members(span, self.arena, entry, |key, field, raw| {
                        match key {
                            "name" => {}
                            "type" => self.paths.push(child_path(
                                self.arena,
                                path,
                                PathPart::Member("type"),
                            )),
                            "description" if text(field).is_some() => {
                                tool.description = text(field)
                            }
                            "parameters" => tool.parameters = Some(RawJson(raw)),
                            _ => self.extension(path, key, raw),
                        }
                        Some(())
                    })?;
                    ToolDeclaration::Function(tool)
                }
                None => {
                    if !unique_members(fields, self.arena) {
                        return None;
                    }
                    ToolDeclaration::Native(RawJson(span))
                }
            };
            tools.push(declaration);
        }
        Some(tools.into_bump_slice())
    }
}

fn child_path<'f>(
    arena: &'f Bump,
    path: &[PathPart<'f>],
    part: PathPart<'f>,
) -> &'f [PathPart<'f>] {
    let mut child = ArenaVec::with_capacity_in(path.len() + 1, arena);
    child.extend_from_slice(path);
    child.push(part);
    child.into_bump_slice()
}

fn session_event<'f, T>(
    frame: &'f [u8],
    arena: &'f Bump,
    value: &'f Lite<'f>,
    kind: impl FnOnce(SessionPatch<'f>) -> T,
) -> Option<Event<'f, T>> {
    let mut reader = SessionReader {
        arena,
        patch: SessionPatch::default(),
        raw: ArenaVec::new_in(arena),
        paths: ArenaVec::new_in(arena),
    };
    value.only("session").ok()??;
    members(frame, arena, value, |name, field, span| {
        match name {
            "type" | "event_id" => {}
            "session" => reader.session(span, field)?,
            _ => reader.extension(&[], name, span),
        }
        Some(())
    })?;
    reader.patch.wire_paths = reader.paths.into_bump_slice();
    Some(Event {
        origin: Origin {
            dialect: Dialect("openai_realtime"),
            bytes: frame,
        },
        wire_kind: string(value, "type")?,
        event_id: optional_string(value, "event_id")?,
        kind: kind(reader.patch),
        unmodeled: reader.raw.into_bump_slice(),
    })
}
