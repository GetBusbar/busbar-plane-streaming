// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! Gemini's native token counts and their shared live and staged billing projection.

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

    fn including_cache(self, cache: Self) -> Self {
        let audio = self.audio.max(cache.audio);
        let image = self.image.max(cache.image);
        let video = self.video.max(cache.video);
        let text = self.text.max(cache.text);
        Self {
            audio,
            image,
            video,
            text,
            // A row without an identified modality may overlap any cached modality.
            total: self
                .total
                .max(cache.total)
                .max(audio + image + video + text),
        }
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
    pub(crate) tool_count: u64,
    pub(crate) response: Split,
    pub(crate) thoughts: u64,
}

impl UsageMetadata {
    pub(crate) fn tool_tokens(&self) -> u64 {
        self.tool_count.max(self.tool.total)
    }

    pub(crate) fn classes(&self) -> IrDuplexUsage {
        let prompt = self.prompt.including_cache(self.cache);
        let cached = self.cached_count.unwrap_or_default().max(self.cache.total);
        let mut input = self
            .prompt_count
            .unwrap_or_default()
            .max(prompt.total)
            .max(cached)
            .saturating_add(self.tool_tokens());
        let mut output = self
            .response_count
            .unwrap_or_default()
            .max(self.response.total)
            .saturating_add(self.thoughts);
        let remainder = self
            .total_count
            .unwrap_or_default()
            .saturating_sub(input.saturating_add(output));
        // A prompt scalar fixes the input side when only the response scalar is missing.
        // Otherwise retain the established input fallback for an unattributed remainder.
        if self.prompt_count.is_some() && self.response_count.is_none() {
            output = output.saturating_add(remainder);
        } else {
            input = input.saturating_add(remainder);
        }
        let audio_in = prompt.audio + self.tool.audio;
        let image_in = prompt.image + self.tool.image;
        let video_in = prompt.video + self.tool.video;
        IrDuplexUsage {
            audio_in,
            image_in,
            video_in,
            text_in: input - audio_in - image_in - video_in,
            audio_out: self.response.audio,
            text_out: output - self.response.audio,
            cached,
            floor: false,
        }
    }
}
