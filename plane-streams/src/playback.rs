// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! How much of the model's audio the caller heard: call state, measured by the marks a caller's
//! carrier echoes as it plays what it was sent. It holds no frame shape: the carrier's envelope
//! writes the marks it names and reads their echoes, and the far end's dialect writes the cut.

use std::fmt;

use crate::codec::ir::media::AudioFormat;

/// The model audio item last relayed toward the caller on a call, as far as the caller heard it,
/// measured by the marks the carrier echoes.
#[derive(Debug, Default)]
pub struct Playback {
    /// The item's id, as the far end named it: one buffer for the call, rewritten per item.
    item_id: String,
    /// The item's number on the call (0: no item yet): its marks name it, so an earlier item's
    /// echo is told apart.
    item: u64,
    /// The bytes of the item relayed toward the caller.
    sent: u64,
    /// The bytes of the item the carrier's newest echoed mark says it played.
    played: u64,
    /// The item was cut at a barge-in.
    cut: bool,
}

/// A mark sent after model audio: the item it follows (its number on the call) and the bytes of
/// that item sent before it. Its display is the name the carrier is sent and echoes back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mark {
    item: u64,
    sent: u64,
}

/// Between the item a mark's name numbers and the bytes of it sent before the mark.
const MARK_SEPARATOR: char = ':';

impl fmt::Display for Mark {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}{MARK_SEPARATOR}{}", self.item, self.sent)
    }
}

impl Mark {
    /// The mark a carrier echoes by the name `name`; `None` for a name this plane never writes.
    #[must_use]
    pub fn read(name: &str) -> Option<Mark> {
        let (item, sent) = name.split_once(MARK_SEPARATOR)?;
        Some(Mark {
            item: item.parse().ok()?,
            sent: sent.parse().ok()?,
        })
    }
}

/// The item a barge-in cut, and where: the far end's conversation keeps only what was heard.
#[derive(Debug, PartialEq, Eq)]
pub struct Cut<'a> {
    /// The item's id, as the far end named it.
    pub item_id: &'a str,
    /// The milliseconds of the item's audio the caller heard.
    pub audio_end_ms: u64,
}

impl Playback {
    /// A checkpoint after all audio relayed so far. Repeating the position on
    /// an item boundary has the same playback semantics as its original mark.
    pub(crate) fn checkpoint(&self) -> Mark {
        Mark {
            item: self.item,
            sent: self.sent,
        }
    }
    /// `bytes` more audio of the item `item_id` go toward the caller: the mark to send after
    /// them, or `None` where the item was cut at a barge-in, so its audio is not relayed. Another
    /// item's audio starts that item's measure from nothing.
    pub fn relay(&mut self, item_id: &str, bytes: usize) -> Option<Mark> {
        if self.item == 0 || self.item_id != item_id {
            self.item_id.clear();
            self.item_id.push_str(item_id);
            self.item += 1;
            self.sent = 0;
            self.played = 0;
            self.cut = false;
        }
        if self.cut {
            return None;
        }
        self.sent = self.sent.saturating_add(bytes as u64);
        Some(Mark {
            item: self.item,
            sent: self.sent,
        })
    }

    /// Media without provider item ids still gets a distinct mark after every
    /// frame. A clear starts a new sequence so its discarded echoes are stale.
    pub fn relay_unnamed(&mut self, bytes: usize) -> Mark {
        if self.cut {
            self.item += 1;
            self.sent = 0;
            self.played = 0;
            self.cut = false;
        }
        self.relay("", bytes).expect("the anonymous item is active")
    }

    /// The carrier played (or, at a clear, discarded) the audio sent before `mark`: where the
    /// mark follows the item still playing, that much of it was heard. An earlier item's mark,
    /// a cut item's, or one past what was sent moves nothing.
    pub fn echoed(&mut self, mark: Mark) {
        if self.item != 0 && !self.cut && mark.item == self.item && mark.sent <= self.sent {
            self.played = self.played.max(mark.sent);
        }
    }

    /// The caller started to speak over the item playing, its audio in `format`: where the caller
    /// had not yet heard all of it, it is cut at what they heard. An item is cut once; none of its
    /// later audio is relayed.
    pub fn barge_in(&mut self, format: AudioFormat) -> Option<Cut<'_>> {
        if self.item == 0 || self.cut || self.played >= self.sent {
            return None;
        }
        self.cut = true;
        Some(Cut {
            item_id: &self.item_id,
            audio_end_ms: self.played / format.bytes_per_ms(),
        })
    }
}
