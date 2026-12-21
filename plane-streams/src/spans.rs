// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! The structural JSON scanner the governed splice reads a frame's top-level members with: where each
//! member's key and value sit in the frame, without building a tree. It reads positions only; every key
//! is read as JSON by the caller. (The plugin owns this reader: a plane crate names no core crate for it.)

use std::borrow::Cow;

/// `i` moved past the JSON whitespace (space, tab, line feed, carriage return) at it.
#[must_use]
pub fn past_ws(b: &[u8], mut i: usize) -> usize {
    while matches!(b.get(i), Some(b' ' | b'\t' | b'\n' | b'\r')) {
        i += 1;
    }
    i
}

/// One past the closing quote of the JSON string whose opening quote is at `open_quote`, honouring
/// backslash escapes; `None` when the string does not close.
#[must_use]
pub fn string_end(b: &[u8], open_quote: usize) -> Option<usize> {
    if b.get(open_quote) != Some(&b'"') {
        return None;
    }
    busbar_plugin_sdk::json::past_string_body(b, open_quote + 1)
}

/// One past the JSON value that starts at `start` (whitespace before it allowed), respecting nested
/// strings, objects and arrays; `None` when it does not close.
#[must_use]
pub fn value_end(b: &[u8], start: usize) -> Option<usize> {
    let mut i = past_ws(b, start);
    match b.get(i)? {
        b'"' => string_end(b, i),
        b'{' | b'[' => {
            let mut depth = 0usize;
            while let Some(c) = b.get(i) {
                match c {
                    b'"' => i = string_end(b, i)?,
                    b'{' | b'[' => {
                        depth += 1;
                        i += 1;
                    }
                    b'}' | b']' => {
                        depth = depth.checked_sub(1)?;
                        i += 1;
                        if depth == 0 {
                            return Some(i);
                        }
                    }
                    _ => i += 1,
                }
            }
            None
        }
        _ => {
            let first = i;
            while !matches!(
                b.get(i),
                None | Some(b',' | b'}' | b']' | b' ' | b'\t' | b'\n' | b'\r')
            ) {
                i += 1;
            }
            (i > first).then_some(i)
        }
    }
}

/// One member as [`scan`] meets it: the raw key (quotes included, escapes as written) and the
/// member's positions.
#[derive(Clone, Copy, Debug)]
pub struct RawMember<'a> {
    /// The key as written, quotes included.
    pub raw_key: &'a [u8],
    /// The key's opening quote.
    pub key_start: usize,
    /// The value's first byte.
    pub value_start: usize,
    /// One past the value's last byte.
    pub value_end: usize,
}

/// Visit members of an already validated JSON object in wire order. Return the brace positions
/// so a caller scanning a complete document can check the bytes after the closing brace.
pub fn scan<'a>(
    b: &'a [u8],
    at: usize,
    mut each: impl FnMut(RawMember<'a>),
) -> Option<(usize, usize)> {
    let open = past_ws(b, at);
    if b.get(open) != Some(&b'{') {
        return None;
    }
    let mut i = past_ws(b, open + 1);
    if b.get(i) == Some(&b'}') {
        return Some((open, i));
    }
    loop {
        let key_start = i;
        let key_end = string_end(b, i)?;
        i = past_ws(b, key_end);
        if b.get(i) != Some(&b':') {
            return None;
        }
        let value_start = past_ws(b, i + 1);
        let end = value_end(b, value_start)?;
        i = past_ws(b, end);
        let comma = match b.get(i) {
            Some(b',') => Some(i),
            Some(b'}') => None,
            _ => return None,
        };
        each(RawMember {
            raw_key: b.get(key_start..key_end)?,
            key_start,
            value_start,
            value_end: end,
        });
        match comma {
            Some(c) => i = past_ws(b, c + 1),
            None => return Some((open, i)),
        }
    }
}

/// Select the same last native member as Lite without decoding unrelated response output.
pub(crate) fn last_member<'a>(object: &'a [u8], name: &str) -> Option<Option<&'a [u8]>> {
    let mut selected = None;
    scan(object, 0, |member| {
        if member.raw_key.len() <= 2 + name.len() * 6
            && text_of(member.raw_key).as_deref() == Some(name)
        {
            selected = Some(&object[member.value_start..member.value_end]);
        }
    })?;
    Some(selected)
}

