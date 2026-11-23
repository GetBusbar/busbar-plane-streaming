// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! Call state connecting a carrier's typed events to the provider codec.

use crate::codec::ir::codec::WireEvent;
use crate::codec::ir::media::AudioFormat;
use crate::dialect::twilio_media_streams::{read, write, FORMAT};
use crate::dialect::ModelAudio;
use crate::ir::bridge::{Converter, Limits, Queue};
use crate::ir::event::{Carrier, Down, Part, Payload, Up};
use crate::ir::seam::{Direction, Dropped, Drops, Seam};
use crate::playback::{Mark, Playback};
use crate::session_unit::Carry;
#[cfg(test)]
use bytes::Bytes;
use bytes::BytesMut;

#[derive(Debug)]
struct AudioFilters {
    uplink: Converter,
    downlink: Converter,
}

#[derive(Debug)]
pub struct TwilioBridge {
    model: ModelAudio,
    conversion: Option<Box<AudioFilters>>,
    pub limits: Limits,
    awaiting_setup: bool,
    held: Queue,
    held_audio: usize,
    pub closed: bool,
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

#[cfg(test)]
impl Default for TwilioBridge {
    fn default() -> Self {
        Self::new(crate::provider::OPENAI_REALTIME)
    }
}

impl TwilioBridge {
    pub fn new(dialect: &'static str) -> Self {
        let model = ModelAudio::for_dialect(dialect);
        Self {
            model,
            conversion: model.pcm.then(|| {
                Box::new(AudioFilters {
                    uplink: Converter::new(Self::AUDIO, true),
                    downlink: Converter::new(Self::AUDIO, false),
                })
            }),
            limits: Limits::default(),
            awaiting_setup: model.pcm,
            held: Queue::default(),
            held_audio: 0,
            closed: false,
            drops: Drops::default(),
            stream: None,
            out: BytesMut::new(),
        }
    }

    /// A ready provider receives all admitted audio in order. Bill its source bytes once.
    pub fn flush_ready(&mut self, to: &mut dyn Carry) -> usize {
        if self.awaiting_setup || self.closed {
            return 0;
        }
        for frame in self.held.drain() {
            to.far_end(&frame);
        }
        std::mem::take(&mut self.held_audio)
    }
    pub const AUDIO: AudioFormat = AudioFormat::G711Ulaw;

    pub fn started(&self) -> bool {
        self.stream.is_some()
    }

