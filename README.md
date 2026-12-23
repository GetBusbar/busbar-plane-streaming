# busbar-plane-streaming

The Busbar 1.6.0 streaming plane runs live, two-way voice and realtime sessions. Busbar governs and meters each turn the same way it meters a request. The plane is linked into the default Busbar 1.6.0 distribution. In core-only builds, you can load it as a signed drop-in `kind: plane` plugin instead.

| Kind | Module / Alias | Crate | Busbar | License |
|---|---|---|---|---|
| `plane` | `streams` / `streaming` | `busbar-plane-streams` (linked), `busbar-plane-streams-plugin` (drop-in) | 1.6.0 | Apache-2.0 |

[Busbar](https://github.com/GetBusbar/busbar) · [Plugin Guide](https://github.com/GetBusbar/busbar/blob/main/docs/plugins.md)

## Overview

The plane loads under the module name `streams` and keeps `streaming` as a compatibility alias. It speaks three caller dialects:

| Dialect | Doors |
|---|---|
| `openai-realtime` | <ul><li>WebSocket: `GET /v1/realtime`</li><li>Browser ephemeral ticket: `POST /v1/realtime/client_secrets`. Busbar issues the ticket after the provider mints a credential.</li><li>Browser WebRTC SDP call placement: `POST /v1/realtime/calls`</li><li>Sideband socket: `/v1/realtime/sideband/{call_id}`</li></ul> |
| `gemini-live` | WebSocket: `/v1/realtime/gemini/{call_id}` |
| `twilio-media-streams` | Twilio Media Streams telephony: `/twilio/{call_id}`. Carries phone audio (µ-law, 8 kHz). |

Capabilities and guarantees:

- **Cross-dialect bridging.** The plane dials the catalog model that the session names and bridges in every direction:
  - An OpenAI Realtime client can use a Gemini Live backend.
  - A Gemini Live client can use an OpenAI Realtime backend.
  - Twilio phone audio can reach a Gemini Live or an OpenAI Realtime backend.

  The router pairs a caller with a backend by the member's `protocol`, so no flag is needed. A pairing that cannot be carried is refused before dialing. When the two sample rates differ, the bridge decodes the audio and re-encodes it.
- **Locked sessions.** Every live session opens with the configured `streams.session`. Caller updates cannot replace the locked instructions, tools, voice, modality, tool choice, or ceilings.
- **Metering.**
  - The native doors drop audio frames they cannot meter.
  - Input transcription is refused: the plane removes its configuration, because it does not meter the separate transcription model.
  - Audio injected directly on the sideband still counts toward ingress seconds.
- **Session ceiling.** A session lives at most 3600 seconds (60 minutes), the OpenAI Realtime session maximum. The plane states this ceiling to the engine, and the engine enforces it. Gemini Live enforces its own, shorter limit by ending the session from its server.
- **Session continuity.**
  - A session keeps the configuration it was admitted with across refreshes.
  - A sideband inherits its brokered call's lock and does not bill mirrored provider usage a second time.
  - The sideband projection exposes no new session parameters and cannot rewrite the existing call. Ownership is checked when the sideband attaches.
- **Capacity.** Capacity limits refuse new calls. They never evict live calls.
- **Twilio robustness.** Twilio ends the call if its event envelope or media payload is unreadable. It ignores otherwise valid media for an unrecognized stream.
- **Responsibility boundary.** Core owns governance, breaker state, hook execution, and pricing. The plane reports facts, usage, and intents, and core decides. The plane holds provider credentials only briefly, during mint and redeemed-call placement. It opens no sockets, reads no files, and reads only the clock the host hands it.
- **Diagnostics.** The plane's `describe()` response publishes its capabilities and the diagnostic codes listed in [docs/diagnostics.json](docs/diagnostics.json).

## Configuration (Busbar 1.6.0)

The plane is linked into the default Busbar 1.6.0 binary, so it needs no plugin directory. It is off unless the deployment writes a `streams:` section. In a core-only build, place the signed `busbar-plane-streams-plugin` tarball in the plugin directory and enable plugins:

```yaml
plugins:
  enabled: true
  dir: plugins
```

A minimal working configuration defines a `providers:` entry, at least one model under `streams.models`, and a default member for the door under `streams.doors` (core owns the member grammar and provider resolution, while the plane reads `doors`):

```yaml
public_url: https://voice.example.com     # bare HTTP(S) origin; public hosts require HTTPS

providers:
  openai-rt:
    protocol: openai_realtime             # the realtime dialect needs a provider entry of its own
    base_url: https://api.openai.com
    api_key: { env: OPENAI_API_KEY }

streams:
  models:
    realtime-main:
      provider: openai-rt
      upstream_model: gpt-realtime
  doors:
    realtime: realtime-main
  session_max_secs: 1800                  # 1–3600 (default: unset)
  context_window_tokens: 32768
  max_output_tokens: 4096                 # nonzero; must be below context_window_tokens
  session:
    modalities: ["audio"]                 # [] or exactly ["audio"] or ["text"]
    instructions: "You are a concise phone assistant."
    turn_detection:
      type: server_vad
      silence_duration_ms: 500
  routes:
    "2":
      media:
        listen: 203.0.113.10              # IP address only; each call binds its own UDP port
```

See [the `streams` section](docs/voice.md#the-streams-section) for the full schema.

### Top-level and section keys

| Key | Meaning |
|---|---|
| `public_url` (top level) | Must be a bare HTTP(S) origin (`scheme://host[:port]`, optionally with a trailing slash). Public hosts require HTTPS. Core rejects an invalid value at boot, when configuration is applied, and under `--validate`. Inside the plane's settings it must be a string or `null`. |
| `streams.models` | The plane's members, as a map. Core reads each member with its member grammar and resolves it against `providers:` to get the provider and wire model. The value must be a map or `null`. |
| `streams.doors` | Model selection per door. Replaces the legacy `streams.session.model` (see [Legacy session shapes](#legacy-session-shapes)). |
| `streams.session` | The locked session every live session opens with. See below. |
| `streams.bridge` | Configures the cross-dialect bridge setup timeout and per-session resource bounds. |
| `streams.session_max_secs` | 1–3600 seconds (default: unset). See [Session duration](#session-duration). |
| `streams.context_window_tokens` | The basis for the provider's history-management threshold, after output tokens are reserved. Default `32768`. |
| `streams.max_output_tokens` | The output ceiling per response. Default `4096`. Rejects `0` and must be below `context_window_tokens`. |
| `streams.routes."2".media.listen` | The IP address of the media listener for the SDP route. |
| `streams.routes.5.auth_instances` | The Twilio signature verifier(s) for the Twilio route. |

The section has no `pools` key and refuses any key it does not own.

### `streams.session`

The plane reads the session strictly. It refuses any key it does not model and names that key's path, for example `streams.session.foo: not a key of the locked session`.

| Key | Notes |
|---|---|
| `modalities` | Accepts an empty list `[]`; when nonempty, must be exactly `["audio"]` or `["text"]`. A realtime session answers in one modality. |
| `instructions` | Locked; callers cannot replace them. |
| `voice` | A map from provider protocol to voice. The legacy forms are covered in [Legacy session shapes](#legacy-session-shapes). |
| `input_audio_format`, `output_audio_format` | For OpenAI GA, the plane translates these into nested `audio.input` and `audio.output` objects. |
| `turn_detection` | Voice activity detection. Default: server VAD with 500 ms of silence, also applied when a written session omits `turn_detection`. An explicit `null` disables VAD. |
| `tools` | One list every door shares. Function tools may be written in either provider's shape (an OpenAI Realtime `{"type":"function","name",...}` or a Gemini Live `{"functionDeclarations":[...]}`); each provider is told them in its own shape. Other entries pass through verbatim. Provider-executed tools of `type: mcp` are refused, because the provider would run them outside the plane, unmetered. |
| `tool_choice` | Supported for OpenAI Realtime. Gemini Live has no tool-choice policy field, so omit it for a Gemini model. An explicit policy is refused there rather than silently ignored. |
| `max_output_tokens` | `0` is refused. OpenAI response limits are clamped to its supported range, 1–4096. |
| `model` | **Legacy exception.** Accepted only when `streams.doors` is absent. |

`turn_detection` keys by `type`:

| `type` | Allowed keys |
|---|---|
| `server_vad` | `type`, `threshold`, `prefix_padding_ms`, `silence_duration_ms`, `create_response`, `interrupt_response`, `idle_timeout_ms` |
| `semantic_vad` | `type`, `eagerness`, `create_response`, `interrupt_response`, `idle_timeout_ms` |

The plane translates the session into each provider's wire format. See [provider-specific limits](docs/voice.md#the-streams-section).

### Session duration

The listener enforces the plane's 3600-second WebSocket limit from the upgrade request. A configured `session_max_secs` requests a timer that starts after the provider accepts the session, and pending socket writes can delay its delivery. For browser SDP calls, the plane puts the timer request in the SDP response and core retains it for the held call.

### Browser WebRTC (SDP)

Core carries browser WebRTC media itself (ICE, DTLS-SRTP, and data channels) through the linked `webrtc` transport. The SDP route serves calls once core has a media listener for it at `streams.routes."2".media.listen`. That value is an IP address with no port, because each call binds its own UDP port.

Browser WebRTC calls are **qualified in 1.6.0** (verified green 14/14 on Chromium and Firefox in `busbar-transport-webrtc` conformance). Core refuses a media route that hooks reach, and the SDP route refuses output-gated calls. See [SDP media and host support](docs/voice.md#sdp-media-and-host-support).

### WebSocket routes and Twilio

In 1.6.0, core does not mount WebSocket routes that gate, rewrite, or routing hooks reach.

Twilio also needs a signature verifier bound to `streams.routes.5.auth_instances`. The route mounts only if each bound verifier has a role with a `group` in `auth.role_bindings`. See [Twilio request signatures and replay](docs/voice.md#twilio-request-signatures-and-replay).

## Compatibility

Streaming is new in Busbar 1.6.0: there is no 1.5.5 `streams:` section to migrate. The reader still accepts a few earlier session shapes, and refuses one. For provider-specific metering, unreadable usage reports, and rate-card pricing (including the optional Gemini `unitemized_tokens` rate-card entry), see the OpenAI Realtime and Gemini Live notes in [docs/voice.md](docs/voice.md).

### Legacy session shapes

- **`streams.session.model`.** Accepted only when `streams.doors` is absent; the plane reads it as the model selection. Writing both is refused with `streams.session.model has been replaced by streams.doors`.
- **Single-voice `streams.session.voice`.** When `streams.doors` is absent, the plane accepts a voice name string (`voice: alloy`) or a single-key object (`voice: { id: alloy }`) and normalizes either into per-protocol voice settings. When `streams.doors` is present, `voice` must be a map from provider protocol to voice; otherwise it is refused with `expected a map of provider protocols to voices`.
- **Section-level `media`.** The former `streams.media.listen` is refused at load and not converted. Use `streams.routes."2".media.listen` instead.

## Building & Testing

The workspace has two crates and requires Rust 1.98 or later:

| Crate | Role |
|---|---|
| `busbar-plane-streams` (`plane-streams/`) | The plane's logic (rlib). A Busbar build that links it registers its `PLUGIN` header as the `streaming` plane. |
| `busbar-plane-streams-plugin` (`plane-streams-plugin/`) | A thin cdylib that exports the same header as its single symbol, `busbar_plugin`, for the signed drop-in tarball. |

Neither crate has product features. The only feature, `golden`, is test-only and drives the wire golden recorder.

Build the drop-in library:

```bash
cargo build --release -p busbar-plane-streams-plugin
```

Run the tests:

```bash
cargo test -p busbar-plane-streams
BUSBAR_PLUGIN_CDYLIB=/absolute/path/to/libbusbar_plane_streams_plugin.so \
  cargo test -p busbar-plane-streams-plugin
```

The integration suite exercises both the linked plane and the loadable library. Set `BUSBAR_PLUGIN_CDYLIB` to the absolute path of the built library first. The plugin crate's tests also include a vendor-document suite, which checks pinned OpenAI Realtime, Gemini Live, and Twilio Media Streams documents and fixtures.

The [contributing guide](CONTRIBUTING.md#before-you-open-a-pull-request) shows the Linux runner commands.

The `voice-capture` example is a manual tool that requires provider credentials. See [testing/voice-capture/README.md](testing/voice-capture/README.md).

Further reading:

- [docs/voice.md](docs/voice.md): the full `streams` section, provider-specific limits, SDP media, and Twilio signatures
- [docs/diagnostics.json](docs/diagnostics.json): the diagnostic codes `describe()` publishes
- [SECURITY.md](SECURITY.md): how to report vulnerabilities

## License

Apache-2.0. See [LICENSE](LICENSE).
