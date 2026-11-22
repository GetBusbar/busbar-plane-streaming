// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! The G.711 vectors are derived here from the structure of ITU-T G.711 Tables 1a and 2a (segment
//! end points and steps), independently of the encoder's bit tricks; the resampler thresholds are
//! derived from the filter requirement in `pcm.rs` (`STOPBAND_DB`, `PASS_FRACTION`,
//! `STOP_FRACTION`), not picked.

use super::*;
use std::f64::consts::PI;

/// µ-law reconstruction value of `code` from G.711 Table 2a's structure, 16-bit scale: segment `e`
/// starts at `2^(e+5) - 33` (14-bit units), holds 16 steps of `2^(e+1)`, and decodes to the step's
/// midpoint; the 16-bit scale is x4. The character is sent with every bit inverted; bit 7 of the
/// inverted character set means negative.
fn g711_ulaw(code: u8) -> i16 {
    let u = !code;
    let e = i32::from((u >> 4) & 7);
    let m = i32::from(u & 0x0F);
    let magnitude = 4 * ((1 << (e + 5)) - 33 + (1 << (e + 1)) * m + (1 << e));
    let value = if u & 0x80 != 0 { -magnitude } else { magnitude };
    i16::try_from(value).expect("µ-law reconstruction values fit PCM16")
}

/// A-law reconstruction value of `code` from G.711 Table 1a's structure, 16-bit scale: segment 0
/// covers [0, 32) in steps of 2, segment `e >= 1` covers `[2^(e+4), 2^(e+5))` in steps of `2^e`
/// (12-bit magnitude units), each decoding to its step's midpoint; the 16-bit scale is x8. The
/// even bits are inverted on the line; bit 7 of the restored character set means positive.
fn g711_alaw(code: u8) -> i16 {
    let a = code ^ 0x55;
    let e = i32::from((a >> 4) & 7);
    let m = i32::from(a & 0x0F);
    let magnitude = if e == 0 {
        8 * (2 * m + 1)
    } else {
        8 * ((1 << (e + 4)) + (1 << e) * m + (1 << (e - 1)))
    };
    let value = if a & 0x80 != 0 { magnitude } else { -magnitude };
    i16::try_from(value).expect("A-law reconstruction values fit PCM16")
}

#[test]
fn g711_decode_tables_match_the_g711_reconstruction_values() {
    for code in 0..=255u8 {
        assert_eq!(ulaw_to_pcm(code), g711_ulaw(code), "µ-law {code:#04x}");
        assert_eq!(alaw_to_pcm(code), g711_alaw(code), "A-law {code:#04x}");
    }
    // The end points G.711 prints: µ-law ±8031 (Table 2a, 14-bit) and A-law ±4032 and ±1
    // (Table 1a, 13-bit), on the 16-bit scale.
    assert_eq!(ulaw_to_pcm(0x80), 8031 * 4);
    assert_eq!(ulaw_to_pcm(0x00), -8031 * 4);
    assert_eq!(ulaw_to_pcm(0xFF), 0);
    assert_eq!(ulaw_to_pcm(0x7F), 0);
    assert_eq!(alaw_to_pcm(0xAA), 4032 * 8);
    assert_eq!(alaw_to_pcm(0x2A), -4032 * 8);
    assert_eq!(alaw_to_pcm(0xD5), 8);
    assert_eq!(alaw_to_pcm(0x55), -8);
}

#[test]
fn g711_characters_round_trip_through_pcm16() {
    for code in 0..=255u8 {
        // µ-law has two zeros; the encoder writes the positive one.
        let ulaw = if code == 0x7F { 0xFF } else { code };
        assert_eq!(pcm_to_ulaw(ulaw_to_pcm(code)), ulaw, "µ-law {code:#04x}");
        assert_eq!(pcm_to_alaw(alaw_to_pcm(code)), code, "A-law {code:#04x}");
    }
}

#[test]
fn g711_encoding_lands_every_pcm16_sample_within_half_a_step() {
    for sample in i16::MIN..=i16::MAX {
        let x = i32::from(sample);

        let code = pcm_to_ulaw(sample);
        let e = i32::from(((!code) >> 4) & 7);
        let error = (x - i32::from(ulaw_to_pcm(code))).abs();
        if x.abs() <= ULAW_CLIP {
            assert!(error <= 1 << (e + 2), "µ-law {sample}: error {error}");
        } else {
            assert_eq!(
                code & 0x7F,
                0,
                "µ-law {sample} overloads to the end character"
            );
        }

        let code = pcm_to_alaw(sample);
        let e = i32::from(((code ^ 0x55) >> 4) & 7);
        let half_step = if e < 2 { 8 } else { 1 << (e + 2) };
        let error = (x - i32::from(alaw_to_pcm(code))).abs();
        assert!(error <= half_step, "A-law {sample}: error {error}");
    }
}

