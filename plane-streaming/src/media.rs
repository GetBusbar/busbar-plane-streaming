// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! Standard base64 as the dialect wires carry audio: padded on write, lenient on read.

use base64::alphabet::STANDARD as STANDARD_ALPHABET;
use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig, STANDARD};
use base64::engine::DecodePaddingMode;
use base64::Engine as _;

/// Standard base64 (RFC 4648 section 4, with `=` padding).
#[must_use]
pub fn base64_encode(input: &[u8]) -> String {
    STANDARD.encode(input)
}

/// The decoder's reading: the standard alphabet, trailing padding already cut, and non-zero trailing
/// bits in the last symbol accepted.
const LENIENT: GeneralPurpose = GeneralPurpose::new(
    &STANDARD_ALPHABET,
    GeneralPurposeConfig::new()
        .with_decode_allow_trailing_bits(true)
        .with_decode_padding_mode(DecodePaddingMode::RequireNone),
);

/// Decode standard base64 (padding optional; whitespace ignored). `None` on any invalid byte.
#[must_use]
pub fn base64_decode(input: &str) -> Option<Vec<u8>> {
    let compact: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    let end = compact
        .iter()
        .rposition(|&b| b != b'=')
        .map_or(0, |i| i + 1);
    LENIENT.decode(&compact[..end]).ok()
}
