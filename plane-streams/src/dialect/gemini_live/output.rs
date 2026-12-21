// SPDX-License-Identifier: Apache-2.0

use super::gemini_live::read::{function, model_item, root, transcription, Node};
use super::output::{fields, unique, Delivery, Document, LIMIT};
use crate::codec::ir::codec::peek::{base64_len_any_alphabet, reset_frame_arena, Lite};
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
    /// The arena every frame (and every caller `setup`) is read in, reset for each read.
    arena: Bump,
    /// The turn boundaries of the frame being read, delivered after the turn's held frames.
    boundaries: Vec<Vec<u8>>,
    /// The held frames a `setup` sorts through, reused.
    sorting: Vec<HeldFrame>,
}

#[derive(Debug)]
struct HeldFrame {
    bytes: Vec<u8>,
    output_transcript: bool,
}

/// A selected member of the frame being read, re-enveloped only where a coalesced message needs
/// different delivery times. The member is the reader's exact source span.
#[derive(Clone, Copy)]
enum Wrap<'f> {
    /// `raw` between a literal prefix and suffix.
    Envelope(&'static [u8], &'f [u8], &'static [u8]),
    /// `raw` as the member `key` of an object, itself the member `parent` of one (when named).
    Member(&'static str, &'f str, &'f [u8]),
}

impl Wrap<'_> {
    fn len(self) -> usize {
        match self {
            Wrap::Envelope(prefix, raw, suffix) => prefix.len() + raw.len() + suffix.len(),
            Wrap::Member(parent, key, raw) => {
                let outer = if parent.is_empty() {
                    0
                } else {
                    parent.len() + 5
                };
                outer + key.len() + raw.len() + 5
            }
        }
    }

    /// Write the frame at the end of `into`.
    fn write(self, into: &mut Vec<u8>) {
        match self {
            Wrap::Envelope(prefix, raw, suffix) => {
                into.extend_from_slice(prefix);
                into.extend_from_slice(raw);
                into.extend_from_slice(suffix);
            }
            Wrap::Member(parent, key, raw) => {
                if !parent.is_empty() {
                    into.extend_from_slice(b"{\"");
                    into.extend_from_slice(parent.as_bytes());
                    into.extend_from_slice(b"\":");
                }
                into.extend_from_slice(b"{\"");
                into.extend_from_slice(key.as_bytes());
                into.extend_from_slice(b"\":");
                into.extend_from_slice(raw);
                into.push(b'}');
                if !parent.is_empty() {
                    into.push(b'}');
                }
            }
        }
    }

    /// Whether the frame is exactly `bytes`: then `bytes` is delivered as it arrived.
    fn is(self, bytes: &[u8]) -> bool {
        if bytes.len() != self.len() {
            return false;
        }
        let mut rest = bytes;
        let mut take = |piece: &[u8]| match rest.strip_prefix(piece) {
            Some(after) => {
                rest = after;
                true
            }
            None => false,
        };
        match self {
            Wrap::Envelope(prefix, raw, suffix) => take(prefix) && take(raw) && take(suffix),
            Wrap::Member(parent, key, raw) => {
                let opened = parent.is_empty()
                    || (take(b"{\"".as_slice())
                        && take(parent.as_bytes())
                        && take(b"\":".as_slice()));
                opened
                    && take(b"{\"".as_slice())
                    && take(key.as_bytes())
                    && take(b"\":".as_slice())
                    && take(raw)
                    && take(b"}".as_slice())
                    && (parent.is_empty() || take(b"}".as_slice()))
            }
        }
    }

    /// The frame, in a buffer of `out`'s.
    fn frame(self, out: &mut Delivery) -> Vec<u8> {
        let mut frame = out.buffer();
        self.write(&mut frame);
        frame
    }
}

/// The frames a read delivers at once, in order. The first is kept unwritten until a second
/// comes (or the read ends): a frame that is a single such member is delivered as it arrived.
struct Immediate<'f> {
    first: Option<Wrap<'f>>,
}

impl<'f> Immediate<'f> {
    fn push(&mut self, wrap: Wrap<'f>, out: &mut Delivery) {
        if self.first.is_none() && out.frames.is_empty() {
            self.first = Some(wrap);
            return;
        }
        self.flush(out);
        let frame = wrap.frame(out);
        out.frames.push(frame);
    }

