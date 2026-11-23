// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! OpenAI Realtime events. Stacked with S0-PUMP, which attaches the private modules.

pub mod read;
pub mod write;

use crate::ir::event::{
    AudioFormat,
    PathPart::{self, Member as M},
};

const PCM: AudioFormat<'static> = AudioFormat {
    encoding: "pcm_s16le",
    rate: 24_000,
    channels: 1,
};
const PCMU: AudioFormat<'static> = AudioFormat {
    encoding: "g711_ulaw",
    rate: 8_000,
    channels: 1,
};
const PCMA: AudioFormat<'static> = AudioFormat {
    encoding: "g711_alaw",
    rate: 8_000,
    channels: 1,
};

const SESSION: &[PathPart<'static>] = &[M("session")];
const AUDIO: &[PathPart<'static>] = &[M("session"), M("audio")];
const INPUT: &[PathPart<'static>] = &[M("session"), M("audio"), M("input")];
const OUTPUT: &[PathPart<'static>] = &[M("session"), M("audio"), M("output")];
const INPUT_FORMAT: &[PathPart<'static>] = &[M("session"), M("audio"), M("input"), M("format")];
const OUTPUT_FORMAT: &[PathPart<'static>] = &[M("session"), M("audio"), M("output"), M("format")];
const VOICE: &[PathPart<'static>] = &[M("session"), M("audio"), M("output"), M("voice")];
