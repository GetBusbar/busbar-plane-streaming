// SPDX-License-Identifier: Apache-2.0
//! Live server messages synthesized for a Live caller served by a member of another dialect, and
//! the caller's own activity settings read for that member.
use super::wire::{encode, object};
use crate::{
    codec::ir::{config::IrVad, usage::IrDuplexUsage},
    session_unit::Carry,
};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

/// The member took the caller's setup.
pub(super) const SETUP_COMPLETE: &[u8] = br#"{"setupComplete":{}}"#;
/// The model's output so far was cut by the caller's activity.
pub(super) const INTERRUPTED: &[u8] = br#"{"serverContent":{"interrupted":true}}"#;

/// One model audio part, already in the 24 kHz PCM16 Live sends.
pub(super) fn audio(data: &str, buf: &mut Vec<u8>, to: &mut dyn Carry) {
    to.caller(encode(buf,object!("serverContent"=>object!("modelTurn"=>object!("parts"=>[object!("inlineData"=>object!("mimeType"=>"audio/pcm;rate=24000","data"=>data))])))));
}

/// One model text part.
pub(super) fn text(text: &str, buf: &mut Vec<u8>, to: &mut dyn Carry) {
    to.caller(encode(
        buf,
        object!("serverContent"=>object!("modelTurn"=>object!("parts"=>[object!("text"=>text)]))),
    ));
}

/// A transcript of the caller's audio (`input`) or of the model's.
pub(super) fn transcription(input: bool, text: &str, buf: &mut Vec<u8>, to: &mut dyn Carry) {
    let body = object!("text" => text);
    to.caller(if input {
        encode(
            buf,
            object!("serverContent"=>object!("inputTranscription"=>body)),
        )
    } else {
        encode(
            buf,
            object!("serverContent"=>object!("outputTranscription"=>body)),
        )
    });
}

/// A function call the model asks the caller to run; `args` is the call's JSON object.
pub(super) fn tool_call(
    id: &str,
    name: &str,
    args: &RawValue,
    buf: &mut Vec<u8>,
    to: &mut dyn Carry,
) {
    to.caller(encode(buf,object!("toolCall"=>object!("functionCalls"=>[object!("id"=>id,"name"=>name,"args"=>args)]))));
}

/// The Live `usageMetadata` of one settled report.
fn metadata(u: &IrDuplexUsage) -> impl Serialize {
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Detail {
        modality: &'static str,
        token_count: u64,
    }
    struct PromptDetails {
        text: u64,
        audio: u64,
        image: u64,
        video: u64,
    }
    impl Serialize for PromptDetails {
        fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
            use serde::ser::SerializeSeq;
            let len = 2 + usize::from(self.image > 0) + usize::from(self.video > 0);
            let mut seq = s.serialize_seq(Some(len))?;
            seq.serialize_element(&Detail {
                modality: "TEXT",
                token_count: self.text,
            })?;
            seq.serialize_element(&Detail {
                modality: "AUDIO",
                token_count: self.audio,
            })?;
            if self.image > 0 {
                seq.serialize_element(&Detail {
                    modality: "IMAGE",
                    token_count: self.image,
                })?;
            }
            if self.video > 0 {
                seq.serialize_element(&Detail {
                    modality: "VIDEO",
                    token_count: self.video,
                })?;
            }
            seq.end()
        }
    }
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Metadata {
        prompt_token_count: u64,
        response_token_count: u64,
        total_token_count: u64,
        #[serde(skip_serializing_if = "is_zero")]
        cached_content_token_count: u64,
        prompt_tokens_details: PromptDetails,
        response_tokens_details: [Detail; 2],
    }
    fn is_zero(n: &u64) -> bool {
        *n == 0
    }
    let prompt = u
        .text_in
        .saturating_add(u.audio_in)
        .saturating_add(u.image_in)
        .saturating_add(u.video_in);
    let response = u.text_out.saturating_add(u.audio_out);
    Metadata {
        prompt_token_count: prompt,
        response_token_count: response,
        total_token_count: prompt.saturating_add(response).saturating_add(u.unitemized),
        cached_content_token_count: u.cached,
        prompt_tokens_details: PromptDetails {
            text: u.text_in,
            audio: u.audio_in,
            image: u.image_in,
            video: u.video_in,
        },
        response_tokens_details: [
            Detail {
                modality: "TEXT",
                token_count: u.text_out,
            },
            Detail {
                modality: "AUDIO",
                token_count: u.audio_out,
            },
        ],
    }
}