    fn drop_event(&mut self, direction: Direction, path: &'static str) -> Option<Dropped> {
        self.drops
            .scope(Seam {
                direction,
                ingress: "twilio_media_streams",
                egress: self.model.dialect,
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
                let Some((payload, audio_len)) = write::audio(*chunk) else {
                    return refused(read::Error::BadPayload);
                };
                if !bound {
                    return CallerStep::Nothing;
                }
                if self.awaiting_setup
                    && (self.held_audio.saturating_add(audio_len) as u64)
                        > u64::from(self.limits.held_audio_ms) * Self::AUDIO.bytes_per_ms()
                {
                    return Self::overflow();
                }
                let chunk = match self.conversion.as_mut() {
                    Some(conversion) => {
                        let Some((data, _)) = conversion.uplink.convert(payload, true) else {
                            return refused(read::Error::BadPayload);
                        };
                        crate::ir::event::Chunk {
                            format: crate::ir::event::AudioFormat {
                                encoding: "pcm_s16le",
                                rate: 16_000,
                                channels: 1,
                            },
                            payload: Payload::Base64(data),
                        }
                    }
                    None => *chunk,
                };
                if (self.model.write)(&chunk, &mut self.out).is_none() {
                    return CallerStep::Refused;
                }
                self.note_request(to, "media.streamSid");
                let frame = WireEvent(self.out.split().freeze());
                if self.awaiting_setup {
                    let ticks = (audio_len as u64).saturating_mul(48) / Self::AUDIO.bytes_per_ms();
                    if !self.held.push(
                        &frame.0,
                        ticks,
                        self.limits.held_events,
                        self.limits.held_bytes,
                        u64::from(self.limits.held_audio_ms) * 48,
                    ) {
                        return Self::overflow();
                    }
                    self.held_audio += audio_len;
                    CallerStep::Nothing
                } else {
                    CallerStep::Append { frame, audio_len }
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

    fn overflow() -> CallerStep {
        tracing::warn!(
            diag = u64::from(crate::reply::BRIDGE_OVERFLOW),
            "carrier audio exceeded the setup queue"
        );
        CallerStep::Refused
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
        let Some(event) = (self.model.read)(frame, &arena, FORMAT) else {
            return false;
        };
        self.render(&event.kind, playback, to)
    }

    fn render(&mut self, event: &Down<'_>, playback: &mut Playback, to: &mut dyn Carry) -> bool {
        match event {
            Down::Batch(events) => {
                let mut interrupted = false;
                for event in *events {
                    interrupted |= self.render(event, playback, to);
                    if self.closed {
                        break;
                    }
                }
                return interrupted;
            }
            Down::Ready(_) if self.started() => self.awaiting_setup = false,
            Down::GoAway { .. } | Down::Closed { .. } => {
                self.closed = true;
                return false;
            }
            Down::Error { .. } if self.awaiting_setup => {
                tracing::warn!(
                    diag = u64::from(crate::reply::BRIDGE_UNAVAILABLE),
                    "provider refused carrier setup"
                );
                self.closed = true;
                return false;
            }
            _ if self.awaiting_setup => return false,
            Down::SpeechStarted { .. } if self.model.pcm => return false,
            Down::ItemAdded(item) if self.conversion.is_some() => {
                for part in item.parts {
                    match part {
                        Part::Audio { chunk, .. } => self.render_pcm(*chunk, playback, to),
                        Part::ToolCall(_) => self.note_response(to, "function_call"),
                        Part::Text { .. } => self.note_response(to, "text"),
                        _ => {}
                    }
                }
                return false;
            }

            _ => {}
        }
        let envelope = self.stream.as_ref().map(|(_, envelope)| envelope);
        match write::down(event, envelope, &mut self.out) {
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
                if let Some(conversion) = &mut self.conversion {
                    conversion.downlink.reset();
                    if playback.barge_in(Self::AUDIO).is_some() {
                        self.note_request(to, "truncate");
                    }
                    return false;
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

    /// A playback checkpoint carries a completed output item's screening facts.
    /// Its echo acknowledges the current playback position.
    pub(crate) fn output_mark(&mut self, mark: Mark, to: &mut dyn Carry) {
        if let Some((_, envelope)) = &self.stream {
            envelope.mark(mark, &mut self.out);
            to.caller(&self.out);
            self.out.clear();
        }
    }

    fn note_response(&mut self, to: &mut dyn Carry, path: &'static str) {
        if let Some(dropped) = self.drop_event(Direction::Response, path) {
            to.degraded(dropped);
        }
    }

    fn render_pcm(
        &mut self,
        chunk: crate::ir::event::Chunk<'_>,
        playback: &mut Playback,
        to: &mut dyn Carry,
    ) {
        let (Some((_, envelope)), Some(conversion)) = (&self.stream, &mut self.conversion) else {
            return;
        };
        let Payload::Base64(data) = chunk.payload else {
            return;
        };
        if chunk.format.encoding != "pcm_s16le"
            || chunk.format.channels != 1
            || chunk.format.rate != 24_000
        {
            self.note_response(to, "delta");
            return;
        }
        let Some((data, _)) = conversion.downlink.convert(data, false) else {
            self.note_response(to, "delta");
            return;
        };
        let chunk = crate::ir::event::Chunk {
            format: FORMAT,
            payload: Payload::Base64(data),
        };
        if matches!(chunk.payload, Payload::Base64("")) {
            return;
        }
        let Some(len) = envelope.media(chunk, &mut self.out) else {
            return;
        };
        to.caller(&self.out);
        self.out.clear();
        envelope.mark(playback.relay_unnamed(len), &mut self.out);
        to.caller(&self.out);
        self.out.clear();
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
