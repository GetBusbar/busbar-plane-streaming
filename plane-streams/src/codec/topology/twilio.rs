// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! Call state connecting a carrier's typed events to the provider codec.

use crate::codec::ir::codec::{peek::reset_frame_arena, WireEvent};
use crate::codec::ir::media::AudioFormat;
use crate::dialect::twilio_media_streams::{read, write, FORMAT};
use crate::dialect::ModelAudio;
use crate::ir::bridge::{Converter, Limits, Queue};
use crate::ir::event::{Carrier, Down, Part, Payload, Up};
use crate::ir::seam::{Direction, Dropped, Drops, Seam};
use crate::playback::{Cut, Mark, Playback, PlaybackLimit};
use crate::session_unit::Carry;
#[cfg(test)]
use bytes::Bytes;
use bytes::BytesMut;

/// Carrier scratch above this is released after the frame is delivered.
const MAX_RETAINED_FRAME_BYTES: usize = 64 * 1024;

/// The provider's event that says it took the locked session.
const LOCK_TAKEN: &str = "session.updated";

// Maximum streamSid length (8 KiB UTF-8); repeated on every outbound carrier frame.
const MAX_STREAM_SID_BYTES: usize = 8 * 1024;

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
    /// A far end that takes the call's audio at once has not yet taken the locked session: its
    /// refusal would leave the call on the provider's own defaults.
    lock_pending: bool,
    held: Queue,
    held_audio: usize,
    /// Remaining time from a provider notice, consumed by the host's monotonic timer.
    pub(crate) go_away_ns: Option<u64>,
    pub closed: bool,
    arena: bumpalo::Bump,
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

/// A nonnegative ProtoJSON Duration, to nanosecond precision. An unreadable notice
/// leaves the call running until the provider closes the connection.
fn remaining_ns(value: &str) -> Option<u64> {
    let value = value.strip_suffix('s')?;
    let (seconds, fraction) = match value.split_once('.') {
        Some((s, f)) if (1..=9).contains(&f.len()) && f.bytes().all(|b| b.is_ascii_digit()) => {
            (s, f.parse::<u64>().ok()? * 10_u64.pow(9 - f.len() as u32))
        }
        Some(_) => return None,
        None => (value, 0),
    };
    if !seconds.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    seconds
        .parse::<u64>()
        .ok()?
        .checked_mul(1_000_000_000)?
        .checked_add(fraction)
}

fn refused(why: &read::Error<'_>) -> CallerStep {
    crate::log_bridge::plane_warn!("the telephony carrier's frame ends the call: {why}");
    CallerStep::Refused
}

