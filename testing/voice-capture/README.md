# voice-capture (STREAMS-P3-GEMINI-CAPTURE)

A manual capture kit. Nothing here runs in CI except `plane-streaming-plugin/tests/voice_capture.rs`, which checks the
scenario scripts, the transcript schema and every `transcript.jsonl` under `transcripts/`. The driver needs keys and
fails without them (it never skips and reports success). It never prints or stores a key.

## Transcript schema
`transcript.jsonl`, one JSON object per line, the same shape as `testing/voice-conformance/fixtures/*/transcript.jsonl`:
`dir` is `meta`, `client` or `server`; `t_ms` is whole milliseconds and never goes back; `meta` has `note` (a string);
`client` and `server` have `event` (the frame as an object).

## Scenarios (`scenarios/<dialect>/<name>.json`)
`{scenario, dialect, about, setup (gemini only; the driver adds model), steps[]}`; a step is exactly one of `send`
(frame; the string `"$tool_call_id"` becomes the last call id seen), `silence_ms`, `wait_ms`,
`wait_for` + `timeout_ms` (an OpenAI `type`, or a dotted path in a Gemini frame).
Gemini: `tools`, `cancel`, `greet-first`, `barge-in`, run once per family (`--family 2.5`, `--family 3`).
OpenAI GA through busbar: `tools`, `barge-in`.

## Run (operator, with keys; the driver is its own crate, built by hand)
Run the crate at `testing/voice-capture/Cargo.toml` with, for example:
`--scenario testing/voice-capture/scenarios/gemini/tools.json --family 2.5 --out testing/voice-capture/transcripts/gemini-2.5/tools`

Env: `GEMINI_API_KEY`, `BUSBAR_CAPTURE_GEMINI_25_MODEL`, `BUSBAR_CAPTURE_GEMINI_3_MODEL`; for OpenAI through busbar
`BUSBAR_CAPTURE_URL`, `BUSBAR_CAPTURE_TOKEN`. Check the result is free of keys, then commit the `transcript.jsonl`.

## Agents SDK slot: `transcripts/agents-sdk/`
Not scripted here (it needs the Python Agents SDK and real keys). Steps: point an OpenAI Agents SDK realtime agent
(tools and one interruption) at busbar's realtime door with a busbar token, record every frame the SDK sends and
receives with timestamps into the schema above, and save it as `transcripts/agents-sdk/transcript.jsonl`. The test
fails if that file is present and does not parse.
