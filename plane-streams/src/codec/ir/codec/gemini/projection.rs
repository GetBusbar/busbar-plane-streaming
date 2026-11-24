// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! Meter the selected fields of a valid server message that exceeds the whole-frame reader.

use super::{
    emit_boundary, emit_usage_and_tools, usage_floor, usage_from_metadata, Lite, Metered,
    Unreadable, FUNCTION_CALLS, INVALID_KIND, SERVER_FIELDS, TURN_COMPLETE,
};
use crate::codec::ir::codec::peek::MAX_LITE_NODES;
use crate::spans::{each_element, past_ws, scan, text_of};

type Field<'a> = Result<Option<&'a [u8]>, Unreadable<'static, 'static>>;

const INVALID_FIELD: Unreadable<'static, 'static> =
    Unreadable::Said("a Gemini field set to null and to a value, or read off a non-object");

/// Keep one borrowed value per group in wire order, using the same null/alias rule as
/// `proto_member`. The caller has validated the complete document, including skipped values.
fn fields<'a, const N: usize>(object: &'a [u8], groups: &[[&str; 2]; N]) -> [Field<'a>; N] {
    let mut selected: [Field<'a>; N] = [Ok(None); N];
    // These schema names are ASCII. Even a fully escaped name takes at most six bytes per letter.
    let max_key_len = groups
        .iter()
        .flatten()
        .map(|key| key.len())
        .max()
        .unwrap_or(0)
        * 6
        + 2;
    let scanned = scan(object, 0, |member| {
        if member.raw_key.len() > max_key_len {
            return;
        }
        let Some(key) = text_of(member.raw_key) else {
            return;
        };
        let Some(i) = groups
            .iter()
            .position(|names| names.contains(&key.as_ref()))
        else {
            return;
        };
        let value = &object[member.value_start..member.value_end];
        selected[i] = match selected[i] {
            Ok(Some(previous)) if previous == b"null" || value == b"null" => Err(INVALID_FIELD),
            Ok(_) => Ok(Some(value)),
            error => error,
        };
    });
    if scanned.is_none() {
        return [Err(INVALID_FIELD); N];
    }
    selected.map(|field| field.map(|value| value.filter(|v| *v != b"null")))
}

fn member<'a>(object: &'a [u8], names: [&str; 2]) -> Field<'a> {
    let [field] = fields(object, &[names]);
    field
}

/// Count array entries without decoding their argument objects. The array itself consumes one
/// node, just as it does in the whole-frame reader.
fn tool_count(calls: &[u8]) -> Result<usize, Unreadable<'static, 'static>> {
    let malformed = Unreadable::Said("Gemini functionCalls is not an array");
    if calls.first() != Some(&b'[') {
        return Err(malformed);
    }
    let mut count = 0;
    each_element(calls, 0, |at| {
        if calls.get(at) != Some(&b'{') {
            return Err(super::INVALID_TOOL_ENTRY);
        }
        count += 1;
        if count >= MAX_LITE_NODES {
            return Err(Unreadable::Said(
                "Gemini functionCalls exceeds the bounded tool count",
            ));
        }
        Ok(())
    })
    .map_err(|error| error.unwrap_or(malformed))?;
    Ok(count)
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

pub(super) fn meter(frame: &[u8], out: &mut Vec<Metered>) {
    if busbar_contract::json::parse_foreign::<serde::de::IgnoredAny>(frame).is_err()
        || !valid_strings(frame)
    {
        tracing::warn!(
            delivered = frame.len(),
            "a Gemini frame is not JSON: nothing in it is metered"
        );
        return;
    }
    if frame.get(past_ws(frame, 0)) != Some(&b'{') {
        return;
    }
    let [metadata, kinds @ ..] = fields(frame, &SERVER_FIELDS);
    let mut kind = None;
    for (names, field) in SERVER_FIELDS[1..].iter().zip(kinds) {
        match field {
            Ok(None) => {}
            Ok(Some(value)) if kind.is_none() => kind = Some((names[0], value)),
            _ => {
                out.push(Metered::Usage(usage_floor(frame.len(), INVALID_KIND)));
                return;
            }
        }
    }
    let arena = bumpalo::Bump::new();
    let metadata = metadata.and_then(|report| {
        report
            .map(|raw| {
                Lite::read_in(raw, &arena).ok_or(Unreadable::Said(
                    "Gemini usageMetadata exceeds the bounded JSON reader",
                ))
            })
            .transpose()
    });
    let usage = match &metadata {
        Ok(report) => report.as_ref().map(usage_from_metadata).transpose(),
        Err(error) => Err(*error),
    };
    let tools = match kind {
        Some(("toolCall", object)) => {
            member(object, FUNCTION_CALLS).and_then(|calls| calls.map_or(Ok(0), tool_count))
        }
        _ => Ok(0),
    };
    emit_usage_and_tools(usage, tools, frame.len(), out);
    if let Some(("serverContent", object)) = kind {
        let boundary = match member(object, TURN_COMPLETE) {
            Ok(Some(b"true")) => Some(true),
            Ok(None | Some(b"false")) => Some(false),
            _ => None,
        };
        emit_boundary(boundary, frame.len(), out);
    }
}

#[cfg(test)]
mod tests {
    use super::valid_strings;

    #[test]
    fn skipped_strings_require_valid_json_escapes_and_unicode_scalars() {
        for invalid in [
            br#""\uqqqq""#.as_slice(),
            br#""\ud800""#,
            br#""\udc00""#,
            br#""\ud800\u0041""#,
        ] {
            assert!(!valid_strings(invalid));
        }
        for valid in [
            br#""\u0041""#.as_slice(),
            br#""\ud83d\ude00""#,
            br#""\\uqqqq""#,
            br#""\"\/\b\f\n\r\t""#,
        ] {
            assert!(valid_strings(valid));
        }
    }
}
