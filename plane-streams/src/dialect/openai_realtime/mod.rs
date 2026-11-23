// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! OpenAI Realtime events. Stacked with S0-PUMP, which attaches the private modules.

pub mod read;
pub mod write;

use crate::ir::event::PathPart::{self, Member as M};

const SESSION: &[PathPart<'static>] = &[M("session")];
const AUDIO: &[PathPart<'static>] = &[M("session"), M("audio")];
const INPUT: &[PathPart<'static>] = &[M("session"), M("audio"), M("input")];
const OUTPUT: &[PathPart<'static>] = &[M("session"), M("audio"), M("output")];
const INPUT_FORMAT: &[PathPart<'static>] = &[M("session"), M("audio"), M("input"), M("format")];
const OUTPUT_FORMAT: &[PathPart<'static>] = &[M("session"), M("audio"), M("output"), M("format")];
const VOICE: &[PathPart<'static>] = &[M("session"), M("audio"), M("output"), M("voice")];
