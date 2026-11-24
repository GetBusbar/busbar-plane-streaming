// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! The production writer: a translated audio chunk appended into the session's reusable output
//! buffer. Whole-event reconstruction (`up`/`down`) has only test callers and lives in the
//! test-only `reconstruct` module.

use crate::ir::event::*;
use bytes::{BufMut, BytesMut};
use serde::Serialize;

struct Object<'a> {
    out: &'a mut BytesMut,
    first: bool,
}
impl Object<'_> {
    fn field(&mut self, key: &str, value: impl Serialize) -> Option<()> {
        self.key(key)?;
        self.serial(value)
    }
    fn serial(&mut self, value: impl Serialize) -> Option<()> {
        serde_json::to_writer((&mut *self.out).writer(), &value).ok()
    }
    fn key(&mut self, key: &str) -> Option<()> {
        if !self.first {
            self.out.extend_from_slice(b",");
        }
        self.first = false;
        serde_json::to_writer((&mut *self.out).writer(), key).ok()?;
        self.out.extend_from_slice(b":");
        Some(())
    }
    fn audio(&mut self, key: &str, chunk: &Chunk<'_>) -> Option<()> {
        audio_mime(chunk.format)?;
        let Payload::Base64(data) = chunk.payload else {
            return None;
        };
        self.field(key, data)
    }
}

/// Write a translated audio chunk after the session has accounted for the source envelope.
pub fn append_audio(chunk: &Chunk<'_>, out: &mut BytesMut) -> Option<()> {
    let start = out.len();
    out.extend_from_slice(br#"{"type":"input_audio_buffer.append""#);
    let mut object = Object { out, first: false };
    if object.audio("audio", chunk).is_none() {
        object.out.truncate(start);
        return None;
    }
    object.out.extend_from_slice(b"}");
    Some(())
}

fn audio_mime(format: AudioFormat<'_>) -> Option<&'static str> {
    if format == super::PCM {
        Some("audio/pcm")
    } else if format == super::PCMU {
        Some("audio/pcmu")
    } else if format == super::PCMA {
        Some("audio/pcma")
    } else {
        None
    }
}

// Only tests reconstruct whole events; production relays a frame's own bytes.
#[cfg(test)]
mod reconstruct;
#[cfg(test)]
pub use reconstruct::{down, up};
