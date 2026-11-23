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
    /// Whether marks measure only the content part the far end can truncate.
    truncatable_only: bool,
    state: PlaybackState,
}

#[derive(Debug, Default)]
enum PlaybackState {
    #[default]
    Playing,
    /// Barge-in froze the heard offset. No audio has been withheld from this part yet.
    WaitingForAudio(u64),
    /// Audio was withheld. Keep the offset until the provider finishes writing the part.
    WaitingForDone(u64),
    /// The item stays suppressed and owes no further truncate.
    Suppressed,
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

/// A request to truncate an item at the audio the caller heard.
#[derive(Debug, PartialEq, Eq)]
pub struct Cut<'a> {
    /// The item's id, as the far end named it.
    pub item_id: &'a str,
    /// The milliseconds of the item's audio the caller heard.
    pub audio_end_ms: u64,
}

impl Playback {
    /// Return the mark for relayed audio, or suppress a delta after barge-in.
    pub fn relay(
        &mut self,
        item_id: &str,
        bytes: usize,
        truncatable_content: bool,
    ) -> Option<Mark> {
        if self.item == 0 || self.item_id != item_id {
            self.item_id.clear();
            self.item_id.push_str(item_id);
            self.item += 1;
            self.sent = 0;
            self.played = 0;
            self.truncatable_only = true;
            self.state = PlaybackState::Playing;
        }
        match self.state {
            PlaybackState::Playing => {
                if bytes > 0 {
                    self.truncatable_only &= truncatable_content;
                }
                self.sent = self.sent.saturating_add(bytes as u64);
                Some(Mark {
                    item: self.item,
                    sent: self.sent,
                })
            }
            PlaybackState::WaitingForAudio(offset) if bytes > 0 && truncatable_content => {
                self.state = PlaybackState::WaitingForDone(offset);
                None
            }
            _ => None,
        }
    }

    /// The far end finished the truncatable content part. Request a deferred truncate
    /// once, after all of that part's audio has arrived.
    pub fn audio_done(&mut self, item_id: &str) -> Option<Cut<'_>> {
        if self.item == 0 || self.item_id != item_id {
            return None;
        }
        match self.state {
            PlaybackState::WaitingForAudio(_) => {
                self.state = PlaybackState::Suppressed;
                None
            }
            PlaybackState::WaitingForDone(audio_end_ms) => {
                self.state = PlaybackState::Suppressed;
                Some(Cut {
                    item_id: &self.item_id,
                    audio_end_ms,
                })
            }
            _ => None,
        }
    }

    /// The carrier played (or, at a clear, discarded) the audio before the mark. Only a
    /// mark for the item still playing and within the sent bytes updates the heard offset.
    pub fn echoed(&mut self, mark: Mark) {
        if self.item != 0
            && matches!(self.state, PlaybackState::Playing)
            && mark.item == self.item
            && mark.sent <= self.sent
        {
            self.played = self.played.max(mark.sent);
        }
    }

    /// A barge-in freezes the heard offset. Truncate immediately if unplayed audio is
    /// already known. A fully heard item can request a deferred truncate on completion.
    pub fn barge_in(&mut self, format: AudioFormat) -> Option<Cut<'_>> {
        if self.item == 0 || !matches!(self.state, PlaybackState::Playing) {
            return None;
        }
        let audio_end_ms = self.played / format.bytes_per_ms();
        if self.played >= self.sent {
            self.state = if self.truncatable_only {
                PlaybackState::WaitingForAudio(audio_end_ms)
            } else {
                PlaybackState::Suppressed
            };
            return None;
        }
        self.state = PlaybackState::Suppressed;
        Some(Cut {
            item_id: &self.item_id,
            audio_end_ms,
        })
    }
}
