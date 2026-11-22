// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! Audio for bridged sessions (STREAMS-P3-DESIGN.md s2.7): G.711 µ-law and A-law to and from
//! PCM16, and stateful polyphase FIR resamplers between 8, 16 and 24 kHz.
//!
//! Allocation-free. The G.711 decode tables and every filter kernel are computed at compile time
//! (`const` evaluation), never built at boot. A [`Resampler`] owns no heap memory: its filter
//! history is an inline array, it carries that history and its phase across chunks (a stream split
//! anywhere resamples to the same samples), and it hands each output sample to the caller, who
//! writes it into the unit's reused buffer.
//!
//! The paths a bridge needs: Twilio to Gemini (µ-law 8 kHz to PCM16 16 kHz), Gemini to Twilio
//! (24 kHz to µ-law 8 kHz), a Gemini caller to OpenAI (16 to 24 kHz); OpenAI to a Gemini caller is
//! 24 kHz both sides and passes through (no resampler).

#[cfg(test)]
#[path = "pcm_tests.rs"]
mod tests;
