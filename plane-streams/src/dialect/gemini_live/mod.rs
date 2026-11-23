// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! Live's borrowed event reader and same-dialect reconstruction writer.
//!
//! Stacked with S0-PUMP, which declares the private production modules. The
//! reconstruction layout retains punctuation and unknown member spans, but removes
//! every bound modeled value: writing those values must consult the event facts.

pub mod read;
pub mod write;

use crate::ir::event::Event;

/// A frame's facts and its borrowed same-dialect reconstruction layout.
#[derive(Debug)]
pub struct Frame<'f, T> {
    /// Dialect-neutral facts, in source order.
    pub event: Event<'f, T>,
    pub(crate) pieces: &'f [Piece<'f>],
}

#[derive(Debug)]
pub(crate) enum Piece<'f> {
    Raw(&'f [u8]),
    Fact { event: usize, field: Fact<'f> },
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct SourceMime<'f> {
    text: &'f str,
    rate: u32,
    has_data: bool,
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum Fact<'f> {
    Text,
    Flag,
    Role,
    Vad,
    PartId(usize),
    PartResultId(usize),
    PartResultName(usize),
    PartResultOutput(usize),
    Audio,
    AudioMime(SourceMime<'f>),
    Video,
    VideoMime { has_data: bool },
    PartMedia(usize),
    PartMediaMime(usize, bool),
    Model,
    Instructions,
    Voice,
    Modality(usize),
    ToolName(usize),
    ToolDescription(usize),
    ToolSchema(usize),
    MaxTokens,
    TurnDetection,
    PartText(usize),
    PartAudio(usize),
    PartAudioMime(usize, SourceMime<'f>),
    PartName(usize),
    PartArgs(usize),
    CallId,
    CallName,
    CallArgs,
    ResultId,
    ResultName,
    ResultOutput,
    GoAway,
    CancelId(usize),
}

fn is_audio(mime: &str) -> bool {
    mime.split_once('/')
        .is_some_and(|(kind, _)| kind.trim().eq_ignore_ascii_case("audio"))
}
