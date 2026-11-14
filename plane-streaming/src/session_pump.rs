// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! The session pump: what one live session does with each frame, in both directions, sans I/O.

use std::borrow::Cow;

use crate::codec::ir::codec::peek::{Head, Lite};
use crate::codec::ir::codec::{DuplexReader, Metered, WireEvent};
use crate::codec::ir::config::SessionConfig;
use crate::codec::ir::media::AudioFormat;
use crate::codec::ir::usage::IrDuplexUsage;
use crate::session::TurnCounters;
use crate::splice::{splice, LockedKeys, Rule};

/// The reason code of the error frame a session past its configured ceiling is closed with.
pub const SESSION_CEILING_REASON: &str = "session_expired";

/// ONE FRAME'S PLAN: what the caller carries to each side, and whether the session ends.
#[derive(Debug, Default)]
pub struct Outbound {
    /// Frames bound for the far end.
    pub upstream: Vec<WireEvent>,
    /// Frames bound for the caller.
    pub downlink: Vec<WireEvent>,
    /// The session must close: its turn sink answered that it may not continue.
    pub close: bool,
    /// The far end reported usage the reader could not read: the turn bills the plane's floor.
    pub usage_unreadable: bool,
}

/// Where a closed turn goes: its usage and its counters.
pub trait TurnSink {
    /// One turn closed.
    fn turn_closed(&mut self, usage: Option<&IrDuplexUsage>, counters: TurnCounters) -> bool;
}

/// The session pump over the session's codec `C`.
#[derive(Debug)]
pub struct SessionPump<C> {
    codec: C,
    turn: TurnCounters,
    /// The locked `session` config: its keys are spliced over a caller's own.
    locked_config: Option<SessionConfig>,
    /// The format uplink audio is counted in when a frame's wire states none: the locked config's
    /// input format, else the one the caller's session update states, else PCM16.
    audio_in: AudioFormat,
    /// The governed splices every caller frame takes under the lock, built once at the lock.
    rules: Vec<Rule>,
    /// Whether the session already said, once, that it refused a caller's audio it cannot meter.
    told_unmeterable: bool,
    /// Whether the session already said, once, that it did not relay a caller's frame.
    told_dropped: bool,
}

