// SPDX-License-Identifier: Apache-2.0
//! Live client messages written from negotiated session and input facts.
use super::{
    negotiated::{Function, Negotiated},
    wire::{encode, object},
};
use crate::{
    codec::ir::config::{IrVad, Voice},
    ir::event::{Part, Payload},
    session_unit::Carry,
};
use serde::Serialize;
use serde_json::value::RawValue;

pub(super) const GREET: &[u8] = br#"{"clientContent":{"turnComplete":true}}"#;
pub(super) const START: &[u8] = br#"{"realtimeInput":{"activityStart":{}}}"#;
pub(super) const END: &[u8] = br#"{"realtimeInput":{"activityEnd":{}}}"#;
pub(super) const STREAM_END: &[u8] = br#"{"realtimeInput":{"audioStreamEnd":true}}"#;

pub(super) fn setup(cfg: &Negotiated, buf: &mut Vec<u8>, to: &mut dyn Carry) {
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Setup<M: Serialize, G: Serialize, I: Serialize, V: Serialize, C: Serialize> {
        model: M,
        generation_config: G,
        #[serde(skip_serializing_if = "Option::is_none")]
        system_instruction: Option<I>,
        #[serde(flatten)]
        declarations: V,
        #[serde(skip_serializing_if = "Option::is_none")]
        realtime_input_config: Option<Activity>,
        #[serde(skip_serializing_if = "Option::is_none")]
        context_window_compression: Option<C>,
        output_audio_transcription: Empty,
    }
    #[derive(Serialize)]
    struct Empty {}
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Declarations<'a> {
        function_declarations: &'a [Function],
    }
    #[derive(Serialize)]
    struct Tools<'a> {
        #[serde(skip_serializing_if = "Option::is_none")]
        tools: Option<[Declarations<'a>; 1]>,
    }
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Generation<S: Serialize> {
        #[serde(skip_serializing_if = "Option::is_none")]
        response_modalities: Option<[&'static str; 1]>,
        #[serde(skip_serializing_if = "Option::is_none")]
        max_output_tokens: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        speech_config: Option<S>,
    }
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Activity {
        automatic_activity_detection: Detection,
        #[serde(skip_serializing_if = "Option::is_none")]
        activity_handling: Option<&'static str>,
    }
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Detection {
        disabled: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        prefix_padding_ms: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        silence_duration_ms: Option<u32>,
    }
    /// A prebuilt voice by its name, or a custom one by its id.
    struct Speaker<'a>(&'a Voice);
    impl Serialize for Speaker<'_> {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            match self.0 {
                Voice::Name(name) => {
                    object!("prebuiltVoiceConfig"=>object!("voiceName"=>name)).serialize(serializer)
                }
                Voice::Custom { id } => object!("voice"=>id).serialize(serializer),
            }
        }
    }
    let activity = cfg.vad.as_ref().map(|v| {
        let (pad, silence, interrupt) = match v {
            Some(IrVad::ServerVad {
                prefix_padding_ms,
                silence_duration_ms,
                interrupt_response,
                ..
            }) => (
                Some(*prefix_padding_ms),
                Some(*silence_duration_ms),
                Some(*interrupt_response),
            ),
            Some(IrVad::SemanticVad {
                interrupt_response, ..
            }) => (None, None, Some(*interrupt_response)),
            // The caller signals its own activity: Live would otherwise cut the model off at the
            // first audio it is sent.
            None => (None, None, Some(false)),
        };
        Activity {
            automatic_activity_detection: Detection {
                disabled: v.is_none(),
                prefix_padding_ms: pad,
                silence_duration_ms: silence,
            },
            activity_handling: interrupt.map(|i| {
                if i {
                    "START_OF_ACTIVITY_INTERRUPTS"
                } else {
                    "NO_INTERRUPTION"
                }
            }),
        }
    });
    let model = cfg.lock.model.as_deref().unwrap_or_default();
    let prefix = if model.contains('/') { "" } else { "models/" };
    let body=Setup{model:format_args!("{prefix}{model}"),generation_config:Generation{
        response_modalities:cfg.modality.as_deref().map(|m|[if m=="audio" {"AUDIO"}else{"TEXT"}]),max_output_tokens:cfg.limit,
        speech_config:cfg.voice.as_ref().map(|voice|object!("voiceConfig"=>Speaker(voice)))},
        system_instruction:cfg.instructions.as_ref().map(|s|object!("parts"=>[object!("text"=>s)])),
        declarations:Tools{tools:(!cfg.functions.is_empty()).then_some([Declarations{function_declarations:&cfg.functions}])},
        realtime_input_config:activity,context_window_compression:cfg.lock.context_window_tokens.map(|n|object!("triggerTokens"=>n.saturating_sub(cfg.limit.unwrap_or(0)),"slidingWindow"=>Empty{})),output_audio_transcription:Empty{}};
    to.far_end(encode(buf, object!("setup"=>body)));
}
fn write_audio(data: &str, out: impl std::io::Write) {
    serde_json::to_writer(out,&object!("realtimeInput"=>object!("audio"=>object!("mimeType"=>"audio/pcm;rate=16000","data"=>data)))).expect("audio serializes into memory");
}

