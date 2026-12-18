// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! Borrowed session events shared by the dialect readers and writers.
//!
//! The frame and its one-read Lite arena outlive every event/fact returned by a
//! reader. Collections below are slices allocated in that arena, never owned DOMs.
//! A frame can contain several events (notably Live model parts plus usage).
//! Readers return them in wire order; an event's origin is the entire source frame.
//!
//! Same-dialect relay may use Origin.bytes. A reconstruction test withholds those
//! bytes: writers must render the modeled fields plus the borrowed raw members.
//! Unmodeled members are preserved only for their source dialect; translating them
//! requires the session's seam drop, never silent omission. Native events likewise
//! require a same-dialect relay or a seam drop. Native exceptions are enumerated in
//! events.tsv, including all four output_audio_buffer events (no media carrier).
//!
//! Audio conversion is ONE stage owned by the session unit in the IR layer, chosen
//! at open from (caller format, far format), with resampler state held per session.
//! Dialect writers accept only their own format. Chunk identifies the payload form;
//! AudioFormat is open to another encoding (including future 48 kHz Opus) without
//! changing Up or Down. There is no Track reader/writer in 1.6.0.

use crate::codec::ir::usage::IrDuplexUsage;

/// Dialect identity is supplied by the registry, without a dependency on a dialect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Dialect<'f>(
    /// Registry name of the wire dialect.
    pub &'f str,
);

/// The original frame, used only by the same-dialect relay optimization.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Origin<'f> {
    /// The reader's dialect.
    pub dialect: Dialect<'f>,
    /// Empty when testing reconstruction rather than the relay.
    pub bytes: &'f [u8],
}

/// A validated JSON value borrowed directly from the source frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawJson<'f>(
    /// Exact bytes of the source value.
    pub &'f [u8],
);

/// An unmodeled member and its enclosing object path, including array indices.
/// Readers validate the span and allocate only the path in the frame's arena.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawMember<'f> {
    /// Path to the enclosing object, or to a whole unmodeled array element, relative to the frame root.
    pub path: &'f [PathPart<'f>],
    /// Decoded member name, borrowed from the frame or arena. Empty for a whole array element.
    pub name: &'f str,
    /// The member's original JSON value, including its quoting/escaping.
    pub value: RawJson<'f>,
}

/// A position in a nested object or array.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathPart<'f> {
    /// An object member.
    Member(&'f str),
    /// An array element.
    Index(usize),
}

/// One event with the source information shared by every Up/Down variant.
#[derive(Debug)]
pub struct Event<'f, T> {
    /// The source frame; writers must also work when its bytes are withheld.
    pub origin: Origin<'f>,
    /// Source event/message discriminator; used for same-dialect reconstruction.
    pub wire_kind: &'f str,
    /// Source event identifier, absent where the protocol supplies none.
    pub event_id: Option<&'f str>,
    /// Typed, dialect-neutral facts.
    pub kind: T,
    /// Members not modeled below; same-dialect reconstruction preserves them.
    pub unmodeled: &'f [RawMember<'f>],
}

/// A codec name with its media parameters. Encoding is an open vocabulary:
/// adding a codec does not add a variant to either event enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioFormat<'f> {
    /// Codec identity, normalized by the reader (e.g. pcm_s16le or g711_ulaw).
    pub encoding: &'f str,
    /// Samples per second, as negotiated or stated on the frame.
    pub rate: u32,
    /// Number of interleaved channels.
    pub channels: u16,
}

/// The payload's physical representation; no decode/re-encode merely to read it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Payload<'f> {
    /// Base64 text from a JSON string, decoded for escapes by Lite if necessary.
    Base64(&'f str),
    /// Unencoded bytes (a later media carrier can use this without another IR).
    Raw(&'f [u8]),
}

/// An audio chunk in the format its source actually carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Chunk<'f> {
    /// Codec and sample rate before the session conversion stage.
    pub format: AudioFormat<'f>,
    /// Borrowed payload with an explicit representation.
    pub payload: Payload<'f>,
}

/// Non-audio media, including a video/image input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Blob<'f> {
    /// The source MIME type.
    pub mime_type: &'f str,
    /// Inline payload, if present.
    pub payload: Option<Payload<'f>>,
    /// A referenced resource, if present instead of inline data.
    pub uri: Option<&'f str>,
}

