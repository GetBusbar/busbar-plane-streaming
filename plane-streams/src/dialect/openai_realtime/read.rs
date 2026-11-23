// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! Borrowed OpenAI event facts; protocol members outside the model retain raw spans.

use crate::codec::ir::codec::peek::Lite;
use crate::ir::event::*;
use bumpalo::{collections::Vec as ArenaVec, Bump};

/// Read a caller event. The caller supplies the negotiated input audio format.
pub fn up<'f>(
    frame: &'f [u8],
    arena: &'f Bump,
    format: AudioFormat<'f>,
) -> Option<Event<'f, Up<'f>>> {
    let value = arena.alloc(Lite::read_in(frame, arena)?);
    let kind = string(value, "type")?;
    let (event, modeled): (Up<'f>, &[&str]) = match kind {
        "input_audio_buffer.commit" => (Up::Commit, &[]),
        "input_audio_buffer.clear" => (Up::Clear, &[]),
        _ if native("Up", kind) => (Up::Native(kind), &[]),
        _ => return None,
    };
    let _ = format;
    envelope(frame, arena, value, event, modeled)
}

/// Read a provider event. Audio uses the actual negotiated output format.
pub fn down<'f>(
    frame: &'f [u8],
    arena: &'f Bump,
    format: AudioFormat<'f>,
) -> Option<Event<'f, Down<'f>>> {
    let value = arena.alloc(Lite::read_in(frame, arena)?);
    let kind = string(value, "type")?;
    let position = position(value);
    let (event, modeled): (Down<'f>, &[&str]) = match kind {
        "response.output_text.delta" => (
            Down::TextDelta {
                position,
                text: string(value, "delta")?,
            },
            &["delta"],
        ),
        _ if native("Down", kind) => (Down::Native(kind), &[]),
        _ => return None,
    };
    let _ = format;
    envelope(frame, arena, value, event, modeled)
}

fn native(direction: &str, kind: &str) -> bool {
    include_str!("../../ir/events.tsv").lines().any(|line| {
        let mut fields = line.split('\t');
        fields.next() == Some("openai_realtime")
            && fields.next() == Some(direction)
            && fields.next() == Some(kind)
            && fields.next() == Some("Native")
    })
}

fn string<'f>(value: &'f Lite<'f>, name: &str) -> Option<&'f str> {
    match value.only(name).ok()?? {
        Lite::Str(s) => Some(s.as_ref()),
        _ => None,
    }
}

fn number(value: &Lite<'_>, name: &str) -> Option<u64> {
    value.only(name).ok()??.as_number()?.0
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
    frame: &'f [u8],
    arena: &'f Bump,
    value: &'f Lite<'f>,
    kind: T,
    modeled: &[&str],
) -> Option<Event<'f, T>> {
    let Lite::Obj(members) = value else {
        return None;
    };
    let mut raw = ArenaVec::new_in(arena);
    let mut cursor = 1;
    // Lite has validated the entire object. This pass locates each original value
    // without copying it or materializing another JSON tree.
    for (name, _) in *members {
        while frame
            .get(cursor)
            .is_some_and(|b| b.is_ascii_whitespace() || *b == b',')
        {
            cursor += 1;
        }
        let key_end = span_end(frame, cursor)?;
        cursor = key_end;
        while frame
            .get(cursor)
            .is_some_and(|b| b.is_ascii_whitespace() || *b == b':')
        {
            cursor += 1;
        }
        let start = cursor;
        cursor = span_end(frame, start)?;
        // Reject duplicates even for unknown members: no first/last ambiguity.
        value.only(name).ok()?;
        if name != "type" && name != "event_id" && !modeled.contains(&name.as_ref()) {
            raw.push(RawMember {
                path: &[],
                name: name.as_ref(),
                value: RawJson(&frame[start..cursor]),
            });
        }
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

fn span_end(frame: &[u8], start: usize) -> Option<usize> {
    let mut values = serde_json::Deserializer::from_slice(frame.get(start..)?)
        .into_iter::<serde::de::IgnoredAny>();
    values.next()?.ok()?;
    Some(start + values.byte_offset())
}
