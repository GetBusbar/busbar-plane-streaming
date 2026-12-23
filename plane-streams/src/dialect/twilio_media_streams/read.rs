// SPDX-License-Identifier: Apache-2.0
//! Read the carrier identity and caller event together from one bounded JSON read.

use super::FORMAT;
use crate::ir::event::{
    AudioFormat, Carrier, Chunk, Dialect, Event, Origin, PathPart, Payload, RawJson, RawMember, Up,
};
use crate::ir::Lite;
use bumpalo::Bump;
use std::fmt;

/// Typed caller event and the connection identity to which it belongs.
#[derive(Debug)]
pub struct Frame<'f> {
    pub(super) fields: &'f [Binding<'f>],
    pub(super) tail: &'f [u8],
    /// Carrier stream identity, empty before the handshake binds the stream.
    pub stream_sid: &'f str,
    /// Borrowed caller facts.
    pub event: Event<'f, Up<'f>>,
}

/// The reason a carrier envelope cannot be read or relayed.
#[derive(Debug, PartialEq, Eq)]
pub enum Error<'f> {
    /// Invalid JSON or a missing required member.
    Malformed,
    /// Unrecognized event discriminator.
    Unknown(&'f str),
    /// Invalid base64 payload.
    BadPayload,
    /// Negotiation outside the accepted telephony format.
    FormatMismatch {
        /// Supplied media encoding.
        encoding: &'f str,
        /// Supplied sampling frequency in Hz.
        sample_rate: u64,
        /// Supplied channel count.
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

/// The stream identity `value` states, if any: one that is not a string identifies nothing.
fn stream_sid<'f>(value: &'f Lite<'_>) -> Result<Option<&'f str>, Error<'f>> {
    match value.get("streamSid") {
        None => Ok(None),
        Some(Lite::Str(sid)) => Ok(Some(sid.as_ref())),
        Some(_) => Err(Error::Malformed),
    }
}

fn count(value: &Lite<'_>, key: &str) -> u64 {
    value
        .get(key)
        .and_then(Lite::as_number)
        .and_then(|(n, _)| n)
        .unwrap_or_default()
}

/// Read a caller envelope with its source members and typed audio or lifecycle facts.
pub fn up<'f>(bytes: &'f [u8], arena: &'f Bump) -> Result<Frame<'f>, Error<'f>> {
    read(bytes, arena, true)
}

/// [`up`] for an envelope that is never written back: its facts alone, under the same refusals.
pub(crate) fn up_facts<'f>(bytes: &'f [u8], arena: &'f Bump) -> Result<Frame<'f>, Error<'f>> {
    read(bytes, arena, false)
}

fn read<'f>(bytes: &'f [u8], arena: &'f Bump, keep: bool) -> Result<Frame<'f>, Error<'f>> {
    let top = arena.alloc(Lite::read_in(bytes, arena).ok_or(Error::Malformed)?);
    let mut sid = stream_sid(top)?.unwrap_or_default();
    let wire_kind = text(top, "event").ok_or(Error::Malformed)?;
    let kind = match wire_kind {
        "connected" => Up::Carrier(Carrier::Connected),
        "start" => {
            let start = top.get("start").ok_or(Error::Malformed)?;
            if let Some(nested_sid) = stream_sid(start)? {
                if !sid.is_empty() && sid != nested_sid {
                    return Err(Error::Malformed);
                }
                sid = nested_sid;
            }
            let media = start.get("mediaFormat").ok_or(Error::Malformed)?;
            let encoding = media.str_at("encoding");
            let sample_rate = count(media, "sampleRate");
            let channels = count(media, "channels");
            let mismatch = Error::FormatMismatch {
                encoding,
                sample_rate,
                channels,
            };
            let (Ok(rate), Ok(channels)) = (u32::try_from(sample_rate), u16::try_from(channels))
            else {
                return Err(mismatch);
            };
            // Translate only the carrier's negotiated spelling into the IR codec word.
            if encoding != "audio/x-mulaw" {
                return Err(mismatch);
            }
            Up::Carrier(Carrier::Start {
                call_id: text(start, "callSid"),
                format: AudioFormat {
                    encoding: FORMAT.encoding,
                    rate,
                    channels,
                },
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
    let mut layout = Layout {
        fields: bumpalo::collections::Vec::new_in(arena),
        raw: bumpalo::collections::Vec::new_in(arena),
        bytes,
        cursor: 0,
    };
    let readable = if keep {
        layout.object(0, top, &[], wire_kind).is_some()
    } else {
        layout.cursor = bytes.len();
        unambiguous(top, wire_kind)
    };
    if !readable {
        return Err(Error::Malformed);
    }
    Ok(Frame {
        fields: layout.fields.into_bump_slice(),
        tail: &bytes[layout.cursor..],
        stream_sid: sid,
        event: Event {
            origin: Origin {
                dialect: Dialect("twilio_media_streams"),
                bytes,
            },
            event_id: None,
            wire_kind,
            kind,
            unmodeled: layout.raw.into_bump_slice(),
        },
    })
}

/// Whether `object` names `name` once, or only with values no reader would take: the refusal
/// [`Layout::object`] makes as it walks.
fn once(object: &Lite<'_>, name: &str, reads: fn(&Lite<'_>) -> bool) -> bool {
    let Lite::Obj(members) = object else {
        return true;
    };
    object.only(name).is_ok()
        || !members
            .iter()
            .any(|(key, value)| key == name && reads(value))
}

/// Whether every member an envelope of `kind` is read from is stated once.
fn unambiguous(top: &Lite<'_>, kind: &str) -> bool {
    fn any(_: &Lite<'_>) -> bool {
        true
    }
    fn object(value: &Lite<'_>) -> bool {
        matches!(value, Lite::Obj(_))
    }
    fn string(value: &Lite<'_>) -> bool {
        matches!(value, Lite::Str(_))
    }
    if !once(top, "event", any) || !once(top, "streamSid", any) {
        return false;
    }
    if !matches!(kind, "start" | "media" | "mark" | "dtmf") {
        return true;
    }
    if !once(top, kind, object) {
        return false;
    }
    let Some(body) = top.get(kind) else {
        return true;
    };
    match kind {
        "start" => {
            once(body, "streamSid", any)
                && once(body, "callSid", string)
                && once(body, "mediaFormat", object)
                && body.get("mediaFormat").is_none_or(|media| {
                    ["encoding", "sampleRate", "channels"]
                        .iter()
                        .all(|name| once(media, name, any))
                })
        }
        "media" => once(body, "payload", any),
        "mark" => once(body, "name", string),
        _ => once(body, "digit", string),
    }
}

/// A source layout keeps only punctuation and unbound values. Modeled values
/// must be supplied by the IR even when the writer receives no original bytes.
#[derive(Debug)]
pub(super) struct Binding<'f> {
    pub before: &'f [u8],
    pub field: Field,
}

#[derive(Debug, Clone, Copy)]
pub(super) enum Field {
    Kind,
    Stream,
    Call,
    Encoding,
    Rate,
    Channels,
    Audio,
    Mark,
    Digit,
}

struct Layout<'f> {
    fields: bumpalo::collections::Vec<'f, Binding<'f>>,
    raw: bumpalo::collections::Vec<'f, crate::ir::event::RawMember<'f>>,
    bytes: &'f [u8],
    cursor: usize,
}