#[test]
fn g711_encoding_is_monotonic() {
    let mut last = (i16::MIN, i16::MIN);
    for sample in i16::MIN..=i16::MAX {
        let now = (
            ulaw_to_pcm(pcm_to_ulaw(sample)),
            alaw_to_pcm(pcm_to_alaw(sample)),
        );
        assert!(now.0 >= last.0 && now.1 >= last.1, "{sample}");
        last = now;
    }
}

// ---- resamplers -------------------------------------------------------------------------------

/// The test tone's amplitude: half of full scale, so the passband ripple cannot clip it.
const AMP: f64 = 16384.0;

/// The least SNR (and alias or image rejection) the requirement admits for a tone of amplitude
/// `AMP`, in dB. Noise: one PCM16 rounding on the way in and one on the way out (`1/12` LSB² each,
/// an upper bound for the filtered input share), plus the signal times the design's ripple or
/// stopband gain (`10^(-STOPBAND_DB/10)` in power). Kaiser's formulas are estimates (Kaiser 1974),
/// so the noise power is allowed to be twice that (3 dB).
fn bound_db() -> f64 {
    let signal = AMP * AMP / 2.0;
    let noise = 2.0 / 12.0 + signal * 10f64.powf(-STOPBAND_DB / 10.0);
    10.0 * (signal / noise).log10() - 10.0 * 2f64.log10()
}

fn tone(rate: u32, freq: f64, n: usize) -> Vec<i16> {
    (0..n)
        .map(|k| {
            let t = k as f64 / f64::from(rate);
            (AMP * (2.0 * PI * freq * t).sin()).round() as i16
        })
        .collect()
}

fn resample(from: u32, to: u32, input: &[i16]) -> Vec<i16> {
    let mut resampler = Resampler::new(from, to).expect("a supported pair");
    let mut out = Vec::with_capacity(resampler.max_out(input.len()));
    resampler.process(input.iter().copied(), &mut |s| out.push(s));
    out
}

/// The first output sample whose filter window holds no sample from before the stream began.
fn settled(kernel: &Kernel) -> usize {
    (kernel.up * kernel.taps).div_ceil(kernel.down) + 1
}

#[test]
fn every_pair_keeps_passband_tones_above_the_derived_snr() {
    let bound = bound_db();
    for (from, to) in PAIRS {
        let kernel = kernel_for(from, to).expect("a supported pair");
        let fmin = lower(from, to);
        // Linear phase: the whole filter delays by (N - 1) / 2 upsampled samples.
        let delay = (kernel.up * kernel.taps - 1) as f64 / 2.0;
        for freq in [1000.0, 0.4 * fmin] {
            assert!(freq < PASS_FRACTION * fmin);
            let input = tone(from, freq, from as usize / 2);
            let out = resample(from, to, &input);
            let (mut signal, mut error) = (0.0, 0.0);
            for (n, &y) in out.iter().enumerate().skip(settled(kernel)) {
                let t_in = ((n * kernel.down) as f64 - delay) / kernel.up as f64;
                let ideal = AMP * (2.0 * PI * freq * t_in / f64::from(from)).sin();
                signal += ideal * ideal;
                error += (f64::from(y) - ideal).powi(2);
            }
            let snr = 10.0 * (signal / error).log10();
            assert!(
                snr >= bound,
                "{from} -> {to} Hz, {freq} Hz tone: SNR {snr:.1} dB < {bound:.1} dB"
            );
        }
    }
}

#[test]
fn decimation_rejects_tones_that_would_alias_into_the_passband() {
    let bound = bound_db();
    for (from, to) in PAIRS.into_iter().filter(|(from, to)| to < from) {
        let kernel = kernel_for(from, to).expect("a supported pair");
        let edge = STOP_FRACTION * lower(from, to);
        let nyquist = f64::from(from) / 2.0;
        for freq in [edge, (edge + nyquist) / 2.0] {
            let input = tone(from, freq, from as usize / 2);
            let out = resample(from, to, &input);
            let tail = &out[settled(kernel)..];
            let power = tail.iter().map(|&y| f64::from(y).powi(2)).sum::<f64>() / tail.len() as f64;
            let rejection = 10.0 * (AMP * AMP / 2.0 / power).log10();
            assert!(
                rejection >= bound,
                "{from} -> {to} Hz, {freq} Hz tone: rejection {rejection:.1} dB < {bound:.1} dB"
            );
        }
    }
}

