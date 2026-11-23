// SPDX-License-Identifier: Apache-2.0
//! Render the carrier's three outbound envelopes using the session's admitted stream id.

use super::FORMAT;
use crate::ir::base64_len;
use crate::ir::event::{Chunk, Payload};
use bytes::{BufMut, Bytes, BytesMut};
use std::fmt;

/// The carrier accepts only 8 kHz mono µ-law. A validated payload can be copied
/// between JSON strings without changing its base64 spelling.
pub(crate) fn audio(chunk: Chunk<'_>) -> Option<(&str, usize)> {
    let Payload::Base64(data) = chunk.payload else {
        return None;
    };
    if chunk.format != FORMAT || data.bytes().any(|b| b < 0x20) {
        return None;
    }
    Some((data, base64_len(data)?))
}

#[derive(Debug)]
pub(crate) struct Envelope {
    media_prefix: Bytes,
    mark_prefix: Bytes,
    pub clear: Bytes,
}

impl Envelope {
    pub(crate) fn new(stream_sid: &str, out: &mut BytesMut) -> Self {
        out.put_slice(br#"{"event":"media","streamSid":"#);
        let sid_at = out.len();
        serde_json::to_writer((&mut *out).writer(), stream_sid)
            .expect("a string serializes into memory");
        let sid_end = out.len();
        out.put_slice(br#","media":{"payload":""#);
        let media_prefix = out.split().freeze();
        let sid = &media_prefix[sid_at..sid_end];
        out.put_slice(br#"{"event":"clear","streamSid":"#);
        out.put_slice(sid);
        out.put_slice(b"}");
        let clear = out.split().freeze();
        out.put_slice(br#"{"event":"mark","streamSid":"#);
        out.put_slice(sid);
        out.put_slice(br#","mark":{"name":"#);
        Self {
            media_prefix,
            clear,
            mark_prefix: out.split().freeze(),
        }
    }

    pub(crate) fn media(&self, chunk: Chunk<'_>, out: &mut BytesMut) -> Option<usize> {
        let (data, len) = audio(chunk)?;
        out.reserve(self.media_prefix.len() + data.len() + 3);
        out.put_slice(&self.media_prefix);
        out.put_slice(data.as_bytes());
        out.put_slice(br#""}}"#);
        Some(len)
    }

    pub(crate) fn mark(&self, name: impl fmt::Display, out: &mut BytesMut) {
        out.put_slice(&self.mark_prefix);
        serde_json::to_writer((&mut *out).writer(), &format_args!("{name}"))
            .expect("a mark serializes into memory");
        out.put_slice(b"}}");
    }
}
