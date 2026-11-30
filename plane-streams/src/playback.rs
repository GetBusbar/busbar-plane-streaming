// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! Carrier playback measured by the marks echoed before a clear. Provider items can interleave.

use std::fmt;

use crate::codec::ir::media::AudioFormat;

/// Bound both the per-call ledger and the number and size of truncate requests on one clear.
pub(crate) const MAX_ITEMS: usize = 32;
/// Shared budget for all stored provider identifiers and their portion of a truncate batch.
pub(crate) const MAX_ID_BYTES: usize = 8 * 1024;

/// A further named delta could not be tracked. The call ends before relaying it.
#[derive(Debug)]
pub struct PlaybackLimit;

/// Named items with unfinished generation, unresolved marks or an outstanding truncate.
#[derive(Debug, Default)]
pub struct Playback {
    items: Vec<Item>,
    /// Never reuse mark names, even when an item's slot is reused.
    serial: u64,
}

#[derive(Debug, Default)]
struct Item {
    id: Box<str>,
    serial: u64,
    sent: Position,
    heard: Position,
    /// The provider finished streaming the entire item.
    finished: bool,
    /// The provider finished streaming content part zero's audio.
    audio_done: bool,
    state: PlaybackState,
}

#[derive(Debug, Default)]
enum PlaybackState {
    #[default]
    Playing,
    /// The heard offset is frozen and all further media is suppressed.
    Interrupted,
    /// Some part-zero audio arrived after interruption. Request its cut on audio.done.
    Withheld,
    /// No further truncate is due for this item.
    Settled,
}

impl Item {
    fn reusable(&self) -> bool {
        self.finished
            && match self.state {
                PlaybackState::Playing => self.heard == self.sent,
                PlaybackState::Withheld => false,
                PlaybackState::Interrupted | PlaybackState::Settled => true,
            }
    }

    fn cut(&self, format: AudioFormat) -> Cut<'_> {
        Cut {
            item_id: &self.id,
            audio_end_ms: self.heard.part_zero / format.bytes_per_ms(),
        }
    }
}

/// Bytes of an item before a mark. Only explicit content part zero can be truncated.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Position {
    part_zero: u64,
    other: u64,
}

impl Position {
    fn includes(self, earlier: Self) -> bool {
        self.part_zero >= earlier.part_zero && self.other >= earlier.other
    }
}

/// Opaque carrier mark naming the item and its cumulative position.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mark {
    item: u64,
    position: Position,
}

impl fmt::Display for Mark {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.item, self.position.part_zero)?;
        if self.position.other != 0 {
            write!(f, ":{}", self.position.other)?;
        }
        Ok(())
    }
}

impl Mark {
    /// Parse a mark name returned by the carrier.
    #[must_use]
    pub fn read(name: &str) -> Option<Self> {
        let (item, bytes) = name.split_once(':')?;
        let (part_zero, other) = match bytes.split_once(':') {
            Some((part_zero, other)) => (part_zero, other.parse().ok()?),
            None => (bytes, 0),
        };
        Some(Self {
            item: item.parse().ok()?,
            position: Position {
                part_zero: part_zero.parse().ok()?,
                other,
            },
        })
    }
}

/// A request to truncate an item at the last confirmed mark before interruption.
#[derive(Debug, PartialEq, Eq)]
pub struct Cut<'a> {
    /// Provider identifier of the assistant message.
    pub item_id: &'a str,
    /// Milliseconds confirmed in the first content part.
    pub audio_end_ms: u64,
}

impl Playback {
    /// Retire settled identities and admit the new one within the shared byte and entry limits.
    fn start(&mut self, id: &str) -> Result<&mut Item, PlaybackLimit> {
        if id.len() > MAX_ID_BYTES {
            return Err(PlaybackLimit);
        }
        let mut bytes = id.len();
        let mut index = 0;
        while let Some(item) = self.items.get(index) {
            if item.reusable() {
                self.items.swap_remove(index);
            } else {
                bytes += item.id.len();
                index += 1;
            }
        }
        if bytes > MAX_ID_BYTES || self.items.len() >= MAX_ITEMS {
            return Err(PlaybackLimit);
        }
        self.serial = self.serial.checked_add(1).ok_or(PlaybackLimit)?;
        let index = self.items.len();
        self.items.push(Item {
            id: Box::from(id),
            serial: self.serial,
            ..Item::default()
        });
        Ok(&mut self.items[index])
    }