    /// Write the kept first frame, if any.
    fn flush(&mut self, out: &mut Delivery) {
        if let Some(first) = self.first.take() {
            let frame = first.frame(out);
            out.frames.push(frame);
        }
    }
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

/// Whether a caller frame has a top-level `setup` member (literal or JSON-escaped).
/// Audio and other caller messages are skipped without full parsing or byte-window scans.
fn may_name_setup(bytes: &[u8]) -> bool {
    let mut i = crate::spans::past_ws(bytes, 0);
    if bytes.get(i) != Some(&b'{') {
        return false;
    }
    i = crate::spans::past_ws(bytes, i + 1);
    if bytes.get(i) == Some(&b'}') {
        return false;
    }
    loop {
        let key_start = i;
        let Some(key_end) = crate::spans::string_end(bytes, i) else {
            return false;
        };
        let raw_key = &bytes[key_start..key_end];
        if raw_key == b"\"setup\""
            || (raw_key.len() <= 2 + "setup".len() * 6
                && raw_key.contains(&b'\\')
                && crate::spans::text_of(raw_key).as_deref() == Some("setup"))
        {
            return true;
        }
        i = crate::spans::past_ws(bytes, key_end);
        if bytes.get(i) != Some(&b':') {
            return false;
        }
        let Some(end) = crate::spans::value_end(bytes, i + 1) else {
            return false;
        };
        i = crate::spans::past_ws(bytes, end);
        match bytes.get(i) {
            Some(b',') => i = crate::spans::past_ws(bytes, i + 1),
            _ => return false,
        }
    }
}

impl Turn {
    pub(crate) fn setup(&mut self, bytes: &[u8], out: &mut Delivery) {
        if !may_name_setup(bytes) {
            return;
        }
        let mut arena = std::mem::take(&mut self.arena);
        reset_frame_arena(&mut arena);
        self.setup_in(bytes, &arena, out);
        self.arena = arena;
    }

    fn setup_in(&mut self, bytes: &[u8], arena: &Bump, out: &mut Delivery) {
        if let Some(setup) = Lite::read_in(bytes, arena)
            .as_ref()
            .and_then(|top| top.get("setup"))
        {
            self.requested = unique(setup)
                && ["outputAudioTranscription", "output_audio_transcription"]
                    .iter()
                    .any(|k| matches!(setup.get(k), Some(Lite::Obj(_))));
            if !self.requested {
                // The held output transcripts are dropped (their bytes stay counted).
                std::mem::swap(&mut self.held, &mut self.sorting);
                for frame in self.sorting.drain(..) {
                    if frame.output_transcript {
                        out.recycle(frame.bytes);
                    } else {
                        self.held.push(frame);
                    }
                }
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

    /// Hold `wrap`'s frame until the turn ends.
    fn hold(&mut self, wrap: Wrap<'_>, output_transcript: bool, out: &mut Delivery) -> Option<()> {
        self.account(wrap.len())?;
        let frame = wrap.frame(out);
        self.held.push(HeldFrame {
            bytes: frame,
            output_transcript,
        });
        Some(())
    }

    fn model<'f>(
        &mut self,
        node: Node<'f>,
        arena: &'f Bump,
        out: &mut Delivery,
        now: &mut Immediate<'f>,
    ) -> Option<()> {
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
            let wrap = Wrap::Envelope(prefix, part.raw, b"]}}}");
            match fact {
                Part::Text { text, .. } => {
                    if thought {
                        self.thought.push_str(text);
                    } else {
                        self.text.push_str(text);
                    }
                    self.hold(wrap, false, out)?;
                }
                Part::Audio { chunk, .. } if !thought => {
                    fields(field.value, &["mimeType", "data"])?;
                    let Payload::Base64(audio) = chunk.payload else {
                        return None;
                    };
                    base64_len_any_alphabet(audio)?;
                    self.audio = true;
                    out.unread = true;
                    now.push(wrap, out);
                }
                Part::ToolCall(call) if !thought => {
                    call_fields(field)?;
                    out.facts.call(call)?;
                    now.push(wrap, out);
                }
                _ => return None,
            }
        }
        facts.next().is_none().then_some(())
    }

    /// The turn ended: its facts are stated and its held frames delivered (after the frames
    /// already delivered); its text is cleared for the next turn, its storage kept.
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
        self.audio = false;
        self.transcript.clear();
        self.input_transcript.clear();
        self.text.clear();
        self.thought.clear();
        self.bytes = 0;
        Some(())
    }

