// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! Allocation-free G.711 u-law/A-law codecs and compile-time polyphase FIR resamplers (8/16/24 kHz).

use std::f64::consts::PI;

// G.711 (ITU-T Recommendation G.711) with G.191 / Sun g711.c 16-bit scaling
// (u-law 14-bit range << 2, A-law 13-bit range << 3).
// u-law bias 0x84 (= 33 << 2) aligns segment endpoints on powers of two; clip 32635 keeps biased values in 15 bits.
const ULAW_BIAS: i32 = 0x84;
const ULAW_CLIP: i32 = 32635;
// ITU-T G.711 Table 1a: even bits are inverted on the line.
const ALAW_INVERT: u8 = 0x55;

static ULAW_TO_PCM: [i16; 256] = {
    let mut table = [0i16; 256];
    let mut code = 0;
    while code < 256 {
        table[code] = ulaw_decode(code as u8);
        code += 1;
    }
    table
};

static ALAW_TO_PCM: [i16; 256] = {
    let mut table = [0i16; 256];
    let mut code = 0;
    while code < 256 {
        table[code] = alaw_decode(code as u8);
        code += 1;
    }
    table
};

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

pub(crate) fn ulaw_to_pcm(code: u8) -> i16 {
    ULAW_TO_PCM[usize::from(code)]
}

pub(crate) fn alaw_to_pcm(code: u8) -> i16 {
    ALAW_TO_PCM[usize::from(code)]
}

/// Encodes PCM16 to G.711 u-law (zero maps to positive zero `0xFF`).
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

/// Encodes PCM16 to G.711 A-law (13-bit range).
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

pub(crate) const HZ_8K: u32 = 8_000;
pub(crate) const HZ_16K: u32 = 16_000;
pub(crate) const HZ_24K: u32 = 24_000;

// Passband edge (3400 Hz at 8 kHz, ITU-T G.712 telephone band); stopband is its Nyquist mirror.
const PASS_FRACTION: f64 = 3400.0 / 8000.0;
const STOP_FRACTION: f64 = 1.0 - PASS_FRACTION;
// Full-scale 16-bit PCM SQNR (6.02 * 16 + 1.76 dB) so aliasing/ripple stays below PCM16 noise floor.
const STOPBAND_DB: f64 = 6.02 * 16.0 + 1.76;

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

const fn up(from: u32, to: u32) -> usize {
    (to / gcd(from, to)) as usize
}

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

const fn ceil(x: f64) -> usize {
    let t = x as usize;
    if (t as f64) < x {
        t + 1
    } else {
        t
    }
}

// Compile-time sin reduced to [-pi, pi], Taylor series to x^29 (< 1e-16 error).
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

// Inline polyphase resampler holding a doubled ring buffer so every filter window is contiguous.
#[derive(Debug)]
pub(crate) struct Resampler {
    kernel: &'static Kernel,
    history: [f32; 2 * MAX_TAPS],
    newest: usize,
    offset: usize,
}

impl Resampler {
    pub(crate) fn new(from: u32, to: u32) -> Option<Self> {
        let kernel = kernel_for(from, to)?;
        Some(Self {
            kernel,
            history: [0.0; 2 * MAX_TAPS],
            newest: kernel.taps - 1,
            offset: 0,
        })
    }

    pub(crate) fn reset(&mut self) {
        self.history.fill(0.0);
        self.newest = self.kernel.taps - 1;
        self.offset = 0;
    }

    #[cfg(test)]
    pub(crate) fn max_out(&self, n: usize) -> usize {
        (n * self.kernel.up).div_ceil(self.kernel.down)
    }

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
