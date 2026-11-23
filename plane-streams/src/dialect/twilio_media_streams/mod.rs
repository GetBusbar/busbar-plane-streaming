// SPDX-License-Identifier: Apache-2.0
//! Caller-side Twilio Media Streams envelopes.

pub(crate) mod read;
pub(crate) mod write;

use crate::ir::event::AudioFormat;

pub(crate) const FORMAT: AudioFormat<'static> = AudioFormat {
    encoding: "g711_ulaw",
    rate: 8_000,
    channels: 1,
};
