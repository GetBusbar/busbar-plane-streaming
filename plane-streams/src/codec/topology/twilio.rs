// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! The Twilio Media Streams envelope for the telephony topology.

use std::fmt;
use std::fmt::Write as _;

#[cfg(test)]
use serde::Serialize;

#[cfg(test)]
use crate::media::{base64_decode, base64_encode};
use bytes::{BufMut, Bytes, BytesMut};

use crate::codec::ir::codec::peek::{base64_shape, reset_frame_arena, Head, Lite};
use crate::codec::ir::codec::{openai_wire::INPUT_AUDIO_APPEND, WireEvent};
use crate::codec::ir::media::AudioFormat;
use crate::playback::{Cut, Mark, Playback, PlaybackLimit};
use crate::session_unit::Carry;

/// The most characters of a carrier-chosen string a log line repeats.
const LOGGED_CHARS: usize = 64;

/// The plane's UTF-8 storage budget for the carrier identifier of a live call.
const MAX_STREAM_SID_BYTES: usize = 8 * 1024;

/// Keep ordinary audio framing scratch between messages.
const MAX_RETAINED_FRAME_BYTES: usize = 64 * 1024;

/// `text` as a log line may carry it: escaped (no line break or control character the carrier
/// wrote reaches the log as itself) and cut at [`LOGGED_CHARS`] characters.
struct Loggable<'a>(&'a str);

impl fmt::Display for Loggable<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for c in self
            .0
            .chars()
            .take(LOGGED_CHARS)
            .flat_map(char::escape_debug)
        {
            fmt::Write::write_char(f, c)?;
        }
        if self.0.chars().nth(LOGGED_CHARS).is_some() {
            f.write_str("...")?;
        }
        Ok(())
    }
}

/// Twilio's negotiated µ-law encoding string on the `start` event's media format.
pub(crate) const TWILIO_MULAW_ENCODING: &str = "audio/x-mulaw";
/// The only sample rate the 8 kHz passthrough carrier accepts.
pub(crate) const TWILIO_SAMPLE_RATE: u64 = 8000;
/// The only channel count the mono barge-in arithmetic accepts.
pub(crate) const TWILIO_CHANNELS: u64 = 1;

/// A REFUSAL on the Twilio envelope boundary — every variant fails closed rather than admitting a
/// frame the session engine would then trust.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TwilioError {
    /// The WS frame was not the expected Twilio JSON shape (unparseable, or a required field missing).
    Malformed,
    /// A well-formed frame carried an `event` the envelope does not model.
    #[cfg(test)]
    UnknownEvent(String),
    /// A `media` payload was not valid base64.
    BadPayload,
    /// The `start` event's negotiated media format is not `g711_ulaw` / 8000 Hz / mono — refused so the
    /// wrong-format bytes never reach the barge-in truncate math.
    #[cfg(test)]
    FormatMismatch {
        /// The encoding Twilio actually negotiated.
        encoding: String,
        /// The sample rate Twilio actually negotiated.
        sample_rate: u64,
        /// The channel count Twilio actually negotiated.
        channels: u64,
    },
}

impl std::fmt::Display for TwilioError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TwilioError::Malformed => write!(f, "malformed Twilio Media Streams frame"),
            #[cfg(test)]
            TwilioError::UnknownEvent(e) => write!(f, "unknown Twilio event: {}", Loggable(e)),
            TwilioError::BadPayload => write!(f, "Twilio media payload is not valid base64"),
            #[cfg(test)]
            TwilioError::FormatMismatch {
                encoding,
                sample_rate,
                channels,
            } => fmt::Display::fmt(
                &FormatRefusal {
                    encoding,
                    sample_rate: *sample_rate,
                    channels: *channels,
                },
                f,
            ),
        }
    }
}

impl std::error::Error for TwilioError {}

/// The negotiated media format Twilio declares on its `start` event.
#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaFormat {
    /// The wire encoding (`audio/x-mulaw` for the passthrough carrier).
    pub encoding: String,
    /// The sample rate in Hz (8000 for the passthrough carrier).
    pub sample_rate: u64,
    /// The channel count (1 for the passthrough carrier).
    pub channels: u64,
}

