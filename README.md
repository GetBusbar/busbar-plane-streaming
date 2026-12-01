<!-- fleet:header:begin (rendered by `busbar-release plugin heal` from example-private/busbar-release template/ and busbar's plugins.yaml; edit it there) -->
# busbar-plane-streams

First-party signed kind:plane plugin cdylib: the streaming plane, packaged as a droppable busbar plugin. Drop the signed tarball into plugins/.

| kind | alias | crate | busbar | license |
|---|---|---|---|---|
| `plane` | `streaming` | `busbar-plane-streams-plugin` | 1.6.0 (pinned in `.busbar-ref`) | Apache-2.0 |

<!-- fleet:header:end -->

## What it is for

`busbar-plane-streams` is busbar's streaming plane: live, two-way voice and realtime sessions,
each turn governed and metered as busbar meters a request. It speaks three caller dialects:

- `openai-realtime`: OpenAI Realtime over a WebSocket (`GET /v1/realtime`), the browser's ephemeral
  ticket (`POST /v1/realtime/client_secrets`, issued by Busbar after the provider mints a credential),
  and browser WebRTC SDP call placement (`POST /v1/realtime/calls`)
  and its sideband socket (`/v1/realtime/sideband/{call_id}`).
- `gemini-live`: Gemini Live over a WebSocket (`/v1/realtime/gemini/{call_id}`).
- `twilio-media-streams`: Twilio Media Streams telephony (`/twilio/{call_id}`), carrying phone audio (µ-law 8 kHz) to
  either an OpenAI Realtime or a Gemini Live backend.

The plugin loads under `streams` and retains the compatibility alias `streaming`.

It dials the catalog model the session names, and bridges all three directions: an OpenAI Realtime
client can use a Gemini Live backend, a Gemini Live client can use an OpenAI Realtime backend, and
Twilio phone audio can reach a Gemini Live backend (as well as OpenAI Realtime). The router pairs
by the member's `protocol`; no flag is needed. A pairing that cannot be carried is refused before
dialing.

## Config

Off unless the deployment writes a `streams:` section. If configured, the top-level `public_url`
must be a bare HTTP(S) origin (`scheme://host[:port]`, with an optional trailing slash). Public
hosts require HTTPS. Core rejects invalid values at boot, on configuration apply and under
`--validate`. The section's `models` map (D_UPSTREAM_PATH `/models/*`) holds the plane's members.
Core reads them with its member grammar and resolves them against `providers:` for the session
model's provider and wire model.

- `session`: the locked session every live session opens with (the plane's flat session configuration:
  model, modalities, instructions, voice, audio formats, `turn_detection`, tools, `tool_choice`, and `max_output_tokens`).
  The plane translates the other keys into each provider's wire format. It passes accepted
  `tools` entries through verbatim and refuses provider-executed tools of type `mcp`. OpenAI GA audio settings
  become nested `audio.input`/`audio.output` objects. Default: server VAD, 500 ms of silence,
  including a written session that omits `turn_detection`; explicit `null` disables VAD. A key the plane does not model is refused, naming its path.
  Gemini Live has no tool-choice policy field: omit `tool_choice` for a Gemini model. An explicit
  policy is refused instead of being silently ignored; OpenAI Realtime supports this setting.
- `session_max_secs` accepts 1–3600 seconds. The listener enforces the plane's 3600-second
  WebSocket limit from the upgrade request. A configured value requests a timer after provider
  acceptance, and pending socket writes can delay delivery. Core keeps the same timer request on
  the HTTP reply that places an SDP call, so the configured duration applies to browser calls too.
- `context_window_tokens`: the basis for the provider's history management threshold after
  reserving output tokens. Default 32768. See [provider-specific limits](docs/voice.md#the-streams-section).
- `max_output_tokens`: the output ceiling per response. Default 4096. Must be below
  `context_window_tokens`.

Core carries browser WebRTC media itself (ICE, DTLS-SRTP and data channels through the linked webrtc
transport). An SDP route serves calls once core has a media listener for it:
`streams.routes."2".media.listen: <IP address>` (no port: each call binds its own UDP port). A section
`media` key (the former `streams.media.listen`) is refused at load: the plane converts no older shape.
Core refuses a media route that hooks reach (BUSBAR-3174), and the SDP route refuses output-gated calls.
Browser WebRTC qualification for this release is stated once, in
[SDP media and host support](docs/voice.md#sdp-media-and-host-support).

In 1.6.0, core does not mount WebSocket routes that gate, rewrite or routing hooks reach. Twilio also needs a signature
verifier bound to `streams.routes.5.auth_instances`. Each bound verifier must have a role with a
`group` in `auth.role_bindings` for the route to mount. See
[Twilio request signatures and replay](docs/voice.md#twilio-request-signatures-and-replay).

Caller updates cannot replace locked instructions, tools, voice, modality, tool choice, or
ceilings. Input transcription is refused by removing its configuration because the plane does not
meter the separate transcription model. The native doors drop audio frames they cannot meter.
Twilio ends the call if its event envelope or media payload is unreadable and ignores otherwise
valid media for an unrecognized stream. OpenAI response limits are clamped to its supported range, 1–4096 tokens.

A session retains the configuration used for its admission across refreshes. A sideband inherits
its brokered call's lock and does not bill mirrored provider usage again. Sideband projection exposes
no new session parameters and cannot rewrite the existing call; ownership is checked when attaching.
Audio injected directly
on the sideband still contributes ingress seconds. Capacity limits refuse new calls without
evicting live calls.

## Diagnostics

The plane's `describe()` response publishes its
capabilities and the diagnostic codes listed in [docs/diagnostics.json](docs/diagnostics.json).

## Build

```bash
cargo build --release -p busbar-plane-streams-plugin
```

## Tests

The integration suite exercises both the linked plane and its loadable library. Set
`BUSBAR_PLUGIN_CDYLIB` to the absolute path of the built library before running the suite.
The [contributing guide](CONTRIBUTING.md#before-you-open-a-pull-request) shows the Linux runner commands.

## License

Apache-2.0. See [LICENSE](LICENSE).