/// A deterministic broadband test signal (a 32-bit LCG, Numerical Recipes' constants).
fn noise(n: usize) -> Vec<i16> {
    let mut state: u32 = 0x1234_5678;
    (0..n)
        .map(|_| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 16) as u16 as i16
        })
        .collect()
}

#[test]
fn a_stream_split_anywhere_resamples_to_the_same_samples() {
    let input = noise(400);
    for (from, to) in PAIRS {
        let whole = resample(from, to, &input);
        let kernel = kernel_for(from, to).expect("a supported pair");
        assert_eq!(
            whole.len(),
            (input.len() * kernel.up).div_ceil(kernel.down),
            "{from} -> {to} Hz: the output runs at exactly the target rate"
        );
        for split in 0..=input.len() {
            let mut resampler = Resampler::new(from, to).expect("a supported pair");
            let mut out = Vec::new();
            resampler.process(input[..split].iter().copied(), &mut |s| out.push(s));
            resampler.process(input[split..].iter().copied(), &mut |s| out.push(s));
            assert_eq!(out, whole, "{from} -> {to} Hz split at {split}");
        }
        // Many uneven chunks, one sample long among them.
        let mut resampler = Resampler::new(from, to).expect("a supported pair");
        let mut out = Vec::new();
        let mut rest = &input[..];
        for size in [1usize, 7, 2, 13, 1, 64, 3].into_iter().cycle() {
            if rest.is_empty() {
                break;
            }
            let (chunk, tail) = rest.split_at(size.min(rest.len()));
            resampler.process(chunk.iter().copied(), &mut |s| out.push(s));
            rest = tail;
        }
        assert_eq!(out, whole, "{from} -> {to} Hz in uneven chunks");
    }
}

#[test]
fn resampling_allocates_nothing_and_fills_a_reused_buffer() {
    // Owning no heap memory, a resampler has nothing to drop.
    assert!(!std::mem::needs_drop::<Resampler>());
    let chunk = noise(160);
    for (from, to) in PAIRS {
        let mut resampler = Resampler::new(from, to).expect("a supported pair");
        let mut out = Vec::with_capacity(resampler.max_out(chunk.len()));
        let (buffer, capacity) = (out.as_ptr(), out.capacity());
        for _ in 0..50 {
            out.clear();
            resampler.process(chunk.iter().copied(), &mut |s| out.push(s));
            assert!(out.len() <= resampler.max_out(chunk.len()));
            assert_eq!(
                (out.as_ptr(), out.capacity()),
                (buffer, capacity),
                "{from} -> {to} Hz"
            );
        }
    }
}

#[test]
fn equal_rates_pass_through_and_other_rates_are_not_resampled() {
    for rate in [HZ_8K, HZ_16K, HZ_24K] {
        assert!(Resampler::new(rate, rate).is_none());
    }
    assert!(Resampler::new(HZ_8K, 44_100).is_none());
}

#[test]
fn twilio_mulaw_reaches_gemini_and_back_through_the_resamplers() {
    // µ-law 8 kHz -> PCM16 16 kHz (Twilio to Gemini) and 24 kHz -> µ-law 8 kHz (Gemini to Twilio),
    // the decode and encode fused into the resampler's input and output with no buffer between.
    let ulaw: Vec<u8> = tone(HZ_8K, 1000.0, 800)
        .into_iter()
        .map(pcm_to_ulaw)
        .collect();
    let mut up = Resampler::new(HZ_8K, HZ_16K).expect("8 -> 16 kHz");
    let mut wide = Vec::with_capacity(up.max_out(ulaw.len()));
    up.process(ulaw.iter().map(|&c| ulaw_to_pcm(c)), &mut |s| wide.push(s));
    assert_eq!(wide.len(), 2 * ulaw.len());

    let gemini = tone(HZ_24K, 1000.0, 2400);
    let mut down = Resampler::new(HZ_24K, HZ_8K).expect("24 -> 8 kHz");
    let mut line = Vec::with_capacity(down.max_out(gemini.len()));
    down.process(gemini.iter().copied(), &mut |s| line.push(pcm_to_ulaw(s)));
    assert_eq!(line.len(), gemini.len() / 3);
}