/// A field distinguishes absence, an explicit null and a value.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum Field<T> {
    /// A partial patch leaves this setting unchanged.
    #[default]
    Absent,
    /// The source explicitly clears this setting.
    Null,
    /// A supplied value.
    Value(T),
}

/// Borrowed session settings; protocol-specific settings remain raw members.
#[derive(Debug, Default, PartialEq)]
pub struct SessionPatch<'f> {
    /// Model identifier when the protocol permits the caller to supply it.
    pub model: Field<&'f str>,
    /// System instructions visible to lock/hook readers.
    pub instructions: Field<&'f str>,
    /// Requested modalities.
    pub modalities: Field<&'f [&'f str]>,
    /// Synthesis voice.
    pub voice: Field<&'f str>,
    /// Caller input format.
    pub input_audio: Field<AudioFormat<'f>>,
    /// Requested output format.
    pub output_audio: Field<AudioFormat<'f>>,
    /// Turn detection configuration; null has independent semantics.
    pub turn_detection: Field<RawJson<'f>>,
    /// Tool declarations, exposed as borrowed names/descriptions/schemas.
    pub tools: Field<&'f [ToolDeclaration<'f>]>,
    /// Tool selection policy.
    pub tool_choice: Field<RawJson<'f>>,
    /// Output limit, including protocol-specific unlimited tokens.
    pub max_output_tokens: Field<RawJson<'f>>,
    /// Source paths whose presence matters to reconstruction, e.g. an empty
    /// audio object or an explicit rate equal to the format's default.
    pub wire_paths: &'f [&'f [PathPart<'f>]],
}

/// A declaration in wire order. Only named functions have callable schema facts.
#[derive(Debug, PartialEq)]
pub enum ToolDeclaration<'f> {
    /// A named function with arguments described by a schema.
    Function(Tool<'f>),
    /// A dialect-specific declaration (for example a remote MCP server).
    Native(RawJson<'f>),
}

impl<'f> ToolDeclaration<'f> {
    /// Borrow the function facts when this declaration describes a function.
    pub fn function(&self) -> Option<&Tool<'f>> {
        match self {
            Self::Function(tool) => Some(tool),
            Self::Native(_) => None,
        }
    }
}

/// A function tool declaration.
#[derive(Debug, PartialEq)]
pub struct Tool<'f> {
    /// Function name.
    pub name: &'f str,
    /// Description if supplied.
    pub description: Option<&'f str>,
    /// Borrowed argument schema.
    pub parameters: Option<RawJson<'f>>,
    /// Original location of this declaration's extension members. Extensions
    /// follow a retained declaration when the tool list is reordered.
    pub source_path: &'f [PathPart<'f>],
}

/// One item part; text and tool content are facts for the output gate.
#[derive(Debug, PartialEq)]
pub enum Part<'f> {
    /// Text with its source part type (input/output text, for example).
    Text {
        /// Decoded text supplied by the source.
        text: &'f str,
        /// Source content-part type.
        kind: &'f str,
    },
    /// Audio with an optional associated transcript.
    Audio {
        /// Audio payload and its format.
        chunk: Chunk<'f>,
        /// Transcript associated with this audio.
        transcript: Option<&'f str>,
    },
    /// Image or video content.
    Media(Blob<'f>),
    /// A function call, including history authored by a caller.
    ToolCall(ToolCall<'f>),
    /// A function's result.
    ToolResult(ToolResult<'f>),
    /// A named part retained only for the same dialect.
    Native {
        /// Source content-part type.
        kind: &'f str,
        /// Original JSON value.
        value: RawJson<'f>,
    },
}

/// A conversation item, not an owned copy of its JSON object.
#[derive(Debug, PartialEq)]
pub struct Item<'f> {
    /// Item id if supplied.
    pub id: Option<&'f str>,
    /// User/assistant/system role as supplied by the source.
    pub role: Option<&'f str>,
    /// Content in wire order, allocated in the read arena.
    pub parts: &'f [Part<'f>],
    /// The insertion position; absence means append.
    pub previous_id: Field<&'f str>,
}

