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

use std::f64::consts::PI;

// ---------------------------------------------------------------------------------------------
// G.711 (ITU-T Recommendation G.711, "Pulse code modulation (PCM) of voice frequencies").
//
// The 16-bit scaling is the one of the ITU-T G.191 Software Tools Library and of the public-domain
// Sun Microsystems g711.c: µ-law's 14-bit codec range shifted up two bits, A-law's 13-bit range
// shifted up three.
// ---------------------------------------------------------------------------------------------

/// The µ-law bias, 16-bit scale: G.711's µ-law segment end points are `2^(e+6) - 33` in 14-bit
/// units (Table 2a: 31, 95, ..., 8159), so adding 33 (x4 = 0x84 here) aligns every segment on a
/// power of two.
const ULAW_BIAS: i32 = 0x84;

/// The largest µ-law magnitude encoded without overload, 16-bit scale: G.711 Table 2a's last
/// decision value 8159 (14-bit units) x4, less one, so the biased value (32635 + 0x84 = 32767)
/// stays inside 15 bits.
const ULAW_CLIP: i32 = 32635;

/// The bits G.711 inverts on an A-law character (Table 1a note: even bits inverted).
const ALAW_INVERT: u8 = 0x55;

/// µ-law character to PCM16, the G.711 Table 2a reconstruction values (x4).
static ULAW_TO_PCM: [i16; 256] = {
    let mut table = [0i16; 256];
    let mut code = 0;
    while code < 256 {
        table[code] = ulaw_decode(code as u8);
        code += 1;
    }
    table
};

/// A-law character to PCM16, the G.711 Table 1a reconstruction values (x8).
static ALAW_TO_PCM: [i16; 256] = {
    let mut table = [0i16; 256];
    let mut code = 0;
    while code < 256 {
        table[code] = alaw_decode(code as u8);
        code += 1;
    }
    table
};

/// One µ-law character decoded (G.711 Table 2a). Builds [`ULAW_TO_PCM`] at compile time.
const fn ulaw_decode(code: u8) -> i16 {
    let u = !code;
    let exponent = ((u >> 4) & 0x07) as i32;
    let mantissa = (u & 0x0F) as i32;
    let magnitude = (((mantissa << 3) + ULAW_BIAS) << exponent) - ULAW_BIAS;
    if u & 0x80 != 0 {
        (-magnitude) as i16
    } else {
        magnitude as i16
    }
}

/// One A-law character decoded (G.711 Table 1a). Builds [`ALAW_TO_PCM`] at compile time.
const fn alaw_decode(code: u8) -> i16 {
    let a = code ^ ALAW_INVERT;
    let quant = ((a & 0x0F) as i32) << 4;
    let segment = ((a & 0x70) >> 4) as i32;
    let magnitude = match segment {
        0 => quant + 8,
        1 => quant + 0x108,
        _ => (quant + 0x108) << (segment - 1),
    };
    if a & 0x80 != 0 {
        magnitude as i16
    } else {
        (-magnitude) as i16
    }
}

/// A µ-law character as PCM16.
pub(crate) fn ulaw_to_pcm(code: u8) -> i16 {
    ULAW_TO_PCM[usize::from(code)]
}

/// An A-law character as PCM16.
pub(crate) fn alaw_to_pcm(code: u8) -> i16 {
    ALAW_TO_PCM[usize::from(code)]
}

/// A PCM16 sample as a µ-law character (G.711 Table 2a; zero is the positive zero `0xFF`). The
/// segment is the position of the biased magnitude's top bit, so no search and no table.
pub(crate) const fn pcm_to_ulaw(sample: i16) -> u8 {
    let s = sample as i32;
    let (sign, magnitude) = if s < 0 { (0x80, -s) } else { (0x00, s) };
    let clipped = if magnitude > ULAW_CLIP {
        ULAW_CLIP
    } else {
        magnitude
    };
    let biased = clipped + ULAW_BIAS;
    // `biased` is in [0x84, 0x7FFF]: its top set bit is bit 7 plus the segment.
    let exponent = 24 - (biased as u32).leading_zeros();
    let mantissa = (biased >> (exponent + 3)) & 0x0F;
    (!(sign | ((exponent as i32) << 4) | mantissa)) as u8
}

