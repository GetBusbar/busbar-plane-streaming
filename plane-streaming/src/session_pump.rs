// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! The session pump: what one live session does with each frame, in both directions, sans I/O.

use crate::codec::ir::codec::peek::{Head, Lite};
use crate::codec::ir::codec::{DuplexReader, Metered, WireEvent};
use crate::codec::ir::config::SessionConfig;
use crate::codec::ir::media::AudioFormat;
use crate::codec::ir::usage::IrDuplexUsage;
use crate::session::TurnCounters;
use crate::splice::{splice_into, LockedKeys, Rule};

/// The reason code of the error frame a session past its configured ceiling is closed with.
pub const SESSION_CEILING_REASON: &str = "session_expired";

/// ONE FRAME'S PLAN: what the caller carries to each side, and whether the session ends (the
/// tests' view of [`SessionPump::client_frame`] and [`SessionPump::server_frame`]).
#[cfg(test)]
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

impl Outbound {
    /// Empty again, keeping the room its frame lists hold.
    pub fn clear(&mut self) {
        self.upstream.clear();
        self.downlink.clear();
        self.close = false;
        self.usage_unreadable = false;
    }
}

/// Where a closed turn goes: its usage and its counters.
pub trait TurnSink {
    /// One turn closed.
    fn turn_closed(&mut self, usage: Option<&IrDuplexUsage>, counters: TurnCounters) -> bool;
}

/// What a far-end frame settled: whether the session must close, and whether its usage report
/// could not be read.
#[derive(Debug, Default, Clone, Copy)]
pub struct Down {
    /// The session must close: its turn sink answered that it may not continue.
    pub close: bool,
    /// The far end reported usage the reader could not read: the turn bills the plane's floor.
    pub usage_unreadable: bool,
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
    /// The governed splice of the object that configures the session, built once at the lock.
    configure: Option<Rule>,
    /// The governed splice of the object that asks for one response, built once at the lock.
    response: Option<Rule>,
    /// The two buffers a caller frame's splices are written into, in turn, reused frame to frame.
    spliced: [Vec<u8>; 2],
    /// What the far end's frame says that the session meters, reused frame to frame.
    metered: Vec<Metered>,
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
        let (configure, response) = match &locked_config {
            Some(locked) => (
                Some(codec.configure_rule(locked)),
                codec.response_rule(locked),
            ),
            None => (None, None),
        };
        SessionPump {
            codec,
            configure,
            response,
            spliced: [Vec::new(), Vec::new()],
            metered: Vec::new(),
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
            .ceiling_frame(SESSION_CEILING_REASON, ceiling_secs)
            .map(WireEvent)
    }

    /// The locked session as a frame that configures the far end, in the shape its socket reads
    /// ([`LockedKeys::locked_frame`]): what a caller-side envelope that configures nothing
    /// itself (the telephony carrier) is translated into.
    pub fn locked_update(&mut self) -> Option<WireEvent> {
        let frame = self.codec.locked_frame(self.locked_config.as_ref()?)?;
        Some(WireEvent(frame.into()))
    }

    /// A frame from the far end whose head the caller already read as `head` (`None`: it is not
    /// a JSON object, or it is empty): what it meters is settled. The frame itself, when it is not
    /// empty, is relayed to the caller unchanged (the caller of this writes it, borrowed or owned,
    /// in whatever envelope reads the same head).
    pub fn server_frame(
        &mut self,
        head: Option<&Head<'_>>,
        frame: &[u8],
        sink: &mut dyn TurnSink,
    ) -> Down {
        let mut down = Down::default();
        if frame.is_empty() {
            return down;
        }
        for metered in self.codec.meter_head(head, frame) {
            match metered {
                Metered::Usage(u) => {
                    down.usage_unreadable |= u.floor;
                    down.close |= self.settle_turn(sink, Some(&u));
                }
                Metered::Error => down.close |= self.settle_turn(sink, None),
                Metered::ToolOpen => self.turn.open_tool_call(),
            }
        }
        down
    }

    /// A frame from the far end, as the tests read the plan: [`Self::server_frame`], the frame
    /// relayed to the caller.
    #[cfg(test)]
    pub fn on_server_frame(&mut self, frame: WireEvent, sink: &mut dyn TurnSink) -> Outbound {
        let down = self.server_frame(&frame.0, sink);
        Outbound {
            upstream: Vec::new(),
            downlink: if frame.0.is_empty() {
                Vec::new()
            } else {
                vec![frame]
            },
            close: down.close,
            usage_unreadable: down.usage_unreadable,
        }
    }

