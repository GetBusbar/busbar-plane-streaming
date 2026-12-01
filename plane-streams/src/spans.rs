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

/// The JSON string `raw` (quotes included), unescaped: borrowed from the frame where it holds no
/// escape; `None` when it is no JSON string.
pub(crate) fn text_of(raw: &[u8]) -> Option<Cow<'_, str>> {
    match serde_json::from_slice::<&str>(raw) {
        Ok(text) => Some(Cow::Borrowed(text)),
        Err(_) => serde_json::from_slice::<String>(raw).ok().map(Cow::Owned),
    }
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

fn hex_quad(bytes: &mut impl Iterator<Item = u8>) -> Option<u16> {
    let mut value = 0u16;
    for _ in 0..4 {
        let digit = char::from(bytes.next()?).to_digit(16)?;
        value = (value << 4) | digit as u16;
    }
    Some(value)
}

/// The host's skipped-value reader checks raw UTF-8 and structure. Validate the
/// contents of skipped strings without allocating a decoded copy of opaque data.
fn valid_strings(frame: &[u8]) -> bool {
    let mut bytes = frame.iter().copied();
    let mut quoted = false;
    while let Some(byte) = bytes.next() {
        match byte {
            b'"' => quoted = !quoted,
            b'\\' if quoted => match bytes.next() {
                Some(b'u') => match hex_quad(&mut bytes) {
                    Some(0xd800..=0xdbff) => {
                        if bytes.next() != Some(b'\\')
                            || bytes.next() != Some(b'u')
                            || !matches!(hex_quad(&mut bytes), Some(0xdc00..=0xdfff))
                        {
                            return false;
                        }
                    }
                    Some(0xdc00..=0xdfff) | None => return false,
                    Some(_) => {}
                },
                Some(b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't') => {}
                _ => return false,
            },
            0..=31 if quoted => return false,
            _ => {}
        }
    }
    !quoted
}

/// Validate a skipped-value projection, including UTF-8, escaped scalars and nesting.
pub(crate) fn valid_document(frame: &[u8]) -> bool {
    busbar_plugin_sdk::json::parse_foreign::<serde::de::IgnoredAny>(frame).is_ok()
        && valid_strings(frame)
}

/// Check opaque JSON beyond the ordinary tree-depth limit without recursion. A bit per open
/// container records whether its closer must be a brace; the bits live in the frame's `arena`, the
/// op's scratch, like every other tree read of the frame. The normal parser checks each scalar.
pub(crate) fn valid_deep_document(frame: &[u8], arena: &bumpalo::Bump) -> bool {
    if std::str::from_utf8(frame).is_err() || !valid_strings(frame) {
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
    let mut objects = bumpalo::collections::Vec::<u8>::new_in(arena);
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
            let object = objects[parent / 8] & (1 << (parent % 8)) != 0;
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
                    let index = depth / 8;
                    if index == objects.len() {
                        objects.push(0);
                    }
                    let mask = 1u8 << (depth % 8);
                    if byte == b'{' {
                        objects[index] |= mask;
                        next = Next::FirstKey;
                    } else {
                        objects[index] &= !mask;
                        next = Next::FirstValue;
                    }
                    depth += 1;
                    at += 1;
                }
                b'"' => {
                    let Some(end) = string_end(frame, at) else {
                        return false;
                    };
                    at = end;
                    next = Next::After;
                }
                _ => {
                    let Some(end) = value_end(frame, at) else {
                        return false;
                    };
                    // Pass only a scalar to the parser so it never allocates a nesting stack.
                    if serde_json::from_slice::<serde::de::IgnoredAny>(&frame[at..end]).is_err() {
                        return false;
                    }
                    at = end;
                    next = Next::After;
                }
            },
            Next::Key | Next::FirstKey => {
                let Some(end) = string_end(frame, at) else {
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
                next = if objects[parent / 8] & (1 << (parent % 8)) != 0 {
                    Next::Key
                } else {
                    Next::Value
                };
                at += 1;
            }
            _ => return false,
        }
    }
}
