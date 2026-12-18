// SPDX-License-Identifier: Apache-2.0
//! Live server messages synthesized for a Live caller served by a member of another dialect, and
//! the caller's own activity settings read for that member.
use super::wire::{encode, object};
use crate::{
    codec::ir::{config::IrVad, usage::IrDuplexUsage},
    session_unit::Carry,
};
use serde::{
    de::{self, DeserializeSeed, IgnoredAny, MapAccess, Visitor},
    Deserialize, Serialize,
};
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

/// Tell the caller which issued calls to cancel when its activity interrupts a turn.
pub(super) fn cancel_calls(
    ids: &std::collections::BTreeSet<String>,
    buf: &mut Vec<u8>,
    to: &mut dyn Carry,
) {
    if !ids.is_empty() {
        to.caller(encode(
            buf,
            object!("toolCallCancellation"=>object!("ids"=>ids)),
        ));
    }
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

pub(super) struct Activity {
    pub vad: Option<IrVad>,
    pub interrupt: bool,
    pub lost: bool,
}

/// Activity handling also applies when the caller signals activity itself (no detector).
/// Each member is read in either ProtoJSON spelling, by the Gemini reader's rule:
/// the last spelling given wins, and a null beside a second spelling is ambiguous. `None` when the
/// setting cannot be read.
pub(super) fn activity(raw: &[u8]) -> Option<Activity> {
    let config: Config<'_> = serde_json::from_slice(raw).ok()?;
    let detection = config.detection;
    let interrupt = config.handling != Some("NO_INTERRUPTION");
    let mut lost = config.coverage.is_some();
    if detection.as_ref().is_some_and(|d| d.disabled) {
        return Some(Activity {
            vad: None,
            interrupt,
            lost,
        });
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
    Some(Activity {
        vad: Some(IrVad::ServerVad {
            threshold,
            prefix_padding_ms,
            silence_duration_ms,
            create_response,
            interrupt_response: interrupt,
            idle_timeout_ms,
        }),
        interrupt,
        lost,
    })
}

/// The caller's `realtimeInputConfig`, as [`activity`] reads it.
struct Config<'a> {
    detection: Option<Detection<'a>>,
    handling: Option<&'a str>,
    coverage: Option<&'a RawValue>,
}

/// Its `automaticActivityDetection`.
struct Detection<'a> {
    disabled: bool,
    prefix_padding_ms: Option<u32>,
    silence_duration_ms: Option<u32>,
    start_of_speech_sensitivity: Option<&'a RawValue>,
    end_of_speech_sensitivity: Option<&'a RawValue>,
}

/// One modelled member as the spellings given so far leave it: unset, null, or a value.
enum Slot<T> {
    Unset,
    Null,
    Set(T),
}

impl<T> Slot<T> {
    /// Read the member's next spelling: it replaces the one before, unless either is a null, which
    /// a second spelling leaves ambiguous.
    fn read<'de, A: MapAccess<'de>>(
        &mut self,
        name: &'static str,
        map: &mut A,
    ) -> Result<(), A::Error>
    where
        T: Deserialize<'de>,
    {
        let next = map.next_value::<Option<T>>()?;
        if matches!(self, Slot::Null) || (next.is_none() && !matches!(self, Slot::Unset)) {
            return Err(de::Error::duplicate_field(name));
        }
        *self = next.map_or(Slot::Null, Slot::Set);
        Ok(())
    }
    fn value(self) -> Option<T> {
        match self {
            Slot::Set(value) => Some(value),
            Slot::Unset | Slot::Null => None,
        }
    }
}

/// A member name matched to its slot index in either ProtoJSON spelling; `None` for a member the
/// reading does not model.
struct Member(fn(&str) -> Option<usize>);

impl<'de> DeserializeSeed<'de> for Member {
    type Value = Option<usize>;
    fn deserialize<D: de::Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        d.deserialize_str(self)
    }
}

impl Visitor<'_> for Member {
    type Value = Option<usize>;
    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a member name")
    }
    fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
        Ok((self.0)(v))
    }
}

fn config_member(v: &str) -> Option<usize> {
    match v {
        "automaticActivityDetection" | "automatic_activity_detection" => Some(0),
        "activityHandling" | "activity_handling" => Some(1),
        "turnCoverage" | "turn_coverage" => Some(2),
        _ => None,
    }
}

fn detection_member(v: &str) -> Option<usize> {
    match v {
        "disabled" => Some(0),
        "prefixPaddingMs" | "prefix_padding_ms" => Some(1),
        "silenceDurationMs" | "silence_duration_ms" => Some(2),
        "startOfSpeechSensitivity" | "start_of_speech_sensitivity" => Some(3),
        "endOfSpeechSensitivity" | "end_of_speech_sensitivity" => Some(4),
        _ => None,
    }
}

const CONFIG_MEMBERS: &[&str] = &[
    "automaticActivityDetection",
    "activityHandling",
    "turnCoverage",
];

impl<'de> Deserialize<'de> for Config<'de> {
    fn deserialize<D: de::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Read;
        impl<'de> Visitor<'de> for Read {
            type Value = Config<'de>;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("realtimeInputConfig")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut detection = Slot::<Detection<'de>>::Unset;
                let mut handling = Slot::<&'de str>::Unset;
                let mut coverage = Slot::<&'de RawValue>::Unset;
                while let Some(member) = map.next_key_seed(Member(config_member))? {
                    match member {
                        Some(0) => detection.read(CONFIG_MEMBERS[0], &mut map)?,
                        Some(1) => handling.read(CONFIG_MEMBERS[1], &mut map)?,
                        Some(2) => coverage.read(CONFIG_MEMBERS[2], &mut map)?,
                        _ => {
                            map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(Config {
                    detection: detection.value(),
                    handling: handling.value(),
                    coverage: coverage.value(),
                })
            }
        }
        d.deserialize_map(Read)
    }
}

const DETECTION_MEMBERS: &[&str] = &[
    "disabled",
    "prefixPaddingMs",
    "silenceDurationMs",
    "startOfSpeechSensitivity",
    "endOfSpeechSensitivity",
];

impl<'de> Deserialize<'de> for Detection<'de> {
    fn deserialize<D: de::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Read;
        impl<'de> Visitor<'de> for Read {
            type Value = Detection<'de>;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("automaticActivityDetection")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut disabled = Slot::<bool>::Unset;
                let (mut padding, mut silence) = (Slot::<u32>::Unset, Slot::<u32>::Unset);
                let mut start = Slot::<&'de RawValue>::Unset;
                let mut end = Slot::<&'de RawValue>::Unset;
                while let Some(member) = map.next_key_seed(Member(detection_member))? {
                    match member {
                        Some(0) => disabled.read(DETECTION_MEMBERS[0], &mut map)?,
                        Some(1) => padding.read(DETECTION_MEMBERS[1], &mut map)?,
                        Some(2) => silence.read(DETECTION_MEMBERS[2], &mut map)?,
                        Some(3) => start.read(DETECTION_MEMBERS[3], &mut map)?,
                        Some(4) => end.read(DETECTION_MEMBERS[4], &mut map)?,
                        _ => {
                            map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(Detection {
                    disabled: disabled.value().unwrap_or(false),
                    prefix_padding_ms: padding.value(),
                    silence_duration_ms: silence.value(),
                    start_of_speech_sensitivity: start.value(),
                    end_of_speech_sensitivity: end.value(),
                })
            }
        }
        d.deserialize_map(Read)
    }
}
