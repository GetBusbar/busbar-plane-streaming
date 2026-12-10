// SPDX-License-Identifier: Apache-2.0
//! Per-session readiness, capacity and conversion state shared by the two dialect ends.
use super::pcm::{self, Resampler};
use crate::codec::ir::media::AudioFormat;
use base64::{engine::general_purpose::STANDARD, Engine};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Limits {
    pub configure_secs: u32,
    pub held_audio_ms: u32,
    pub held_events: usize,
    pub held_bytes: usize,
    pub text_items: usize,
    pub text_bytes: usize,
    pub calls: usize,
    pub item_ids: usize,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            configure_secs: 5,
            held_audio_ms: 2000,
            held_events: 64,
            held_bytes: 4 * 1024 * 1024,
            text_items: 32,
            text_bytes: 64 * 1024,
            calls: 64,
            item_ids: 1024,
        }
    }
}
impl Limits {
    /// The first bound an operator set to zero, which no translated session could work under.
    #[must_use]
    pub fn zero_bound(&self) -> Option<&'static str> {
        [
            ("configure_secs", self.configure_secs == 0),
            ("held_audio_ms", self.held_audio_ms == 0),
            ("held_events", self.held_events == 0),
            ("held_bytes", self.held_bytes == 0),
            ("text_items", self.text_items == 0),
            ("text_bytes", self.text_bytes == 0),
            ("calls", self.calls == 0),
            ("item_ids", self.item_ids == 0),
        ]
        .into_iter()
        .find_map(|(key, zero)| zero.then_some(key))
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Phase {
    Opened,
    Configuring,
    Ready,
    Closing,
}

#[derive(Debug, Default)]
pub(crate) struct Queue {
    frames: VecDeque<bytes::Bytes>,
    bytes: usize,
    // Duration in 1/48,000s units, exact for each supported PCM or G.711 rate.
    ticks: u64,
}
impl Queue {
    pub fn push(
        &mut self,
        frame: &[u8],
        ticks: u64,
        count: usize,
        bytes: usize,
        duration: u64,
    ) -> bool {
        let size = self.bytes.saturating_add(frame.len());
        let time = self.ticks.saturating_add(ticks);
        if self.frames.len() >= count || size > bytes || time > duration {
            return false;
        }
        self.frames.push_back(bytes::Bytes::copy_from_slice(frame));
        self.bytes = size;
        self.ticks = time;
        true
    }
    pub fn drain(&mut self) -> impl Iterator<Item = bytes::Bytes> + '_ {
        self.bytes = 0;
        self.ticks = 0;
        self.frames.drain(..)
    }
}

/// Conversion scratch above this is released before the next frame.
pub(crate) const MAX_RETAINED_CONVERTER_BYTES: usize = 64 * 1024;

/// Free `buf` when its capacity exceeds [`MAX_RETAINED_CONVERTER_BYTES`], so one large frame does not
/// pin its peak for the session.
pub(crate) fn release_peak(buf: &mut Vec<u8>) {
    if buf.capacity() > MAX_RETAINED_CONVERTER_BYTES {
        *buf = Vec::new();
    }
}

