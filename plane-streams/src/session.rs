//! Per-turn metering counters and closed-turn class totals.

use crate::codec::ir::{AudioFormat, IrDuplexUsage};
use crate::meta;

/// Per-turn counters for fields not reported by provider usage frames.
///
/// Settled on response/turn completion or shutdown (not on errors or barge-in). Carries
/// sub-millisecond remainders in [`TICKS_PER_MS`] ticks and cumulative settled seconds across
/// turns so multi-turn sessions round up once overall rather than once per turn.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TurnCounters {
    /// Milliseconds of ingress audio admitted since the turn opened.
    pub audio_ms_in: u64,
    /// Tool calls opened by upstream since the turn opened.
    pub tool_calls: u64,
    audio_ms_before: u64,
    audio_ticks_rem: u64,
    // Carried remainder at turn open; prevents an empty turn from appearing non-empty.
    audio_ticks_at_open: u64,
    audio_seconds_before: u64,
}

// LCM of every AudioFormat's bytes_per_ms (48, 32, 8) so every byte is an exact integer tick.
const TICKS_PER_MS: u64 = 96;

const _: () = {
    assert!(TICKS_PER_MS.is_multiple_of(AudioFormat::Pcm16.bytes_per_ms()));
    assert!(TICKS_PER_MS.is_multiple_of(AudioFormat::Pcm16At16k.bytes_per_ms()));
    assert!(TICKS_PER_MS.is_multiple_of(AudioFormat::G711Ulaw.bytes_per_ms()));
    assert!(TICKS_PER_MS.is_multiple_of(AudioFormat::G711Alaw.bytes_per_ms()));
};

impl TurnCounters {
    /// Counts `bytes` of admitted uplink audio under `format`, carrying sub-millisecond remainders.
    pub fn admit_audio(&mut self, format: AudioFormat, bytes: usize) {
        let ticks = (bytes as u64).saturating_mul(TICKS_PER_MS / format.bytes_per_ms());
        let total = self.audio_ticks_rem.saturating_add(ticks);
        self.audio_ms_in = self.audio_ms_in.saturating_add(total / TICKS_PER_MS);
        self.audio_ticks_rem = total % TICKS_PER_MS;
    }

    /// Adds upstream-opened tool calls for this turn.
    pub fn open_tool_calls(&mut self, count: u64) {
        self.tool_calls = self.tool_calls.saturating_add(count);
    }

    /// Returns `true` if no new audio or tool calls were recorded since turn open.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.audio_ms_in == 0
            && self.audio_ticks_rem == self.audio_ticks_at_open
            && self.tool_calls == 0
    }

    /// Returns the completed turn's counters and resets for the next turn while carrying audio position.
    pub fn close(&mut self) -> TurnCounters {
        let closed = *self;
        *self = TurnCounters {
            audio_ms_before: closed.audio_ms_before.saturating_add(closed.audio_ms_in),
            audio_ticks_rem: closed.audio_ticks_rem,
            audio_ticks_at_open: closed.audio_ticks_rem,
            audio_seconds_before: closed.cumulative_audio_seconds(),
            ..TurnCounters::default()
        };
        closed
    }

    /// Incremental `audio_seconds_in` billed by this turn (cumulative seconds delta via [`meta::audio_seconds_in`]).
    #[must_use]
    pub fn audio_seconds_in(&self) -> u64 {
        self.cumulative_audio_seconds()
            .saturating_sub(self.audio_seconds_before)
    }

    fn cumulative_audio_seconds(&self) -> u64 {
        let ms = self.audio_ms_before.saturating_add(self.audio_ms_in);

        meta::audio_seconds_in(ms).saturating_add(u64::from(
            ms.is_multiple_of(1_000) && self.audio_ticks_rem != 0,
        ))
    }
}

/// Non-zero metered class counts for a closed turn.
#[cfg(test)]
#[must_use]
pub fn class_counts(
    usage: Option<&IrDuplexUsage>,
    counters: TurnCounters,
) -> Vec<(&'static str, u64)> {
    crate::session_unit::CLASSES
        .into_iter()
        .zip(class_amounts(usage, counters))
        .filter(|(_, n)| *n != 0)
        .collect()
}

/// Counts in the one declared class order, without allocating an intermediate vector.
pub fn class_amounts(
    usage: Option<&IrDuplexUsage>,
    counters: TurnCounters,
) -> [u64; crate::session_unit::CLASSES.len()] {
    let reported = usage.copied().unwrap_or_default();
    [
        reported.audio_in,
        reported.audio_out,
        reported.text_in,
        reported.text_out,
        counters.audio_seconds_in(),
        counters.tool_calls,
        reported.image_in,
        reported.video_in,
        reported.tool_use_prompt,
        reported.unitemized,
    ]
}

#[cfg(test)]
#[path = "tests/session_tests.rs"]
mod tests;