/// The `start` event's carried identity + format — the one place the call's `streamSid`, Twilio's
/// `callSid`, and the negotiated format arrive together.
#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TwilioStart {
    /// The `streamSid` Twilio minted for this Media Streams connection, repeated on every later frame.
    pub stream_sid: String,
    /// Twilio's `callSid` for the underlying PSTN call.
    pub call_sid: String,
    /// The negotiated media format to validate against the locked `g711_ulaw` config.
    pub media_format: MediaFormat,
}

/// One decoded Twilio Media Streams event. Only [`TwilioEvent::Media`] carries session audio; the
/// lifecycle variants drive the adapter, not the session pump.
#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TwilioEvent {
    /// The one-time handshake event, first on the socket.
    Connected,
    /// The stream opened; carries identity + the negotiated media format.
    Start(TwilioStart),
    /// A ~20 ms audio frame — `payload` is the raw µ-law bytes for `client_in`.
    Media {
        /// The connection's `streamSid`, to check against the admitted value.
        stream_sid: String,
        /// The base64-decoded raw µ-law audio bytes.
        payload: Vec<u8>,
    },
    /// A playback-position ack: the carrier played (or, at a `clear`, discarded) the audio sent
    /// before the mark of this name. The bridge measures an item's played audio by these echoes.
    Mark {
        /// The connection's `streamSid`.
        stream_sid: String,
        /// The mark name the outbound side chose.
        name: String,
    },
    /// A touch-tone keypress heard on the inbound track — sent only when the stream has DTMF
    /// enabled. It carries no session audio: the adapter discards it exactly like [`Self::Mark`].
    /// It is modelled rather than left unknown because an unmodelled event is a decode ERROR, and a
    /// caller pressing a key must not be handled as a garbled or forged frame.
    Dtmf {
        /// The connection's `streamSid`.
        stream_sid: String,
        /// The key that was pressed (`0`-`9`, `*`, `#`, `A`-`D`), or empty when Twilio omits it.
        digit: String,
    },
    /// The terminal event; the adapter closes `client_in` on it.
    Stop,
}

/// One inbound Twilio WS frame's event, read off the frame it borrows: what the bridge reads of
/// it ([`TwilioEnvelope::decode`] reads the same fields, owned).
enum Event<'l> {
    Connected,
    Start {
        stream_sid: &'l str,
        #[cfg(test)]
        call_sid: &'l str,
        encoding: &'l str,
        sample_rate: u64,
        channels: u64,
    },
    Media {
        stream_sid: &'l str,
        payload: &'l str,
    },
    Mark {
        stream_sid: &'l str,
        name: &'l str,
    },
    Dtmf {
        #[cfg(test)]
        stream_sid: &'l str,
        #[cfg(test)]
        digit: &'l str,
    },
    Stop {
        stream_sid: Option<&'l str>,
    },
}

/// Select playback identity from a validated event, even when its content exceeds the tree budget.
fn playback_item_id(
    frame: &[u8],
    opened: bool,
) -> Result<Option<std::borrow::Cow<'_, str>>, PlaybackLimit> {
    use crate::spans::{last_member, text_of};
    let Some(item) = last_member(frame, "item").flatten() else {
        return Ok(None);
    };
    let matches = |name, expected: &str| {
        last_member(item, name).flatten().is_some_and(|raw| {
            raw.len() <= 2 + 6 * expected.len() && text_of(raw).as_deref() == Some(expected)
        })
    };
    if opened && !(matches("type", "message") && matches("role", "assistant")) {
        return Ok(None);
    }
    let Some(raw) = last_member(item, "id")
        .flatten()
        .filter(|raw| raw.first() == Some(&b'"'))
    else {
        return Ok(None);
    };
    if raw.len() > 2 + 6 * crate::playback::MAX_ID_BYTES {
        // An oversized completed ID cannot match an entry we admitted.
        return if opened { Err(PlaybackLimit) } else { Ok(None) };
    }
    Ok(text_of(raw))
}

