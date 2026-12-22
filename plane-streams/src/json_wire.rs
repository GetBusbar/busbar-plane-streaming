// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! Direct-wire JSON writer and structural `Lite` equality helpers (no `serde_json::Value` DOM).

use std::fmt::Write as _;

use crate::codec::ir::codec::peek::{Lite, Num};

const HEX: &[u8; 16] = b"0123456789abcdef";

#[inline]
fn escape_byte(byte: u8, buf: &mut [u8; 6]) -> Option<usize> {
    match byte {
        b'"' => {
            buf[0] = b'\\';
            buf[1] = b'"';
            Some(2)
        }
        b'\\' => {
            buf[0] = b'\\';
            buf[1] = b'\\';
            Some(2)
        }
        0x08 => {
            buf[0] = b'\\';
            buf[1] = b'b';
            Some(2)
        }
        0x09 => {
            buf[0] = b'\\';
            buf[1] = b't';
            Some(2)
        }
        0x0a => {
            buf[0] = b'\\';
            buf[1] = b'n';
            Some(2)
        }
        0x0c => {
            buf[0] = b'\\';
            buf[1] = b'f';
            Some(2)
        }
        0x0d => {
            buf[0] = b'\\';
            buf[1] = b'r';
            Some(2)
        }
        0x00..=0x1f => {
            buf[0] = b'\\';
            buf[1] = b'u';
            buf[2] = b'0';
            buf[3] = b'0';
            buf[4] = HEX[usize::from(byte >> 4)];
            buf[5] = HEX[usize::from(byte & 0x0f)];
            Some(6)
        }
        _ => None,
    }
}

fn push_escaped_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    let mut start = 0;
    let mut buf = [0u8; 6];
    for (i, &byte) in bytes.iter().enumerate() {
        if let Some(n) = escape_byte(byte, &mut buf) {
            if start < i {
                out.extend_from_slice(&bytes[start..i]);
            }
            out.extend_from_slice(&buf[..n]);
            start = i + 1;
        }
    }
    if start < bytes.len() {
        out.extend_from_slice(&bytes[start..]);
    }
}

/// Appends `text` as a JSON string with `serde_json` escaping.
pub(crate) fn put_str(out: &mut Vec<u8>, text: &str) {
    out.push(b'"');
    push_escaped_bytes(out, text.as_bytes());
    out.push(b'"');
}

/// Appends `parts` concatenated into one JSON string with `serde_json` escaping.
pub(crate) fn put_str_parts(out: &mut Vec<u8>, parts: &[&str]) {
    out.push(b'"');
    for part in parts {
        push_escaped_bytes(out, part.as_bytes());
    }
    out.push(b'"');
}

/// Appends `text` ASCII-uppercased as one JSON string with `serde_json` escaping.
pub(crate) fn put_str_upper(out: &mut Vec<u8>, text: &str) {
    out.push(b'"');
    let mut buf = [0u8; 6];
    for &byte in text.as_bytes() {
        let upper = byte.to_ascii_uppercase();
        if let Some(n) = escape_byte(upper, &mut buf) {
            out.extend_from_slice(&buf[..n]);
        } else {
            out.push(upper);
        }
    }
    out.push(b'"');
}

/// Appends an unsigned 64-bit integer in base 10.
pub(crate) fn put_u64(out: &mut Vec<u8>, mut n: u64) {
    let mut buf = [0u8; 20];
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    out.extend_from_slice(&buf[i..]);
}

/// Appends a signed 64-bit integer in base 10.
pub(crate) fn put_i64(out: &mut Vec<u8>, n: i64) {
    if n < 0 {
        out.push(b'-');
    }
    put_u64(out, n.unsigned_abs());
}

/// Appends a JSON boolean literal.
pub(crate) fn put_bool(out: &mut Vec<u8>, value: bool) {
    out.extend_from_slice(if value { b"true" } else { b"false" });
}

/// Appends the JSON `null` literal.
pub(crate) fn put_null(out: &mut Vec<u8>) {
    out.extend_from_slice(b"null");
}

/// Appends pre-validated JSON bytes verbatim.
pub(crate) fn put_raw(out: &mut Vec<u8>, raw: &[u8]) {
    out.extend_from_slice(raw);
}

/// Appends a parsed [`Num`] as `serde_json` prints it.
pub(crate) fn put_num(out: &mut Vec<u8>, n: Num<'_>) {
    match n {
        Num::Unsigned(u) => put_u64(out, u),
        Num::Signed(i) => put_i64(out, i),
        Num::Decimal(raw) => out.extend_from_slice(raw.as_bytes()),
        Num::Float(x) => {
            if x.is_finite() {
                let _ = serde_json::to_writer(&mut *out, &x);
            } else {
                put_null(out);
            }
        }
    }
}

/// Direct-wire JSON object writer appending straight into a caller-owned buffer.
pub(crate) struct Obj<'a> {
    out: &'a mut Vec<u8>,
    comma: bool,
}

impl<'a> Obj<'a> {
    pub(crate) fn open(out: &'a mut Vec<u8>) -> Self {
        out.push(b'{');
        Self { out, comma: false }
    }

    fn key(&mut self, name: &str) {
        if self.comma {
            self.out.push(b',');
        }
        self.comma = true;
        put_str(self.out, name);
        self.out.push(b':');
    }

    pub(crate) fn field_str(&mut self, name: &str, value: &str) {
        self.key(name);
        put_str(self.out, value);
    }

