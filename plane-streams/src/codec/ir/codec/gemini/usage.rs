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
    audio: u64,
    image: u64,
    video: u64,
    text: u64,
    pub(crate) total: u64,
}

impl Split {
    pub(crate) fn record(&mut self, modality: &str, n: u64) {
        self.total += n;
        let class = if modality.eq_ignore_ascii_case("AUDIO") {
            &mut self.audio
        } else if modality.eq_ignore_ascii_case("IMAGE") {
            &mut self.image
        } else if modality.eq_ignore_ascii_case("VIDEO") {
            &mut self.video
        } else if modality.is_empty() || modality.eq_ignore_ascii_case("MODALITY_UNSPECIFIED") {
            return;
        } else {
            &mut self.text
        };
        *class += n;
    }

    /// Whether the breakdown states a modality for any of its tokens.
    fn states_a_modality(self) -> bool {
        self.audio != 0 || self.image != 0 || self.video != 0 || self.text != 0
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
    /// rule UNREADABLE USAGE: the report is unread, nothing is stated, never estimated):
    /// - a cached slice with no prompt count: an input of 0 would read the absent count as fact;
    /// - modality rows above the scalar they break down: billing them would exceed Google's own
    ///   prompt or response count, and text is never zeroed to make room.
    pub(crate) fn classes(&self) -> Option<IrDuplexUsage> {
        // The prompt count Google reported, or its breakdown's when the scalar is absent. The cached
        // slice is attribution inside the prompt, never a prompt count of its own.
        let prompt_stated = self.prompt_count.is_some() || self.prompt.total != 0;
        let input = self.prompt_count.unwrap_or(self.prompt.total);
        let cached = self.cached_count.unwrap_or(self.cache.total);
        if cached != 0 && !prompt_stated {
            return None;
        }
        // Google prices output "including thinking tokens".
        let output = self
            .response_count
            .unwrap_or(self.response.total)
            .saturating_add(self.thoughts);
        // The prompt breakdown attributes the prompt; the cached breakdown (a slice of the prompt)
        // does only when the prompt breakdown states no modality. Text is what the prompt leaves.
        let modal = if self.prompt.states_a_modality() {
            self.prompt
        } else {
            self.cache
        };
        let (audio_in, image_in, video_in) = (modal.audio, modal.image, modal.video);
        let text_in = input.checked_sub(audio_in.checked_add(image_in)?.checked_add(video_in)?)?;
        let audio_out = self.response.audio;
        let text_out = output.checked_sub(audio_out)?;
        let tool_use_prompt = self.tool_tokens();
        let itemized = [audio_in, image_in, video_in, audio_out, tool_use_prompt]
            .into_iter()
            .fold(text_in.saturating_add(text_out), u64::saturating_add);
        Some(IrDuplexUsage {
            audio_in,
            image_in,
            video_in,
            text_in,
            audio_out,
            text_out,
            cached,
            tool_use_prompt,
            // A stated total above the itemized counts: counted, never attributed to a direction.
            unitemized: self
                .total_count
                .map_or(0, |total| total.saturating_sub(itemized)),
        })
    }
}