/// The string member `key` of `v`; `None` where it is absent or no string.
fn text<'l>(v: &'l Lite<'_>, key: &str) -> Option<&'l str> {
    match v.get(key) {
        Some(Lite::Str(s)) => Some(s),
        _ => None,
    }
}

/// Realtime permits truncate only for the first content part. Require an explicit zero.
fn truncatable_content(v: &Lite<'_>) -> bool {
    v.get("content_index")
        .and_then(Lite::as_number)
        .and_then(|(index, _)| index)
        == Some(0)
}

/// The whole-number member `key` of `v`, as a whole-frame read takes it; `0` where there is none.
fn count(v: &Lite<'_>, key: &str) -> u64 {
    v.get(key)
        .and_then(Lite::as_number)
        .and_then(|(n, _)| n)
        .unwrap_or_default()
}

/// The event `v` (a frame read whole) is; `Err` for a frame not in Twilio's shape, or an event
/// the envelope does not model (`unknown` its name).
fn read_event<'l>(v: &'l Lite<'_>) -> Result<Event<'l>, Option<&'l str>> {
    let event = text(v, "event").ok_or(None)?;
    match event {
        "connected" => Ok(Event::Connected),
        "start" => {
            let start = v.get("start").ok_or(None)?;
            let stream_sid = text(start, "streamSid")
                .or_else(|| text(v, "streamSid"))
                .ok_or(None)?;
            let mf = start.get("mediaFormat").ok_or(None)?;
            Ok(Event::Start {
                stream_sid,
                #[cfg(test)]
                call_sid: text(start, "callSid").unwrap_or_default(),
                encoding: text(mf, "encoding").unwrap_or_default(),
                sample_rate: count(mf, "sampleRate"),
                channels: count(mf, "channels"),
            })
        }
        "media" => Ok(Event::Media {
            stream_sid: text(v, "streamSid").unwrap_or_default(),
            payload: v
                .get("media")
                .and_then(|m| text(m, "payload"))
                .ok_or(None)?,
        }),
        "mark" => Ok(Event::Mark {
            stream_sid: text(v, "streamSid").unwrap_or_default(),
            name: v
                .get("mark")
                .and_then(|m| text(m, "name"))
                .unwrap_or_default(),
        }),
        "dtmf" => Ok(Event::Dtmf {
            #[cfg(test)]
            stream_sid: text(v, "streamSid").unwrap_or_default(),
            #[cfg(test)]
            digit: v
                .get("dtmf")
                .and_then(|d| text(d, "digit"))
                .unwrap_or_default(),
        }),
        "stop" => Ok(Event::Stop {
            stream_sid: text(v, "streamSid"),
        }),
        other => Err(Some(other)),
    }
}

/// The Twilio envelope codec: stateless decode/encode between Twilio's JSON Media Streams frames and the realtime audio envelope.
#[cfg(test)]
pub struct TwilioEnvelope;

#[cfg(test)]
impl TwilioEnvelope {
    /// DECODE one inbound Twilio WS frame into a [`TwilioEvent`]. A `media` event's base64 payload is decoded into raw audio bytes.
    pub fn decode(frame: &[u8]) -> Result<TwilioEvent, TwilioError> {
        let v = Lite::read(frame).ok_or(TwilioError::Malformed)?;
        match read_event(&v) {
            Ok(Event::Connected) => Ok(TwilioEvent::Connected),
            Ok(Event::Start {
                stream_sid,
                call_sid,
                encoding,
                sample_rate,
                channels,
            }) => Ok(TwilioEvent::Start(TwilioStart {
                stream_sid: stream_sid.to_string(),
                call_sid: call_sid.to_string(),
                media_format: MediaFormat {
                    encoding: encoding.to_string(),
                    sample_rate,
                    channels,
                },
            })),
            Ok(Event::Media {
                stream_sid,
                payload,
            }) => Ok(TwilioEvent::Media {
                stream_sid: stream_sid.to_string(),
                payload: base64_decode(payload)
                    .ok_or(TwilioError::BadPayload)?
                    .to_vec(),
            }),
            Ok(Event::Mark { stream_sid, name }) => Ok(TwilioEvent::Mark {
                stream_sid: stream_sid.to_string(),
                name: name.to_string(),
            }),
            Ok(Event::Dtmf { stream_sid, digit }) => Ok(TwilioEvent::Dtmf {
                stream_sid: stream_sid.to_string(),
                digit: digit.to_string(),
            }),
            Ok(Event::Stop { .. }) => Ok(TwilioEvent::Stop),
            Err(Some(other)) => Err(TwilioError::UnknownEvent(other.to_string())),
            Err(None) => Err(TwilioError::Malformed),
        }
    }