/// Function calls and argument deltas retain the name and arguments for hooks.
#[derive(Debug, PartialEq)]
pub struct ToolCall<'f> {
    /// The call's identifier, when present on this event.
    pub call_id: Option<&'f str>,
    /// The function name, when present on this event.
    pub name: Option<&'f str>,
    /// JSON argument string or argument delta, already decoded by Lite.
    pub arguments: Option<&'f str>,
    /// Structured arguments used by Live instead of an encoded JSON string.
    pub structured_arguments: Option<RawJson<'f>>,
    /// Whether this event completes the arguments.
    pub done: bool,
}

/// A caller-supplied function result.
#[derive(Debug, PartialEq)]
pub struct ToolResult<'f> {
    /// Identifier of the originating function call.
    pub call_id: &'f str,
    /// Function name where the source carries one.
    pub name: Option<&'f str>,
    /// Text result (OpenAI).
    pub output: Option<&'f str>,
    /// Structured result (Live).
    pub structured_output: Option<RawJson<'f>>,
}

/// Request to generate a response, including a bare greet-first trigger.
#[derive(Debug, PartialEq)]
pub struct ResponseCreate<'f> {
    /// An out-of-band response rather than the current conversation.
    pub out_of_band: bool,
    /// Optional overrides, merged under the operator lock.
    pub overrides: Option<SessionPatch<'f>>,
    /// Input items for an out-of-band request.
    pub input: Option<&'f [Item<'f>]>,
    /// Opaque metadata echoed by the bridge.
    pub metadata: Field<RawJson<'f>>,
}

/// Source position for output deltas and item lifecycle events.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Position<'f> {
    /// Response identifier.
    pub response_id: Option<&'f str>,
    /// Item identifier.
    pub item_id: Option<&'f str>,
    /// Index of the output item.
    pub output_index: Option<u64>,
    /// Index of the content part.
    pub content_index: Option<u64>,
}

