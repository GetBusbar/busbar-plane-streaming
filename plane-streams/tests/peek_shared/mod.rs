// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! The reader's shared helpers, checked in every test crate that compiles the reader from its source path.

use bumpalo::Bump;

/// A frame's parse arena is kept for the next frame only while it is small; a large one is dropped.
#[test]
fn a_large_frame_arena_is_not_kept_for_the_next_frame() {
    let mut arena = Bump::new();
    arena.alloc_slice_fill_copy(64 * 1024, 0_u8);
    crate::peek::reset_frame_arena(&mut arena);
    assert!(arena.allocated_bytes_including_metadata() <= crate::peek::MAX_RETAINED_ARENA_BYTES);
}

/// A known lowerCamelCase field matches itself and its snake_case ProtoJSON spelling, nothing else.
#[test]
fn a_proto_field_matches_either_spelling() {
    assert!(crate::peek::proto_field_matches(
        "turnComplete",
        "turnComplete"
    ));
    assert!(crate::peek::proto_field_matches(
        "turn_complete",
        "turnComplete"
    ));
    assert!(!crate::peek::proto_field_matches(
        "turn_completed",
        "turnComplete"
    ));
    assert!(!crate::peek::proto_field_matches(
        "turncomplete",
        "turnComplete"
    ));
}

/// Counting a base64 payload's length is one counted walk.
#[test]
fn a_base64_length_is_one_counted_walk() {
    let before = crate::counts::get(&crate::counts::BASE64_LENS);
    assert_eq!(crate::peek::base64_len("AQID"), Some(3));
    assert_eq!(crate::counts::get(&crate::counts::BASE64_LENS) - before, 1);
}
