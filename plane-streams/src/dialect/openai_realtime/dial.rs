// SPDX-License-Identifier: Apache-2.0
//! OpenAI Realtime client events written for a far end bridged from a caller of another dialect,
//! and the one server event the event reader leaves unmodelled that the bridge settles on.
use super::wire::{encode, object};
use crate::{
    codec::ir::{
        codec::{
            peek::{Head, Lite},
            DuplexReader, Metered, OpenAiRealtimeCodec,
        },
        config::{IrVad, SessionConfig},
        usage::IrDuplexUsage,
    },
    ir::event::{Field, SessionPatch},
    session_unit::Carry,
    splice::{splice_into, Rule},
};
use serde::Serialize;
use serde_json::value::RawValue;

/// Close the caller's activity: the buffered audio is one user turn.
pub(super) const COMMIT: &[u8] = br#"{"type":"input_audio_buffer.commit"}"#;
/// Ask for a response on the conversation as it stands.
pub(super) const RESPOND: &[u8] = br#"{"type":"response.create"}"#;
/// Cancel the response in progress.
pub(super) const CANCEL: &[u8] = br#"{"type":"response.cancel"}"#;

/// The 24 kHz PCM16 format both directions of a bridged Live caller use.
#[derive(Serialize)]
struct Format {
    #[serde(rename = "type")]
    kind: &'static str,
    rate: u32,
}
const PCM24: Format = Format {
    kind: "audio/pcm",
    rate: 24_000,
};

/// The caller's setup as a `session.update`, merged under the operator's lock by `rule` (the
/// native Realtime door's own governed splice): audio is 24 kHz PCM16 both ways, `vad` is the
/// caller's activity detection where it stated one (`Some(None)`: the caller signals activity
/// itself), and only what the caller wrote is written. The caller's instructions and tools are
/// never its own to author on either native door (both splices cut them): the operator's lock
/// states them.
pub(super) fn session_update(
    p: &SessionPatch<'_>,
    vad: Option<Option<&IrVad>>,
    rule: &Rule,
    scratch: &mut Vec<u8>,
    buf: &mut Vec<u8>,
    to: &mut dyn Carry,
) {
    #[derive(Serialize)]
    struct Input<'a> {
        format: Format,
        #[serde(skip_serializing_if = "Option::is_none")]
        turn_detection: Option<Option<&'a IrVad>>,
    }
    #[derive(Serialize)]
    struct Session<'a> {
        #[serde(rename = "type")]
        kind: &'static str,
        #[serde(skip_serializing_if = "Option::is_none")]
        output_modalities: Option<[&'static str; 1]>,
        #[serde(skip_serializing_if = "Option::is_none")]
        max_output_tokens: Option<&'a RawValue>,
        audio: AudioPair<'a>,
    }
    #[derive(Serialize)]
    struct AudioPair<'a> {
        input: Input<'a>,
        output: Output,
    }
    #[derive(Serialize)]
    struct Output {
        format: Format,
    }
    let modality = match p.modalities {
        Field::Value(names) => names.iter().find_map(|m| {
            if m.eq_ignore_ascii_case("audio") {
                Some("audio")
            } else if m.eq_ignore_ascii_case("text") {
                Some("text")
            } else {
                None
            }
        }),
        _ => None,
    };
    let session = Session {
        kind: "realtime",
        output_modalities: modality.map(|m| [m]),
        max_output_tokens: match p.max_output_tokens {
            Field::Value(raw) => std::str::from_utf8(raw.0)
                .ok()
                .and_then(|t| serde_json::from_str::<&RawValue>(t).ok()),
            _ => None,
        },
        audio: AudioPair {
            input: Input {
                format: PCM24,
                turn_detection: vad,
            },
            output: Output { format: PCM24 },
        },
    };
    let frame = encode(
        scratch,
        object!("type"=>"session.update","session"=>session),
    );
    buf.clear();
    match splice_into(frame, rule, buf) {
        Some(true) => to.far_end(buf),
        _ => to.far_end(frame),
    }
}

/// The native Realtime door's governed splice of a `session.update`, locked to `lock`.
pub(super) fn rule(lock: &SessionConfig) -> Rule {
    crate::codec::ir::config::realtime_configure_rule(lock)
}

/// Caller audio already widened to 24 kHz.
pub(super) fn append(data: &str, buf: &mut Vec<u8>, to: &mut dyn Carry) {
    to.far_end(encode(
        buf,
        object!("type"=>"input_audio_buffer.append","audio"=>data),
    ));
}

