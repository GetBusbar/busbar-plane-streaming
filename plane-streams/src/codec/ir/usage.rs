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
    /// Image input tokens consumed this turn (OpenAI `input_token_details.image_tokens`, Gemini's
    /// IMAGE modality entries): a class of their own, priced on their own.
    pub image_in: u64,
    /// Video input tokens consumed this turn (Gemini's VIDEO modality entries): a class of their
    /// own, priced on their own.
    pub video_in: u64,
    /// Cached input attribution; already included in input classes and not billed separately.
    pub cached: u64,
    /// Server-side tool-use prompt tokens (Gemini's `toolUsePromptTokenCount`): a count of its own
    /// beside the prompt, never input; the price-optional class `tool_use_prompt_tokens` (A33A-S).
    pub tool_use_prompt: u64,
    /// The part of a provider's stated total its itemized counts do not reach: counted, never
    /// attributed to input or output; the price-required class `unitemized_tokens` (A33A-S).
    pub unitemized: u64,
}

impl IrDuplexUsage {
    /// Two reports of one turn as one (INTERFACE-MOVE row 16, NEVER-LOWER): per count, the larger.
    /// An open turn's report is stated as it arrives, so a later report of the same turn that counts
    /// less in a class never lowers what the session already stated for it.
    #[must_use]
    pub fn at_least(self, later: Self) -> Self {
        Self {
            audio_in: self.audio_in.max(later.audio_in),
            audio_out: self.audio_out.max(later.audio_out),
            text_in: self.text_in.max(later.text_in),
            text_out: self.text_out.max(later.text_out),
            image_in: self.image_in.max(later.image_in),
            video_in: self.video_in.max(later.video_in),
            cached: self.cached.max(later.cached),
            tool_use_prompt: self.tool_use_prompt.max(later.tool_use_prompt),
            unitemized: self.unitemized.max(later.unitemized),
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

/// Nonnegative ProtoJSON int32 count, widened only after checking the wire field.
#[must_use]
pub fn read_gemini_count(v: &crate::codec::ir::codec::peek::Lite<'_>) -> Option<u64> {
    use crate::codec::ir::codec::peek::{decimal::Decimal, Lite};
    let n = match v {
        Lite::Str(text) => text
            .parse()
            .ok()
            .or_else(|| Decimal::parse(text)?.as_u64())?,
        _ => read_count_u64(v)?,
    };
    i32::try_from(n).is_ok().then_some(n)
}
