# voice-capture (STREAMS-P3-GEMINI-CAPTURE)

A manual capture kit. Nothing here runs in CI except `plane-streaming-plugin/tests/voice_capture.rs`, which checks the
scenario scripts, the transcript schema and every `transcript.jsonl` under `transcripts/`. A capture needs keys and
fails without them (nothing skips and reports success). No key is ever printed or stored.

## Transcript schema
`transcript.jsonl`, one JSON object per line, the same shape as `testing/voice-conformance/fixtures/*/transcript.jsonl`:
`dir` is `meta`, `client` or `server`; `t_ms` is whole milliseconds and never goes back; `meta` has `note` (a string);
`client` and `server` have `event` (the frame as an object).

## Scenarios (`scenarios/<dialect>/<name>.json`)
`{scenario, dialect, about, setup (gemini only; the capture adds model), steps[]}`; a step is exactly one of `send`
(frame; the string `"$tool_call_id"` becomes the last call id seen), `silence_ms`, `wait_ms`,
`wait_for` + `timeout_ms` (an OpenAI `type`, or a dotted path in a Gemini frame).
Gemini: `tools`, `cancel`, `greet-first`, `barge-in`, run once per family (2.5 and 3).
OpenAI GA through busbar: `tools`, `barge-in`.

## Run (operator, with keys)
The driver is NOT in this repo yet. A websocket client is in neither busbar's `[workspace.dependencies]` nor
`fleet/deps.toml` [plugin-deps], and a crate outside the plugin workspace is never built or linted by CI (review 22 Nov).
It returns once a websocket-client row exists in busbar's `fleet/deps.toml`; until then the scenarios above are the
script an operator or a driver follows, and a captured `transcript.jsonl` is committed under `transcripts/` as below.
Env the capture uses: `GEMINI_API_KEY`, `BUSBAR_CAPTURE_GEMINI_25_MODEL`, `BUSBAR_CAPTURE_GEMINI_3_MODEL`; for OpenAI
through busbar `BUSBAR_CAPTURE_URL`, `BUSBAR_CAPTURE_TOKEN`. Check the result is free of keys before committing it.

## Agents SDK slot: `transcripts/agents-sdk/`
Not scripted here (it needs the Python Agents SDK and real keys). Steps: point an OpenAI Agents SDK realtime agent
(tools and one interruption) at busbar's realtime door with a busbar token, record every frame the SDK sends and
receives with timestamps into the schema above, and save it as `transcripts/agents-sdk/transcript.jsonl`. The test
fails if that file is present and does not parse.