    /// Register an assistant message before its first audio, so a clear can interrupt it.
    pub(crate) fn announced(&mut self, id: &str) -> Result<(), PlaybackLimit> {
        if !self.items.iter().any(|item| item.id.as_ref() == id) {
            self.start(id)?;
        }
        Ok(())
    }

    /// Return the mark for relayed audio, or suppress empty and interrupted deltas.
    pub fn relay(
        &mut self,
        id: &str,
        bytes: usize,
        part_zero: bool,
    ) -> Result<Option<Mark>, PlaybackLimit> {
        if bytes == 0 {
            return Ok(None);
        }
        let item = match self.items.iter().position(|item| item.id.as_ref() == id) {
            Some(index) => &mut self.items[index],
            None => self.start(id)?,
        };
        match item.state {
            PlaybackState::Playing if !item.finished => {
                let sent = if part_zero {
                    &mut item.sent.part_zero
                } else {
                    &mut item.sent.other
                };
                *sent = sent.checked_add(bytes as u64).ok_or(PlaybackLimit)?;
                Ok(Some(Mark {
                    item: item.serial,
                    position: item.sent,
                }))
            }
            PlaybackState::Interrupted if part_zero && !item.audio_done && !item.finished => {
                item.state = PlaybackState::Withheld;
                Ok(None)
            }
            _ => Ok(None),
        }
    }

    /// A checkpoint after all audio relayed so far of the newest item. Its echo acknowledges that
    /// item's playback position; with no item yet it names none, so its echo moves nothing.
    pub(crate) fn checkpoint(&self) -> Mark {
        self.items
            .iter()
            .max_by_key(|item| item.serial)
            .map_or_else(
                || Mark {
                    item: 0,
                    position: Position::default(),
                },
                |item| Mark {
                    item: item.serial,
                    position: item.sent,
                },
            )
    }

    /// Media without provider item ids still gets a distinct mark after every frame. After a
    /// clear the anonymous item starts a new sequence, so its discarded echoes are stale.
    pub fn relay_unnamed(&mut self, bytes: usize) -> Result<Option<Mark>, PlaybackLimit> {
        if let Some(index) = self
            .items
            .iter()
            .position(|item| item.id.is_empty() && !matches!(item.state, PlaybackState::Playing))
        {
            self.items.swap_remove(index);
        }
        self.relay("", bytes, true)
    }

    /// Finish the first content part and release a deferred truncate once.
    pub fn audio_done(&mut self, id: &str, format: AudioFormat) -> Option<Cut<'_>> {
        let item = self.items.iter_mut().find(|item| item.id.as_ref() == id)?;
        item.audio_done = true;
        if matches!(item.state, PlaybackState::Withheld) {
            item.state = PlaybackState::Settled;
            return Some(item.cut(format));
        }
        None
    }

    /// The output item stopped streaming. Its queued marks can still be echoed or cleared.
    pub fn item_done(&mut self, id: &str) {
        if let Some(item) = self.items.iter_mut().find(|item| item.id.as_ref() == id) {
            item.finished = true;
        }
    }

    /// An echoed mark after a clear may describe discarded audio.
    pub fn echoed(&mut self, mark: Mark) {
        let Some(item) = self.items.iter_mut().find(|item| item.serial == mark.item) else {
            return;
        };
        if matches!(item.state, PlaybackState::Playing)
            && item.sent.includes(mark.position)
            && mark.position.includes(item.heard)
        {
            item.heard = mark.position;
        }
    }

    /// Freeze every active item and request a cut for each known unplayed part-zero tail.
    pub fn barge_in(&mut self, format: AudioFormat, mut truncate: impl FnMut(Cut<'_>)) {
        for item in &mut self.items {
            if matches!(item.state, PlaybackState::Playing) {
                if item.heard.part_zero < item.sent.part_zero {
                    item.state = PlaybackState::Settled;
                    truncate(item.cut(format));
                } else {
                    item.state = PlaybackState::Interrupted;
                }
            }
        }
    }
}
