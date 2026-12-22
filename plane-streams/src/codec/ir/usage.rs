// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! Usage extraction.

/// Provider token counts for one duplex turn. [`crate::session::class_amounts`] maps these
/// counts to the plane's declared billing classes. Cached tokens are part of the input count.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IrDuplexUsage {
    /// Audio input tokens consumed this turn.
    pub audio_in: u64,
    /// Audio output tokens produced this turn.
    pub audio_out: u64,
    /// Text input tokens consumed this turn.
    pub text_in: u64,
    /// Text output tokens produced this turn.
    pub text_out: u64,
    /// Image input tokens consumed this turn (billed as their own class).
    pub image_in: u64,
    /// Video input tokens consumed this turn (billed as their own class).
    pub video_in: u64,
    /// Cached input attribution; already included in input classes and not billed separately.
    pub cached: u64,
    /// Server-side tool-use prompt tokens (`tool_use_prompt_tokens`, separate from prompt input).
    pub tool_use_prompt: u64,
    /// Remainder of a provider's stated total beyond itemized counts (`unitemized_tokens`).
    pub unitemized: u64,
}

impl IrDuplexUsage {
    fn itemized_total(self) -> u128 {
        u128::from(self.audio_in)
            + u128::from(self.audio_out)
            + u128::from(self.text_in)
            + u128::from(self.text_out)
            + u128::from(self.image_in)
            + u128::from(self.video_in)
            + u128::from(self.tool_use_prompt)
    }

    /// Element-wise maximum of itemized counts across two reports for the same turn,
    /// reconciling the unitemized remainder against the cumulative total so reclassified
    /// tokens are never billed twice while neither itemized counts nor total decrease.
    #[must_use]
    pub fn at_least(self, later: Self) -> Self {
        let audio_in = self.audio_in.max(later.audio_in);
        let audio_out = self.audio_out.max(later.audio_out);
        let text_in = self.text_in.max(later.text_in);
        let text_out = self.text_out.max(later.text_out);
        let image_in = self.image_in.max(later.image_in);
        let video_in = self.video_in.max(later.video_in);
        let cached = self.cached.max(later.cached);
        let tool_use_prompt = self.tool_use_prompt.max(later.tool_use_prompt);
        let min_total = self
            .itemized_total()
            .saturating_add(u128::from(self.unitemized))
            .max(
                later
                    .itemized_total()
                    .saturating_add(u128::from(later.unitemized)),
            );
        let merged_itemized = u128::from(audio_in)
            + u128::from(audio_out)
            + u128::from(text_in)
            + u128::from(text_out)
            + u128::from(image_in)
            + u128::from(video_in)
            + u128::from(tool_use_prompt);
        let unitemized =
            u64::try_from(min_total.saturating_sub(merged_itemized)).unwrap_or(u64::MAX);
        Self {
            audio_in,
            audio_out,
            text_in,
            text_out,
            image_in,
            video_in,
            cached,
            tool_use_prompt,
            unitemized,
        }
    }
}

/// Read an exact nonnegative count. Integer tokens span all of u64. Counts in decimal
/// or exponent notation must be integral and below 2^53.
#[must_use]
pub fn read_count_u64(v: &crate::codec::ir::codec::peek::Lite<'_>) -> Option<u64> {
    use crate::codec::ir::codec::peek::{decimal::Decimal, Lite, Num};

    const FLOAT_LIMIT: u64 = 1 << 53;
    match v {
        Lite::Num(Num::Unsigned(n)) => Some(*n),
        Lite::Num(Num::Signed(n)) => u64::try_from(*n).ok(),
        Lite::Num(Num::Float(n)) => {
            ((0.0..FLOAT_LIMIT as f64).contains(n) && n.fract() == 0.0).then_some(*n as u64)
        }
        Lite::Num(Num::Decimal(raw)) => {
            let value = Decimal::parse(raw)?.as_u64()?;
            (value < FLOAT_LIMIT || !raw.contains(['.', 'e', 'E'])).then_some(value)
        }
        _ => None,
    }
}

/// Parses a nonnegative Gemini int32 token count; quoted numbers are rejected as unreadable.
#[must_use]
pub fn read_gemini_count(v: &crate::codec::ir::codec::peek::Lite<'_>) -> Option<u64> {
    let n = read_count_u64(v)?;
    i32::try_from(n).is_ok().then_some(n)
}
