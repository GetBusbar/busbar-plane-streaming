// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! Call state connecting a carrier's typed events to the provider codec.

use crate::codec::ir::codec::WireEvent;
use crate::codec::ir::media::AudioFormat;
use crate::dialect::twilio_media_streams::{read, write, FORMAT};
use crate::dialect::{read_model_event, write_model_audio};
use crate::ir::event::{Carrier, Up};
use crate::ir::seam::{Direction, Dropped, Drops, Seam};
use crate::playback::{Mark, Playback};
use crate::session_unit::Carry;
#[cfg(test)]
use bytes::Bytes;
use bytes::BytesMut;

#[derive(Debug, Default)]
pub struct TwilioBridge {
    drops: Drops,
    stream: Option<(String, write::Envelope)>,
    out: BytesMut,
}

#[derive(Debug, PartialEq, Eq)]
pub enum CallerStep {
    Append { frame: WireEvent, audio_len: usize },
    Stop,
    Refused,
    Played(Mark),
    Nothing,
}

fn refused(why: read::Error<'_>) -> CallerStep {
    tracing::warn!("the telephony carrier's frame ends the call: {why}");
    CallerStep::Refused
}

impl TwilioBridge {
    pub const AUDIO: AudioFormat = AudioFormat::G711Ulaw;

    pub fn started(&self) -> bool {
        self.stream.is_some()
    }

    fn drop_event(&mut self, direction: Direction, path: &'static str) -> Option<Dropped> {
        self.drops
            .scope(Seam {
                direction,
                ingress: "twilio_media_streams",
                egress: "openai_realtime",
            })
            .note(path)
    }

    pub fn caller_piece(&mut self, frame: &[u8], to: &mut dyn Carry) -> CallerStep {
        let arena = bumpalo::Bump::new();
        let read::Frame {
            stream_sid, event, ..
        } = match read::up(frame, &arena) {
            Ok(frame) => frame,
            Err(read::Error::Unknown(_)) => return self.omitted(to, "event"),
            Err(read::Error::FormatMismatch { .. }) if self.started() => {
                return CallerStep::Nothing
            }
            Err(why) => return refused(why),
        };
        let bound = self
            .stream
            .as_ref()
            .is_some_and(|(sid, _)| sid == stream_sid);
        match &event.kind {
            Up::Carrier(Carrier::Start { .. }) if self.started() => CallerStep::Nothing,
            Up::Carrier(Carrier::Start { format, .. }) => {
                if *format != FORMAT {
                    return refused(read::Error::FormatMismatch {
                        encoding: format.encoding,
                        sample_rate: u64::from(format.rate),
                        channels: u64::from(format.channels),
                    });
                }
                if stream_sid.is_empty() {
                    return refused(read::Error::Malformed);
                }
                #[cfg(test)]
                crate::counts::bump(&crate::counts::SID_ESCAPES);
                self.stream = Some((
                    stream_sid.to_owned(),
                    write::Envelope::new(stream_sid, &mut self.out),
                ));
                self.omitted(to, "start")
            }
            Up::Audio(chunk) => {
                let Some((_, audio_len)) = write::audio(*chunk) else {
                    return refused(read::Error::BadPayload);
                };
                if !bound {
                    return CallerStep::Nothing;
                }
                if write_model_audio(chunk, &mut self.out).is_none() {
                    return CallerStep::Refused;
                }
                self.note_request(to, "media.streamSid");
                CallerStep::Append {
                    frame: WireEvent(self.out.split().freeze()),
                    audio_len,
                }
            }
            Up::Carrier(Carrier::Stop) if !stream_sid.is_empty() && !bound => CallerStep::Nothing,
            Up::Carrier(Carrier::Stop) => CallerStep::Stop,
            Up::Carrier(Carrier::Mark(name)) => match Mark::read(name) {
                Some(mark) if bound => CallerStep::Played(mark),
                Some(_) => CallerStep::Nothing,
                None => self.omitted(to, "mark"),
            },
            Up::Carrier(Carrier::Dtmf(_)) => self.omitted(to, "dtmf"),
            Up::Carrier(Carrier::Connected) => self.omitted(to, "connected"),
            _ => CallerStep::Refused,
        }
    }

    fn note_request(&mut self, to: &mut dyn Carry, path: &'static str) {
        if let Some(dropped) = self.drop_event(Direction::Request, path) {
            to.degraded(dropped);
        }
    }

    fn omitted(&mut self, to: &mut dyn Carry, path: &'static str) -> CallerStep {
        self.note_request(to, path);
        CallerStep::Nothing
    }

    #[cfg(test)]
    pub fn caller_event(&mut self, frame: &[u8]) -> CallerStep {
        self.caller_piece(frame, &mut crate::session_unit::Plan::default())
    }

    /// Render the provider's typed event for the carrier. Return true when
    /// playback was interrupted so the session can truncate the provider item.
    pub fn rewrite_for_caller(
        &mut self,
        frame: &[u8],
        playback: &mut Playback,
        to: &mut dyn Carry,
    ) -> bool {
        let arena = bumpalo::Bump::new();
        let Some(event) = read_model_event(frame, &arena, FORMAT) else {
            return false;
        };
        let envelope = self.stream.as_ref().map(|(_, envelope)| envelope);
        match write::down(&event.kind, envelope, &mut self.out) {
            write::Output::Media { item_id, len } => {
                let mark = if let Some(item_id) = item_id {
                    let Some(mark) = playback.relay(item_id, len) else {
                        self.out.clear();
                        return false;
                    };
                    Some(mark)
                } else {
                    None
                };
                to.caller(&self.out);
                self.out.clear();
                if let (Some(mark), Some(envelope)) = (mark, envelope) {
                    envelope.mark(mark, &mut self.out);
                    to.caller(&self.out);
                    self.out.clear();
                }
                false
            }
            write::Output::Clear => {
                if let Some(envelope) = envelope {
                    to.caller(&envelope.clear);
                }
                true
            }
            write::Output::Omitted(path) => {
                if let Some(dropped) = self.drop_event(Direction::Response, path) {
                    to.degraded(dropped);
                }
                false
            }
            write::Output::Nothing => false,
        }
    }

    #[cfg(test)]
    pub fn carry(&mut self, frame: &[u8]) -> crate::session_unit::Plan {
        let mut plan = crate::session_unit::Plan::default();
        self.rewrite_for_caller(frame, &mut Playback::default(), &mut plan);
        plan
    }

    #[cfg(test)]
    pub fn to_caller(&mut self, frame: &[u8]) -> Option<Bytes> {
        let mut plan = self.carry(frame);
        assert!(
            plan.to_far_end.is_empty() && plan.to_caller.len() <= 1,
            "{plan:?}"
        );
        plan.to_caller.pop()
    }
}

#[cfg(test)]
#[path = "tests/twilio_tests.rs"]
mod twilio_tests;