    pub(crate) fn read(&mut self, bytes: &[u8], out: &mut Delivery) -> Option<()> {
        let mut arena = std::mem::take(&mut self.arena);
        reset_frame_arena(&mut arena);
        let read = self.read_in(bytes, &arena, out);
        self.arena = arena;
        read
    }

    fn read_in<'f>(&mut self, bytes: &'f [u8], arena: &'f Bump, out: &mut Delivery) -> Option<()> {
        let top = root(bytes, arena)?;
        if !unique(top.value) || top.children().is_empty() {
            return None;
        }
        let mut now = Immediate { first: None };
        self.boundaries.clear();
        for (key, node) in top.children() {
            match *key {
                "serverContent" => {
                    object(*node)?;
                    for (key, field) in node.children() {
                        match *key {
                            "modelTurn" => self.model(*field, arena, out, &mut now)?,
                            "outputTranscription" => {
                                fields(field.value, &["text", "finished"])?;
                                let Down::TranscriptDelta { text, .. } =
                                    transcription(*field, arena, false)?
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
                                    let wrap = Wrap::Envelope(
                                        br#"{"serverContent":{"outputTranscription":"#,
                                        field.raw,
                                        b"}}",
                                    );
                                    self.hold(wrap, true, out)?;
                                }
                            }
                            "turnComplete" | "interrupted"
                                if matches!(field.value, Lite::Bool(true)) =>
                            {
                                // A boundary can precede the transcript in the same object.
                                let frame =
                                    Wrap::Member("serverContent", key, field.raw).frame(out);
                                self.boundaries.push(frame);
                            }
                            "inputTranscription" | "interimInputTranscription" => {
                                fields(field.value, &["text", "finished"])?;
                                let Down::TranscriptDelta { text, .. } =
                                    transcription(*field, arena, true)?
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
                                self.input_transcript.push_str(text.unwrap_or_default());
                                self.hold(
                                    Wrap::Member("serverContent", key, field.raw),
                                    false,
                                    out,
                                )?;
                            }
                            "generationComplete" | "waitingForInput" | "turnComplete"
                            | "interrupted"
                                if matches!(field.value, Lite::Bool(_)) =>
                            {
                                out.facts.text("control", key)?;
                                let wrap = Wrap::Member("serverContent", key, field.raw);
                                if self.held.is_empty() {
                                    now.push(wrap, out);
                                } else {
                                    self.hold(wrap, false, out)?;
                                }
                            }
                            "interactionStatus"
                                if matches!(
                                    field.string(),
                                    Some(
                                        "INTERACTION_STATUS_UNSPECIFIED"
                                            | "IN_PROGRESS"
                                            | "REQUIRES_ACTION"
                                            | "IDLE"
                                    )
                                ) =>
                            {
                                out.facts.text("control", key)?;
                                let wrap = Wrap::Member("serverContent", key, field.raw);
                                if self.held.is_empty() {
                                    now.push(wrap, out);
                                } else {
                                    self.hold(wrap, false, out)?;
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
                        structured_call(*call, &mut out.facts, arena)?;
                    }
                    now.push(Wrap::Member("", key, node.raw), out);
                }
                "setupComplete" if node.children().is_empty() => {
                    object(*node)?;
                    out.facts.text("control", key)?;
                    now.push(Wrap::Member("", key, node.raw), out);
                }
                "goAway" => {
                    fields(node.value, &["timeLeft"])?;
                    out.facts.text("go_away", node.get("timeLeft")?.string()?)?;
                    now.push(Wrap::Member("", key, node.raw), out);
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
                    now.push(Wrap::Member("", key, node.raw), out);
                }
                _ => return None,
            }
        }
        if !self.boundaries.is_empty() {
            now.flush(out);
            self.finish(out)?;
            out.frames.append(&mut self.boundaries);
            out.facts.text("control", "turn_end")?;
            // A media-only caller renders no frame of the boundary: its transcript is screened
            // at a playback checkpoint instead.
            out.checkpoint = true;
        } else if let Some(first) = now.first.take() {
            if out.frames.is_empty() && first.is(bytes) {
                out.current = true;
            } else {
                let frame = first.frame(out);
                out.frames.push(frame);
            }
        }
        Some(())
    }
}

#[cfg(test)]
#[path = "../../tests/live_output_gate.rs"]
mod gate_tests;