    /// ENCODE raw µ-law bytes into a Twilio outbound `media` envelope for a given `stream_sid`. The audio payload is standard base64.
    #[must_use]
    pub fn encode_media(stream_sid: &str, mulaw: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        Self::encode_media_into(&mut out, stream_sid, mulaw);
        out
    }

    /// The same envelope, rendered into a buffer the caller already holds.
    #[cfg(test)]
    pub fn encode_media_into(out: &mut Vec<u8>, stream_sid: &str, mulaw: &[u8]) {
        out.clear();
        if !is_bare_json_string(stream_sid) {
            let doc = OutboundMedia {
                event: "media",
                stream_sid,
                media: OutboundPayload {
                    payload: base64_encode(mulaw),
                },
            };
            out.extend_from_slice(
                &serde_json::to_vec(&doc).expect("the outbound media envelope always serializes"),
            );
            return;
        }
        const HEAD: &[u8] = br#"{"event":"media","streamSid":""#;
        const MIDDLE: &[u8] = br#"","media":{"payload":""#;
        const TAIL: &[u8] = br#""}}"#;
        out.reserve(
            HEAD.len() + stream_sid.len() + MIDDLE.len() + mulaw.len().div_ceil(3) * 4 + TAIL.len(),
        );
        out.extend_from_slice(HEAD);
        out.extend_from_slice(stream_sid.as_bytes());
        out.extend_from_slice(MIDDLE);
        base64_encode_into(mulaw, out);
        out.extend_from_slice(TAIL);
    }
}

/// Whether a string is its own JSON body: printable ASCII with neither character a JSON string must escape.
#[cfg(test)]
fn is_bare_json_string(s: &str) -> bool {
    s.bytes()
        .all(|b| (0x20..0x7f).contains(&b) && b != b'"' && b != b'\\')
}

/// Standard base64 (RFC 4648) with padding, appended to a buffer the caller holds: the same bytes as the contract encoder, without a temporary allocation.
#[cfg(test)]
fn base64_encode_into(data: &[u8], out: &mut Vec<u8>) {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    for chunk in data.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
        let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(ALPHABET[((n >> 18) & 63) as usize]);
        out.push(ALPHABET[((n >> 12) & 63) as usize]);
        out.push(if chunk.len() > 1 {
            ALPHABET[((n >> 6) & 63) as usize]
        } else {
            b'='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[(n & 63) as usize]
        } else {
            b'='
        });
    }
}

#[cfg(test)]
#[derive(Serialize)]
struct OutboundMedia<'a> {
    event: &'static str,
    #[serde(rename = "streamSid")]
    stream_sid: &'a str,
    media: OutboundPayload,
}

#[cfg(test)]
#[derive(Serialize)]
struct OutboundPayload {
    payload: String,
}

/// ASSERT the negotiated media format is the locked `g711_ulaw` / 8000 Hz / mono carrier, refusing every other format.
#[cfg(test)]
pub fn assert_g711_ulaw(fmt: &MediaFormat) -> Result<(), TwilioError> {
    if is_g711_ulaw(&fmt.encoding, fmt.sample_rate, fmt.channels) {
        Ok(())
    } else {
        Err(format_mismatch(
            &fmt.encoding,
            fmt.sample_rate,
            fmt.channels,
        ))
    }
}

/// Whether a negotiated media format is the locked `g711_ulaw` / 8000 Hz / mono carrier.
fn is_g711_ulaw(encoding: &str, sample_rate: u64, channels: u64) -> bool {
    encoding == TWILIO_MULAW_ENCODING
        && sample_rate == TWILIO_SAMPLE_RATE
        && channels == TWILIO_CHANNELS
}