#[derive(Debug)]
pub(crate) struct Converter {
    format: AudioFormat,
    filter: Option<Resampler>,
    compact: Vec<u8>,
    decoded: Vec<u8>,
    pcm: Vec<u8>,
    encoded: String,
}
impl Converter {
    pub fn new(format: AudioFormat, up: bool) -> Self {
        let rate = if format == AudioFormat::Pcm16 {
            pcm::HZ_24K
        } else {
            pcm::HZ_8K
        };
        Self {
            format,
            filter: if up {
                Resampler::new(rate, pcm::HZ_16K)
            } else {
                Resampler::new(pcm::HZ_24K, rate)
            },
            compact: Vec::new(),
            decoded: Vec::new(),
            pcm: Vec::new(),
            encoded: String::new(),
        }
    }
    /// A Live caller's 16 kHz PCM16 widened to the 24 kHz an OpenAI Realtime far end reads.
    pub fn widen() -> Self {
        Self {
            format: AudioFormat::Pcm16At16k,
            filter: Resampler::new(pcm::HZ_16K, pcm::HZ_24K),
            compact: Vec::new(),
            decoded: Vec::new(),
            pcm: Vec::new(),
            encoded: String::new(),
        }
    }
    pub fn reset(&mut self) {
        if let Some(filter) = &mut self.filter {
            filter.reset();
        }
    }
    pub fn convert<'a>(&'a mut self, data: &'a str, up: bool) -> Option<(&'a str, usize)> {
        self.convert_inner(data, up, false)
    }
    /// Like [`Self::convert`], accepting both standard (`+`, `/`) and URL-safe (`-`, `_`) ProtoJSON
    /// base64 alphabets and normalizing passthrough output to standard padded base64.
    pub fn convert_protojson<'a>(
        &'a mut self,
        data: &'a str,
        up: bool,
    ) -> Option<(&'a str, usize)> {
        self.convert_inner(data, up, true)
    }
    /// Validate and normalize ProtoJSON base64 (standard or URL-safe, optional padding/whitespace)
    /// to standard padded base64, returning the normalized slice and its decoded byte count.
    pub fn normalize_standard<'a>(&'a mut self, data: &'a str) -> Option<(&'a str, usize)> {
        self.release_peaks();
        let (n, needs_rewrite) = self.decode_into(data, true)?;
        if !needs_rewrite {
            return Some((data, n));
        }
        self.encoded.clear();
        STANDARD.encode_string(&self.decoded, &mut self.encoded);
        Some((&self.encoded, n))
    }
    fn release_peaks(&mut self) {
        for buf in [&mut self.compact, &mut self.decoded, &mut self.pcm] {
            release_peak(buf);
        }
        if self.encoded.capacity() > MAX_RETAINED_CONVERTER_BYTES {
            self.encoded = String::new();
        }
    }
    fn decode_into(&mut self, data: &str, allow_url_safe: bool) -> Option<(usize, bool)> {
        self.decoded.clear();
        // Carrier readers admit base64 with optional padding and spaces; ProtoJSON additionally
        // admits the URL-safe alphabet (`-`, `_`).
        const DECODER: base64::engine::GeneralPurpose = base64::engine::GeneralPurpose::new(
            &base64::alphabet::STANDARD,
            base64::engine::GeneralPurposeConfig::new()
                .with_decode_allow_trailing_bits(true)
                .with_decode_padding_mode(base64::engine::DecodePaddingMode::Indifferent),
        );
        let has_special = data
            .bytes()
            .any(|b| b.is_ascii_whitespace() || (allow_url_safe && matches!(b, b'-' | b'_')));
        let encoded = if has_special {
            self.compact.clear();
            for b in data.bytes() {
                if b.is_ascii_whitespace() {
                    continue;
                }
                self.compact.push(match b {
                    b'-' if allow_url_safe => b'+',
                    b'_' if allow_url_safe => b'/',
                    other => other,
                });
            }
            self.compact.as_slice()
        } else {
            data.as_bytes()
        };
        DECODER.decode_vec(encoded, &mut self.decoded).ok()?;
        let needs_rewrite = has_special || !data.len().is_multiple_of(4);
        Some((self.decoded.len(), needs_rewrite))
    }
    fn convert_inner<'a>(
        &'a mut self,
        data: &'a str,
        up: bool,
        allow_url_safe: bool,
    ) -> Option<(&'a str, usize)> {
        self.release_peaks();
        let (n, needs_rewrite) = self.decode_into(data, allow_url_safe)?;
        let linear = matches!(self.format, AudioFormat::Pcm16 | AudioFormat::Pcm16At16k);
        if (!up || linear) && !n.is_multiple_of(2) {
            return None;
        }
        let Some(filter) = self.filter.as_mut() else {
            if allow_url_safe && needs_rewrite {
                self.encoded.clear();
                STANDARD.encode_string(&self.decoded, &mut self.encoded);
                return Some((&self.encoded, n));
            }
            return Some((data, n));
        };
        self.pcm.clear();
        let pcm = &mut self.pcm;
        let fmt = self.format;
        let mut emit = |s: i16| {
            if up || linear {
                pcm.extend_from_slice(&s.to_le_bytes());
            } else {
                pcm.push(if fmt == AudioFormat::G711Ulaw {
                    pcm::pcm_to_ulaw(s)
                } else {
                    pcm::pcm_to_alaw(s)
                });
            }
        };
        if up && !linear {
            filter.process(
                self.decoded.iter().map(|&b| {
                    if fmt == AudioFormat::G711Ulaw {
                        pcm::ulaw_to_pcm(b)
                    } else {
                        pcm::alaw_to_pcm(b)
                    }
                }),
                &mut emit,
            );
        } else {
            filter.process(
                self.decoded
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|b| i16::from_le_bytes(*b)),
                &mut emit,
            );
        }
        self.encoded.clear();
        STANDARD.encode_string(&self.pcm, &mut self.encoded);
        Some((&self.encoded, n))
    }
}

#[cfg(test)]
#[path = "../tests/converter_retention.rs"]
mod retention_tests;