const LO: u64 = 0x0101_0101_0101_0101;
const HI: u64 = 0x8080_8080_8080_8080;
const CTRL: u64 = 0x2020_2020_2020_2020;
const QUOTE: u64 = 0x2222_2222_2222_2222;
const SLASH: u64 = 0x5c5c_5c5c_5c5c_5c5c;

/// Returns `true` if any byte in `word` is non-ASCII (`>= 0x80`), a JSON control character
/// (`< 0x20`), a quote (`"`), or a backslash (`\`).
#[inline]
fn has_special_string_byte(word: u64) -> bool {
    let high = word & HI;
    let ctrl = word.wrapping_sub(CTRL) & HI;
    let q = word ^ QUOTE;
    let has_quote = q.wrapping_sub(LO) & !q & HI;
    let s = word ^ SLASH;
    let has_slash = s.wrapping_sub(LO) & !s & HI;
    (high | ctrl | has_quote | has_slash) != 0
}

#[inline]
fn trim_json_ws(mut b: &[u8]) -> &[u8] {
    while let Some(&first) = b.first() {
        if matches!(first, b' ' | b'\t' | b'\n' | b'\r') {
            b = &b[1..];
        } else {
            break;
        }
    }
    while let Some(&last) = b.last() {
        if matches!(last, b' ' | b'\t' | b'\n' | b'\r') {
            b = &b[..b.len() - 1];
        } else {
            break;
        }
    }
    b
}

/// The JSON string `raw` (quotes included), unescaped: borrowed from the frame where it holds no
/// escape; `None` when it is no JSON string.
pub(crate) fn text_of(raw: &[u8]) -> Option<Cow<'_, str>> {
    let trimmed = trim_json_ws(raw);
    if trimmed.len() < 2 || trimmed[0] != b'"' || trimmed[trimmed.len() - 1] != b'"' {
        return None;
    }
    let inner = &trimmed[1..trimmed.len() - 1];
    let mut i = 0;
    while i < inner.len() {
        while i + 8 <= inner.len() {
            let word = u64::from_ne_bytes([
                inner[i],
                inner[i + 1],
                inner[i + 2],
                inner[i + 3],
                inner[i + 4],
                inner[i + 5],
                inner[i + 6],
                inner[i + 7],
            ]);
            if has_special_string_byte(word) {
                break;
            }
            i += 8;
        }
        let Some(&byte) = inner.get(i) else {
            break;
        };
        match byte {
            b'\\' => {
                return serde_json::from_slice::<String>(trimmed)
                    .ok()
                    .map(Cow::Owned)
            }
            b'"' | 0x00..=0x1f => return None,
            _ => i += 1,
        }
    }
    std::str::from_utf8(inner).ok().map(Cow::Borrowed)
}

/// Each element of the array at `b[open]`, where it starts, handed to `f` in order until `f`
/// answers `Err(e)` (answered `Err(Some(e))`); nothing when `b[open]` is not an array, and
/// `Err(None)` when it is one that cannot be read.
pub(crate) fn each_element<E>(
    b: &[u8],
    open: usize,
    mut f: impl FnMut(usize) -> Result<(), E>,
) -> Result<(), Option<E>> {
    if b.get(open) != Some(&b'[') {
        return Ok(());
    }
    let mut i = past_ws(b, open + 1);
    if b.get(i) == Some(&b']') {
        return Ok(());
    }
    loop {
        let end = value_end(b, i).ok_or(None)?;
        f(i).map_err(Some)?;
        let next = past_ws(b, end);
        match b.get(next).ok_or(None)? {
            b',' => i = past_ws(b, next + 1),
            b']' => return Ok(()),
            _ => return Err(None),
        }
    }
}

#[inline]
fn hex_digit(byte: u8) -> Option<u16> {
    match byte {
        b'0'..=b'9' => Some(u16::from(byte - b'0')),
        b'a'..=b'f' => Some(u16::from(byte - b'a' + 10)),
        b'A'..=b'F' => Some(u16::from(byte - b'A' + 10)),
        _ => None,
    }
}

#[inline]
fn hex_quad_at(b: &[u8], at: usize) -> Option<u16> {
    let d0 = hex_digit(*b.get(at)?)?;
    let d1 = hex_digit(*b.get(at + 1)?)?;
    let d2 = hex_digit(*b.get(at + 2)?)?;
    let d3 = hex_digit(*b.get(at + 3)?)?;
    Some((d0 << 12) | (d1 << 8) | (d2 << 4) | d3)
}

