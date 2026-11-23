// SPDX-License-Identifier: Apache-2.0
//! Session-owned conversion between mono telephony and linear PCM chunks.

use super::event::{AudioFormat, Chunk, Payload};
use super::pcm::{pcm_to_ulaw, ulaw_to_pcm, Resampler, HZ_16K, HZ_24K, HZ_8K};
use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig, STANDARD};
use base64::{alphabet, engine::DecodePaddingMode, Engine};

pub(crate) const INPUT: AudioFormat<'static> = AudioFormat {
    encoding: "pcm_s16le",
    channels: 1,
    rate: HZ_16K,
};
const OUTPUT: AudioFormat<'static> = AudioFormat {
    rate: HZ_24K,
    ..INPUT
};
const PHONE: AudioFormat<'static> = AudioFormat {
    encoding: "g711_ulaw",
    channels: 1,
    rate: HZ_8K,
};
const DECODER: GeneralPurpose = GeneralPurpose::new(
    &alphabet::STANDARD,
    GeneralPurposeConfig::new()
        .with_decode_allow_trailing_bits(true)
        .with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

#[derive(Debug)]
pub(crate) struct Conversion {
    up: Resampler,
    down: Resampler,
    compact: Vec<u8>,
    decoded: Vec<u8>,
    converted: Vec<u8>,
    encoded: String,
}

impl Default for Conversion {
    fn default() -> Self {
        Self {
            up: Resampler::new(HZ_8K, HZ_16K).expect("supported rate pair"),
            down: Resampler::new(HZ_24K, HZ_8K).expect("supported rate pair"),
            compact: Vec::new(),
            decoded: Vec::new(),
            converted: Vec::new(),
            encoded: String::new(),
        }
    }
}

impl Conversion {
    pub(crate) fn reset_output(&mut self) {
        self.down = Resampler::new(HZ_24K, HZ_8K).expect("supported rate pair");
    }

    /// Validate a whole source chunk before advancing either filter.
    pub(crate) fn convert(&mut self, chunk: Chunk<'_>) -> Option<Chunk<'_>> {
        let Payload::Base64(data) = chunk.payload else {
            return None;
        };
        let raw = if data.bytes().any(|b| b.is_ascii_whitespace()) {
            self.compact.clear();
            self.compact
                .extend(data.bytes().filter(|b| !b.is_ascii_whitespace()));
            &self.compact[..]
        } else {
            data.as_bytes()
        };
        self.decoded.clear();
        DECODER.decode_vec(raw, &mut self.decoded).ok()?;
        self.converted.clear();
        let format = match chunk.format {
            PHONE => {
                self.converted
                    .reserve(self.up.max_out(self.decoded.len()) * 2);
                self.up
                    .process(self.decoded.iter().copied().map(ulaw_to_pcm), &mut |s| {
                        self.converted.extend_from_slice(&s.to_le_bytes())
                    });
                INPUT
            }
            OUTPUT if self.decoded.len().is_multiple_of(2) => {
                self.converted
                    .reserve(self.down.max_out(self.decoded.len() / 2));
                self.down.process(
                    self.decoded
                        .chunks_exact(2)
                        .map(|s| i16::from_le_bytes([s[0], s[1]])),
                    &mut |s| self.converted.push(pcm_to_ulaw(s)),
                );
                PHONE
            }
            _ => return None,
        };
        self.encoded.clear();
        STANDARD.encode_string(&self.converted, &mut self.encoded);
        Some(Chunk {
            format,
            payload: Payload::Base64(&self.encoded),
        })
    }
}