    /// A FRAME FROM THE CALLER, as the tests read the plan: [`Self::client_frame`].
    #[cfg(test)]
    pub fn on_client_frame(&mut self, frame: WireEvent) -> Outbound {
        let upstream = match self.client_frame(Cow::Borrowed(&frame.0[..])) {
            None => Vec::new(),
            Some(Cow::Borrowed(_)) => vec![frame.clone()],
            Some(Cow::Owned(edited)) => vec![WireEvent(edited.into())],
        };
        Outbound {
            upstream,
            ..Outbound::default()
        }
    }

    /// A FRAME FROM THE CALLER: what the far end is sent for it (the frame itself, borrowed as it
    /// came, or its governed splice), or `None` where it is not relayed.
    pub fn client_frame<'a>(&mut self, frame: Cow<'a, [u8]>) -> Option<Cow<'a, [u8]>> {
        let mut switch = None;

        // A frame the meter cannot read (not JSON, or more values than it reads) is never
        // relayed: whatever audio it carries could not be counted.
        let Some(read) = Lite::read(&frame) else {
            self.dropped("it is not a JSON frame the meter reads");
            return None;
        };
        let plain =
            Lite::keys(&read).is_some_and(|mut keys| !keys.any(|k| C::GOVERNED.contains(&k)));
        if !plain {
            let locked_format = self
                .locked_config
                .as_ref()
                .and_then(|c| c.input_audio_format);
            let Ok(named) = self.codec.uplink_format(&frame) else {
                self.dropped("it names an uplink audio format the plane cannot meter");
                return None;
            };
            match (locked_format, named) {
                (Some(locked), Some(named)) if locked != named => {
                    self.dropped("it names an uplink audio format other than the locked one");
                    return None;
                }
                (None, Some(named)) => switch = Some(named),
                _ => {}
            }
            if self.locked_config.is_some() && self.codec.authors_instructions(&frame) {
                self.dropped("it authors an instruction the locked session holds");
                return None;
            }
        }

        let mut spliced = None;
        if !plain && !self.rules.is_empty() {
            let mut bytes = Cow::Borrowed(&frame[..]);
            for rule in &self.rules {
                let edited = match splice(&bytes, rule) {
                    Some(Cow::Borrowed(_)) => None,
                    Some(Cow::Owned(edited)) => Some(edited),
                    None => {
                        self.dropped("its governed object cannot be read as one JSON object");
                        return None;
                    }
                };
                if let Some(edited) = edited {
                    bytes = Cow::Owned(edited);
                }
                last = Some(usize::from(last == Some(0)));
            }

            let bytes = bytes.into_owned();
            if bytes[..] != frame[..] {
                spliced = Some(bytes);
            }
        }
        let spliced = last
            .map(|i| &self.spliced[i][..])
            .filter(|bytes| **bytes != frame.0[..]);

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
            return None;
        }
        drop(read);

        let upstream = match spliced {
            Some(bytes) => WireEvent(bytes::Bytes::copy_from_slice(bytes)),
            None => frame,
        };
        if let Some(named) = switch {
            self.audio_in = named;
        }
        self.turn = counted;
        Some(match spliced {
            Some(bytes) => Cow::Owned(bytes),
            None => frame,
        })
    }

    /// A caller frame known to be the dialect's plain uplink append
    /// (`{"type":"input_audio_buffer.append","audio":"…"}`, no governed member) whose audio its
    /// writer already counted as `audio_len` decoded bytes ([`DuplexReader::KNOWN_APPEND`]): the
    /// tail [`Self::client_frame`] runs for such a frame (nothing to splice, nothing to refuse,
    /// the audio counted in the session's format), without reading the frame again.
    pub fn client_append<'a>(
        &mut self,
        frame: Cow<'a, [u8]>,
        audio_len: usize,
    ) -> Option<Cow<'a, [u8]>> {
        debug_assert!(
            C::KNOWN_APPEND,
            "only a dialect whose append the writer knows"
        );
        self.turn.admit_audio(self.audio_in, audio_len);
        Some(frame)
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

    /// Close the open turn: its usage and counters go to `sink`. Answers whether the session
    /// must close: the sink refused to continue.
    fn settle_turn(&mut self, sink: &mut dyn TurnSink, usage: Option<&IrDuplexUsage>) -> bool {
        let counters = self.turn.close();
        !sink.turn_closed(usage, counters)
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
        self.settle_turn(sink, None);
    }
}

#[cfg(test)]
#[path = "tests/session_pump_tests.rs"]
mod tests;