/// The refusal of a negotiated media format that is not the locked carrier's.
#[cfg(test)]
fn format_mismatch(encoding: &str, sample_rate: u64, channels: u64) -> TwilioError {
    TwilioError::FormatMismatch {
        encoding: crate::cold::owned(encoding),
        sample_rate,
        channels,
    }
}

/// A format refusal borrows the encoding until the bounded diagnostic is written.
struct FormatRefusal<'a> {
    encoding: &'a str,
    sample_rate: u64,
    channels: u64,
}

impl fmt::Display for FormatRefusal<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Twilio media format refused: {} {}Hz {}ch is not g711_ulaw/8000Hz/mono",
            Loggable(self.encoding),
            self.sample_rate,
            self.channels,
        )
    }
}

/// The telephony carrier's envelope around a session: the caller speaks Twilio Media Streams, the
/// far end the realtime dialect locked to `g711_ulaw` both ways, so the audio passes through
/// unchanged and only the envelope is rewritten.
#[derive(Debug, Default)]
pub struct TwilioBridge {
    arena: bumpalo::Bump,
    drops: crate::ir::seam::Drops,
    stream_sid: Option<String>,
    /// The call's envelope pieces, written once at the admitted `start`.
    envelope: Option<Envelope>,
    /// Whether the bridge already said, once, that it dropped model audio it could not read.
    told_unreadable: bool,
    /// Whether the first provider error on this carrier call was logged.
    told_provider_error: bool,
    /// The frames the bridge writes, each split off as its own: one allocation the bridge reuses
    /// once the frames written from it are dropped.
    out: BytesMut,
}

/// What one caller frame on the telephony leg is.
#[derive(Debug, PartialEq, Eq)]
pub enum CallerStep {
    /// A newly observed loss, to be written on the session audit chain.
    Dropped(crate::ir::seam::Dropped),
    /// Caller audio, as the far end's dialect frames an uplink append, with the decoded length of
    /// its audio the bridge counted while reading the carrier's frame.
    Append {
        /// The append frame.
        frame: WireEvent,
        /// The decoded bytes of the frame's audio.
        audio_len: usize,
    },
    /// The call ended.
    Stop,
    /// The call is refused (no stream id, another media format, a frame not in Twilio's shape, a
    /// payload that is not clean base64): the session ends.
    Refused,
    /// The carrier echoed a mark the bridge sent after model audio: it played (or, at a `clear`,
    /// discarded) the audio sent before it. Nothing for the far end.
    Played(Mark),
    /// Nothing for the far end (the handshake, a start, a mark the bridge never sent, a keypress,
    /// an event this reader does not model, or media for another stream).
    Nothing,
}

/// A carrier frame that ends the call, said in one log line naming why: the call drops, and the caller receives no further audio.
fn refused(why: &impl fmt::Display) -> CallerStep {
    tracing::warn!("the telephony carrier's frame ends the call: {why}");
    CallerStep::Refused
}

impl TwilioBridge {
    /// The audio the carrier plays: a call is admitted only in 8 kHz mono µ-law
    /// ([`is_g711_ulaw`]), and the model's audio passes through to it unchanged.
    pub const AUDIO: AudioFormat = AudioFormat::G711Ulaw;

    /// Whether the carrier has stated its stream: its `start` was read and admitted.
    #[must_use]
    pub fn started(&self) -> bool {
        self.stream_sid.is_some()
    }

    /// Read one caller frame. A start with no stream id, or in another media format, is refused; so is malformed media.
    pub fn read_caller(&mut self, frame: &[u8]) -> CallerStep {
        let mut arena = std::mem::take(&mut self.arena);
        let step = self.read_caller_in(frame, &arena);
        reset_frame_arena(&mut arena);
        self.arena = arena;
        step
    }

