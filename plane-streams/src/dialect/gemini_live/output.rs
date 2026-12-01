// SPDX-License-Identifier: Apache-2.0

use super::gemini_live::read::{function, model_item, root, transcription, Node};
use super::output::{fields, unique, Delivery, Document, LIMIT};
use crate::codec::ir::codec::peek::{base64_len, Lite};
use crate::ir::event::{Down, Part, Payload};
use bumpalo::Bump;

#[derive(Debug, Default)]
pub(crate) struct Turn {
    requested: bool,
    audio: bool,
    transcript: String,
    input_transcript: String,
    text: String,
    thought: String,
    held: Vec<HeldFrame>,
    bytes: usize,
}

#[derive(Debug)]
struct HeldFrame {
    bytes: Vec<u8>,
    output_transcript: bool,
}

// Re-envelope a borrowed member only where a coalesced message needs different
// delivery times. The selected value is the reader's exact source span.
fn envelope(prefix: &[u8], raw: &[u8], suffix: &[u8]) -> Vec<u8> {
    let mut framed = Vec::with_capacity(prefix.len() + raw.len() + suffix.len());
    framed.extend_from_slice(prefix);
    framed.extend_from_slice(raw);
    framed.extend_from_slice(suffix);
    framed
}

fn object(node: Node<'_>) -> Option<()> {
    (node.raw.first() == Some(&b'{') && matches!(node.value, Lite::Obj(_))).then_some(())
}

fn call_fields(node: Node<'_>) -> Option<()> {
    fields(node.value, &["id", "name", "args"])?;
    if let Some(id) = node.get("id") {
        id.string()?;
    }
    object(node.get("args")?)
}

fn structured_call(node: Node<'_>, facts: &mut Document, arena: &Bump) -> Option<()> {
    call_fields(node)?;
    facts.call(&function(node, arena)?)
}

impl Turn {
    pub(crate) fn setup(&mut self, bytes: &[u8]) {
        let arena = Bump::new();
        if let Some(setup) = Lite::read_in(bytes, &arena)
            .as_ref()
            .and_then(|top| top.get("setup"))
        {
            self.requested = unique(setup)
                && ["outputAudioTranscription", "output_audio_transcription"]
                    .iter()
                    .any(|k| matches!(setup.get(k), Some(Lite::Obj(_))));
            if !self.requested {
                let held = std::mem::take(&mut self.held);
                self.held
                    .extend(held.into_iter().filter(|frame| !frame.output_transcript));
            }
        }
    }

    pub(crate) fn incomplete(&self) -> bool {
        self.audio || !self.transcript.is_empty() || !self.held.is_empty()
    }

    fn account(&mut self, size: usize) -> Option<()> {
        self.bytes = self.bytes.checked_add(size)?;
        (self.bytes <= LIMIT).then_some(())
    }

    fn model(&mut self, node: Node<'_>, arena: &Bump, out: &mut Delivery) -> Option<()> {
        fields(node.value, &["parts", "role"])?;
        if node
            .get("role")
            .is_some_and(|n| n.string() != Some("model"))
        {
            return None;
        }
        let parts = node.get("parts")?;
        if !matches!(parts.value, Lite::Arr(_)) {
            return None;
        }
        let item = model_item(node, arena)?;
        let mut facts = item.parts.iter();
        for (_, part) in parts.children() {
            // A Part's data is a union. The optional thought boolean is metadata on text.
            let mut thought = false;
            let mut content = None;
            for (key, field) in part.children() {
                let fact = facts.next()?;
                if *key == "thought" {
                    let Lite::Bool(value) = field.value else {
                        return None;
                    };
                    thought = *value;
                } else if content.replace((fact, *field)).is_some() {
                    return None;
                }
            }
            let (fact, field) = content?;
            let prefix = if node.get("role").is_some() {
                br#"{"serverContent":{"modelTurn":{"role":"model","parts":["#.as_slice()
            } else {
                br#"{"serverContent":{"modelTurn":{"parts":["#
            };
            let frame = envelope(prefix, part.raw, b"]}}}");
            match fact {
                Part::Text { text, .. } => {
                    self.account(frame.len())?;
                    if thought {
                        self.thought.push_str(text);
                    } else {
                        self.text.push_str(text);
                    }
                    self.held.push(HeldFrame {
                        bytes: frame,
                        output_transcript: false,
                    });
                }
                Part::Audio { chunk, .. } if !thought => {
                    fields(field.value, &["mimeType", "data"])?;
                    let Payload::Base64(audio) = chunk.payload else {
                        return None;
                    };
                    base64_len(audio)?;
                    self.audio = true;
                    out.unread = true;
                    out.frames.push(frame);
                }
                Part::ToolCall(call) if !thought => {
                    call_fields(field)?;
                    out.facts.call(call)?;
                    out.frames.push(frame);
                }
                _ => return None,
            }
        }
        facts.next().is_none().then_some(())
    }

