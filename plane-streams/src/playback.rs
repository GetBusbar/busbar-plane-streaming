// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! Carrier playback measured by the marks echoed before a clear. Provider items can interleave.

use std::collections::BTreeMap;
use std::fmt;

use foldhash::HashMap;

use crate::codec::ir::media::AudioFormat;

/// Bound both the per-call ledger and the number and size of truncate requests on one clear.
pub(crate) const MAX_ITEMS: usize = 32;
/// Shared budget for all stored provider identifiers and their portion of a truncate batch.
pub(crate) const MAX_ID_BYTES: usize = 8 * 1024;
/// A retired identifier buffer is kept for reuse only up to this capacity, so the spare buffers
/// together stay within twice the identifier budget.
const SPARE_ID_BYTES: usize = MAX_ID_BYTES / MAX_ITEMS;

/// A further named delta could not be tracked. The call ends before relaying it.
#[derive(Debug)]
pub struct PlaybackLimit;

/// Named items with unfinished generation, unresolved marks or an outstanding truncate.
#[derive(Debug, Default)]
pub struct Playback {
    /// The ledger, in slot order: a retired item's slot takes the last item.
    items: Vec<Item>,
    /// Each tracked item's provider id -> its slot: a delta or a completion finds its item by key.
    by_id: HashMap<String, usize>,
    /// Each tracked item's serial -> its slot: an echo finds its item by key, and the last entry is
    /// the newest item, the checkpoint's.
    by_serial: BTreeMap<u64, usize>,
    /// Retired identifier buffers, reused by later admissions: a steady call allocates none.
    spare: Vec<String>,
    /// Never reuse mark names, even when an item's slot is reused.
    serial: u64,
}

#[derive(Debug, Default)]
struct Item {
    id: String,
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
    /// The slot of the item named `id`. Identifiers are unique: an item is admitted only when no
    /// tracked item has its id.
    fn slot(&self, id: &str) -> Option<usize> {
        self.by_id.get(id).copied()
    }

    /// A buffer holding `id`: a retired one reused, or a new one.
    fn id_buffer(&mut self, id: &str) -> String {
        let mut buffer = self.spare.pop().unwrap_or_default();
        buffer.push_str(id);
        buffer
    }

    /// Keep a retired identifier buffer for reuse, unless it is oversized or enough are kept.
    fn keep_spare(&mut self, mut buffer: String) {
        if buffer.capacity() <= SPARE_ID_BYTES && self.spare.len() < 2 * MAX_ITEMS {
            buffer.clear();
            self.spare.push(buffer);
        }
    }

    /// Drop the item in `slot`. The last item takes its slot, and that item's keys follow it.
    fn retire(&mut self, slot: usize) {
        let item = self.items.swap_remove(slot);
        if let Some((key, _)) = self.by_id.remove_entry(item.id.as_str()) {
            self.keep_spare(key);
        }
        self.by_serial.remove(&item.serial);
        if let Some(moved) = self.items.get(slot) {
            if let Some(entry) = self.by_id.get_mut(moved.id.as_str()) {
                *entry = slot;
            }
            if let Some(entry) = self.by_serial.get_mut(&moved.serial) {
                *entry = slot;
            }
        }
        self.keep_spare(item.id);
    }

    /// Retire settled identities and admit the new one within the shared byte and entry limits.
    fn start(&mut self, id: &str) -> Result<&mut Item, PlaybackLimit> {
        if id.len() > MAX_ID_BYTES {
            return Err(PlaybackLimit);
        }
        let mut bytes = id.len();
        let mut index = 0;
        while let Some(item) = self.items.get(index) {
            if item.reusable() {
                self.retire(index);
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
        let key = self.id_buffer(id);
        self.by_id.insert(key, index);
        self.by_serial.insert(self.serial, index);
        let id = self.id_buffer(id);
        self.items.push(Item {
            id,
            serial: self.serial,
            ..Item::default()
        });
        Ok(&mut self.items[index])
    }

    /// Register an assistant message before its first audio, so a clear can interrupt it.
    pub(crate) fn announced(&mut self, id: &str) -> Result<(), PlaybackLimit> {
        if self.slot(id).is_none() {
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
        let item = match self.slot(id) {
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
        self.by_serial.last_key_value().map_or_else(
            || Mark {
                item: 0,
                position: Position::default(),
            },
            |(_, &index)| {
                let item = &self.items[index];
                Mark {
                    item: item.serial,
                    position: item.sent,
                }
            },
        )
    }

    /// Media without provider item ids still gets a distinct mark after every frame. After a
    /// clear the anonymous item starts a new sequence, so its discarded echoes are stale.
    pub fn relay_unnamed(&mut self, bytes: usize) -> Result<Option<Mark>, PlaybackLimit> {
        if let Some(index) = self.slot("") {
            if !matches!(self.items[index].state, PlaybackState::Playing) {
                self.retire(index);
            }
        }
        self.relay("", bytes, true)
    }

    /// Finish the first content part and release a deferred truncate once.
    pub fn audio_done(&mut self, id: &str, format: AudioFormat) -> Option<Cut<'_>> {
        let index = self.slot(id)?;
        let item = &mut self.items[index];
        item.audio_done = true;
        if matches!(item.state, PlaybackState::Withheld) {
            item.state = PlaybackState::Settled;
            return Some(item.cut(format));
        }
        None
    }

    /// The output item stopped streaming. Its queued marks can still be echoed or cleared.
    pub fn item_done(&mut self, id: &str) {
        if let Some(index) = self.slot(id) {
            self.items[index].finished = true;
        }
    }

    /// An echoed mark after a clear may describe discarded audio.
    pub fn echoed(&mut self, mark: Mark) {
        let Some(&index) = self.by_serial.get(&mark.item) else {
            return;
        };
        let item = &mut self.items[index];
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

#[cfg(test)]
mod tests {
    use super::{Playback, MAX_ITEMS};
    use crate::codec::ir::media::AudioFormat;

    /// The keyed lookups follow an item moved into a retired item's slot: its deltas, echo,
    /// completion and cut still reach it, and the checkpoint still names the newest item.
    #[test]
    fn keys_follow_an_item_moved_into_a_retired_slot() {
        let mut playback = Playback::default();
        let first = playback.relay("first", 48, true).unwrap().unwrap();
        playback.relay("second", 48, true).unwrap();
        let third = playback.relay("third", 48, true).unwrap().unwrap();
        // `first` finishes and is fully heard, so the next admission retires it and `third`
        // moves into its slot.
        playback.item_done("first");
        playback.echoed(first);
        let fourth = playback.relay("fourth", 48, true).unwrap().unwrap();
        assert_eq!(playback.items.len(), 3);
        assert_eq!(playback.items[0].id, "third");
        assert_eq!(playback.checkpoint(), fourth);
        assert_eq!(playback.slot("first"), None);
        // `third` is found by id and by serial in its new slot.
        let more = playback.relay("third", 48, true).unwrap().unwrap();
        assert_eq!(more.to_string(), format!("{}:96", third.item));
        playback.echoed(third);
        let mut cuts = Vec::new();
        playback.barge_in(AudioFormat::Pcm16, |cut| {
            cuts.push((String::from(cut.item_id), cut.audio_end_ms));
        });
        assert_eq!(
            cuts,
            [
                (String::from("third"), 1),
                (String::from("second"), 0),
                (String::from("fourth"), 0),
            ]
        );
        assert!(playback.audio_done("third", AudioFormat::Pcm16).is_none());
        // The retired identifier's buffers are reused, never more than the bound.
        assert!(playback.spare.len() <= 2 * MAX_ITEMS);
    }
}
