# voice-capture (STREAMS-P3-GEMINI-CAPTURE)

A manual capture kit. CI compiles the driver example and runs `plane-streams-plugin/tests/voice_capture.rs`, which checks the
scenario scripts, the transcript schema and every `transcript.jsonl` under `transcripts/`. A capture needs keys and
fails without them (nothing skips and reports success). No key is ever printed or stored.

## Transcript schema
`transcript.jsonl`, one JSON object per line, the same shape as `testing/voice-conformance/fixtures/*/transcript.jsonl`:
`dir` is `meta`, `client` or `server`; `t_ms` is whole milliseconds and never goes back; `meta` has `note` (a string);
`client` and `server` have `event` (the frame as an object).

## Scenarios (`scenarios/<dialect>/<name>.json`)
`{scenario, dialect, about, setup (gemini only; the capture adds model), steps[]}`; a step is exactly one of `send`
(frame; the string `"$tool_call_id"` becomes the last call id seen), `silence_ms` (Gemini 16 kHz PCM), `wait_ms`,
`wait_for` + `timeout_ms` (an OpenAI `type`, a terminal outcome such as `response.done:cancelled`, or a dotted path in a Gemini frame).
An `observe` array with `window_ms` records through the end of the window or a normal server close and requires all named observations. The final Gemini turn uses this to retain usage updates before, with or after turn completion.
Gemini: `tools`, `cancel`, `greet-first`, `barge-in`, run once per family (2.5 and 3).
OpenAI GA through busbar: `tools`, `barge-in`. For `tools`, configure the target streaming
session with a function named `get_weather` whose parameters require a string `city`. Busbar
supplies the tool from the operator's locked session. The Gemini cancel scenario records nine
seconds after the cancellation request so that continued generation is visible too.

## Run (operator, with keys)
The driver is the `voice-capture` binary example in `busbar-plane-streams-plugin`, using the pinned core's
`tungstenite` workspace dependency version. It is a dev dependency and is compiled with workspace examples;
the live capture runs only when an operator supplies credentials. From the repository root:

```sh
cargo run -p busbar-plane-streams-plugin --example voice-capture -- --scenario testing/voice-capture/scenarios/gemini/tools.json --family 2.5 --out CAPTURE_DIR
```

Run each Gemini scenario with both `--family 2.5` and `--family 3`. For the OpenAI scenarios use their path and omit
`--family`. Commit the resulting `transcript.jsonl` under `transcripts/` only after checking it contains no credentials.
Env the capture uses: `GEMINI_API_KEY`, `BUSBAR_CAPTURE_GEMINI_25_MODEL`, `BUSBAR_CAPTURE_GEMINI_3_MODEL`; for OpenAI
through busbar `BUSBAR_CAPTURE_URL`, `BUSBAR_CAPTURE_TOKEN`. Check the result is free of keys before committing it.

## Agents SDK slot: `transcripts/agents-sdk/`
Not scripted here (it needs the Python Agents SDK and real keys). Steps: point an OpenAI Agents SDK realtime agent
(tools and one interruption) at busbar's realtime door with a busbar token, record every frame the SDK sends and
receives with timestamps into the schema above, and save it as `transcripts/agents-sdk/transcript.jsonl`. The test
fails if that file is present and does not parse.
