// SPDX-License-Identifier: Apache-2.0
//! Project the negotiated fields once per setup and report exactly the fields the bridge serves.
use super::wire::object;
use crate::codec::ir::{
    config::{IrVad, MaxOutputTokens, SessionConfig},
    media::AudioFormat,
};
use crate::ir::event::{Field, SessionPatch, ToolDeclaration};
use serde::Serialize;
use serde_json::value::RawValue;

#[derive(Debug, Serialize)]
pub(super) struct Function {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parameters: Option<Box<RawValue>>,
}
#[derive(Debug)]
pub(super) struct Negotiated {
    pub lock: SessionConfig,
    pub input: AudioFormat,
    pub output: AudioFormat,
    pub functions: Vec<Function>,
    pub instructions: Option<String>,
    pub voice: Option<String>,
    pub modality: Option<String>,
    pub limit: Option<u32>,
    pub vad: Option<Option<IrVad>>,
    pub lost: Vec<&'static str>,
    /// Whether the lock wrote `tools` at all (an empty list included).
    pub tools_written: bool,
}
impl Negotiated {
    pub fn new(lock: SessionConfig) -> Self {
        let lost = crate::codec::ir::config::gemini_dropped_vad(&lock);
        let vad = lock.turn_detection.clone();
        // Whether the lock wrote `tools` (even empty): read once here, never scanned per patch.
        let tools_written = lock.written.contains(&"tools");
        let mut this = Self {
            input: lock.input_audio_format.unwrap_or(AudioFormat::Pcm16),
            output: lock.output_audio_format.unwrap_or(AudioFormat::Pcm16),
            instructions: lock.instructions.clone(),
            voice: None,
            modality: lock.modalities.first().cloned(),
            limit: match lock.max_output_tokens {
                Some(MaxOutputTokens::Limit(n)) => Some(n),
                _ => None,
            },
            functions: Vec::new(),
            vad,
            lost,
            tools_written,
            lock,
        };
        this.declare();
        this
    }

