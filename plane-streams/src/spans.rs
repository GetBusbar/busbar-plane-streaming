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
    let mut i = open_quote + 1;
    while let Some(c) = b.get(i) {
        match c {
            b'\\' => i += 2,
            b'"' => return Some(i + 1),
            _ => i += 1,
        }
    }
    None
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

/// SCAN the object whose opening brace is the first significant byte at or after `at`, meeting each
/// member in order. Answers the positions of the opening and closing braces, or `None` when the bytes
/// are not one well-formed object.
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
