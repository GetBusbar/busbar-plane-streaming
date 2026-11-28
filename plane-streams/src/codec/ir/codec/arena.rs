// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! The bump arena a frame read borrows, kept between frames at a bounded size.

use bumpalo::Bump;

/// Maximum parser backing storage kept for the next frame, including chunk metadata.
pub(crate) const MAX_RETAINED_ARENA_BYTES: usize = 4 * 1024;

/// Empty `arena` for the next frame, keeping its chunk only while it stays within
/// [`MAX_RETAINED_ARENA_BYTES`].
pub(crate) fn reset_frame_arena(arena: &mut Bump) {
    arena.reset();
    if arena.allocated_bytes_including_metadata() > MAX_RETAINED_ARENA_BYTES {
        *arena = Bump::new();
    }
}