    fn read_caller_in(&mut self, frame: &[u8], arena: &bumpalo::Bump) -> CallerStep {
        let Some(top) = Lite::read_in(frame, arena) else {
            return refused(&TwilioError::Malformed);
        };
        match read_event(&top) {
            Ok(Event::Start { .. }) if self.stream_sid.is_some() => CallerStep::Nothing,
            Ok(Event::Start {
                stream_sid,
                encoding,
                sample_rate,
                channels,
                ..
            }) => {
                if stream_sid.is_empty() || stream_sid.len() > MAX_STREAM_SID_BYTES {
                    return refused(&TwilioError::Malformed);
                }
                if !is_g711_ulaw(encoding, sample_rate, channels) {
                    return refused(&FormatRefusal {
                        encoding,
                        sample_rate,
                        channels,
                    });
                }
                let Some(envelope) = self.envelope(stream_sid) else {
                    return refused(&TwilioError::Malformed);
                };
                self.envelope = Some(envelope);
                self.stream_sid = Some(crate::cold::owned(stream_sid));
                CallerStep::Nothing
            }
            Ok(Event::Media {
                stream_sid,
                payload,
            }) => {
                // The payload is counted, never decoded: it is relayed as the carrier wrote it.
                let Some(shape) = base64_shape(payload) else {
                    return refused(&TwilioError::BadPayload);
                };
                // A JSON-decoded payload may contain literal control characters (a
                // source \n that base64_len skips as whitespace). Embedding them in
                // the append frame below produces invalid JSON, so reject them.
                if shape.has_control {
                    return refused(&TwilioError::BadPayload);
                }
                if stream_sid.is_empty() || self.stream_sid.as_deref() != Some(stream_sid) {
                    return CallerStep::Nothing;
                }
                CallerStep::Append {
                    frame: WireEvent(self.append(payload)),
                    audio_len: shape.decoded_len,
                }
            }
            Ok(Event::Stop { stream_sid }) => match self.stream_sid.as_deref().zip(stream_sid) {
                Some((bound, stated)) if bound != stated => CallerStep::Nothing,
                _ => CallerStep::Stop,
            },
            Ok(Event::Mark { stream_sid, name })
                if !stream_sid.is_empty()
                    && self.stream_sid.as_deref() == Some(stream_sid)
                    && Mark::read(name).is_some() =>
            {
                Mark::read(name).map_or(CallerStep::Nothing, CallerStep::Played)
            }
            // One of this plane's marks on another stream: not this call's echo.
            Ok(Event::Mark { name, .. }) if Mark::read(name).is_some() => CallerStep::Nothing,
            // A mark this plane never wrote, and every keypress: no OpenAI Realtime peer.
            Ok(event @ (Event::Mark { .. } | Event::Dtmf { .. })) => {
                let path = match event {
                    Event::Mark { .. } => "mark",
                    _ => "dtmf",
                };
                self.drops
                    .scope(crate::ir::seam::Seam {
                        direction: crate::ir::seam::Direction::Request,
                        ingress: "twilio_media_streams",
                        egress: "openai_realtime",
                    })
                    .note(path)
                    .map_or(CallerStep::Nothing, CallerStep::Dropped)
            }
            Ok(Event::Connected) | Err(Some(_)) => CallerStep::Nothing,
            Err(None) => refused(&TwilioError::Malformed),
        }
    }

    /// The realtime dialect's uplink append of the base64 `audio`, written into the bridge's own
    /// buffer.
    fn append(&mut self, audio: &str) -> Bytes {
        const HEAD: &[u8] = br#"{"type":""#;
        const MIDDLE: &[u8] = br#"","audio":""#;
        const TAIL: &[u8] = br#""}"#;
        let kind = INPUT_AUDIO_APPEND.as_bytes();
        self.out
            .reserve(HEAD.len() + kind.len() + MIDDLE.len() + audio.len() + TAIL.len());
        self.out.put_slice(HEAD);
        self.out.put_slice(kind);
        self.out.put_slice(MIDDLE);
        self.out.put_slice(audio.as_bytes());
        self.out.put_slice(TAIL);
        let frame = self.out.split().freeze();
        if frame.len() > MAX_RETAINED_FRAME_BYTES || self.out.capacity() > MAX_RETAINED_FRAME_BYTES
        {
            self.out = BytesMut::new();
        }
        frame
    }