pub(super) fn append_audio(
    chunk: &crate::ir::event::Chunk<'_>,
    out: &mut bytes::BytesMut,
) -> Option<()> {
    use bytes::BufMut;
    let Payload::Base64(data) = chunk.payload else {
        return None;
    };
    if chunk.format.encoding != "pcm_s16le"
        || chunk.format.channels != 1
        || chunk.format.rate != 16_000
    {
        return None;
    }
    write_audio(data, out.writer());
    Some(())
}

pub(super) fn audio(data: &str, buf: &mut Vec<u8>, to: &mut dyn Carry) {
    buf.clear();
    write_audio(data, &mut *buf);
    to.far_end(buf);
}
pub(super) fn result(id: &str, name: &str, output: &str, buf: &mut Vec<u8>, to: &mut dyn Carry) {
    let raw = serde_json::from_str::<&RawValue>(output)
        .ok()
        .filter(|r| r.get().starts_with('{'));
    #[derive(Serialize)]
    #[serde(untagged)]
    enum Output<'a> {
        Object(&'a RawValue),
        Text { output: &'a str },
    }
    let response = raw.map_or(Output::Text { output }, Output::Object);
    to.far_end(encode(buf,object!("toolResponse"=>object!("functionResponses"=>[object!("id"=>id,"name"=>name,"response"=>response)]))));
}
/// One caller item part as Live context. An OpenAI Realtime item never asks for a response by itself,
/// so the turn is left open (`turnComplete: false`) for the caller's `response.create` to complete.
pub(super) fn item_part(
    role: &str,
    part: &Part<'_>,
    pcm: Option<&str>,
    buf: &mut Vec<u8>,
    to: &mut dyn Carry,
) -> bool {
    fn turn(role: &str, part: impl Serialize, buf: &mut Vec<u8>, to: &mut dyn Carry) {
        to.far_end(encode(buf,object!("clientContent"=>object!("turns"=>[object!("role"=>role,"parts"=>[part])],"turnComplete"=>false))));
    }
    match part {
        Part::Text { text, .. } => turn(role, object!("text"=>text), buf, to),
        Part::Audio { .. } => {
            let Some(data) = pcm else { return false };
            turn(
                role,
                object!("inlineData"=>object!("mimeType"=>"audio/pcm;rate=16000","data"=>data)),
                buf,
                to,
            )
        }
        Part::Media(blob) => {
            let Some(Payload::Base64(data)) = blob.payload else {
                return false;
            };
            if !blob.mime_type.starts_with("image/") {
                return false;
            }
            to.far_end(encode(buf,object!("realtimeInput"=>object!("video"=>object!("mimeType"=>blob.mime_type,"data"=>data)))));
        }
        Part::ToolCall(call) => {
            let (Some(name), Some(args)) = (
                call.name,
                call.arguments
                    .and_then(|s| serde_json::from_str::<&RawValue>(s).ok())
                    .filter(|v| v.get().starts_with('{')),
            ) else {
                return false;
            };
            #[derive(Serialize)]
            struct Call<'a> {
                name: &'a str,
                args: &'a RawValue,
                #[serde(skip_serializing_if = "Option::is_none")]
                id: Option<&'a str>,
            }
            turn(
                "model",
                object!("functionCall"=>Call{name,args,id:call.call_id}),
                buf,
                to,
            )
        }
        _ => return false,
    }
    true
}