impl<'f> Layout<'f> {
    fn object(
        &mut self,
        at: usize,
        object: &'f Lite<'f>,
        path: &'static [PathPart<'static>],
        kind: &str,
    ) -> Option<()> {
        let Lite::Obj(members) = object else {
            return None;
        };
        let mut members = members.iter();
        let mut valid = true;
        crate::ir::scan(self.bytes, at, |span| {
            let Some((name, value)) = members.next() else {
                valid = false;
                return;
            };
            if !valid {
                return;
            }
            let name = name.as_ref();
            let field = match (path, name) {
                ([], "event") => Field::Kind,
                ([], "streamSid") | ([PathPart::Member("start")], "streamSid") => Field::Stream,
                ([PathPart::Member("start")], "callSid") if matches!(value, Lite::Str(_)) => {
                    Field::Call
                }
                ([PathPart::Member("start"), PathPart::Member("mediaFormat")], "encoding") => {
                    Field::Encoding
                }
                ([PathPart::Member("start"), PathPart::Member("mediaFormat")], "sampleRate") => {
                    Field::Rate
                }
                ([PathPart::Member("start"), PathPart::Member("mediaFormat")], "channels") => {
                    Field::Channels
                }
                ([PathPart::Member("media")], "payload") => Field::Audio,
                ([PathPart::Member("mark")], "name") if matches!(value, Lite::Str(_)) => {
                    Field::Mark
                }
                ([PathPart::Member("dtmf")], "digit") if matches!(value, Lite::Str(_)) => {
                    Field::Digit
                }
                _ => {
                    let nested: Option<&'static [PathPart<'static>]> = match (path, name, kind) {
                        ([], "start", "start") => Some(&[PathPart::Member("start")]),
                        ([], "media", "media") => Some(&[PathPart::Member("media")]),
                        ([], "mark", "mark") => Some(&[PathPart::Member("mark")]),
                        ([], "dtmf", "dtmf") => Some(&[PathPart::Member("dtmf")]),
                        ([PathPart::Member("start")], "mediaFormat", "start") => {
                            Some(&[PathPart::Member("start"), PathPart::Member("mediaFormat")])
                        }
                        _ => None,
                    };
                    if let Some(nested) = nested.filter(|_| matches!(value, Lite::Obj(_))) {
                        valid &= object.only(name).is_ok()
                            && self.object(span.value_start, value, nested, kind).is_some();
                    } else {
                        self.raw.push(RawMember {
                            path,
                            name,
                            value: RawJson(&self.bytes[span.value_start..span.value_end]),
                        });
                    }
                    return;
                }
            };
            if object.only(name).is_err() {
                valid = false;
                return;
            }
            self.fields.push(Binding {
                before: &self.bytes[self.cursor..span.value_start],
                field,
            });
            self.cursor = span.value_end;
        })?;
        (valid && members.next().is_none()).then_some(())
    }
}
