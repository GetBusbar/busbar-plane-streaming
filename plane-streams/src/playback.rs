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
    state: PlaybackState,
}

#[derive(Debug, Default)]
enum PlaybackState {
    #[default]
    Playing,
    /// The item can send no more audio to the carrier. An offset is held until the first
    /// unheard delta when the caller had heard all the audio available at barge-in.
    Suppressed(Option<u64>),
}

pub enum Relay<'a> {
    Send(Mark),
    Suppress(Option<Cut<'a>>),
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
    /// A delta either goes to the carrier with a mark or stays suppressed. The first
    /// unheard delta after a fully played barge-in also supplies a truncate.
    pub fn relay(&mut self, item_id: &str, bytes: usize) -> Relay<'_> {
        if self.item == 0 || self.item_id != item_id {
            self.item_id.clear();
            self.item_id.push_str(item_id);
            self.item += 1;
            self.sent = 0;
            self.played = 0;
            self.state = PlaybackState::Playing;
        }
        if let PlaybackState::Suppressed(pending) = &mut self.state {
            let cut = if bytes > 0 {
                pending.take().map(|audio_end_ms| Cut {
                    item_id: &self.item_id,
                    audio_end_ms,
                })
            } else {
                None
            };
            return Relay::Suppress(cut);
        }
        self.sent = self.sent.saturating_add(bytes as u64);
        Relay::Send(Mark {
            item: self.item,
            sent: self.sent,
        })
    }

    /// The carrier played (or, at a clear, discarded) the audio before the mark. Only a
    /// mark for the item still playing and within the sent bytes updates the heard offset.
    pub fn echoed(&mut self, mark: Mark) {
        if self.item != 0
            && matches!(self.state, PlaybackState::Playing)
            && mark.item == self.item
            && mark.sent <= self.sent
        {
            self.played = mark.sent;
        }
    }

    /// A barge-in freezes the heard offset. Truncate immediately if unplayed audio is
    /// already known, or hold the offset until an unheard delta arrives for the item.
    pub fn barge_in(&mut self, format: AudioFormat) -> Option<Cut<'_>> {
        if self.item == 0 || !matches!(self.state, PlaybackState::Playing) {
            return None;
        }
        let audio_end_ms = self.played / format.bytes_per_ms();
        if self.played >= self.sent {
            self.state = PlaybackState::Suppressed(Some(audio_end_ms));
            return None;
        }
        self.state = PlaybackState::Suppressed(None);
        Some(Cut {
            item_id: &self.item_id,
            audio_end_ms,
        })
    }
}