/// A PCM16 sample as an A-law character (G.711 Table 1a, on its 13-bit range). The segment is the
/// position of the magnitude's top bit (segment end points `2^(e+5)`), so no search and no table.
pub(crate) const fn pcm_to_alaw(sample: i16) -> u8 {
    let s = (sample as i32) >> 3;
    let (mask, magnitude) = if s >= 0 { (0xD5, s) } else { (0x55, -s - 1) };
    // `magnitude` is in [0, 4095]; segments 0 and 1 share the step of two.
    let segment = if magnitude < 0x20 {
        0
    } else {
        27 - (magnitude as u32).leading_zeros()
    };
    let quant = if segment < 2 {
        (magnitude >> 1) & 0x0F
    } else {
        (magnitude >> segment) & 0x0F
    };
    ((((segment as i32) << 4) | quant) ^ mask) as u8
}

// ---------------------------------------------------------------------------------------------
// Resampling.
//
// One rational resampler per rate pair: up by L, filter, down by M, run as L polyphase branches of
// one linear-phase lowpass (only the branch an output sample needs is computed). The prototype is a
// Kaiser-windowed sinc, its length and window derived from the requirement below.
// ---------------------------------------------------------------------------------------------

/// Telephony audio: Twilio Media Streams' µ-law rate.
pub(crate) const HZ_8K: u32 = 8_000;
/// Gemini Live's input rate.
pub(crate) const HZ_16K: u32 = 16_000;
/// OpenAI Realtime's PCM16 rate and Gemini Live's output rate.
pub(crate) const HZ_24K: u32 = 24_000;

/// Passband edge as a fraction of the lower of the two rates: 3400 Hz of 8000 Hz, the upper edge of
/// the 300-3400 Hz telephone channel G.711 audio is specified over (ITU-T G.712). At 16 kHz it
/// keeps 6800 Hz.
const PASS_FRACTION: f64 = 3400.0 / 8000.0;

/// Stopband edge as a fraction of the lower rate: the lowest frequency the lower rate's Nyquist
/// folds into the passband (`f -> Fmin - f` lands below `PASS_FRACTION * Fmin` exactly when
/// `f > (1 - PASS_FRACTION) * Fmin`). Everything above it is rejected, so no alias or image lands
/// in the passband. The cutoff, halfway, is `Fmin / 2`.
const STOP_FRACTION: f64 = 1.0 - PASS_FRACTION;

/// Stopband attenuation (and passband ripple, Kaiser's design ties the two), in dB: the
/// signal-to-quantisation-noise ratio of a full-scale sine in 16-bit PCM, `6.02 * 16 + 1.76`. The
/// filter leaves no alias or ripple above what the PCM16 carrier itself can represent.
const STOPBAND_DB: f64 = 6.02 * 16.0 + 1.76;

/// Every rate pair a [`Resampler`] runs.
const PAIRS: [(u32, u32); 6] = [
    (HZ_8K, HZ_16K),
    (HZ_16K, HZ_8K),
    (HZ_16K, HZ_24K),
    (HZ_24K, HZ_16K),
    (HZ_8K, HZ_24K),
    (HZ_24K, HZ_8K),
];

const fn gcd(a: u32, b: u32) -> u32 {
    let (mut a, mut b) = (a, b);
    while b != 0 {
        let rest = a % b;
        a = b;
        b = rest;
    }
    a
}

/// The upsampling factor L from `from` to `to`.
const fn up(from: u32, to: u32) -> usize {
    (to / gcd(from, to)) as usize
}

/// The downsampling factor M from `from` to `to`.
const fn down(from: u32, to: u32) -> usize {
    (from / gcd(from, to)) as usize
}

const fn lower(from: u32, to: u32) -> f64 {
    if from < to {
        from as f64
    } else {
        to as f64
    }
}

/// The smallest integer not below `x` (`x >= 0`).
const fn ceil(x: f64) -> usize {
    let t = x as usize;
    if (t as f64) < x {
        t + 1
    } else {
        t
    }
}