    pub(crate) fn field_str_parts(&mut self, name: &str, parts: &[&str]) {
        self.key(name);
        put_str_parts(self.out, parts);
    }

    pub(crate) fn field_u64(&mut self, name: &str, value: u64) {
        self.key(name);
        put_u64(self.out, value);
    }

    pub(crate) fn field_u32(&mut self, name: &str, value: u32) {
        self.field_u64(name, u64::from(value));
    }

    pub(crate) fn field_bool(&mut self, name: &str, value: bool) {
        self.key(name);
        put_bool(self.out, value);
    }

    pub(crate) fn field_null(&mut self, name: &str) {
        self.key(name);
        put_null(self.out);
    }

    pub(crate) fn field_raw(&mut self, name: &str, raw: &[u8]) {
        self.key(name);
        put_raw(self.out, raw);
    }

    pub(crate) fn field_obj(&mut self, name: &str, f: impl FnOnce(&mut Obj<'_>)) {
        self.key(name);
        let mut child = Obj::open(self.out);
        f(&mut child);
        child.close();
    }

    pub(crate) fn field_arr(&mut self, name: &str, f: impl FnOnce(&mut Arr<'_>)) {
        self.key(name);
        let mut child = Arr::open(self.out);
        f(&mut child);
        child.close();
    }

    pub(crate) fn close(self) {
        self.out.push(b'}');
    }
}

/// Direct-wire JSON array writer appending straight into a caller-owned buffer.
pub(crate) struct Arr<'a> {
    out: &'a mut Vec<u8>,
    comma: bool,
}

impl<'a> Arr<'a> {
    pub(crate) fn open(out: &'a mut Vec<u8>) -> Self {
        out.push(b'[');
        Self { out, comma: false }
    }

    fn sep(&mut self) {
        if self.comma {
            self.out.push(b',');
        }
        self.comma = true;
    }

    pub(crate) fn elem_str(&mut self, value: &str) {
        self.sep();
        put_str(self.out, value);
    }

    pub(crate) fn elem_str_upper(&mut self, value: &str) {
        self.sep();
        put_str_upper(self.out, value);
    }

    pub(crate) fn elem_raw(&mut self, raw: &[u8]) {
        self.sep();
        put_raw(self.out, raw);
    }

    pub(crate) fn elem_obj(&mut self, f: impl FnOnce(&mut Obj<'_>)) {
        self.sep();
        let mut child = Obj::open(self.out);
        f(&mut child);
        child.close();
    }

    pub(crate) fn close(self) {
        self.out.push(b']');
    }
}

struct StackBuf {
    buf: [u8; 64],
    len: usize,
    overflowed: bool,
}

impl StackBuf {
    fn new() -> Self {
        Self {
            buf: [0u8; 64],
            len: 0,
            overflowed: false,
        }
    }

    fn as_str(&self) -> Option<&str> {
        (!self.overflowed)
            .then(|| std::str::from_utf8(&self.buf[..self.len]).ok())
            .flatten()
    }
}

impl std::fmt::Write for StackBuf {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        let bytes = s.as_bytes();
        if bytes.len() > self.buf.len() - self.len {
            self.overflowed = true;
            return Ok(());
        }
        self.buf[self.len..self.len + bytes.len()].copy_from_slice(bytes);
        self.len += bytes.len();
        Ok(())
    }
}

fn num_eq(left: Num<'_>, right: Num<'_>) -> bool {
    match (left, right) {
        (Num::Decimal(a), Num::Decimal(b)) => a == b,
        (Num::Unsigned(a), Num::Unsigned(b)) => a == b,
        (Num::Signed(a), Num::Signed(b)) => a == b,
        (Num::Float(a), Num::Float(b)) => a == b,
        _ => {
            let mut a = StackBuf::new();
            let mut b = StackBuf::new();
            let _ = write!(a, "{left}");
            let _ = write!(b, "{right}");
            match (a.as_str(), b.as_str()) {
                (Some(sa), Some(sb)) => sa == sb,
                _ => false,
            }
        }
    }
}

/// Structural JSON equality matching `serde_json::Value` (with `arbitrary_precision` exact
/// number spelling and last-wins object key deduplication).
pub(crate) fn lite_eq(left: &Lite<'_>, right: &Lite<'_>) -> bool {
    match (left, right) {
        (Lite::Null, Lite::Null) => true,
        (Lite::Bool(a), Lite::Bool(b)) => a == b,
        (Lite::Str(a), Lite::Str(b)) => a == b,
        (Lite::Num(a), Lite::Num(b)) => num_eq(*a, *b),
        (Lite::Arr(a), Lite::Arr(b)) => {
            a.len() == b.len() && a.iter().zip(b.iter()).all(|(x, y)| lite_eq(x, y))
        }
        (Lite::Obj(a), Lite::Obj(b)) => {
            for (i, (k, v)) in a.iter().enumerate() {
                let Some((_, rv)) = b.iter().rev().find(|(rk, _)| rk == k) else {
                    return false;
                };
                if a[i + 1..].iter().any(|(later, _)| later == k) {
                    continue;
                }
                if !lite_eq(v, rv) {
                    return false;
                }
            }
            for (k, _) in b.iter() {
                if !a.iter().any(|(lk, _)| lk == k) {
                    return false;
                }
            }
            true
        }
        _ => false,
    }
}
