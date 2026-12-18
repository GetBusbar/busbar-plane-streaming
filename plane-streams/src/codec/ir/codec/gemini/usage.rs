// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! Gemini's native token counts and their shared live and staged billing projection.
//!
//! Owner rule LEDGER-PLANE-DECIDES (A33A-S, as busbar-plane-llm ledgers the same `usageMetadata`):
//! every count is the one Google reported, used verbatim, never the larger of two related counts
//! and never a count Google did not state. `toolUsePromptTokenCount` is its own class
//! (`tool_use_prompt_tokens`), never input; the part of a stated `totalTokenCount` the itemized
//! counts do not reach is its own class (`unitemized_tokens`), never attributed to input or output.

use crate::codec::ir::usage::IrDuplexUsage;

/// Counts in one native modality breakdown. Unclassified tokens use the text billing class.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Split {
    /// Per modality, in [`AUDIO`], [`IMAGE`], [`VIDEO`], [`TEXT`] order: the row's count.
    rows: [u64; 4],
    /// Per modality: whether the breakdown states a row for it (a stated 0 is a row).
    stated: [bool; 4],
    pub(crate) total: u64,
    /// The rows sum past the widest count: no total stands, so the report is unread.
    overflowed: bool,
}

const AUDIO: usize = 0;
const IMAGE: usize = 1;
const VIDEO: usize = 2;
const TEXT: usize = 3;

impl Split {
    pub(crate) fn record(&mut self, modality: &str, n: u64) {
        let Some(total) = self.total.checked_add(n) else {
            self.overflowed = true;
            return;
        };
        self.total = total;
        let class = if modality.eq_ignore_ascii_case("AUDIO") {
            AUDIO
        } else if modality.eq_ignore_ascii_case("IMAGE") {
            IMAGE
        } else if modality.eq_ignore_ascii_case("VIDEO") {
            VIDEO
        } else if modality.is_empty() || modality.eq_ignore_ascii_case("MODALITY_UNSPECIFIED") {
            return;
        } else {
            TEXT
        };
        // Never past `total`, the sum of every row, which did not overflow.
        self.rows[class] += n;
        self.stated[class] = true;
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct UsageMetadata {
    pub(crate) prompt_count: Option<u64>,
    pub(crate) response_count: Option<u64>,
    pub(crate) cached_count: Option<u64>,
    pub(crate) total_count: Option<u64>,
    pub(crate) prompt: Split,
    pub(crate) cache: Split,
    pub(crate) tool: Split,
    pub(crate) tool_count: Option<u64>,
    pub(crate) response: Split,
    pub(crate) thoughts: u64,
}

impl UsageMetadata {
    /// The tool-use prompt tokens Google reported: the scalar, or its breakdown when the scalar is
    /// absent. Never the larger of the two.
    pub(crate) fn tool_tokens(&self) -> u64 {
        self.tool_count.unwrap_or(self.tool.total)
    }

    /// The report's classes, or `None` when its counts cannot stand as Google stated them (owner
    /// rule UNREADABLE USAGE: the report is unread, nothing is stated, never estimated). One rule
    /// with the OpenAI Realtime reader (A33A-R):
    /// - a cached slice with no prompt count: an input of 0 would read the absent count as fact;
    /// - cached above the prompt count, a cached row above the stated prompt row of its modality,
    ///   or cache rows above `cachedContentTokenCount`;
    /// - breakdown rows above the scalar they break down (the full row sum, text and unspecified
    ///   rows included; the response's against `responseTokenCount` alone): billing them would
    ///   exceed Google's own count, and text is never zeroed to make room;
    /// - a stated total below the itemized counts: never a saturating 0.
    pub(crate) fn classes(&self) -> Option<IrDuplexUsage> {
        // Rows that sum past the widest count state no total at all (never a wrapped one).
        if [self.prompt, self.cache, self.tool, self.response]
            .iter()
            .any(|split| split.overflowed)
        {
            return None;
        }
        // The prompt count Google reported, or its breakdown's when the scalar is absent. The cached
        // slice is attribution inside the prompt, never a prompt count of its own.
        let prompt_stated = self.prompt_count.is_some() || self.prompt.total != 0;
        let input = self.prompt_count.unwrap_or(self.prompt.total);
        let cached = self.cached_count.unwrap_or(self.cache.total);
        if cached != 0 && !prompt_stated
            || cached > input
            || self.cached_count.is_some_and(|n| self.cache.total > n)
            // c4, one rule with the OpenAI reader's `exceeds`: a breakdown's FULL row sum (text and
            // unspecified rows included) above the scalar it breaks down.
            || self.prompt_count.is_some_and(|n| self.prompt.total > n)
            || self.response_count.is_some_and(|n| self.response.total > n)
        {
            return None;
        }
        // Per modality: the prompt row where the prompt breakdown states one (a cached row above it
        // is unread), otherwise the cached row (a slice of the prompt). Text is what the prompt
        // leaves.
        let mut modal = [0u64; 4];
        for (i, row) in modal.iter_mut().enumerate() {
            *row = if self.prompt.stated[i] {
                if self.cache.stated[i] && self.cache.rows[i] > self.prompt.rows[i] {
                    return None;
                }
                self.prompt.rows[i]
            } else {
                self.cache.rows[i]
            };
        }
        let [audio_in, image_in, video_in, text] = modal;
        let text_in = if self.prompt_count.is_some() {
            let residual = modal.into_iter().try_fold(input, u64::checked_sub)?;
            text.checked_add(residual)?
        } else {
            input.checked_sub(audio_in.checked_add(image_in)?.checked_add(video_in)?)?
        };
        // The response count Google reported, or its breakdown's; its audio row is judged against
        // it alone. Google prices output "including thinking tokens", which ride beside it as text.
        let response = self.response_count.unwrap_or(self.response.total);
        let audio_out = self.response.rows[AUDIO];
        let text_out = response
            .checked_sub(audio_out)?
            .checked_add(self.thoughts)?;
        let tool_use_prompt = self.tool_tokens();
        let itemized = [audio_in, image_in, video_in, text_in, audio_out, text_out]
            .into_iter()
            .try_fold(tool_use_prompt, u64::checked_add)?;
        let unitemized = match self.total_count {
            // A stated total above the itemized counts: counted, never attributed to a direction.
            Some(total) => total.checked_sub(itemized)?,
            None => 0,
        };
        Some(IrDuplexUsage {
            audio_in,
            image_in,
            video_in,
            text_in,
            audio_out,
            text_out,
            cached,
            tool_use_prompt,
            unitemized,
        })
    }
}
