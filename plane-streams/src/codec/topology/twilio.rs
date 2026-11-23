// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! Call state connecting a carrier's typed events to the provider codec.

use crate::codec::ir::codec::{peek::Head, WireEvent};
use crate::codec::ir::media::AudioFormat;
use crate::dialect::twilio_media_streams::{read, write, FORMAT};
use crate::dialect::{read_model_event, write_model_event};
use crate::ir::event::{Carrier, Down, Part, Up};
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
    told_unreadable: bool,
    out: BytesMut,
}

#[derive(Debug, PartialEq, Eq)]
pub enum CallerStep {
    Dropped(Dropped),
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

    pub fn caller_event(&mut self, frame: &[u8]) -> CallerStep {
        let arena = bumpalo::Bump::new();
        let read::Frame { stream_sid, event } = match read::up(frame, &arena) {
            Ok(frame) => frame,
            Err(read::Error::Unknown(_)) => return CallerStep::Nothing,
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
            Up::Carrier(Carrier::Start { .. }) => {
                if stream_sid.is_empty() {
                    return refused(read::Error::Malformed);
                }
                #[cfg(test)]
                crate::counts::bump(&crate::counts::SID_ESCAPES);
                self.stream = Some((
                    stream_sid.to_owned(),
                    write::Envelope::new(stream_sid, &mut self.out),
                ));
                CallerStep::Nothing
            }
            Up::Audio(chunk) => {
                let Some((_, audio_len)) = write::audio(*chunk) else {
                    return refused(read::Error::BadPayload);
                };
                if !bound {
                    return CallerStep::Nothing;
                }
                if write_model_event(&event, &mut self.out).is_none() {
                    return CallerStep::Refused;
                }
                CallerStep::Append {
                    frame: WireEvent(self.out.split().freeze()),
                    audio_len,
                }
            }
            Up::Carrier(Carrier::Stop) => CallerStep::Stop,
            Up::Carrier(Carrier::Mark(name)) => match Mark::read(name) {
                Some(mark) if bound => CallerStep::Played(mark),
                Some(_) => CallerStep::Nothing,
                None => self
                    .drop_event(Direction::Request, "mark")
                    .map_or(CallerStep::Nothing, CallerStep::Dropped),
            },
            Up::Carrier(Carrier::Dtmf(_)) => self
                .drop_event(Direction::Request, "dtmf")
                .map_or(CallerStep::Nothing, CallerStep::Dropped),
            Up::Carrier(Carrier::Connected) => CallerStep::Nothing,
            _ => CallerStep::Refused,
        }
    }

    /// Render the provider's typed event for the carrier. Return true when
    /// playback was interrupted so the session can truncate the provider item.
    pub fn rewrite_for_caller(
        &mut self,
        head: &Head<'_>,
        frame: &[u8],
        playback: &mut Playback,
        to: &mut dyn Carry,
    ) -> bool {
        let arena = bumpalo::Bump::new();
        if head.ty.is_none() {
            return false;
        }
        let Some(event) = read_model_event(frame, &arena, FORMAT) else {
            return false;
        };
        match event.kind {
            Down::AudioDelta { position, chunk } => {
                let Some((_, envelope)) = &self.stream else {
                    return false;
                };
                let Some(len) = envelope.media(chunk, &mut self.out) else {
                    if !self.told_unreadable {
                        self.told_unreadable = true;
                        tracing::warn!(
                            "the far end sent unreadable model audio; the carrier hears a gap"
                        );
                    }
                    return false;
                };
                let mark = if let Some(item_id) = position.item_id {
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
                if let Some(mark) = mark {
                    envelope.mark(mark, &mut self.out);
                    to.caller(&self.out);
                    self.out.clear();
                }
                false
            }
            Down::SpeechStarted { .. } | Down::Interrupted => {
                if let Some((_, envelope)) = &self.stream {
                    to.caller(&envelope.clear);
                }
                true
            }
            Down::ToolCall { .. } => {
                self.drop_tool_call(to);
                false
            }
            Down::ItemAdded(item) | Down::ItemDone(item)
                if item.parts.iter().any(|p| matches!(p, Part::ToolCall(_))) =>
            {
                self.drop_tool_call(to);
                false
            }
            _ => false,
        }
    }

    fn drop_tool_call(&mut self, to: &mut dyn Carry) {
        if let Some(dropped) = self.drop_event(Direction::Response, "tool_call") {
            to.degraded(dropped);
        }
    }

    #[cfg(test)]
    pub fn carry(&mut self, frame: &[u8]) -> crate::session_unit::Plan {
        let mut plan = crate::session_unit::Plan::default();
        if let Some(head) = Head::read(frame) {
            self.rewrite_for_caller(&head, frame, &mut Playback::default(), &mut plan);
        }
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
