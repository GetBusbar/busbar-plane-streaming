// SPDX-License-Identifier: Apache-2.0
//! Read the carrier identity and caller event together from one bounded JSON read.

use super::FORMAT;
use crate::ir::event::{Carrier, Chunk, Dialect, Event, Origin, Payload, Up};
use crate::ir::Lite;
use bumpalo::Bump;
use std::fmt;

#[derive(Debug)]
pub(crate) struct Frame<'f> {
    pub stream_sid: &'f str,
    pub event: Event<'f, Up<'f>>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Error<'f> {
    Malformed,
    Unknown(&'f str),
    BadPayload,
    FormatMismatch {
        encoding: &'f str,
        sample_rate: u64,
        channels: u64,
    },
}

impl fmt::Display for Error<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Malformed => f.write_str("malformed Twilio Media Streams frame"),
            Self::Unknown(_) => f.write_str("unknown Twilio Media Streams event"),
            Self::BadPayload => f.write_str("Twilio media payload is not valid base64"),
            Self::FormatMismatch {
                encoding,
                sample_rate,
                channels,
            } => {
                f.write_str("Twilio media format refused: ")?;
                for c in encoding.chars().take(64).flat_map(char::escape_debug) {
                    write!(f, "{c}")?;
                }
                write!(
                    f,
                    " {sample_rate}Hz {channels}ch is not g711_ulaw/8000Hz/mono"
                )
            }
        }
    }
}

fn text<'f>(value: &'f Lite<'_>, key: &str) -> Option<&'f str> {
    match value.get(key)? {
        Lite::Str(text) => Some(text.as_ref()),
        _ => None,
    }
}

fn count(value: &Lite<'_>, key: &str) -> u64 {
    value
        .get(key)
        .and_then(Lite::as_number)
        .and_then(|(n, _)| n)
        .unwrap_or_default()
}

pub(crate) fn up<'f>(bytes: &'f [u8], arena: &'f Bump) -> Result<Frame<'f>, Error<'f>> {
    let top = arena.alloc(Lite::read_in(bytes, arena).ok_or(Error::Malformed)?);
    let mut stream_sid = top.str_at("streamSid");
    let wire_kind = text(top, "event").ok_or(Error::Malformed)?;
    let kind = match wire_kind {
        "connected" => Up::Carrier(Carrier::Connected),
        "start" => {
            let start = top.get("start").ok_or(Error::Malformed)?;
            stream_sid = text(start, "streamSid").unwrap_or(stream_sid);
            let media = start.get("mediaFormat").ok_or(Error::Malformed)?;
            let encoding = media.str_at("encoding");
            let sample_rate = count(media, "sampleRate");
            let channels = count(media, "channels");
            if encoding != "audio/x-mulaw"
                || sample_rate != u64::from(FORMAT.rate)
                || channels != u64::from(FORMAT.channels)
            {
                return Err(Error::FormatMismatch {
                    encoding,
                    sample_rate,
                    channels,
                });
            }
            Up::Carrier(Carrier::Start {
                call_id: text(start, "callSid"),
                format: FORMAT,
            })
        }
        "media" => Up::Audio(Chunk {
            format: FORMAT,
            payload: Payload::Base64(
                top.get("media")
                    .and_then(|media| text(media, "payload"))
                    .ok_or(Error::Malformed)?,
            ),
        }),
        "mark" => Up::Carrier(Carrier::Mark(
            top.get("mark")
                .and_then(|m| text(m, "name"))
                .unwrap_or_default(),
        )),
        "dtmf" => Up::Carrier(Carrier::Dtmf(
            top.get("dtmf")
                .and_then(|d| text(d, "digit"))
                .unwrap_or_default(),
        )),
        "stop" => Up::Carrier(Carrier::Stop),
        other => return Err(Error::Unknown(other)),
    };
    Ok(Frame {
        stream_sid,
        event: Event {
            origin: Origin {
                dialect: Dialect("twilio_media_streams"),
                bytes,
            },
            event_id: None,
            wire_kind,
            kind,
            unmodeled: &[],
        },
    })
}
