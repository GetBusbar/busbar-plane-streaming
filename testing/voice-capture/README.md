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
`capture-agents-sdk.sh` records it with the OpenAI Agents SDK for JS (`agents-sdk/`, versions locked) and an
OpenAI key; nothing is compiled locally. It resolves `.busbar-ref` to the engine sha once, takes the engine and
`busbar-plugin-pack` from `busbar-dev-build/<sha>` and every plugin image from a green `build-linux` job whose
pipeline's `engine-sha` job resolved that same sha (a dependency's from its default branch only), seals them with a throwaway first-party root for the test-harness
engine, boots busbar in a linux/arm64 container and runs one session through its realtime door: a `get_weather` tool
turn, then a long answer that `agents-sdk/barge-in.wav` talks over. Every frame the SDK sends and receives is recorded
into the schema above, scrubbed and checked for credentials, and written to `transcripts/agents-sdk/transcript.jsonl`.
`CAPTURE_DRY=1` stops after the boot and the key mint, before any provider traffic. The key is read from the macOS
Keychain (`openai-ci-capture`, account `ci`) or `OPENAI_API_KEY`, never from argv. The test fails if the transcript is
present and does not parse.

## Own check (origin ours, not third-party conformance)

The shared GitLab conformance job runs the registered suite `streams-replay`.
It installs the hash-locked wheels for openai-python and OpenAI Agents SDK in an isolated
environment. The SDK replay uses an in-memory WebSocket sink and the captured playback offset.
It requires no provider credentials. The suite fails on a missing dependency, replay or recording.
`replays/openai/` (with its `index.json`) is the bridge replay export, committed and held to the bridges by the Rust
suite below. `transcripts/agents-sdk/transcript.jsonl` is a live Agents SDK capture with keys and cannot be generated
in CI. Until it is committed, `run.sh` fails before installing anything and names the missing file.

STREAMS-P3-S3-COVERAGE supplies its **emitted OpenAI frames** under
`testing/voice-capture/replays/openai/`. Its `index.json` maps each OpenAI-facing pair
(`openai-gemini`, `gemini-openai`, `twilio-openai`, `openai-openai`, caller first)
to a nonempty list of session names. Each entry names
`<pair>/<session>/transcript.jsonl` relative to that directory. Use the transcript schema above
and retain emission order. Use `dir: client` for a frame the bridge writes to an OpenAI backend
and `dir: server` for a frame it writes to an OpenAI caller. Every listed transcript must
exist, and every JSONL export must be listed. The synthetic capture examples are inputs to the
Rust suite and cannot substitute for these bridge outputs.
The Rust suite `plane-streams/src/tests/coverage.rs` writes this inventory from the bridges (the
`ga-corpus` session replays the synthetic transcripts of `testing/voice-conformance/fixtures`, the
`xdialect-<case>` session the cross-dialect case; only frames the plane writes, never verbatim
relays) and fails when the committed files differ from it. After a deliberate bridge change, rerun
its `the_openai_replay_inventory_is_the_bridges_own_output` test on a CI runner with
`BUSBAR_BLESS_REPLAYS=1` set and commit the result.

The recorded `transcripts/agents-sdk/transcript.jsonl` supplies the tool and interruption
scenarios. Additional `transcript.jsonl` files under that slot are replayed too. Each session
gets a fresh Agents SDK realtime model. The suite checks its outgoing frames against the
recording, correlates tool results by call ID, and fails on SDK error or exception events.

## Paid-capture guard (`paid-guard.mjs`)
A paid provider call happens once, from the Mac with the owner's Keychain key (then revoked), and is replayed forever; CI
never holds a paid key (busbar-ci's `paid-guard` self-check refuses any job that names one or a live paid endpoint). The
live driver (`capture-agents-sdk.sh`) goes through the guard: it refuses to run in CI (`CI`, `GITLAB_CI`); it digests
what the session sends (locked session, node config, conversation script, barge-in audio, SDK lock) and refuses when
`captures/agents-sdk.json` already holds that digest, or a transcript exists with no record, unless `CAPTURE_FORCE=1`;
it aborts the run at the first frame past `CAPTURE_MAX_REQUESTS` (default 8 responses), `CAPTURE_MAX_TOKENS` (50000) or
`CAPTURE_MAX_USD` (1.00, gpt-realtime list prices, cached input at full rate; `CAPTURE_RATES`, a JSON object of positive rates, overrides). It writes
`captures/agents-sdk.json` (digest, usage, estimate, caps) beside the transcript: commit both.

## Recorded Agents SDK fixture (one paid capture, owner-approved)
`transcripts/agents-sdk/transcript.jsonl` was recorded once on 2026-12-02 with `@openai/agents-realtime` 0.22.0 through busbar engine-green 5088c7acf4d8 to OpenAI `gpt-realtime` (4 responses, about US$0.016), by `capture-agents-sdk.sh`. It holds no keys, organization ids or request ids. CI replays it offline (`streams-replay`) and never re-records it. A re-record needs the owner's approval again; `captures/agents-sdk.json` is the paid-guard record of this one.
