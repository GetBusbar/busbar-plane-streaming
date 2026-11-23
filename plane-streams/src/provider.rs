// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! The names of the upstream dialects this plane dials, in the order the tail's `dialects` lists
//! them. The telephony caller dialect is read on its door and never dialled, so it is not one.

/// OpenAI's bidirectional Realtime voice API.
pub const OPENAI_REALTIME: &str = "openai_realtime";

/// Google's Gemini Live `BidiGenerateContent` API.
pub const GEMINI_LIVE: &str = "gemini_live";