impl<C> SessionPump<C>
where
    C: DuplexReader + LockedKeys,
{
    /// A pump over `codec`, locked to `locked_config` when one is given.
    pub fn new(codec: C, locked_config: Option<SessionConfig>) -> Self {
        let audio_in = locked_config
            .as_ref()
            .and_then(|c| c.input_audio_format)
            .unwrap_or(AudioFormat::Pcm16);
        let rules = match &locked_config {
            Some(locked) => std::iter::once(codec.configure_rule(locked))
                .chain(codec.response_rule(locked))
                .collect(),
            None => Vec::new(),
        };
        SessionPump {
            codec,
            rules,
            turn: TurnCounters::default(),
            locked_config,
            audio_in,
            told_unmeterable: false,
            told_dropped: false,
        }
    }

    /// The error frame a session past its `ceiling_secs` ceiling is told before it closes, in
    /// its dialect; `None` when the dialect has no place to say so.
    pub fn ceiling_error(&mut self, ceiling_secs: u64) -> Option<WireEvent> {
        self.codec
            .ceiling_frame(
                SESSION_CEILING_REASON,
                &format!(
                    "the session reached its configured ceiling of {ceiling_secs} s (streams.session_max_secs)"
                ),
            )
            .map(|frame| WireEvent(frame.into()))
    }

    /// The locked session as a frame that configures the far end, in the shape its socket reads
    /// ([`LockedKeys::locked_frame`]): what a caller-side envelope that configures nothing
    /// itself (the telephony carrier) is translated into.
    pub fn locked_update(&mut self) -> Option<WireEvent> {
        let frame = self.codec.locked_frame(self.locked_config.as_ref()?)?;
        Some(WireEvent(frame.into()))
    }

    /// A frame from the far end.
    #[cfg(test)]
    pub fn on_server_frame(&mut self, frame: WireEvent, sink: &mut dyn TurnSink) -> Outbound {
        let bytes = frame.0.clone();
        self.on_server_frame_read(Head::read(&bytes).as_ref(), frame, sink)
    }

    /// A frame from the far end whose head the caller already read as `head` (`None`: it is not
    /// a JSON object): the frame's one head read, shared with whatever envelope it is relayed in.
    pub fn on_server_frame_read(
        &mut self,
        head: Option<&Head<'_>>,
        frame: WireEvent,
        sink: &mut dyn TurnSink,
    ) -> Outbound {
        let mut out = Outbound::default();
        if frame.0.is_empty() {
            return out;
        }
        for metered in self.codec.meter_head(head, &frame.0) {
            match metered {
                Metered::Usage(u) => {
                    out.usage_unreadable |= u.floor;
                    self.settle_turn(sink, Some(&u), &mut out);
                }
                Metered::Error => self.settle_turn(sink, None, &mut out),
                Metered::ToolOpen => self.turn.open_tool_call(),
            }
        }
        out.downlink.push(frame);
        out
    }

    /// A FRAME FROM THE CALLER.
    pub fn on_client_frame(&mut self, frame: WireEvent) -> Outbound {
        let mut out = Outbound::default();

        let mut switch = None;

        // A frame the meter cannot read (not JSON, or more values than it reads) is never
        // relayed: whatever audio it carries could not be counted.
        let Some(read) = Lite::read(&frame.0) else {
            self.dropped("it is not a JSON frame the meter reads");
            return out;
        };
        let plain =
            Lite::keys(&read).is_some_and(|mut keys| !keys.any(|k| C::GOVERNED.contains(&k)));
        if !plain {
            let locked_format = self
                .locked_config
                .as_ref()
                .and_then(|c| c.input_audio_format);
            let Ok(named) = self.codec.uplink_format(&frame.0) else {
                self.dropped("it names an uplink audio format the plane cannot meter");
                return out;
            };
            match (locked_format, named) {
                (Some(locked), Some(named)) if locked != named => {
                    self.dropped("it names an uplink audio format other than the locked one");
                    return out;
                }
                (None, Some(named)) => switch = Some(named),
                _ => {}
            }
            if self.locked_config.is_some() && self.codec.authors_instructions(&frame.0) {
                self.dropped("it authors an instruction the locked session holds");
                return out;
            }
        }

        let mut spliced = None;
        if !plain && !self.rules.is_empty() {
            // A rule with nothing to edit hands the frame back borrowed: only an edit copies it.
            let mut bytes = Cow::Borrowed(&frame.0[..]);
            for rule in &self.rules {
                let edited = match splice(&bytes, rule) {
                    Some(Cow::Borrowed(_)) => None,
                    Some(Cow::Owned(edited)) => Some(edited),
                    None => {
                        self.dropped("its governed object cannot be read as one JSON object");
                        return out;
                    }
                };
                if let Some(edited) = edited {
                    bytes = Cow::Owned(edited);
                }
            }

            if let Cow::Owned(bytes) = bytes {
                if bytes[..] != frame.0[..] {
                    spliced = Some(bytes);
                }
            }
        }

        // One read of the frame's audio: counted only once all of it is known to be countable.
        let mut counted = self.turn;
        let audio_in = switch.unwrap_or(self.audio_in);
        if self
            .codec
            .uplink_audio(&read, &mut |format, len| {
                counted.admit_audio(format.unwrap_or(audio_in), len)
            })
            .is_err()
        {
            if !std::mem::replace(&mut self.told_unmeterable, true) {
                tracing::warn!(
                    "a caller frame carries audio the streaming plane cannot meter (a format \
                     other than the PCM rates it counts, or data that does not decode); the \
                     frame is not relayed, and nor is any like it on this session"
                );
            }
            return out;
        }

        if let Some(named) = switch {
            self.audio_in = named;
        }
        self.turn = counted;
        out.upstream.push(match spliced {
            Some(bytes) => WireEvent(bytes.into()),
            None => frame,
        });
        out
    }

    /// A caller frame known to be the dialect's plain uplink append
    /// (`{"type":"input_audio_buffer.append","audio":"…"}`, no governed member) whose audio its
    /// writer already counted as `audio_len` decoded bytes ([`DuplexReader::KNOWN_APPEND`]): the
    /// tail [`Self::on_client_frame`] runs for such a frame (nothing to splice, nothing to refuse,
    /// the audio counted in the session's format), without reading the frame again.
    pub fn on_client_append(&mut self, frame: WireEvent, audio_len: usize) -> Outbound {
        debug_assert!(
            C::KNOWN_APPEND,
            "only a dialect whose append the writer knows"
        );
        self.turn.admit_audio(self.audio_in, audio_len);
        Outbound {
            upstream: vec![frame],
            ..Outbound::default()
        }
    }

    /// A caller frame is not relayed because `why`: said once per session (a caller cannot fill
    /// the log), the frame dropped.
    fn dropped(&mut self, why: &str) {
        if !std::mem::replace(&mut self.told_dropped, true) {
            tracing::warn!(
                "a caller frame is not relayed: {why}; no later frame this session drops is said"
            );
        }
    }

    /// Close the open turn: its usage and counters go to `sink`; a sink that refuses to
    /// continue closes the session.
    fn settle_turn(
        &mut self,
        sink: &mut dyn TurnSink,
        usage: Option<&IrDuplexUsage>,
        out: &mut Outbound,
    ) {
        let counters = self.turn.close();
        if !sink.turn_closed(usage, counters) {
            out.close = true;
        }
    }

    /// The open turn's counters as they stand: what [`Self::settle_open_turn`] would settle now.
    #[must_use]
    pub fn open_turn(&self) -> TurnCounters {
        self.turn
    }

    /// The session ends with a turn open: the turn's counters settle, once.
    pub fn settle_open_turn(&mut self, sink: &mut dyn TurnSink) {
        if self.turn.is_empty() {
            return;
        }
        let mut out = Outbound::default();
        self.settle_turn(sink, None, &mut out);
    }
}

#[cfg(test)]
#[path = "tests/session_pump_tests.rs"]
mod tests;
