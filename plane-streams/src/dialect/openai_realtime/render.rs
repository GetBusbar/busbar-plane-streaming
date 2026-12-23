// SPDX-License-Identifier: Apache-2.0
//! Render caller events. An active response owns its open items and parts until they are closed.
use super::{
    negotiated::Negotiated,
    wire::{encode, object, Fields, Member, Present},
};
use crate::{
    ir::bridge::{release_peak, Limits},
    session_unit::Carry,
};
use serde::{ser::SerializeMap, Serialize, Serializer};
use serde_json::value::RawValue;
use std::borrow::Cow;
use std::collections::VecDeque;

#[derive(Debug, Default)]
struct Emitter {
    seq: u64,
    buf: Vec<u8>,
}
impl Emitter {
    fn send(&mut self, kind: &str, body: impl Fields, to: &mut dyn Carry) {
        struct Event<'a, T> {
            id: u64,
            kind: &'a str,
            body: T,
        }
        impl<T: Fields> Serialize for Event<'_, T> {
            fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                let mut m = s.serialize_map(None)?;
                m.serialize_entry("event_id", &format_args!("evt_bb{}", self.id))?;
                m.serialize_entry("type", self.kind)?;
                self.body.fields(&mut m)?;
                m.end()
            }
        }
        self.seq += 1;
        to.caller(encode(
            &mut self.buf,
            Event {
                id: self.seq,
                kind,
                body,
            },
        ));
        // One large echo must not hold its peak for the rest of the session.
        release_peak(&mut self.buf);
    }
}
#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Content {
    OutputAudio { transcript: String },
    OutputText { text: String },
}
/// A content part as the `response.content_part.added` and `.done` events carry it: their GA schema
/// names the part `audio` or `text`, where the item's own content says `output_audio` or
/// `output_text`.
struct Part<'a>(&'a Content);
impl Serialize for Part<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut m = s.serialize_map(Some(2))?;
        match self.0 {
            Content::OutputAudio { transcript } => {
                m.serialize_entry("type", "audio")?;
                m.serialize_entry("transcript", transcript)?;
            }
            Content::OutputText { text } => {
                m.serialize_entry("type", "text")?;
                m.serialize_entry("text", text)?;
            }
        }
        m.end()
    }
}
#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Body {
    Message {
        role: &'static str,
        content: Vec<Content>,
    },
    FunctionCall {
        call_id: String,
        name: String,
        arguments: String,
    },
}
#[derive(Debug, Serialize)]
struct Item {
    id: String,
    object: &'static str,
    status: &'static str,
    #[serde(flatten)]
    body: Body,
}
impl Item {
    fn payload_bytes(&self) -> usize {
        match &self.body {
            Body::Message { content, .. } => content
                .iter()
                .map(|part| match part {
                    Content::OutputAudio { transcript } => transcript.len(),
                    Content::OutputText { text } => text.len(),
                })
                .sum(),
            Body::FunctionCall {
                call_id,
                name,
                arguments,
            } => call_id.len() + name.len() + arguments.len(),
        }
    }
}
#[derive(Debug)]
struct Response {
    id: String,
    output: Vec<Item>,
    previous: Option<String>,
    metadata: Option<Box<RawValue>>,
    open: bool,
    bytes: usize,
    parts: usize,
    calls: usize,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Transcript {
    Sent,
    Dropped,
    Overflow,
}
#[derive(Debug, Default)]
pub(super) struct Caller {
    events: Emitter,
    seq: u64,
    history: VecDeque<String>,
    user: Option<String>,
    response: Option<Response>,
    /// The closed responses' items, newest last, kept as rendered (no audio) to answer
    /// `conversation.item.retrieve`; bounded by both `history_limit` and `max_kept_bytes`.
    kept: VecDeque<Item>,
    kept_bytes: usize,
    pub metadata: Option<Box<RawValue>>,
    history_limit: usize,
    max_response_bytes: usize,
    max_response_parts: usize,
    max_response_calls: usize,
    max_kept_bytes: usize,
}
impl Caller {
    pub fn new(limits: Limits) -> Self {
        Self {
            history_limit: limits.item_ids,
            max_response_bytes: limits.text_bytes,
            max_response_parts: limits.text_items,
            max_response_calls: limits.calls,
            max_kept_bytes: limits.held_bytes.min(limits.text_bytes.saturating_mul(4)),
            ..Self::default()
        }
    }
    fn id(&mut self, prefix: &str) -> String {
        self.seq += 1;
        crate::cold::words(format_args!("{prefix}_bb{}", self.seq))
    }
    pub fn last(&self) -> Option<&str> {
        self.history.back().map(String::as_str)
    }
    fn remember(&mut self, id: &str) {
        if self.history_limit > 0 {
            if self.history.len() == self.history_limit {
                self.history.pop_front();
            }
            self.history.push_back(id.into());
        }
    }
    pub fn session(&mut self, created: bool, cfg: &Negotiated, to: &mut dyn Carry) {
        self.events.send(
            if created {
                "session.created"
            } else {
                "session.updated"
            },
            object!("session"=>cfg.echo()),
            to,
        );
    }
    pub fn error(&mut self, code: &str, message: &str, event: Option<&str>, to: &mut dyn Carry) {
        #[derive(Serialize)]
        struct Error<'a> {
            #[serde(rename = "type")]
            kind: &'a str,
            code: &'a str,
            message: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            event_id: Option<&'a str>,
        }
        self.events.send(
            "error",
            object!("error"=>Error{kind:"invalid_request_error",code,message,event_id:event}),
            to,
        )
    }
    /// Answer `conversation.item.retrieve` for an item this caller was rendered, open or closed, as
    /// it was rendered. `None` when no such item is held; else whether its audio is left out (the
    /// bridge relays audio and keeps none).
    pub fn retrieve(&mut self, id: &str, to: &mut dyn Carry) -> Option<bool> {
        let open = self.response.as_ref().map_or(&[][..], |r| &r.output[..]);
        let mut held = None;
        for item in open.iter().chain(self.kept.iter()) {
            if item.id == id {
                held = Some(item);
                break;
            }
        }
        let item = held?;
        let audio = matches!(&item.body, Body::Message { content, .. }
            if content.iter().any(|c| matches!(c, Content::OutputAudio { .. })));
        self.events
            .send("conversation.item.retrieved", object!("item"=>item), to);
        Some(audio)
    }
    fn keep(&mut self, items: Vec<Item>) {
        if self.history_limit == 0 || self.max_kept_bytes == 0 {
            return;
        }
        for item in items {
            let size = item.payload_bytes();
            if size > self.max_kept_bytes {
                continue;
            }
            while self.kept.len() == self.history_limit
                || self.kept_bytes.saturating_add(size) > self.max_kept_bytes
            {
                let Some(old) = self.kept.pop_front() else {
                    break;
                };
                self.kept_bytes = self.kept_bytes.saturating_sub(old.payload_bytes());
            }
            self.kept_bytes += size;
            self.kept.push_back(item);
        }
    }
    pub fn call_id(&mut self) -> String {
        self.id("call")
    }
    pub fn matches_response(&self, id: &str) -> bool {
        self.response.as_ref().is_some_and(|r| r.id == id)
    }
    pub fn active(&self) -> bool {
        self.response.is_some()
    }
    pub fn speaking(&self) -> bool {
        self.user.is_some()
    }
    pub fn start_speech(&mut self, ms: u64, to: &mut dyn Carry) {
        if self.user.is_some() {
            return;
        }
        let id = self.id("item");
        self.events.send(
            "input_audio_buffer.speech_started",
            object!("audio_start_ms"=>ms,"item_id"=>&id),
            to,
        );
        self.user = Some(id);
    }
    pub fn commit(&mut self, ms: u64, to: &mut dyn Carry) {
        let id = if let Some(id) = self.user.take() {
            self.events.send(
                "input_audio_buffer.speech_stopped",
                object!("audio_end_ms"=>ms,"item_id"=>&id),
                to,
            );
            id
        } else {
            self.id("item")
        };
        self.events.send(
            "input_audio_buffer.committed",
            object!("item_id"=>&id,"previous_item_id"=>self.history.back()),
            to,
        );
        let item = object!("id"=>&id,"object"=>"realtime.item","type"=>"message","role"=>"user","status"=>"completed","content"=>[object!("type"=>"input_audio")]);
        self.history_item(&id, &item, to)
    }
    pub fn history_item(&mut self, id: &str, item: &impl Serialize, to: &mut dyn Carry) {
        for kind in ["conversation.item.added", "conversation.item.done"] {
            self.events.send(
                kind,
                object!("previous_item_id"=>self.history.back(),"item"=>item),
                to,
            )
        }
        self.remember(id)
    }
    pub fn caller_item(&mut self, id: Option<&str>, raw: &RawValue, to: &mut dyn Carry) {
        // A supplied id remains the caller's insertion anchor. Supply an id for anonymous items.
        let id = id.map_or_else(|| self.id("item"), String::from);
        #[derive(serde::Deserialize, Serialize)]
        struct ItemEcho<'a> {
            #[serde(default, borrow)]
            id: Option<Cow<'a, str>>,
            #[serde(rename = "type", borrow)]
            kind: Cow<'a, str>,
            #[serde(skip_serializing_if = "Option::is_none", borrow)]
            role: Option<Cow<'a, str>>,
            #[serde(skip_serializing_if = "Option::is_none")]
            content: Option<&'a RawValue>,
            #[serde(skip_serializing_if = "Option::is_none", borrow)]
            call_id: Option<Cow<'a, str>>,
            #[serde(skip_serializing_if = "Option::is_none", borrow)]
            name: Option<Cow<'a, str>>,
            #[serde(skip_serializing_if = "Option::is_none")]
            arguments: Option<&'a RawValue>,
            #[serde(skip_serializing_if = "Option::is_none")]
            output: Option<&'a RawValue>,
        }
        if let Ok(mut item) = serde_json::from_str::<ItemEcho<'_>>(raw.get()) {
            item.id = Some(Cow::Borrowed(&id));
            self.history_item(&id, &item, to)
        }
    }
    fn begin(&mut self, to: &mut dyn Carry) {
        if self.active() {
            return;
        }
        let id = self.id("resp");
        let metadata = self.metadata.take();
        self.events.send("response.created",object!("response"=>object!("id"=>&id,"object"=>"realtime.response","status"=>"in_progress","output"=>[] as [u8;0],"metadata"=>&metadata)),to);
        self.response = Some(Response {
            id,
            output: Vec::new(),
            metadata,
            previous: None,
            open: false,
            bytes: 0,
            parts: 0,
            calls: 0,
        });
    }
    fn add(&mut self, body: Body, to: &mut dyn Carry) {
        self.begin(to);
        let id = self.id("item");
        let previous = self.history.back().cloned();
        self.remember(&id);
        let r = self.response.as_mut().expect("response opened");
        let item = Item {
            id,
            object: "realtime.item",
            status: "in_progress",
            body,
        };
        self.events.send(
            "conversation.item.added",
            object!("item"=>&item,"previous_item_id"=>&previous),
            to,
        );
        self.events.send(
            "response.output_item.added",
            object!("response_id"=>&r.id,"output_index"=>r.output.len(),"item"=>&item),
            to,
        );
        r.previous = previous;
        r.output.push(item);
        r.open = true;
    }
    pub fn delta(&mut self, audio: bool, data: &str, to: &mut dyn Carry) -> bool {
        let (cur_bytes, cur_parts, need_item, need_part) = match &self.response {
            None => (0, 0, true, true),
            Some(r) if !r.open => (r.bytes, r.parts, true, true),
            Some(r) => {
                let need_part = match r.output.last().map(|item| &item.body) {
                    Some(Body::Message { content, .. }) => match content.last() {
                        None => true,
                        Some(p) => audio != matches!(p, Content::OutputAudio { .. }),
                    },
                    _ => return true,
                };
                (r.bytes, r.parts, false, need_part)
            }
        };
        let added_parts = usize::from(need_part);
        let added_bytes = if audio { 0 } else { data.len() };
        if cur_parts.saturating_add(added_parts) > self.max_response_parts
            || cur_bytes.saturating_add(added_bytes) > self.max_response_bytes
        {
            return false;
        }
        self.begin(to);
        if need_item {
            self.add(
                Body::Message {
                    role: "assistant",
                    content: Vec::new(),
                },
                to,
            )
        }
        let r = self.response.as_mut().expect("response opened");
        let oi = r.output.len() - 1;
        let item = &mut r.output[oi];
        let Body::Message { content, .. } = &mut item.body else {
            return true;
        };
        if need_part {
            if let Some((ci, part)) = content.iter().enumerate().next_back() {
                Self::close_part(&mut self.events, &r.id, &item.id, oi, ci, part, to)
            }
            let part = if audio {
                Content::OutputAudio {
                    transcript: String::new(),
                }
            } else {
                Content::OutputText {
                    text: String::new(),
                }
            };
            self.events.send("response.content_part.added",object!("response_id"=>&r.id,"item_id"=>&item.id,"output_index"=>oi,"content_index"=>content.len(),"part"=>Part(&part)),to);
            content.push(part);
            r.parts += 1;
        }
        let ci = content.len() - 1;
        let kind = if let Content::OutputText { text } = &mut content[ci] {
            text.push_str(data);
            r.bytes += data.len();
            "response.output_text.delta"
        } else {
            "response.output_audio.delta"
        };
        self.events.send(kind,object!("response_id"=>&r.id,"item_id"=>&item.id,"output_index"=>oi,"content_index"=>ci,"delta"=>data),to);
        true
    }
    pub fn transcript(&mut self, data: &str, to: &mut dyn Carry) -> Transcript {
        let Some(r) = &mut self.response else {
            return Transcript::Dropped;
        };
        let Some((oi, item)) = r.output.iter_mut().enumerate().next_back() else {
            return Transcript::Dropped;
        };
        let Body::Message { content, .. } = &mut item.body else {
            return Transcript::Dropped;
        };
        let Some((ci, Content::OutputAudio { transcript })) =
            content.iter_mut().enumerate().next_back()
        else {
            return Transcript::Dropped;
        };
        if r.bytes.saturating_add(data.len()) > self.max_response_bytes {
            return Transcript::Overflow;
        }
        r.bytes += data.len();
        transcript.push_str(data);
        self.events.send("response.output_audio_transcript.delta",object!("response_id"=>&r.id,"item_id"=>&item.id,"output_index"=>oi,"content_index"=>ci,"delta"=>data),to);
        Transcript::Sent
    }
    fn close_part(
        events: &mut Emitter,
        resp: &str,
        item: &str,
        oi: usize,
        ci: usize,
        part: &Content,
        to: &mut dyn Carry,
    ) {
        macro_rules! part_event {($kind:expr $(,$k:literal=>$v:expr)*)=>{events.send($kind,object!("response_id"=>resp,"item_id"=>item,"output_index"=>oi,"content_index"=>ci $(,$k=>$v)*),to)}}
        match part {
            Content::OutputAudio { transcript } => {
                part_event!("response.output_audio.done");
                if !transcript.is_empty() {
                    part_event!("response.output_audio_transcript.done","transcript"=>transcript)
                }
            }
            Content::OutputText { text } => part_event!("response.output_text.done","text"=>text),
        }
        part_event!("response.content_part.done","part"=>Part(part));
    }
    fn close_item(&mut self, interrupted: bool, to: &mut dyn Carry) {
        let Some(r) = &mut self.response else { return };
        if !std::mem::take(&mut r.open) {
            return;
        }
        let oi = r.output.len() - 1;
        let item = &mut r.output[oi];
        if let Body::Message { content, .. } = &item.body {
            if let Some((ci, p)) = content.iter().enumerate().next_back() {
                Self::close_part(&mut self.events, &r.id, &item.id, oi, ci, p, to)
            }
        }
        item.status = if interrupted {
            "incomplete"
        } else {
            "completed"
        };
        self.events.send(
            "response.output_item.done",
            object!("response_id"=>&r.id,"output_index"=>oi,"item"=>&item),
            to,
        );
        self.events.send(
            "conversation.item.done",
            object!("previous_item_id"=>&r.previous,"item"=>item),
            to,
        );
    }
    pub fn tool(&mut self, call: &str, name: &str, args: &str, to: &mut dyn Carry) -> bool {
        let added = call
            .len()
            .saturating_add(name.len())
            .saturating_add(args.len());
        let (cur_bytes, cur_calls) = self
            .response
            .as_ref()
            .map_or((0, 0), |r| (r.bytes, r.calls));
        // An open response keeps every call until it ends, answered or cancelled ones included.
        if cur_calls >= self.max_response_calls
            || cur_bytes.saturating_add(added) > self.max_response_bytes
        {
            return false;
        }
        self.close_item(false, to);
        self.add(
            Body::FunctionCall {
                call_id: call.into(),
                name: name.into(),
                arguments: String::new(),
            },
            to,
        );
        let r = self.response.as_mut().expect("response opened");
        let oi = r.output.len() - 1;
        let item = &mut r.output[oi];
        self.events.send("response.function_call_arguments.delta",object!("response_id"=>&r.id,"item_id"=>&item.id,"output_index"=>oi,"call_id"=>call,"delta"=>args),to);
        self.events.send("response.function_call_arguments.done",object!("response_id"=>&r.id,"item_id"=>&item.id,"output_index"=>oi,"call_id"=>call,"name"=>name,"arguments"=>args),to);
        if let Body::FunctionCall { arguments, .. } = &mut item.body {
            arguments.push_str(args);
        }
        r.bytes += added;
        r.calls += 1;
        self.close_item(false, to);
        true
    }
    pub fn finish(&mut self, reason: Option<&str>, to: &mut dyn Carry) {
        self.close_item(reason.is_some(), to);
        if let Some(r) = self.response.take() {
            let status = if reason.is_some() {
                "cancelled"
            } else {
                "completed"
            };
            // The GA response types `status_details` an object: a completed response omits it.
            let details = reason.map(|s| object!("type"=>"cancelled","reason"=>s));
            let response = Member(
                "id",
                &r.id,
                Member(
                    "object",
                    "realtime.response",
                    Member(
                        "status",
                        status,
                        Present(
                            "status_details",
                            details,
                            object!("metadata"=>&r.metadata,"output"=>&r.output),
                        ),
                    ),
                ),
            );
            self.events
                .send("response.done", object!("response"=>response), to);
            self.keep(r.output)
        }
    }
}