/// One conversation item of the caller's history.
pub(super) enum Item<'a> {
    /// The caller's text.
    UserText(&'a str),
    /// The caller's audio, widened to 24 kHz.
    UserAudio(&'a str),
    /// What the model said, as text.
    ModelText(&'a str),
    /// A call the model made, its arguments the JSON text `arguments`.
    Call {
        call_id: Option<&'a str>,
        name: &'a str,
        arguments: &'a str,
    },
    /// A function's result, as the JSON text `output`.
    Output { call_id: &'a str, output: &'a str },
}

pub(super) fn item(item: &Item<'_>, buf: &mut Vec<u8>, to: &mut dyn Carry) {
    #[derive(Serialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    enum Content<'a> {
        InputText { text: &'a str },
        InputAudio { audio: &'a str },
        OutputText { text: &'a str },
    }
    #[derive(Serialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    enum Body<'a> {
        Message {
            role: &'static str,
            content: [Content<'a>; 1],
        },
        FunctionCall {
            #[serde(skip_serializing_if = "Option::is_none")]
            call_id: Option<&'a str>,
            name: &'a str,
            arguments: &'a str,
        },
        FunctionCallOutput {
            call_id: &'a str,
            output: &'a str,
        },
    }
    let body = match *item {
        Item::UserText(text) => Body::Message {
            role: "user",
            content: [Content::InputText { text }],
        },
        Item::UserAudio(audio) => Body::Message {
            role: "user",
            content: [Content::InputAudio { audio }],
        },
        Item::ModelText(text) => Body::Message {
            role: "assistant",
            content: [Content::OutputText { text }],
        },
        Item::Call {
            call_id,
            name,
            arguments,
        } => Body::FunctionCall {
            call_id,
            name,
            arguments,
        },
        Item::Output { call_id, output } => Body::FunctionCallOutput { call_id, output },
    };
    to.far_end(encode(
        buf,
        object!("type"=>"conversation.item.create","item"=>body),
    ));
}

/// A `response.done`: its usage as the meter reads it (`None` where it cannot be read: owner rule
/// UNREADABLE USAGE, nothing is stated for it, never zeros), the unread reason then, and how the
/// response ended. `None` for any other frame.
pub(super) fn response_done(
    frame: &[u8],
) -> Option<(Option<IrDuplexUsage>, Option<&'static str>, Ended)> {
    let arena = bumpalo::Bump::new();
    let head = OpenAiRealtimeCodec::provider_head(frame, &arena)?;
    if head.ty != Some("response.done") {
        return None;
    }
    let ended = ended(frame, &arena);
    let mut metered = bumpalo::collections::Vec::<Metered>::new_in(&arena);
    OpenAiRealtimeCodec.meter_head(Some(&head), frame, &mut metered);
    let usage = metered.iter().find_map(|m| match m {
        Metered::Usage(u) => Some(*u),
        _ => None,
    });
    let unread = metered.iter().find_map(|m| match m {
        Metered::Unread(reason) => Some(*reason),
        _ => None,
    });
    Some((usage, unread, ended))
}

/// How a response ended, by its `response.done`'s status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Ended {
    /// It ended on its own: `completed`, or `incomplete` (cut short by a limit), or a status that
    /// cannot be read.
    Completed,
    /// It was cancelled.
    Cancelled,
    /// It failed.
    Failed,
}

/// The response's status: read whole where the bounded reader takes the frame, and otherwise the
/// one member alone, by the span scanner.
fn ended(frame: &[u8], arena: &bumpalo::Bump) -> Ended {
    fn of(status: &str) -> Ended {
        match status {
            "cancelled" => Ended::Cancelled,
            "failed" => Ended::Failed,
            _ => Ended::Completed,
        }
    }
    if let Some(value) = Lite::read_in(frame, arena) {
        return value
            .get("response")
            .map_or(Ended::Completed, |r| of(r.str_at("status")));
    }
    crate::spans::last_member(frame, "response")
        .flatten()
        .filter(|response| response.first() == Some(&b'{'))
        .and_then(|response| crate::spans::last_member(response, "status").flatten())
        // No longer spelling can decode to a status the bridge tells apart.
        .filter(|status| status.len() <= "cancelled".len() * 6 + 2)
        .and_then(crate::spans::text_of)
        .map_or(Ended::Completed, |status| of(&status))
}

/// Whether `frame` is a `session.updated` the event reader could not take whole (a session it
/// does not model): the member's answer to the bridge's `session.update` all the same.
pub(super) fn session_updated(frame: &[u8]) -> bool {
    let arena = bumpalo::Bump::new();
    Head::read_naming_in(frame, OpenAiRealtimeCodec::METERED_MEMBERS, &arena)
        .is_some_and(|head| head.ty == Some("session.updated"))
}