/// Sine for compile-time kernel design: reduced to [-π, π], then the Taylor series to x^29 (the
/// remainder is below 1e-16 there).
const fn sin(x: f64) -> f64 {
    let tau = 2.0 * PI;
    let turns = x / tau;
    let whole = if turns >= 0.0 {
        (turns + 0.5) as i64
    } else {
        (turns - 0.5) as i64
    };
    let r = x - whole as f64 * tau;
    let r2 = r * r;
    let mut term = r;
    let mut sum = r;
    let mut n = 1;
    while n < 15 {
        term = -term * r2 / ((2 * n * (2 * n + 1)) as f64);
        sum += term;
        n += 1;
    }
    sum
}

/// Square root on [0, 1] by Newton's iteration from 1 (it converges from above).
const fn sqrt_unit(y: f64) -> f64 {
    if y <= 0.0 {
        return 0.0;
    }
    let mut g = 1.0;
    let mut i = 0;
    while i < 64 {
        g = 0.5 * (g + y / g);
        i += 1;
    }
    g
}

/// The modified Bessel function of the first kind, order zero, by its power series
/// `sum ((x/2)^k / k!)^2`, summed until a term no longer moves the sum.
const fn bessel_i0(x: f64) -> f64 {
    let quarter = x * x / 4.0;
    let mut term = 1.0;
    let mut sum = 1.0;
    let mut k = 1;
    while k < 200 && term > sum * 1e-17 {
        term = term * quarter / ((k * k) as f64);
        sum += term;
        k += 1;
    }
    sum
}

/// Kaiser's window shape for `STOPBAND_DB` (> 50 dB): `β = 0.1102 (A - 8.7)` (Kaiser 1974; Oppenheim
/// and Schafer, Discrete-Time Signal Processing, 3rd ed., eq. 7.62).
const fn kaiser_beta() -> f64 {
    0.1102 * (STOPBAND_DB - 8.7)
}

/// Taps per polyphase branch from `from` to `to`: Kaiser's order estimate `(A - 8) / (2.285 Δω)`
/// (same source, eq. 7.63) for the transition `[PASS_FRACTION, STOP_FRACTION] * Fmin` at the
/// upsampled rate, plus one, rounded up to whole branches.
const fn taps_per_phase(from: u32, to: u32) -> usize {
    let l = up(from, to);
    let upsampled = from as f64 * l as f64;
    let transition = (STOP_FRACTION - PASS_FRACTION) * lower(from, to) / upsampled;
    let order = ceil((STOPBAND_DB - 8.0) / (2.285 * 2.0 * PI * transition));
    (order + 1).div_ceil(l)
}

/// The longest branch of any pair: a [`Resampler`]'s inline history holds two copies of it.
const MAX_TAPS: usize = {
    let mut longest = 0;
    let mut i = 0;
    while i < PAIRS.len() {
        let taps = taps_per_phase(PAIRS[i].0, PAIRS[i].1);
        if taps > longest {
            longest = taps;
        }
        i += 1;
    }
    longest
};

/// The prototype lowpass from `from` to `to` (`N = L * taps` taps, cutoff `Fmin / 2`, Kaiser
/// window), scaled to a DC gain of L (each branch about unity) and laid out branch by branch, each
/// branch reversed so it multiplies the history oldest first.
const fn design<const N: usize>(from: u32, to: u32) -> [f32; N] {
    let l = up(from, to);
    let taps = N / l;
    let cutoff = lower(from, to) / 2.0 / (from as f64 * l as f64);
    let centre = (N - 1) as f64 / 2.0;
    let beta = kaiser_beta();
    let window_norm = bessel_i0(beta);
    let mut h = [0.0f64; N];
    let mut sum = 0.0;
    let mut n = 0;
    while n < N {
        let x = n as f64 - centre;
        let sinc = if 2 * n == N - 1 {
            1.0
        } else {
            let arg = PI * 2.0 * cutoff * x;
            sin(arg) / arg
        };
        let ratio = x / centre;
        let window = bessel_i0(beta * sqrt_unit(1.0 - ratio * ratio)) / window_norm;
        h[n] = 2.0 * cutoff * sinc * window;
        sum += h[n];
        n += 1;
    }
    let scale = l as f64 / sum;
    let mut out = [0.0f32; N];
    let mut phase = 0;
    while phase < l {
        let mut j = 0;
        while j < taps {
            out[phase * taps + j] = (h[phase + (taps - 1 - j) * l] * scale) as f32;
            j += 1;
        }
        phase += 1;
    }
    out
}