#[inline]
fn utf8_char_width(first: u8) -> Option<usize> {
    match first {
        0xc2..=0xdf => Some(2),
        0xe0..=0xef => Some(3),
        0xf0..=0xf4 => Some(4),
        _ => None,
    }
}

fn valid_escape_end(b: &[u8], slash: usize) -> Option<usize> {
    match *b.get(slash + 1)? {
        b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => Some(slash + 2),
        b'u' => match hex_quad_at(b, slash + 2)? {
            0xd800..=0xdbff => {
                if b.get(slash + 6) == Some(&b'\\')
                    && b.get(slash + 7) == Some(&b'u')
                    && matches!(hex_quad_at(b, slash + 8), Some(0xdc00..=0xdfff))
                {
                    Some(slash + 12)
                } else {
                    None
                }
            }
            0xdc00..=0xdfff => None,
            _ => Some(slash + 6),
        },
        _ => None,
    }
}

/// Validates a JSON string starting at `open_quote` in a single pass, enforcing UTF-8,
/// control-character rejection, JSON escape syntax, and UTF-16 surrogate pairs.
fn valid_string_end(b: &[u8], open_quote: usize) -> Option<usize> {
    if b.get(open_quote) != Some(&b'"') {
        return None;
    }
    let mut i = open_quote + 1;
    while i < b.len() {
        while i + 8 <= b.len() {
            let word = u64::from_ne_bytes([
                b[i],
                b[i + 1],
                b[i + 2],
                b[i + 3],
                b[i + 4],
                b[i + 5],
                b[i + 6],
                b[i + 7],
            ]);
            if has_special_string_byte(word) {
                break;
            }
            i += 8;
        }
        let &byte = b.get(i)?;
        match byte {
            b'"' => return Some(i + 1),
            b'\\' => i = valid_escape_end(b, i)?,
            0x00..=0x1f => return None,
            0x20..=0x7f => i += 1,
            _ => {
                let width = utf8_char_width(byte)?;
                let end = i.checked_add(width)?;
                std::str::from_utf8(b.get(i..end)?).ok()?;
                i = end;
            }
        }
    }
    None
}

/// Validates a JSON literal (`true`, `false`, `null`) or RFC 8259 number starting at `start`.
fn valid_scalar_end(b: &[u8], start: usize) -> Option<usize> {
    match *b.get(start)? {
        b't' => (b.get(start..start + 4) == Some(b"true")).then_some(start + 4),
        b'f' => (b.get(start..start + 5) == Some(b"false")).then_some(start + 5),
        b'n' => (b.get(start..start + 4) == Some(b"null")).then_some(start + 4),
        b'-' | b'0'..=b'9' => {
            let mut i = start;
            if b.get(i) == Some(&b'-') {
                i += 1;
            }
            match *b.get(i)? {
                b'0' => i += 1,
                b'1'..=b'9' => {
                    i += 1;
                    while matches!(b.get(i), Some(b'0'..=b'9')) {
                        i += 1;
                    }
                }
                _ => return None,
            }
            if b.get(i) == Some(&b'.') {
                i += 1;
                if !matches!(b.get(i), Some(b'0'..=b'9')) {
                    return None;
                }
                i += 1;
                while matches!(b.get(i), Some(b'0'..=b'9')) {
                    i += 1;
                }
            }
            if matches!(b.get(i), Some(b'e' | b'E')) {
                i += 1;
                if matches!(b.get(i), Some(b'+' | b'-')) {
                    i += 1;
                }
                if !matches!(b.get(i), Some(b'0'..=b'9')) {
                    return None;
                }
                i += 1;
                while matches!(b.get(i), Some(b'0'..=b'9')) {
                    i += 1;
                }
            }
            Some(i)
        }
        _ => None,
    }
}

const INLINE_DEPTH_BITS: usize = 128;
const _: () = assert!(busbar_plugin_sdk::json::MAX_JSON_DEPTH <= INLINE_DEPTH_BITS);

