// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! Field-name spelling for ProtoJSON schemas.

/// Compare a known lowerCamelCase schema field to either ProtoJSON spelling.
/// Unknown names and arbitrary JSON values never pass through a case conversion.
pub(crate) fn proto_field_matches(wire: &str, name: &str) -> bool {
    if wire == name {
        return true;
    }
    if !wire.as_bytes().contains(&b'_') {
        return false;
    }
    let mut bytes = wire.bytes();
    name.bytes().all(|letter| {
        (!letter.is_ascii_uppercase() || bytes.next() == Some(b'_'))
            && bytes.next() == Some(letter.to_ascii_lowercase())
    }) && bytes.next().is_none()
}