/// The end of one model turn, with its usage where the member reported one; a turn that ended in
/// a function call reports its usage alone (the turn continues with the caller's response).
pub(super) fn turn_end(
    complete: bool,
    usage: Option<&IrDuplexUsage>,
    buf: &mut Vec<u8>,
    to: &mut dyn Carry,
) {
    match (complete, usage) {
        (true, Some(u)) => to.caller(encode(
            buf,
            object!("serverContent"=>object!("turnComplete"=>true),"usageMetadata"=>metadata(u)),
        )),
        (true, None) => to.caller(encode(
            buf,
            object!("serverContent"=>object!("turnComplete"=>true)),
        )),
        (false, Some(u)) => to.caller(encode(buf, object!("usageMetadata" => metadata(u)))),
        (false, None) => {}
    }
}

/// The session ends in `seconds` (`0`: now): Live's only end-of-session message.
pub(super) fn go_away(seconds: u64, buf: &mut Vec<u8>, to: &mut dyn Carry) {
    to.caller(encode(
        buf,
        object!("goAway"=>object!("timeLeft"=>format_args!("{seconds}s"))),
    ));
}

/// What the caller's `realtimeInputConfig` asks of activity detection: `Some(None)` when the
/// caller signals activity itself, `Some(Some(vad))` for automatic detection, with `true` where
/// it names a knob the other dialect's detection has no peer for (the start and end sensitivities,
/// turn coverage). `None` when the setting cannot be read.
pub(super) fn activity(raw: &[u8]) -> Option<(Option<IrVad>, bool)> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Config<'a> {
        #[serde(default)]
        automatic_activity_detection: Option<Detection<'a>>,
        #[serde(default, borrow)]
        activity_handling: Option<&'a str>,
        #[serde(default, borrow)]
        turn_coverage: Option<&'a RawValue>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Detection<'a> {
        #[serde(default)]
        disabled: bool,
        #[serde(default)]
        prefix_padding_ms: Option<u32>,
        #[serde(default)]
        silence_duration_ms: Option<u32>,
        #[serde(default, borrow)]
        start_of_speech_sensitivity: Option<&'a RawValue>,
        #[serde(default, borrow)]
        end_of_speech_sensitivity: Option<&'a RawValue>,
    }
    let config: Config<'_> = serde_json::from_slice(raw).ok()?;
    let detection = config.automatic_activity_detection;
    let mut lost = config.turn_coverage.is_some();
    if detection.as_ref().is_some_and(|d| d.disabled) {
        return Some((None, lost));
    }
    let Ok(IrVad::ServerVad {
        threshold,
        mut prefix_padding_ms,
        mut silence_duration_ms,
        create_response,
        idle_timeout_ms,
        ..
    }) = serde_json::from_str::<IrVad>(r#"{"type":"server_vad"}"#)
    else {
        return None;
    };
    if let Some(d) = &detection {
        lost |= d.start_of_speech_sensitivity.is_some() || d.end_of_speech_sensitivity.is_some();
        prefix_padding_ms = d.prefix_padding_ms.unwrap_or(prefix_padding_ms);
        silence_duration_ms = d.silence_duration_ms.unwrap_or(silence_duration_ms);
    }
    Some((
        Some(IrVad::ServerVad {
            threshold,
            prefix_padding_ms,
            silence_duration_ms,
            create_response,
            interrupt_response: config.activity_handling != Some("NO_INTERRUPTION"),
            idle_timeout_ms,
        }),
        lost,
    ))
}