    fn finish(&mut self, out: &mut Delivery) -> Option<()> {
        if self.audio && self.transcript.trim().is_empty() {
            return None;
        }
        if !self.text.is_empty() {
            out.facts.text("text", &self.text)?;
        }
        if !self.thought.is_empty() {
            out.facts.text("thought", &self.thought)?;
        }
        if !self.transcript.is_empty() {
            out.facts.text("transcript", &self.transcript)?;
        }
        if !self.input_transcript.is_empty() {
            out.facts.text("input_transcript", &self.input_transcript)?;
        }
        out.frames.extend(self.held.drain(..).map(|f| f.bytes));
        *self = Self {
            requested: self.requested,
            ..Self::default()
        };
        Some(())
    }

    pub(crate) fn read(&mut self, bytes: &[u8]) -> Option<Delivery> {
        let arena = Bump::new();
        let top = root(bytes, &arena)?;
        if !unique(top.value) || top.children().is_empty() {
            return None;
        }
        let mut out = Delivery::default();
        let mut boundaries = Vec::new();
        for (key, node) in top.children() {
            match *key {
                "serverContent" => {
                    object(*node)?;
                    for (key, field) in node.children() {
                        match *key {
                            "modelTurn" => self.model(*field, &arena, &mut out)?,
                            "outputTranscription" => {
                                fields(field.value, &["text", "finished"])?;
                                let Down::TranscriptDelta { text, .. } =
                                    transcription(*field, &arena, false)?
                                else {
                                    return None;
                                };
                                let text = text.unwrap_or_default();
                                if field.get("text").is_none()
                                    && !matches!(
                                        field.get("finished").map(|n| n.value),
                                        Some(Lite::Bool(true))
                                    )
                                {
                                    return None;
                                }
                                if let Some(flag) = field.get("finished") {
                                    if !matches!(flag.value, Lite::Bool(_)) {
                                        return None;
                                    }
                                }
                                self.account(field.raw.len())?;
                                self.transcript.push_str(text);
                                if self.requested {
                                    let frame = envelope(
                                        br#"{"serverContent":{"outputTranscription":"#,
                                        field.raw,
                                        b"}}",
                                    );
                                    self.account(frame.len())?;
                                    self.held.push(HeldFrame {
                                        bytes: frame,
                                        output_transcript: true,
                                    });
                                }
                            }
                            "turnComplete" | "interrupted"
                                if matches!(field.value, Lite::Bool(true)) =>
                            {
                                // A boundary can precede the transcript in the same object.
                                boundaries.push(member("serverContent", key, field.raw));
                            }
                            "inputTranscription" | "interimInputTranscription" => {
                                fields(field.value, &["text", "finished"])?;
                                let Down::TranscriptDelta { text, .. } =
                                    transcription(*field, &arena, true)?
                                else {
                                    return None;
                                };
                                if text.is_none()
                                    && !matches!(
                                        field.get("finished").map(|n| n.value),
                                        Some(Lite::Bool(true))
                                    )
                                {
                                    return None;
                                }
                                if field
                                    .get("finished")
                                    .is_some_and(|n| !matches!(n.value, Lite::Bool(_)))
                                {
                                    return None;
                                }
                                let frame = member("serverContent", key, field.raw);
                                self.account(frame.len())?;
                                self.input_transcript.push_str(text.unwrap_or_default());
                                self.held.push(HeldFrame {
                                    bytes: frame,
                                    output_transcript: false,
                                });
                            }
                            "generationComplete" | "waitingForInput" | "turnComplete"
                            | "interrupted"
                                if matches!(field.value, Lite::Bool(_)) =>
                            {
                                out.facts.text("control", key)?;
                                let frame = member("serverContent", key, field.raw);
                                if self.held.is_empty() {
                                    out.frames.push(frame);
                                } else {
                                    self.account(frame.len())?;
                                    self.held.push(HeldFrame {
                                        bytes: frame,
                                        output_transcript: false,
                                    });
                                }
                            }
                            _ => return None,
                        }
                    }
                }
                "toolCall" => {
                    fields(node.value, &["functionCalls"])?;
                    let calls = node.get("functionCalls")?;
                    if !matches!(calls.value, Lite::Arr(_)) || calls.children().is_empty() {
                        return None;
                    }
                    for (_, call) in calls.children() {
                        structured_call(*call, &mut out.facts, &arena)?;
                    }
                    out.frames.push(member("", key, node.raw));
                }
                "setupComplete" if node.children().is_empty() => {
                    object(*node)?;
                    out.facts.text("control", key)?;
                    out.frames.push(member("", key, node.raw));
                }
                "goAway" => {
                    fields(node.value, &["timeLeft"])?;
                    out.facts.text("go_away", node.get("timeLeft")?.string()?)?;
                    out.frames.push(member("", key, node.raw));
                }
                "usageMetadata"
                | "voiceActivity"
                | "sessionResumptionUpdate"
                | "toolCallCancellation" => {
                    object(*node)?;
                    let allowed: &[&str] = match *key {
                        "usageMetadata" => &[
                            "promptTokenCount",
                            "cachedContentTokenCount",
                            "responseTokenCount",
                            "toolUsePromptTokenCount",
                            "thoughtsTokenCount",
                            "totalTokenCount",
                            "promptTokensDetails",
                            "cacheTokensDetails",
                            "responseTokensDetails",
                            "toolUsePromptTokensDetails",
                        ],
                        "voiceActivity" => &["type", "audioOffset"],
                        "sessionResumptionUpdate" => {
                            &["newHandle", "resumable", "lastConsumedClientMessageIndex"]
                        }
                        _ => &["ids"],
                    };
                    fields(node.value, allowed)?;
                    super::output::control_text(node.value, &mut out.facts)?;
                    out.facts.text("control", key)?;
                    out.frames.push(member("", key, node.raw));
                }
                _ => return None,
            }
        }
        if !boundaries.is_empty() {
            self.finish(&mut out)?;
            out.frames.append(&mut boundaries);
            out.facts.text("control", "turn_end")?;
            // A media-only caller renders no frame of the boundary: its transcript is screened
            // at a playback checkpoint instead.
            out.checkpoint = true;
        }
        Some(out)
    }
}

// Both keys are selected from the protocol literals above.
fn member(parent: &str, key: &str, raw: &[u8]) -> Vec<u8> {
    let mut framed = Vec::with_capacity(parent.len() + key.len() + raw.len() + 12);
    if !parent.is_empty() {
        framed.extend_from_slice(b"{\"");
        framed.extend_from_slice(parent.as_bytes());
        framed.extend_from_slice(b"\":");
    }
    framed.extend_from_slice(b"{\"");
    framed.extend_from_slice(key.as_bytes());
    framed.extend_from_slice(b"\":");
    framed.extend_from_slice(raw);
    framed.push(b'}');
    if !parent.is_empty() {
        framed.push(b'}');
    }
    framed
}