/// One rate pair's filter: L branches of `taps` coefficients each.
#[derive(Debug)]
struct Kernel {
    up: usize,
    down: usize,
    taps: usize,
    coefs: &'static [f32],
}

macro_rules! kernel {
    ($from:expr, $to:expr) => {{
        const TAPS: usize = taps_per_phase($from, $to);
        static COEFS: [f32; up($from, $to) * TAPS] = design($from, $to);
        Kernel {
            up: up($from, $to),
            down: down($from, $to),
            taps: TAPS,
            coefs: &COEFS,
        }
    }};
}

static UP_8_16: Kernel = kernel!(HZ_8K, HZ_16K);
static DOWN_16_8: Kernel = kernel!(HZ_16K, HZ_8K);
static UP_16_24: Kernel = kernel!(HZ_16K, HZ_24K);
static DOWN_24_16: Kernel = kernel!(HZ_24K, HZ_16K);
static UP_8_24: Kernel = kernel!(HZ_8K, HZ_24K);
static DOWN_24_8: Kernel = kernel!(HZ_24K, HZ_8K);

fn kernel_for(from: u32, to: u32) -> Option<&'static Kernel> {
    match (from, to) {
        (HZ_8K, HZ_16K) => Some(&UP_8_16),
        (HZ_16K, HZ_8K) => Some(&DOWN_16_8),
        (HZ_16K, HZ_24K) => Some(&UP_16_24),
        (HZ_24K, HZ_16K) => Some(&DOWN_24_16),
        (HZ_8K, HZ_24K) => Some(&UP_8_24),
        (HZ_24K, HZ_8K) => Some(&DOWN_24_8),
        _ => None,
    }
}

/// One direction of one session's audio, resampled. It holds the last `taps` input samples (twice,
/// so the window is always one contiguous slice) and the position of the next output between input
/// samples; nothing else, and nothing on the heap.
#[derive(Debug)]
pub(crate) struct Resampler {
    kernel: &'static Kernel,
    history: [f32; 2 * MAX_TAPS],
    /// Where the newest input sample sits (its first copy), in `0..taps`.
    newest: usize,
    /// The next output's place past the newest input sample, in upsampled samples.
    offset: usize,
}

impl Resampler {
    /// The resampler from `from` Hz to `to` Hz; `None` when the two are equal (the audio passes
    /// through) or the pair is not one of 8, 16 and 24 kHz.
    pub(crate) fn new(from: u32, to: u32) -> Option<Self> {
        let kernel = kernel_for(from, to)?;
        Some(Self {
            kernel,
            history: [0.0; 2 * MAX_TAPS],
            newest: kernel.taps - 1,
            offset: 0,
        })
    }

    /// Start a new playout sequence without samples from the cleared output.
    pub(crate) fn reset(&mut self) {
        self.history.fill(0.0);
        self.newest = self.kernel.taps - 1;
        self.offset = 0;
    }

    /// The most output samples `n` input samples can produce: the size a reused output buffer
    /// needs.
    #[cfg(test)]
    pub(crate) fn max_out(&self, n: usize) -> usize {
        (n * self.kernel.up).div_ceil(self.kernel.down)
    }

    /// Resample `input`, handing each output sample to `emit` in order. Filter history and phase
    /// carry over to the next call, so the stream may be split anywhere.
    pub(crate) fn process<F: FnMut(i16)>(
        &mut self,
        input: impl IntoIterator<Item = i16>,
        emit: &mut F,
    ) {
        let kernel = self.kernel;
        let taps = kernel.taps;
        for sample in input {
            self.newest = if self.newest + 1 == taps {
                0
            } else {
                self.newest + 1
            };
            let value = f32::from(sample);
            self.history[self.newest] = value;
            self.history[self.newest + taps] = value;
            let window = &self.history[self.newest + 1..self.newest + 1 + taps];
            while self.offset < kernel.up {
                let branch = &kernel.coefs[self.offset * taps..(self.offset + 1) * taps];
                let acc: f32 = branch.iter().zip(window).map(|(c, x)| c * x).sum();
                // A float-to-int `as` saturates: an overshoot clips at the PCM16 rails.
                emit(acc.round() as i16);
                self.offset += kernel.down;
            }
            self.offset -= kernel.up;
        }
    }
}

#[cfg(test)]
#[path = "pcm_tests.rs"]
mod tests;