    /// The locked voice and tools, built straight into this setup's own fields (once per setup).
    fn declare(&mut self) {
        if let Some(voice) = &self.lock.voice {
            self.voice = Some(String::from(voice.as_str()));
        }
        for tool in &self.lock.tools {
            if tool
                .get("type")
                .and_then(|v| v.as_str())
                .is_some_and(|s| s != "function")
            {
                self.lost.push("tools");
                continue;
            }
            let Some(name) = tool.get("name").and_then(|v| v.as_str()) else {
                self.lost.push("tools");
                continue;
            };
            self.functions.push(Function {
                name: name.into(),
                description: tool
                    .get("description")
                    .and_then(|v| v.as_str())
                    .map(String::from),
                parameters: tool
                    .get("parameters")
                    .and_then(|v| serde_json::value::to_raw_value(v).ok()),
            });
        }
        if matches!(self.vad, Some(Some(IrVad::SemanticVad { .. }))) {
            self.lost.push("semantic_vad")
        }
    }
    pub fn patch(&mut self, p: &SessionPatch<'_>, before: bool) {
        for (field, locked, target) in [
            (p.input_audio, self.lock.input_audio_format, &mut self.input),
            (
                p.output_audio,
                self.lock.output_audio_format,
                &mut self.output,
            ),
        ] {
            if let Field::Value(format) = field {
                if locked.is_none() {
                    if let Some(f) = AudioFormat::from_wire(format.encoding)
                        .or_else(|| (format.encoding == "pcm_s16le").then_some(AudioFormat::Pcm16))
                    {
                        *target = f;
                    }
                }
            }
        }
        for (name, field, locked, target) in [
            ("voice", p.voice, self.lock.voice.is_some(), &mut self.voice),
            (
                "instructions",
                p.instructions,
                self.lock.instructions.is_some(),
                &mut self.instructions,
            ),
        ] {
            match field {
                Field::Absent => {}
                _ if !before => self.lost.push(name),
                _ if locked => {}
                Field::Null => *target = None,
                Field::Value(s) => *target = Some(s.into()),
            }
        }
        if let Field::Value(mods) = p.modalities {
            if before && self.lock.modalities.is_empty() {
                match mods {
                    [m @ ("audio" | "text")] => self.modality = Some(String::from(*m)),
                    _ => self.lost.push("output_modalities"),
                }
            } else if !before {
                self.lost.push("output_modalities")
            }
        }
        if !matches!(p.tool_choice, Field::Absent) {
            self.lost.push("tool_choice")
        }
        if !matches!(p.tools, Field::Absent) {
            if !before {
                self.lost.push("tools")
            } else if self.lock.tools.is_empty() && !self.tools_written {
                self.functions.clear();
                if let Field::Value(tools) = p.tools {
                    for tool in tools {
                        let ToolDeclaration::Function(f) = tool else {
                            self.lost.push("tools");
                            continue;
                        };
                        self.functions.push(Function {
                            name: f.name.into(),
                            description: f.description.map(String::from),
                            parameters: f.parameters.and_then(|r| serde_json::from_slice(r.0).ok()),
                        });
                    }
                }
            }
        }
        if !matches!(p.turn_detection, Field::Absent) {
            if !before {
                self.lost.push("turn_detection")
            } else if self.lock.turn_detection.is_none() {
                match p.turn_detection {
                    Field::Null => self.vad = Some(None),
                    Field::Value(raw) => match serde_json::from_slice::<IrVad>(raw.0) {
                        Ok(v) => {
                            #[derive(serde::Deserialize)]
                            struct Knobs<'a> {
                                #[serde(borrow)]
                                threshold: Option<&'a RawValue>,
                                create_response: Option<&'a RawValue>,
                                idle_timeout_ms: Option<&'a RawValue>,
                                eagerness: Option<&'a RawValue>,
                            }
                            if let Ok(k) = serde_json::from_slice::<Knobs<'_>>(raw.0) {
                                for (path, present) in [
                                    ("threshold", k.threshold),
                                    ("create_response", k.create_response),
                                    ("idle_timeout_ms", k.idle_timeout_ms),
                                    ("eagerness", k.eagerness),
                                ] {
                                    if present.is_some() {
                                        self.lost.push(path)
                                    }
                                }
                            }
                            if matches!(v, IrVad::SemanticVad { .. }) {
                                self.lost.push("semantic_vad")
                            }
                            self.vad = Some(Some(v))
                        }
                        Err(_) => self.lost.push("turn_detection"),
                    },
                    Field::Absent => {}
                }
            }
        }
        if let Field::Value(n) = p.max_output_tokens {
            if before {
                if let Ok(MaxOutputTokens::Limit(n)) = serde_json::from_slice(n.0) {
                    let n = n.max(1);
                    self.limit = Some(self.limit.map_or(n, |cap| cap.min(n)));
                }
            } else {
                self.lost.push("max_output_tokens")
            }
        }
    }
    pub fn manual(&self) -> bool {
        self.vad == Some(None)
    }
    pub fn echo(&self) -> impl Serialize + '_ {
        #[derive(Serialize)]
        struct Session<'a, A: Serialize, T: Serialize> {
            #[serde(rename = "type")]
            kind: &'static str,
            id: &'static str,
            object: &'static str,
            #[serde(skip_serializing_if = "Option::is_none")]
            model: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            instructions: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            output_modalities: Option<[&'a str; 1]>,
            #[serde(skip_serializing_if = "Option::is_none")]
            max_output_tokens: Option<u32>,
            audio: A,
            tools: T,
        }
        #[derive(Serialize)]
        struct Input<F: Serialize, V: Serialize> {
            format: F,
            #[serde(skip_serializing_if = "Option::is_none")]
            turn_detection: Option<Option<V>>,
        }
        #[derive(Serialize)]
        struct Output<'a, F: Serialize> {
            format: F,
            #[serde(skip_serializing_if = "Option::is_none")]
            voice: Option<&'a str>,
        }
        #[derive(Serialize)]
        struct Vad {
            #[serde(rename = "type")]
            kind: &'static str,
            interrupt_response: bool,
            #[serde(skip_serializing_if = "Option::is_none")]
            prefix_padding_ms: Option<u32>,
            #[serde(skip_serializing_if = "Option::is_none")]
            silence_duration_ms: Option<u32>,
        }
        let vad = self.vad.as_ref().map(|v| {
            v.as_ref().map(|v| {
                let (pad, silence, interrupt) = match v {
                    IrVad::ServerVad {
                        prefix_padding_ms,
                        silence_duration_ms,
                        interrupt_response,
                        ..
                    } => (
                        Some(*prefix_padding_ms),
                        Some(*silence_duration_ms),
                        *interrupt_response,
                    ),
                    IrVad::SemanticVad {
                        interrupt_response, ..
                    } => (None, None, *interrupt_response),
                };
                Vad {
                    kind: "server_vad",
                    interrupt_response: interrupt,
                    prefix_padding_ms: pad,
                    silence_duration_ms: silence,
                }
            })
        });
        #[derive(Serialize)]
        struct Tool<'a> {
            #[serde(rename = "type")]
            kind: &'static str,
            #[serde(flatten)]
            f: &'a Function,
        }
        struct Tools<'a>(&'a [Function]);
        impl Serialize for Tools<'_> {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.collect_seq(self.0.iter().map(|f| Tool {
                    kind: "function",
                    f,
                }))
            }
        }
        Session {
            kind: "realtime",
            id: "sess_bb1",
            object: "realtime.session",
            model: self.lock.model.as_deref(),
            instructions: self.instructions.as_deref(),
            output_modalities: self.modality.as_deref().map(|s| [s]),
            max_output_tokens: self.limit,
            audio: object!("input"=>Input{format:ga_format(self.input),turn_detection:vad},"output"=>Output{format:ga_format(self.output),voice:self.voice.as_deref()}),
            tools: Tools(&self.functions),
        }
    }
}
fn ga_format(f: AudioFormat) -> impl Serialize {
    #[derive(Serialize)]
    struct Format {
        #[serde(rename = "type")]
        kind: &'static str,
        #[serde(skip_serializing_if = "Option::is_none")]
        rate: Option<u32>,
    }
    let (kind, rate) = match f {
        AudioFormat::G711Ulaw => ("audio/pcmu", None),
        AudioFormat::G711Alaw => ("audio/pcma", None),
        _ => ("audio/pcm", Some(24000)),
    };
    Format { kind, rate }
}