    /// The call's envelope pieces, written once at the admitted `start` with the `streamSid`
    /// JSON-escaped once (it is constant for the call: a second `start` is ignored).
    fn envelope(&mut self, stream_sid: &str) -> Option<Envelope> {
        #[cfg(test)]
        crate::counts::bump(&crate::counts::SID_ESCAPES);
        self.out.put_slice(CLEAR_HEAD);
        serde_json::to_writer((&mut self.out).writer(), stream_sid).ok()?;
        self.out.put_slice(b"}");
        Some(Envelope {
            clear: self.out.split().freeze(),
        })
    }

    /// The frames the bridge writes the caller for one far-end frame, `playback` a fresh
    /// measure: the tests' reading.
    #[cfg(test)]
    #[must_use]
    pub fn carry(&mut self, frame: &[u8]) -> crate::session_unit::Plan {
        let mut plan = crate::session_unit::Plan::default();
        // The frame's type is read first, borrowing it: only a frame the carrier is told of is
        // read whole.
        if let Some(head) = Head::read(frame) {
            plan.end = self
                .rewrite_for_caller(&head, frame, &mut Playback::default(), &mut plan, |_, _| {})
                .is_err();
        }
        plan
    }

    /// The one frame the bridge writes the caller for `frame`, where it writes at most one (model
    /// audio of no item, so no mark; a barge-in): the tests' reading.
    #[cfg(test)]
    #[must_use]
    pub fn to_caller(&mut self, frame: &[u8]) -> Option<Bytes> {
        let mut plan = self.carry(frame);
        assert!(plan.to_far_end.is_empty(), "{plan:?}");
        assert!(plan.to_caller.len() <= 1, "{plan:?}");
        plan.to_caller.pop()
    }

