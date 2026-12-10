// SPDX-License-Identifier: Apache-2.0
use super::*;

/// The carrier scratch a buffer may keep between frames (twilio's `MAX_RETAINED_FRAME_BYTES`).
const RETAINED: usize = 64 * 1024;

/// One large chunk does not leave its peak in the converter's buffers for the next chunks.
#[test]
fn a_converter_releases_a_large_chunks_buffers() {
    let mut converter = Converter::widen();
    let raw = vec![0u8; 1 << 20];
    // A leading space sends the chunk through the whitespace-compacting buffer too.
    let big = format!(" {}", STANDARD.encode(raw));
    assert!(converter.convert(&big, true).is_some());
    let small = STANDARD.encode([0u8; 64]);
    assert!(converter.convert(&small, true).is_some());
    for capacity in [
        converter.compact.capacity(),
        converter.decoded.capacity(),
        converter.pcm.capacity(),
        converter.encoded.capacity(),
    ] {
        assert!(capacity <= RETAINED, "{capacity}");
    }
}
