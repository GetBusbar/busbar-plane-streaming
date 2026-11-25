//! What this plane declares about itself: its billable classes.

const MS_PER_SECOND: u64 = 1_000;

/// The seconds figure the `audio_seconds_in` class carries, from the milliseconds this plane counts.
#[must_use]
pub const fn audio_seconds_in(ms: u64) -> u64 {
    ms.div_ceil(MS_PER_SECOND)
}

/// The class key the audio a turn RECEIVED is counted under.
pub const CLASS_AUDIO_TOKENS_IN: &str = "audio_tokens_in";

/// The class key the audio a turn EMITTED is counted under.
pub const CLASS_AUDIO_TOKENS_OUT: &str = "audio_tokens_out";

/// The class key the text that PROMPTED a turn is counted under.
pub const CLASS_TEXT_TOKENS_IN: &str = "text_tokens_in";

/// The class key the text a turn EMITTED is counted under.
pub const CLASS_TEXT_TOKENS_OUT: &str = "text_tokens_out";

/// The class key the seconds of inbound audio a turn consumed are counted under.
pub const CLASS_AUDIO_SECONDS_IN: &str = "audio_seconds_in";

/// The class key the image input tokens of a turn are counted under (OpenAI Realtime's
/// `input_token_details.image_tokens`, Gemini Live's IMAGE modality entries).
pub const CLASS_IMAGE_TOKENS_IN: &str = "image_tokens_in";

/// The class key the video input tokens of a turn are counted under (Gemini Live's VIDEO
/// modality entries).
pub const CLASS_VIDEO_TOKENS_IN: &str = "video_tokens_in";

/// The class key the server-side tool-use prompt tokens of a turn are counted under (Gemini Live's
/// `toolUsePromptTokenCount`, the name busbar-plane-llm ledgers the same count under): never input,
/// outside the `tokens` sum, price-optional (A33A-S).
pub const CLASS_TOOL_USE_PROMPT_TOKENS: &str = "tool_use_prompt_tokens";

/// The class key the part of a provider's stated token total its itemized counts do not reach is
/// counted under (busbar-plane-llm's name for the same gap): never attributed to input or output,
/// outside the `tokens` sum, price-required as in busbar-plane-llm (A33A-S J3).
pub const CLASS_UNITEMIZED_TOKENS: &str = "unitemized_tokens";

/// The class key a tool call is counted under.
pub const CLASS_TOOL_CALLS: &str = "tool_calls";

/// The class key a session's duration is counted under: the whole milliseconds from the far end's acceptance,
/// on the host's monotonic clock, as one running total per session.
pub const CLASS_SESSION_MS: &str = "session_ms";

/// The class key the per-session fee is counted under: one unit per live session. It is core's fee
/// unit spelling (`busbar_contract::plane::PER_SESSION`, `fees.per_session`): core prices and counts a
/// session fee only under that name.
pub const CLASS_SESSION: &str = busbar_contract::plane::PER_SESSION;