/// Single-pass non-recursive RFC 8259 validator checking structure, UTF-8, string escapes,
/// UTF-16 surrogates, control characters, and nesting depth.
fn valid_document_with(frame: &[u8], deep_arena: Option<&bumpalo::Bump>) -> bool {
    if deep_arena.is_none() && u32::try_from(frame.len()).is_err() {
        return false;
    }
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Next {
        Value,
        FirstValue,
        Key,
        FirstKey,
        Colon,
        After,
    }
    let mut next = Next::Value;
    let mut depth = 0usize;
    let mut inline_objects = [0u64; 2];
    let mut spill_objects = deep_arena.map(bumpalo::collections::Vec::<u8>::new_in);
    let mut at = 0;
    loop {
        at = past_ws(frame, at);
        let Some(&byte) = frame.get(at) else {
            return depth == 0 && next == Next::After;
        };
        if matches!(byte, b'}' | b']') {
            let Some(parent) = depth.checked_sub(1) else {
                return false;
            };
            let object = if parent < INLINE_DEPTH_BITS {
                inline_objects[parent >> 6] & (1u64 << (parent & 63)) != 0
            } else {
                let spill_depth = parent - INLINE_DEPTH_BITS;
                let Some(spill) = spill_objects.as_ref() else {
                    return false;
                };
                spill[spill_depth >> 3] & (1u8 << (spill_depth & 7)) != 0
            };
            if object != (byte == b'}')
                || !(next == Next::After
                    || (object && next == Next::FirstKey)
                    || (!object && next == Next::FirstValue))
            {
                return false;
            }
            depth = parent;
            next = Next::After;
            at += 1;
            continue;
        }
        match next {
            Next::Value | Next::FirstValue => match byte {
                b'{' | b'[' => {
                    let is_object = byte == b'{';
                    if depth < INLINE_DEPTH_BITS {
                        if deep_arena.is_none() && depth >= busbar_plugin_sdk::json::MAX_JSON_DEPTH
                        {
                            return false;
                        }
                        let mask = 1u64 << (depth & 63);
                        if is_object {
                            inline_objects[depth >> 6] |= mask;
                        } else {
                            inline_objects[depth >> 6] &= !mask;
                        }
                    } else {
                        let Some(spill) = spill_objects.as_mut() else {
                            return false;
                        };
                        let spill_depth = depth - INLINE_DEPTH_BITS;
                        let index = spill_depth >> 3;
                        if index == spill.len() {
                            spill.push(0);
                        }
                        let mask = 1u8 << (spill_depth & 7);
                        if is_object {
                            spill[index] |= mask;
                        } else {
                            spill[index] &= !mask;
                        }
                    }
                    next = if is_object {
                        Next::FirstKey
                    } else {
                        Next::FirstValue
                    };
                    depth += 1;
                    at += 1;
                }
                b'"' => {
                    let Some(end) = valid_string_end(frame, at) else {
                        return false;
                    };
                    at = end;
                    next = Next::After;
                }
                _ => {
                    let Some(end) = valid_scalar_end(frame, at) else {
                        return false;
                    };
                    at = end;
                    next = Next::After;
                }
            },
            Next::Key | Next::FirstKey => {
                let Some(end) = valid_string_end(frame, at) else {
                    return false;
                };
                at = end;
                next = Next::Colon;
            }
            Next::Colon if byte == b':' => {
                at += 1;
                next = Next::Value;
            }
            Next::After if byte == b',' && depth > 0 => {
                let parent = depth - 1;
                let object = if parent < INLINE_DEPTH_BITS {
                    inline_objects[parent >> 6] & (1u64 << (parent & 63)) != 0
                } else {
                    let spill_depth = parent - INLINE_DEPTH_BITS;
                    let Some(spill) = spill_objects.as_ref() else {
                        return false;
                    };
                    spill[spill_depth >> 3] & (1u8 << (spill_depth & 7)) != 0
                };
                next = if object { Next::Key } else { Next::Value };
                at += 1;
            }
            _ => return false,
        }
    }
}

/// Validate a skipped-value projection in one pass, including UTF-8, escaped scalars and nesting.
pub(crate) fn valid_document(frame: &[u8]) -> bool {
    valid_document_with(frame, None)
}

/// Check opaque JSON beyond the ordinary tree-depth limit without recursion in one pass. Container
/// bits up to 128 levels live on the stack and deeper levels spill into the frame's `arena`.
pub(crate) fn valid_deep_document(frame: &[u8], arena: &bumpalo::Bump) -> bool {
    valid_document_with(frame, Some(arena))
}
