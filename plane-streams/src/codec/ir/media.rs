// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! Media: the audio formats a session meters in.

/// Split a media type and its parameters, reporting an unterminated quoted value.
pub(crate) fn mime_parts(mime: &str) -> impl Iterator<Item = Result<&str, ()>> {
    let mut rest = Some(mime);
    std::iter::from_fn(move || {
        let part = rest.take()?;
        let mut quoted = false;
        let mut escaped = false;
        for (i, byte) in part.bytes().enumerate() {
            if escaped {
                escaped = false;
            } else if byte == b'\\' && quoted {
                escaped = true;
            } else if byte == b'"' {
                quoted = !quoted;
            } else if byte == b';' && !quoted {
                rest = Some(&part[i + 1..]);
                return Some(Ok(&part[..i]));
            }
        }
        Some(if quoted { Err(()) } else { Ok(part) })
    })
}

/// Read the PCM sample-rate parameter under Gemini’s MIME rules. A missing rate means 16 kHz.
pub(crate) fn pcm_rate_parameter(mime: &str) -> Option<&str> {
    let mut parts = mime_parts(mime);
    if !parts.next()?.ok()?.trim().eq_ignore_ascii_case("audio/pcm") {
        return None;
    }
    let mut rate: Option<&str> = None;
    for param in parts {
        let param = param.ok()?;
        if param.trim().is_empty() {
            continue;
        }
        let (name, value) = param.split_once('=')?;
        if !name.trim().eq_ignore_ascii_case("rate") {
            continue;
        }
        let value = value.trim();
        let value = value
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .unwrap_or(value);
        if rate.is_some_and(|stated| stated != value) {
            return None;
        }
        rate = Some(value);
    }
    Some(rate.unwrap_or("16000"))
}

/// The negotiated PCM wire format. Two dialect-normalized shapes
/// a session negotiates: signed-16-bit little-endian PCM at 24 kHz (the Realtime default) and G.711
/// µ-law at 8 kHz (the telephony format); and a third a frame's own wire states: signed-16-bit PCM
/// at 16 kHz (the Gemini Live uplink). The plane needs this to turn a byte count into a millisecond position — the
/// barge-in truncate math — because raw PCM carries no timestamps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioFormat {
    /// Signed 16-bit little-endian PCM, 24 kHz, mono — the Realtime default (`pcm16`).
    Pcm16,
    /// G.711 µ-law, 8 kHz, mono — the telephony format (`g711_ulaw`).
    G711Ulaw,
    /// G.711 A-law, 8 kHz, mono — the other telephony format (`g711_alaw`, GA `audio/pcma`).
    G711Alaw,
    /// Signed 16-bit little-endian PCM, 16 kHz, mono — the rate Gemini Live requires on its uplink
    /// (`audio/pcm;rate=16000`). No Realtime dialect names it, so no session config negotiates it:
    /// it is the format a frame's own wire states, and uplink audio is metered at it.
    Pcm16At16k,
}

impl AudioFormat {
    /// The dialect wire token for this format (`pcm16` / `g711_ulaw` / `g711_alaw`).
    #[must_use]
    pub fn wire_name(self) -> &'static str {
        match self {
            AudioFormat::Pcm16 => "pcm16",
            AudioFormat::G711Ulaw => "g711_ulaw",
            AudioFormat::G711Alaw => "g711_alaw",

            AudioFormat::Pcm16At16k => "pcm16_16khz",
        }
    }

    /// Parse a dialect wire token into a format, or `None` for an unrecognized one.
    #[must_use]
    pub fn from_wire(s: &str) -> Option<Self> {
        match s {
            "pcm16" => Some(AudioFormat::Pcm16),
            "g711_ulaw" => Some(AudioFormat::G711Ulaw),
            "g711_alaw" => Some(AudioFormat::G711Alaw),
            "pcm16_16khz" => Some(AudioFormat::Pcm16At16k),
            _ => None,
        }
    }

    /// Whether this format can be negotiated in a session config: `pcm16`, `g711_ulaw` and `g711_alaw` are
    /// the formats a session may name; `Pcm16At16k` is a frame-level format only (the Gemini Live
    /// uplink), never a session-config value.
    #[must_use]
    pub const fn session_negotiable(self) -> bool {
        matches!(
            self,
            AudioFormat::Pcm16 | AudioFormat::G711Ulaw | AudioFormat::G711Alaw
        )
    }

    /// Bytes of audio per millisecond of playback. pcm16 = 24 samples/ms × 2 bytes = 48; g711 µ-law = 8 bytes/ms; Gemini 16 kHz PCM = 32 bytes/ms.
    #[must_use]
    pub const fn bytes_per_ms(self) -> u64 {
        match self {
            AudioFormat::Pcm16 => 48,

            AudioFormat::G711Ulaw | AudioFormat::G711Alaw => 8,

            AudioFormat::Pcm16At16k => 32,
        }
    }
}