    /// One far-end frame whose head the caller already read as `head`, rewritten into the
    /// carrier's envelope and written to `to` as the caller's: model audio becomes a Twilio media
    /// event and the mark `playback` names for it, and the far end's barge-in clears the carrier.
    /// Give each requested cut to the session to write in the far end's dialect.
    pub fn rewrite_for_caller(
        &mut self,
        head: &Head<'_>,
        frame: &[u8],
        playback: &mut Playback,
        to: &mut dyn Carry,
        mut truncate: impl FnMut(Cut<'_>, &mut dyn Carry),
    ) -> Result<(), PlaybackLimit> {
        match head.ty {
            Some("response.output_audio.delta" | "response.audio.delta") => {
                self.relay_audio(frame, playback, to)?;
            }
            Some("response.output_audio.done" | "response.audio.done") => {
                let arena = bumpalo::Bump::new();
                if let Some(top) = Lite::read_in(frame, &arena).filter(truncatable_content) {
                    if let Some(cut) =
                        text(&top, "item_id").and_then(|id| playback.audio_done(id, Self::AUDIO))
                    {
                        truncate(cut, to);
                    }
                }
            }
            Some("response.output_item.added" | "response.output_item.done") => {
                let opened = head.ty == Some("response.output_item.added");
                if !opened || self.envelope.is_some() {
                    if let Some(id) = playback_item_id(frame, opened)? {
                        if opened {
                            playback.announced(&id)?;
                        } else {
                            playback.item_done(&id);
                        }
                    }
                }
            }
            Some("input_audio_buffer.speech_started") => {
                if let Some(envelope) = self.envelope.as_ref() {
                    to.caller(&envelope.clear);
                }
                playback.barge_in(Self::AUDIO, |cut| truncate(cut, to));
            }
            Some("error") if !self.told_provider_error => {
                self.told_provider_error = true;
                let arena = bumpalo::Bump::new();
                let top = Lite::read_in(frame, &arena);
                let error = top.as_ref().and_then(|event| event.get("error"));
                let field = |key| Loggable(error.and_then(|e| text(e, key)).unwrap_or("unknown"));
                tracing::warn!(
                    error_type = %field("type"),
                    code = %field("code"),
                    client_event_id = %field("event_id"),
                    "Realtime reported an error on the telephony call"
                );
            }
            // Tool names, arguments and other provider events stay off the carrier.
            _ => {}
        }
        Ok(())
    }

    /// Model audio goes to the carrier as media followed by a mark for named items. A cut
    /// item's audio stays suppressed.
    fn relay_audio(
        &mut self,
        frame: &[u8],
        playback: &mut Playback,
        to: &mut dyn Carry,
    ) -> Result<(), PlaybackLimit> {
        let mut arena = std::mem::take(&mut self.arena);
        let result = self.relay_audio_in(frame, playback, to, &arena);
        reset_frame_arena(&mut arena);
        self.arena = arena;
        result
    }

    fn relay_audio_in(
        &mut self,
        frame: &[u8],
        playback: &mut Playback,
        to: &mut dyn Carry,
        arena: &bumpalo::Bump,
    ) -> Result<(), PlaybackLimit> {
        let Some(envelope) = self.envelope.as_ref() else {
            return Ok(());
        };
        // The frame is read whole (as `Lite::read` reads it), for its `delta` and `item_id`.
        let top = Lite::read_in(frame, arena);
        let parsed = top.as_ref().and_then(|top| {
            let audio = text(top, "delta")?;
            Some((top, audio, base64_shape(audio)?))
        });
        let Some((top, audio, shape)) = parsed else {
            if !std::mem::replace(&mut self.told_unreadable, true) {
                tracing::warn!("the carrier hears a gap because the model audio delta could not be read as base64");
            }
            return Ok(());
        };
        let len = shape.decoded_len;
        let mark = match text(top, "item_id") {
            Some(item_id) => match playback.relay(item_id, len, truncatable_content(top))? {
                Some(mark) => Some(mark),
                None => return Ok(()),
            },
            None => None,
        };
        let sid = envelope.quoted_sid();
        self.out.reserve(
            MEDIA_HEAD.len()
                + sid.len()
                + MEDIA_PAYLOAD.len()
                + len.div_ceil(3) * 4
                + MEDIA_SUFFIX.len(),
        );
        self.out.put_slice(MEDIA_HEAD);
        self.out.put_slice(sid);
        self.out.put_slice(MEDIA_PAYLOAD);
        // The base64 reader accepts folded data. The carrier payload is plain base64.
        if shape.has_whitespace {
            for digit in audio.bytes().filter(|b| !b.is_ascii_whitespace()) {
                self.out.put_u8(digit);
            }
        } else {
            self.out.put_slice(audio.as_bytes());
        }
        self.out.put_slice(MEDIA_SUFFIX);
        to.caller(&self.out);
        self.out.clear();
        if let Some(mark) = mark {
            self.out.put_slice(MARK_HEAD);
            self.out.put_slice(sid);
            self.out.put_slice(MARK_NAME);
            if write!(self.out, "{mark}").is_ok() {
                self.out.put_slice(MARK_SUFFIX);
                to.caller(&self.out);
            }
            self.out.clear();
        }
        if self.out.capacity() > MAX_RETAINED_FRAME_BYTES {
            self.out = BytesMut::new();
        }
        Ok(())
    }
}

/// The call-constant pieces of every envelope the bridge writes to the caller, the `streamSid`
/// JSON-escaped once.
#[derive(Debug)]
struct Envelope {
    /// The complete clear frame, including the only retained escaped copy of the identifier.
    clear: Bytes,
}

impl Envelope {
    fn quoted_sid(&self) -> &[u8] {
        &self.clear[CLEAR_HEAD.len()..self.clear.len() - 1]
    }
}

const CLEAR_HEAD: &[u8] = br#"{"event":"clear","streamSid":"#;
const MEDIA_HEAD: &[u8] = br#"{"event":"media","streamSid":"#;
const MEDIA_PAYLOAD: &[u8] = br#","media":{"payload":""#;
const MARK_HEAD: &[u8] = br#"{"event":"mark","streamSid":"#;
const MARK_NAME: &[u8] = br#","mark":{"name":""#;

/// The tail a media frame closes its payload, `media` object and frame with.
const MEDIA_SUFFIX: &[u8] = br#""}}"#;

/// The tail a mark frame closes its name, `mark` object and frame with.
const MARK_SUFFIX: &[u8] = br#""}}"#;

#[cfg(test)]
#[path = "tests/twilio_tests.rs"]
mod twilio_tests;
