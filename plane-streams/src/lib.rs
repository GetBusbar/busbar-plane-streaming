//! The streams plane: what bytes mean, for duplex/live sessions. Voice is one dialect inside this
//! plane, never the plane's name.
//!
//! ## What this crate is
//!
//! The plane as a MIN-3 `kind: plane` plugin: [`plane::Streaming`] implements the SDK's `Open` and
//! `Plane` traits, and [`PLUGIN`] is the header a build that links this crate registers and the
//! cdylib twin exports as its one symbol. Everything the plane answers with is here: the doors
//! ([`door`]), the settings and their one migration ([`settings`]), the words a client is answered in
//! ([`reply`]), the calls busbar brokered ([`calls`]), and one live session as the driver serves it
//! (`session_unit` over the frame pump `session_pump`). The meter's reads of each dialect (OpenAI
//! Realtime, Gemini Live) and the session config they lock are this crate's own `codec` module; the
//! Twilio Media Streams envelope is [`codec::topology::twilio`]. No wire format is written twice.
//!
//! ## What this crate is not
//!
//! Core owns governance, breaker state, hook execution and pricing. The plane transiently holds
//! provider credentials during mint and redeemed-call placement. It reports
//! facts, usage and intents; core decides. It opens no socket, reads no file, and reads no clock
//! other than the one the host hands it.
//!
//! ## The dependency seam, stated honestly
//!
//! This crate names two busbar crates: `busbar-plugin-abi`, the SDK (IF 15 rule 1a), and
//! `busbar-contract`, for one call of its JSON facade (DEP-3: the Gemini frame's whole-value
//! validity read). The facade is reachable only through `busbar-contract`, so that one call puts
//! the whole contract crate and what it depends on (`futures` among them) in this crate's graph;
//! nothing here calls any of it. The codecs are this crate's own `codec` module.
//!
//! ## What it holds across calls
//!
//! A plane instance holds its settings and the live calls it brokered; a live session's state (the
//! codec's decode state, the open turn's counters and the session's cumulative units) is a
//! `SessionUnit`, owned by the request's slot.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

mod call_registry;
pub mod calls;
#[allow(missing_docs)]
mod codec;
mod config;
mod dialect;
mod log_bridge;
// Once-per-failure, -refusal or -open allocations: the sanctioned cold module, unmarked.
mod cold;
pub mod door;
// The IR layer dialect writers share (its request-path marker sits on each module inside).
pub mod ir;
// The tests' base64 codec: the plane counts a payload's length, it never decodes or encodes one.
#[cfg(test)]
mod media;
mod meta;
pub mod plane;
// busbar:request-path
#[cfg_attr(
    not(test),
    deny(
        clippy::disallowed_macros,
        clippy::disallowed_methods,
        clippy::disallowed_types,
        clippy::redundant_clone,
        clippy::format_push_string,
        clippy::needless_collect,
        clippy::or_fun_call,
        clippy::needless_pass_by_value,
        clippy::allow_attributes,
        clippy::allow_attributes_without_reason
    )
)]
mod playback;
// busbar:request-path
#[cfg_attr(
    not(test),
    deny(
        clippy::disallowed_macros,
        clippy::disallowed_methods,
        clippy::disallowed_types,
        clippy::redundant_clone,
        clippy::format_push_string,
        clippy::needless_collect,
        clippy::or_fun_call,
        clippy::needless_pass_by_value,
        clippy::allow_attributes,
        clippy::allow_attributes_without_reason
    )
)]
mod provider;
pub mod reply;
mod route_record;
// busbar:request-path
#[cfg_attr(
    not(test),
    deny(
        clippy::disallowed_macros,
        clippy::disallowed_methods,
        clippy::disallowed_types,
        clippy::redundant_clone,
        clippy::format_push_string,
        clippy::needless_collect,
        clippy::or_fun_call,
        clippy::needless_pass_by_value,
        clippy::allow_attributes,
        clippy::allow_attributes_without_reason
    )
)]
mod session;
// busbar:request-path
#[cfg_attr(
    not(test),
    deny(
        clippy::disallowed_macros,
        clippy::disallowed_methods,
        clippy::disallowed_types,
        clippy::redundant_clone,
        clippy::format_push_string,
        clippy::needless_collect,
        clippy::or_fun_call,
        clippy::needless_pass_by_value,
        clippy::allow_attributes,
        clippy::allow_attributes_without_reason
    )
)]
mod session_pump;
// busbar:request-path
#[cfg_attr(
    not(test),
    deny(
        clippy::disallowed_macros,
        clippy::disallowed_methods,
        clippy::disallowed_types,
        clippy::redundant_clone,
        clippy::format_push_string,
        clippy::needless_collect,
        clippy::or_fun_call,
        clippy::needless_pass_by_value,
        clippy::allow_attributes,
        clippy::allow_attributes_without_reason
    )
)]
mod session_unit;
pub mod settings;
// busbar:request-path
#[cfg_attr(
    not(test),
    deny(
        clippy::disallowed_macros,
        clippy::disallowed_methods,
        clippy::disallowed_types,
        clippy::redundant_clone,
        clippy::format_push_string,
        clippy::needless_collect,
        clippy::or_fun_call,
        clippy::needless_pass_by_value,
        clippy::allow_attributes,
        clippy::allow_attributes_without_reason
    )
)]
mod spans;
// busbar:request-path
#[cfg_attr(
    not(test),
    deny(
        clippy::disallowed_macros,
        clippy::disallowed_methods,
        clippy::disallowed_types,
        clippy::redundant_clone,
        clippy::format_push_string,
        clippy::needless_collect,
        clippy::or_fun_call,
        clippy::needless_pass_by_value,
        clippy::allow_attributes,
        clippy::allow_attributes_without_reason
    )
)]
mod splice;

#[cfg(test)]
mod tests;

#[cfg(test)]
pub(crate) mod counts;

pub use plane::{Streaming, PLUGIN};