/// Carrier control used by the separate Twilio dialect slice.
#[derive(Debug, PartialEq)]
pub enum Carrier<'f> {
    /// The carrier has connected.
    Connected,
    /// The carrier has opened a stream in the negotiated format.
    Start {
        /// Carrier call identity, if supplied.
        call_id: Option<&'f str>,
        /// Negotiated audio format for both directions.
        format: AudioFormat<'f>,
    },
    /// A stream ends.
    Stop,
    /// A playout acknowledgement.
    Mark(&'f str),
    /// A keypad signal.
    Dtmf(&'f str),
}

/// Caller-to-provider events. Each is carried in an Event with its origin.
#[derive(Debug, PartialEq)]
pub enum Up<'f> {
    /// Several simultaneous facts carried by one source message, in wire order.
    Batch(&'f [Up<'f>]),
    /// Apply a partial session configuration.
    Configure(SessionPatch<'f>),
    /// Append caller audio.
    Audio(Chunk<'f>),
    /// Commit the input buffer.
    Commit,
    /// Clear the input buffer (output-buffer clear is explicitly Native).
    Clear,
    /// Start manual input activity.
    ActivityStart,
    /// End manual input activity.
    ActivityEnd,
    /// End automatic input audio.
    AudioStreamEnd,
    /// Add a conversation item.
    Item(Item<'f>),
    /// Supply a function result.
    ToolResult(ToolResult<'f>),
    /// Remove unplayed audio from an item.
    Truncate {
        /// Conversation item identifier.
        item_id: &'f str,
        /// Index within the item's content.
        content_index: u64,
        /// Audio position in milliseconds at which playback ends.
        end_ms: u64,
    },
    /// Retrieve a conversation item.
    Retrieve(&'f str),
    /// Delete a conversation item.
    Delete(&'f str),
    /// Trigger a response.
    Respond(ResponseCreate<'f>),
    /// Cancel a response, optionally selected by id.
    Cancel(Option<&'f str>),
    /// Supply realtime text, independently of a stored item.
    Text(&'f str),
    /// Supply video/image content.
    Video(Blob<'f>),
    /// Carrier-specific session control.
    Carrier(Carrier<'f>),
    /// A named but unmodeled event from events.tsv; never an unknown catch-all.
    Native(&'f str),
}

/// Provider-to-caller events. A frame can yield multiple Event<Down> values.
#[derive(Debug, PartialEq)]
pub enum Down<'f> {
    /// Several simultaneous facts carried by one source message, in wire order.
    Batch(&'f [Down<'f>]),
    /// Session created or updated; the source kind distinguishes them.
    Ready(SessionPatch<'f>),
    /// Protocol error with the client's event id, if the source names it.
    Error {
        /// Provider error category.
        class: Option<&'f str>,
        /// Protocol error or close code.
        code: Option<&'f str>,
        /// Error text visible to the caller.
        message: &'f str,
        /// Caller event that caused the error.
        client_event_id: Option<&'f str>,
    },
    /// Input voice activity begins; Live may supply no timestamp.
    SpeechStarted {
        /// Audio offset in milliseconds when supplied.
        ms: Option<u64>,
    },
    /// Input voice activity ends.
    SpeechStopped {
        /// Audio offset in milliseconds when supplied.
        ms: Option<u64>,
    },
    /// Input was committed, with item identity for history bookkeeping.
    Committed {
        /// Conversation item identifier.
        item_id: Option<&'f str>,
        /// Preceding conversation item.
        previous_id: Option<&'f str>,
    },
    /// A response starts.
    RespStart {
        /// Response identifier.
        id: Option<&'f str>,
    },
    /// A conversation item begins.
    ItemAdded(Item<'f>),
    /// A conversation item completes.
    ItemDone(Item<'f>),
    /// A content part begins.
    PartAdded {
        /// Response, item and part to which this event belongs.
        position: Position<'f>,
        /// The content part carried by the event.
        part: Part<'f>,
    },
    /// A content part completes.
    PartDone {
        /// Response, item and part to which this event belongs.
        position: Position<'f>,
        /// The content part carried by the event.
        part: Part<'f>,
    },
    /// Output audio in its source format.
    AudioDelta {
        /// Response, item and part to which this event belongs.
        position: Position<'f>,
        /// Audio payload and its format.
        chunk: Chunk<'f>,
    },
    /// Output audio for a part is complete.
    AudioDone(Position<'f>),
    /// A transcript delta, distinguished by input/output direction.
    TranscriptDelta {
        /// Response, item and part to which this event belongs.
        position: Position<'f>,
        /// Absent on input-transcription events containing only log probabilities.
        text: Option<&'f str>,
        /// Whether this is a transcript of caller input.
        input: bool,
    },
    /// A final transcript, available to hooks as borrowed text.
    TranscriptDone {
        /// Response, item and part to which this event belongs.
        position: Position<'f>,
        /// Decoded text supplied by the source.
        text: &'f str,
        /// Whether this is a transcript of caller input.
        input: bool,
    },
    /// A text delta.
    TextDelta {
        /// Response, item and part to which this event belongs.
        position: Position<'f>,
        /// Decoded text supplied by the source.
        text: &'f str,
    },
    /// Final text of a part.
    TextDone {
        /// Response, item and part to which this event belongs.
        position: Position<'f>,
        /// Decoded text supplied by the source.
        text: &'f str,
    },
    /// A function call or an argument delta.
    ToolCall {
        /// Response, item and part to which this event belongs.
        position: Position<'f>,
        /// Function identity and arguments.
        call: ToolCall<'f>,
    },
    /// Billable opens recovered without the tool payloads by a projected read.
    ToolOpens(u64),
    /// Cancel outstanding function calls.
    ToolCancel(&'f [&'f str]),
    /// A response ends, with status/reason kept as source-neutral words.
    RespDone {
        /// Response identifier.
        id: Option<&'f str>,
        /// Terminal response status.
        status: Option<&'f str>,
        /// Provider's stated reason.
        reason: Option<&'f str>,
    },
    /// Provider interrupted the current output.
    Interrupted,
    /// Generation finished; distinct from completion of playback/turn.
    GenerationComplete,
    /// Provider completed the turn.
    TurnComplete,
    /// Meter facts; settlement timing remains session-owned.
    Usage(IrDuplexUsage),
    /// A usage report that is present but cannot be read: nothing is stated for it (owner rule
    /// UNREADABLE USAGE: never estimated), and the session marks itself unread.
    UsageUnread,
    /// Advance notice of provider shutdown, as the source duration string.
    GoAway {
        /// Remaining time in the provider's duration syntax.
        time_left: &'f str,
    },
    /// Session ended.
    Closed {
        /// Protocol error or close code.
        code: Option<u16>,
        /// Provider's stated reason.
        reason: Option<&'f str>,
    },
    /// A named but unmodeled event from events.tsv.
    Native(&'f str),
}