/// The named item id of a provider item event read without the typed tree, its content beyond the
/// node budget: for an announcement only an assistant message's. An announced id above the
/// playback id limit cannot be tracked and ends the call, as a typed one does.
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
        return if opened { Err(PlaybackLimit) } else { Ok(None) };
    }
    Ok(text_of(raw))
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
            lock_pending: !model.pcm,
            held: Queue::default(),
            held_audio: 0,
            go_away_ns: None,
            closed: false,
            arena: bumpalo::Bump::new(),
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

    fn with_arena<T>(&mut self, read: impl FnOnce(&mut Self, &bumpalo::Bump) -> T) -> T {
        let mut arena = std::mem::take(&mut self.arena);
        let result = read(self, &arena);
        reset_frame_arena(&mut arena);
        self.arena = arena;
        result
    }

    pub fn caller_piece(&mut self, frame: &[u8], to: &mut dyn Carry) -> CallerStep {
        self.with_arena(|bridge, arena| bridge.caller_piece_in(frame, arena, to))
    }

    fn caller_piece_in(
        &mut self,
        frame: &[u8],
        arena: &bumpalo::Bump,
        to: &mut dyn Carry,
    ) -> CallerStep {
        let read::Frame {
            stream_sid, event, ..
        } = match read::up_facts(frame, arena) {
            Ok(frame) => frame,
            Err(read::Error::Unknown(_)) => return self.omitted(to, "event"),
            Err(read::Error::FormatMismatch { .. }) if self.started() => {
                return CallerStep::Nothing
            }
            Err(why) => return refused(&why),
        };
        let bound = self
            .stream
            .as_ref()
            .is_some_and(|(sid, _)| sid == stream_sid);
        match &event.kind {
            Up::Carrier(Carrier::Start { .. }) if self.started() => CallerStep::Nothing,
            Up::Carrier(Carrier::Start { format, .. }) => {
                if *format != FORMAT {
                    return refused(&read::Error::FormatMismatch {
                        encoding: format.encoding,
                        sample_rate: u64::from(format.rate),
                        channels: u64::from(format.channels),
                    });
                }
                if stream_sid.is_empty() || stream_sid.len() > MAX_STREAM_SID_BYTES {
                    return refused(&read::Error::Malformed);
                }
                #[cfg(test)]
                crate::counts::bump(&crate::counts::SID_ESCAPES);
                self.stream = Some((
                    String::from(stream_sid),
                    write::Envelope::new(stream_sid, &mut self.out),
                ));
                self.omitted(to, "start")
            }
            Up::Audio(chunk) => {
                let Some((payload, audio_len)) = write::audio(*chunk) else {
                    return refused(&read::Error::BadPayload);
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
                            return refused(&read::Error::BadPayload);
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
            // Stops for an unbound stream are ignored; unbound or unnamed stops end the call.
            Up::Carrier(Carrier::Stop) if !stream_sid.is_empty() && self.started() && !bound => {
                CallerStep::Nothing
            }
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
        crate::log_bridge::plane_warn!(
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

    /// Render the provider's typed event for the carrier. Each cut playback requests (a barge-in
    /// over unheard audio, or a deferred cut released when the item's first part finishes) goes
    /// to `truncate` for the session to write in the far end's dialect. `Err`: a further named
    /// item could not be tracked, and the call ends before its audio is relayed. `tree` is the
    /// frame already parsed, where the meter's head read parsed it.
    pub fn rewrite_for_caller(
        &mut self,
        frame: &[u8],
        tree: Option<&crate::ir::Lite<'_>>,
        playback: &mut Playback,
        to: &mut dyn Carry,
        mut truncate: impl FnMut(Cut<'_>, &mut dyn Carry),
    ) -> Result<(), PlaybackLimit> {
        let result = self.with_arena(|bridge, arena| {
            match (bridge.model.read)(frame, tree, arena, FORMAT) {
                Some(event) => {
                    bridge.lock_pending &= event.wire_kind != LOCK_TAKEN;
                    bridge.render(&event.kind, playback, to, &mut truncate)
                }
                None => bridge.wide_control(frame, arena, playback, to, &mut truncate),
            }
        });
        // Release unusually large carrier scratch after delivery.
        if self.out.capacity() > MAX_RETAINED_FRAME_BYTES {
            self.out = BytesMut::new();
        }
        result
    }

    /// The provider refused the session the call is locked to, so the call ends: it would run on the
    /// provider's own instructions, ceiling and audio format.
    fn setup_refused(&mut self, message: &str) {
        crate::log_bridge::plane_warn!(
            diag = u64::from(crate::reply::BRIDGE_UNAVAILABLE),
            provider = message,
            "provider refused carrier setup"
        );
        self.closed = true;
    }

    /// Track the assistant item `frame` announces while the output gate holds the frame: the
    /// carrier's playback is cut at a barge-in whether or not the announcement was delivered.
    pub(crate) fn announce_held(
        &self,
        frame: &[u8],
        playback: &mut Playback,
    ) -> Result<(), PlaybackLimit> {
        use crate::spans::{last_member, text_of};
        if self.model.pcm || !self.started() {
            return Ok(());
        }
        let kind = last_member(frame, "type")
            .flatten()
            .filter(|raw| raw.len() <= 64);
        if kind.and_then(text_of).as_deref() == Some("response.output_item.added") {
            if let Some(id) = playback_item_id(frame, true)? {
                playback.announced(&id)?;
            }
        }
        Ok(())
    }

    // Valid provider events exceeding the typed tree budget still drive barge-in clears and
    // assistant item tracking without relaying the oversized payload.
    fn wide_control(
        &mut self,
        frame: &[u8],
        arena: &bumpalo::Bump,
        playback: &mut Playback,
        to: &mut dyn Carry,
        truncate: &mut dyn FnMut(Cut<'_>, &mut dyn Carry),
    ) -> Result<(), PlaybackLimit> {
        use crate::spans::{last_member, text_of};
        if self.model.pcm
            || self.awaiting_setup
            || !self.started()
            || !crate::spans::valid_deep_document(frame, arena)
        {
            return Ok(());
        }
        let Some(Some(raw)) = last_member(frame, "type") else {
            return Ok(());
        };
        if raw.len() > 64 {
            return Ok(());
        }
        match text_of(raw).as_deref() {
            Some(LOCK_TAKEN) => self.lock_pending = false,
            Some("error") if self.lock_pending => {
                self.setup_refused("the refusal exceeds the bounded reader");
            }
            Some("input_audio_buffer.speech_started") => {
                if let Some((_, envelope)) = &self.stream {
                    to.caller(&envelope.clear);
                }
                playback.barge_in(Self::AUDIO, |cut| truncate(cut, to));
            }
            Some(kind @ ("response.output_item.added" | "response.output_item.done")) => {
                let opened = kind == "response.output_item.added";
                if let Some(id) = playback_item_id(frame, opened)? {
                    if opened {
                        playback.announced(&id)?;
                    } else {
                        playback.item_done(&id);
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn render(
        &mut self,
        event: &Down<'_>,
        playback: &mut Playback,
        to: &mut dyn Carry,
        truncate: &mut dyn FnMut(Cut<'_>, &mut dyn Carry),
    ) -> Result<(), PlaybackLimit> {
        match event {
            Down::Batch(events) => {
                for event in *events {
                    self.render(event, playback, to, truncate)?;
                    if self.closed {
                        break;
                    }
                }
                return Ok(());
            }
            Down::Ready(_) if self.started() => self.awaiting_setup = false,
            Down::GoAway { time_left } => {
                match remaining_ns(time_left) {
                    Some(0) => self.closed = true,
                    Some(ns) => {
                        self.go_away_ns = Some(self.go_away_ns.map_or(ns, |old| old.min(ns)))
                    }
                    None => {}
                }
                return Ok(());
            }
            Down::Closed { .. } => {
                self.closed = true;
                return Ok(());
            }
            // The lock is sent as the call starts, ahead of its audio, so the first error answers it.
            Down::Error { message, .. }
                if self.awaiting_setup || (self.lock_pending && self.started()) =>
            {
                self.setup_refused(message);
                return Ok(());
            }
            _ if self.awaiting_setup => return Ok(()),
            Down::SpeechStarted { .. } if self.model.pcm => return Ok(()),
            Down::ItemAdded(item) if self.conversion.is_some() => {
                for part in item.parts {
                    match part {
                        Part::Audio { chunk, .. } => self.render_pcm(*chunk, playback, to)?,
                        Part::ToolCall(_) => self.note_response(to, "function_call"),
                        Part::Text { .. } => self.note_response(to, "text"),
                        _ => {}
                    }
                }
                return Ok(());
            }
            // An assistant message is tracked from its announcement, so a clear before its first
            // audio still interrupts it.
            Down::ItemAdded(item) if self.started() => {
                if let (Some(id), Some("assistant")) = (item.id, item.role) {
                    if !item
                        .parts
                        .iter()
                        .any(|part| matches!(part, Part::ToolCall(_)))
                    {
                        playback.announced(id)?;
                    }
                }
            }
            // The item stopped streaming; its queued marks can still be echoed or cleared.
            Down::ItemDone(item) => {
                if let Some(id) = item.id {
                    playback.item_done(id);
                }
            }
            // Realtime truncates only the first content part: a cut withheld until its audio
            // completed is released now.
            Down::AudioDone(position) if position.content_index == Some(0) => {
                if let Some(cut) = position
                    .item_id
                    .and_then(|id| playback.audio_done(id, Self::AUDIO))
                {
                    truncate(cut, to);
                }
            }
            _ => {}
        }
        let part_zero = matches!(
            event,
            Down::AudioDelta { position, .. } if position.content_index == Some(0)
        );
        let envelope = self.stream.as_ref().map(|(_, envelope)| envelope);
        match write::down(event, envelope, &mut self.out) {
            write::Output::Media { item_id, len } => {
                let mark = match item_id.map(|item_id| playback.relay(item_id, len, part_zero)) {
                    Some(Ok(Some(mark))) => Some(mark),
                    // A cut item's audio stays suppressed.
                    Some(Ok(None)) => {
                        self.out.clear();
                        return Ok(());
                    }
                    Some(Err(limit)) => {
                        self.out.clear();
                        return Err(limit);
                    }
                    None => None,
                };
                to.caller(&self.out);
                self.out.clear();
                if let (Some(mark), Some(envelope)) = (mark, envelope) {
                    envelope.mark(mark, &mut self.out);
                    to.caller(&self.out);
                    self.out.clear();
                }
            }
            write::Output::Clear => {
                if let Some(envelope) = envelope {
                    to.caller(&envelope.clear);
                }
                if let Some(conversion) = &mut self.conversion {
                    conversion.downlink.reset();
                    let mut cut = false;
                    playback.barge_in(Self::AUDIO, |_| cut = true);
                    if cut {
                        self.note_request(to, "truncate");
                    }
                } else {
                    playback.barge_in(Self::AUDIO, |cut| truncate(cut, to));
                }
            }
            write::Output::Omitted(path) => {
                if let Some(dropped) = self.drop_event(Direction::Response, path) {
                    to.degraded(dropped);
                }
            }
            write::Output::Nothing => {}
        }
        Ok(())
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
    ) -> Result<(), PlaybackLimit> {
        let (Some((_, envelope)), Some(conversion)) = (&self.stream, &mut self.conversion) else {
            return Ok(());
        };
        let Payload::Base64(data) = chunk.payload else {
            return Ok(());
        };
        if chunk.format.encoding != "pcm_s16le"
            || chunk.format.channels != 1
            || chunk.format.rate != 24_000
        {
            self.note_response(to, "delta");
            return Ok(());
        }
        let Some((data, _)) = conversion.downlink.convert_protojson(data, false) else {
            self.note_response(to, "delta");
            return Ok(());
        };
        let chunk = crate::ir::event::Chunk {
            format: FORMAT,
            payload: Payload::Base64(data),
        };
        if matches!(chunk.payload, Payload::Base64("")) {
            return Ok(());
        }
        let Some(len) = envelope.media(chunk, &mut self.out) else {
            return Ok(());
        };
        let mark = match playback.relay_unnamed(len) {
            Ok(mark) => mark,
            Err(limit) => {
                self.out.clear();
                return Err(limit);
            }
        };
        to.caller(&self.out);
        self.out.clear();
        if let Some(mark) = mark {
            envelope.mark(mark, &mut self.out);
            to.caller(&self.out);
            self.out.clear();
        }
        Ok(())
    }

    #[cfg(test)]
    pub fn carry(&mut self, frame: &[u8]) -> crate::session_unit::Plan {
        let mut plan = crate::session_unit::Plan::default();
        let mut playback = Playback::default();
        let _ = self.rewrite_for_caller(frame, None, &mut playback, &mut plan, |_, _| {});
        plan
    }

    #[cfg(test)]
    pub fn carry_to_caller(&mut self, frame: &[u8]) -> Option<Bytes> {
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
