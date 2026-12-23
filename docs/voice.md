# Streams and realtime audio

Busbar fronts live, full-duplex voice and realtime sessions: the streams plane. A caller opens a session against Busbar exactly as it reaches any other
audience-checked surface: a key at the door, then a governed open that runs the same admission gate,
the same fail-closed metering discipline and the same audit trail every other plane runs, before a
single audio frame moves. Busbar mints the ephemeral credential a browser needs, or sits between a
telephony carrier or a realtime client and the provider as a thin proxy. Either way Busbar never
becomes a second place tool definitions and instructions live: the locked session is the operator's.

GetBusbar/busbar-plane-streaming contains the `kind: plane` plugin. The default Busbar build links
it, and deployments can also load it as a signed plugin (see [Plugins](https://github.com/GetBusbar/busbar/blob/main/docs/plugins.md)). The plane states what bytes mean and reports usage;
Busbar's core authenticates, admits, meters, prices, audits and runs every socket. This page is the
operator's reference: what `streams:` gets you, its grammar, the doors it mounts, how a session is
metered, and what the deployment must compose around it.

Cross-references: [Circuit breaker](https://github.com/GetBusbar/busbar/blob/main/docs/circuit-breaker.md) · [Configuration](https://github.com/GetBusbar/busbar/blob/main/docs/configuration.md) ·
[Observability](https://github.com/GetBusbar/busbar/blob/main/docs/observability.md) · [Hooks](https://github.com/GetBusbar/busbar/blob/main/docs/hooks.md) · [Operations](https://github.com/GetBusbar/busbar/blob/main/docs/operations.md).

---

## Media and control paths

| Connection | Media or control path |
| --- | --- |
| Browser WebRTC media | On a route with a media listener, the browser connects to Busbar. Busbar places a separate call to the provider and bridges media between the two calls. |
| Browser call sideband | The application connects to Busbar’s sideband socket to exchange control messages for an existing brokered call. |
| Native WebSocket session | The caller connects to Busbar. Busbar opens a WebSocket to the provider and relays messages, including audio, in both directions. |

Core carries browser WebRTC media itself. See
[SDP media and host support](#sdp-media-and-host-support) for the requirements for browser calls and
their qualification in this release.

### Output gates and media

A route with an output gate screens complete text, transcripts and function calls
on the OpenAI Realtime, sideband, Gemini Live and Twilio sockets. The plane sends
core one delivery with its borrowed-IR facts in `streams.output+json-seq`. Core
releases the delivery only after the gate allows it. A function name and its
complete argument object reach the gate together, before the caller can execute
the call. An unreadable item, an incomplete turn at upstream close, or a
contradiction between a delta and its completed item ends the session.

Audio uses the route's unread-media policy. By default core refuses it. On a
route with `allow_unread_output: true`, audio can play immediately, before the
transcript is available. **Audio already played cannot be recalled.** The plane
requires a transcript for audio on a gated socket even when the route allows
unread media. Gemini Live receives `outputAudioTranscription` on every setup.
The gate sees the complete transcript at the turn boundary. The caller receives
transcript events only if its own setup requested them. On Twilio, a playback
mark accompanies the completed item's projection and carries no transcript text.

A gate rejection ends the socket with `policy_blocked`. Held items are discarded
and subsequent media and events stop. The sideband gate covers that socket's
mirrored events. The SDP route refuses gated calls before opening either media
peer, with policy reason `streams.output_gate_sdp_unsupported`. Ungated sockets
keep their usual relay and metering path.

## What the plane is

`streams:` is the streams plane's one top-level section, beside `pools:` / `tools:` / `agents:`.
Unlike `tools:` and `agents:` it is not a named-definition registry: a deployment has exactly one
live-voice posture, the **locked session** every live session opens with, plus a few ceilings. The
section is read strictly: a key the plane does not model is refused at load, naming its path.

The plane speaks three caller dialects:

- **OpenAI Realtime**: a plain realtime socket, the browser's ephemeral secret, the SDP offer of a
  WebRTC call and its sideband socket.
- **Gemini Live**: a native full-duplex WebSocket proxy.
- **Twilio Media Streams**: telephony, bridged to OpenAI Realtime or Gemini Live.

It dials the member of `streams.models` the session names. The Twilio door dials an
`openai_realtime` or a `gemini_live` member. The OpenAI Realtime door dials either: an
`openai_realtime` member natively, a `gemini_live` member through the event bridge (below). The
Gemini door likewise dials a `gemini_live` member natively and an `openai_realtime` member through
the event bridge. Any other pairing is refused at the door before any dial.

### Selecting a model for a call

For a support line, set `streams.doors.<door>` (`realtime`, `gemini`, `twilio` or `sdp`) to the name of a configured `streams.models` member and grant the caller that member in the key's `allowed_streams`. The operator sets the door's model. A model name in a client message does not grant another member or switch the locked session. The mint checks that grant before issuing a ticket, SDP uses the ticket's model and lock, and sideband attaches to the same caller's existing call. The signed Twilio door still requires its configured signature verifier.

| Socket door | OpenAI Realtime backend | Gemini Live backend |
| --- | --- | --- |
| OpenAI Realtime | Native | Translated through the event bridge (below) |
| Gemini Live | Translated through the event bridge (below) | Native |
| Twilio Media Streams | 8 kHz µ-law passthrough | 16 kHz PCM input, 24 kHz PCM output |

The session configuration and usage have a plane-owned intermediate representation (IR). On the Twilio bridge, audio and playback acknowledgements have mappings. A keypad digit has no equivalent OpenAI Realtime event: the first such loss in a session produces a warning and an `AUDIT_DEGRADED` record with action `streams.request_unrepresentable` and detail `dtmf on openai_realtime`. A repeated digit does not produce another warning for that path. A missing dialect pairing is a refusal before dialing, never permission to drop an entire conversation.

### Public origin

Set the deployment's top-level `public_url` to supply its public origin. Core accepts a bare HTTP(S)
origin (`scheme://host[:port]`, with an optional trailing slash). Public hosts require HTTPS. HTTP
is allowed for loopback or private hosts. Paths, queries, fragments and blocked metadata hosts are
rejected. Core checks any configured value at boot, on configuration apply and under `--validate`.
Core passes the origin to the plane when configured. An invalid value causes core to reject the
entire configuration candidate.

---

## Configuration

### The `streams:` section

| Key | Type | Default | What it is |
|---|---|---|---|
| `models` | map | none | Streams entries, each naming a provider and optionally an `upstream_model`. Clients may select an entry by either name. |
| `doors` | map | none | The default entry for each enabled door. Use `realtime`, `gemini`, `twilio` and `sdp`. The last controls client secrets, calls and sideband together. |
| `session` | object | the locked session defaults below | The shared instructions, modalities, audio formats, turn detection, tools, tool choice and output limit. The optional `voice` map names one voice per served provider protocol. |
| `bridge` | object | the defaults below | Per-session bounds of an OpenAI Realtime caller bridged to a Gemini Live member. `configure_secs` (5): how long the bridge waits for the caller's first `session.update`, input or bare `response.create` before it sends the Live `setup` on the lock alone. `held_audio_ms` (2000), `held_events` (64), `held_bytes` (4194304): caller input held between `setup` and `setupComplete`. `text_items` (32), `text_bytes` (65536): text items held while a response is active. `calls` (64): open tool calls, and the tool calls one response holds or tells its caller. `item_ids` (1024): caller item ids remembered per session, the oldest forgotten first (never an error). Exceeding any of the first six ends the session with diagnostic 7117. Each is an operator setting, not a vendor limit; `0` is refused. |
| `session_max_secs` | integer (seconds) | unset | Accepted range 1–3600 s. A configured duration requests a timer after provider acceptance. See [session deadlines](#session-deadlines) for how the host delivers it. |
| `context_window_tokens` | integer | `32768` | Basis for the provider's history management threshold after reserving output tokens. |
| `max_output_tokens` | integer | `4096` | Per-response output ceiling. Must be **below** `context_window_tokens`; `0` is refused. |

The output reserve is `streams.max_output_tokens` or the lower session output cap, when set.
OpenAI Realtime clamps that reserve to 1–4096 and uses `context_window_tokens` minus the result
as `truncation.token_limits.post_instructions`. This conversation threshold excludes instructions
and tool definitions, including provider-supplied instructions. Gemini Live uses
`context_window_tokens` minus the configured output reserve as the `contextWindowCompression.triggerTokens`
threshold for sliding-window compression before a turn. These settings control provider history
management and the requested response size. Total context and billing are outside their scope.

**Locked session defaults.** When you write no `session:` (or omit `turn_detection` within it):
server-side voice-activity detection, threshold `0.5`, 300 ms prefix padding, **500 ms** silence,
`create_response: true`, `interrupt_response: true`. An explicit `turn_detection: null` disables VAD.
`modalities` is `[audio]` or `[text]` (a realtime session answers in one). Gemini Live has no
tool-choice policy field: omit `tool_choice` for a Gemini model (an explicit policy is refused rather
than silently ignored). Gemini accepts `pcm16` (24 kHz) as an explicit input format.
With that lock, each consumed audio blob must declare 24 kHz PCM. Without an input lock,
the plane admits 16 kHz and 24 kHz PCM. Omit `output_audio_format` for Gemini Live.
The native door forwards the provider's audio bytes. Gemini's `AUDIO_L16` response setting
and sample rate do not establish the little-endian mono layout required by `pcm16`,
so the door refuses explicit output format locks.

```yaml
public_url: https://gateway.example.com

providers:
  openai-rt:
    protocol: openai_realtime       # the realtime provider: its own entry, owned by this plane
    base_url: https://api.openai.com

streams:
  models:
    my-realtime-model:
      provider: openai-rt           # a provider that speaks the realtime dialect
      upstream_model: gpt-realtime
  doors: {realtime: my-realtime-model, sdp: my-realtime-model}
  session:
    voice: {openai_realtime: marin}
    instructions: You are a support agent for Acme. Be concise.
    turn_detection:
      type: server_vad
      threshold: 0.6
      prefix_padding_ms: 300
      silence_duration_ms: 400
      create_response: true
      interrupt_response: true
  session_max_secs: 1800
  context_window_tokens: 16384
  max_output_tokens: 2048
```

The native WebSocket doors send the configured session before dependent caller traffic. They
preserve pipelined frames and can forward those frames before the provider acknowledges setup.
For OpenAI Realtime, send an initial `session.update`, then wait for `session.updated` and use
the effective input format it reports. Do the same after requesting a format change. A rejected
configuration produces an error and the provider can retain its previous settings. For Gemini
Live, send the initial `setup`, then wait for `setupComplete` before sending audio or other
session content.

Caller updates cannot replace the locked instructions, tools, voice, modality, tool choice or
ceilings, and a caller item or Gemini Live `clientContent` turn in a `system` or `developer` role is
dropped. Input transcription is refused by removing its configuration, because the plane does not
meter the separate transcription model. The native OpenAI and Gemini doors drop an uplink frame
whose audio they cannot meter and log a bounded diagnostic. The Twilio bridge ends the call if
it cannot read the event envelope or its media payload. It ignores an otherwise valid media
payload unless the event names the admitted stream. OpenAI response limits are clamped to
the provider's supported range of 1 to 4096 tokens.

`streams:` carries no credential field. The realtime provider is its own `providers:` entry, whose
`protocol` is `openai_realtime` or `gemini_live` (this plane's words; the model plane's `openai` and
`gemini` entries are not reachable from `streams:`; `twilio_media_streams` is a caller-side word,
read on the telephony door and never dialled, so it is not a provider protocol and an entry stating
it is refused), with its own `base_url`. Each door selects an entry in `streams.models`, which names its provider.
Core applies an explicit outbound `auth` binding when configured. For an API-key provider with the
binding omitted, the dialect declaration supplies the default presentation: bearer for OpenAI
Realtime, or the `x-goog-api-key` header for Gemini Live.

Like every plane section, `streams:` accepts the reserved core-owned keys `hooks`, `rate_card` and
`fees`. See [Reserved names](https://github.com/GetBusbar/busbar/blob/main/docs/configuration.md#reserved-names).

Its billable classes are `audio_tokens_in`, `audio_tokens_out`, `text_tokens_in`, `text_tokens_out`,
`audio_seconds_in`, `tool_calls`, `image_tokens_in`, `video_tokens_in`, `tool_use_prompt_tokens`,
`unitemized_tokens` and a per-session count (`per_session`, core's fee unit priced by
`fees.per_session`).

Every class is price-optional (core, SDK rc.2): each is always counted and can be limited and
budgeted by count, and a present rate card may leave any of them unpriced, in which case it is
recorded but never billed and never refuses the configuration. To charge a class, write a rate for
it by name in `streams.rate_card`. Neither `tool_use_prompt_tokens` nor `unitemized_tokens` counts
toward the `tokens` sum.

- `tool_use_prompt_tokens` holds Gemini Live's `usageMetadata.toolUsePromptTokenCount`: the
  server-side tool-use prompt tokens Google reports beside the prompt. busbar-plane-llm ledgers the
  same count under the same name. These tokens are never added to `text_tokens_in` or any other
  input class.
- `unitemized_tokens` holds the part of a stated total that the itemized counts do not reach. On
  Gemini Live that is `totalTokenCount` above the prompt, response with thinking and tool-use
  prompt counts. On OpenAI Realtime it is `response.done` `usage.total_tokens` above the input and
  output counts. The plane never assigns this part to input or output.

The plane uses every Gemini Live count exactly as Google reported it. It never takes the larger
of two related counts, and it never invents a count Google did not state. Some reports cannot be
counted as stated:

- a cached count (`cachedContentTokenCount` or `cacheTokensDetails`) with no prompt count;
- a cached count above the prompt count;
- a cached row above the prompt row of the same modality;
- cache rows that add up to more than `cachedContentTokenCount`;
- breakdown rows (every row, text and unspecified rows included) that add up to more than
  `promptTokenCount` or `responseTokenCount`, or a response audio row above `responseTokenCount`
  (thinking tokens never cover it);
- a stated `totalTokenCount` below the itemized counts.

A cached row for a modality that the prompt breakdown has no row for names that modality's
input tokens. The OpenAI Realtime reader applies the same rules. Any of these reports is
unreadable. It is never read as an input of 0, and text is never zeroed to make
room. Nothing is stated for it, and the session states its one `LEDGER_UNREAD` mark.

The plane uses every OpenAI Realtime count the same way. `input_tokens` is the input count and
`output_tokens` is the output count. The stated audio and image rows of `input_token_details` and
the audio row of `output_token_details` are their classes, and text is the rest of the reported
count. When a reported count is missing, the breakdown's own rows are the counts. A cached row
(`cached_tokens_details`) names the modality of input tokens only where `input_token_details`
states no row for that modality.

The plane never reads a missing OpenAI Realtime count as 0, and it never clamps one. A
`response.done` usage report is unreadable when it states no input count (neither
`input_tokens` nor an `input_token_details` row) or no output count. It is also unreadable when
counts that itemize another count add up to more than it: breakdown rows above `input_tokens` or
`output_tokens`, input and output above `total_tokens`, `cached_tokens` above the input, cached
rows above `cached_tokens`, or a cached row above the input row of the same modality. An
unreadable report states nothing and marks the session `LEDGER_UNREAD` (see [Governance and billing](#governance-and-billing)).

### Upgrading to 1.6: Gemini Live counts

1.5.5 had no Gemini Live plane, so there is no earlier bill to match. Before the A33A-S fix, 1.6
pre-releases counted some Gemini Live tokens in different classes:

- Tool-use prompt tokens were added to `text_tokens_in` (or to the modality the tool-use breakdown
  named). They now go to `tool_use_prompt_tokens`, which costs nothing until you price it.
  UNPROVEN: whether Google bills these tokens, and at which rate. Its reference describes them only
  as tokens "present in tool-use prompt(s)". A Cloud Billing export line for a Live session that
  used tools, compared with that session's `usageMetadata`, would settle it. If your invoice bills
  them, price the class at your text input rate.
- A stated total above the itemized counts was added to input, or to output when Google reported
  only the prompt. It now goes to `unitemized_tokens`, which is price-optional: it is counted but
  not billed until you price it in `streams.rate_card`, for example at your text input rate.
- Where a count and its breakdown disagreed, the larger one was billed. Now the reported scalar is
  billed. Where a prompt modality row and the cached row for the same modality disagreed, the
  larger was billed. Now the prompt row is used, and a cached row above it makes the report
  unread.
- Several reports used to be billed by stretching or clamping counts:
  - a cached count with no prompt count, or one above the prompt count, was billed as input;
  - modality rows above their count were billed in full;
  - a stated total below the itemized counts was ignored.

  All of these reports are now unread (`LEDGER_UNREAD`), and nothing is billed for them.

### Upgrading to 1.6: OpenAI Realtime counts

1.5.5 had no realtime socket plane. Its `realtime` pool in the example configuration is an
ordinary HTTP model pool with a short `attempt_timeout_ms`, so there is no earlier socket bill to
match. Where 1.5.5 read OpenAI usage over HTTP, it billed the reported input and output counts
exactly and never billed `total_tokens`. The plane now does the same for `response.done`. Before
the A33A-R fix, 1.6 pre-releases counted some OpenAI Realtime tokens differently:

- A `total_tokens` above the input and output counts was added to input text, or to output text
  when OpenAI reported `input_tokens` but no `output_tokens`. It now goes to `unitemized_tokens`,
  which your `streams.rate_card` prices by name like any other class.
- A missing input or output count was read as 0. Now the report is unreadable and the session is
  marked `LEDGER_UNREAD`.
- Where a breakdown added up to more than the count it itemizes, the larger was billed. Now the
  report is unreadable and the session is marked `LEDGER_UNREAD`.

Reports that close exactly (`total_tokens` equal to `input_tokens` plus `output_tokens`, and each
count at least its breakdown) bill the same as before. OpenAI's GA `response.done` states both
counts, so a marked session points to a malformed report worth raising with OpenAI.

### SDP media and host support

**Qualification (1.6.0):** browser WebRTC calls are qualified in 1.6.0 (verified green 14/14 on headless Chromium and Firefox in the `webrtc-browser` conformance suite of `busbar-transport-webrtc`).
OpenAI Realtime over a WebSocket, the client-secret mint, Gemini Live and Twilio are supported.

Core carries the media: it accepts the browser's offer, binds a UDP port per call, judges every
address the call names with the destination policy, runs DTLS with its own certificate and checks the
far certificate against the digest in the description. The linked webrtc transport runs ICE, SRTP
and data channels. Core then places the separate provider call and bridges the two. The SDP route
serves calls once it has a media listener, written as core configuration under the plane's section:

```yaml
streams:
  routes:
    "2": { media: { listen: "203.0.113.5" } }   # POST /v1/realtime/calls
```

`listen` is an IP address with no port: each call binds its own UDP port on it. Without a listener,
or without the build's webrtc transport or a crypto provider with datagram TLS, the HTTP route is
present but every offer is refused as unavailable before any provider call. Core refuses a media
route that hooks reach (BUSBAR-3174), and the SDP route refuses output-gated calls (see
[Output gates and media](#output-gates-and-media)).

The plane converts no older shape: a section `media` key (the former `streams.media.listen`) is
refused at load.

### Session deadlines

The listener applies the plane's advertised 3600-second WebSocket ceiling (`D_SESSION_CEILING_S`)
from the upgrade request, including the dial and handshake. A configured `session_max_secs` also
requests a timer after provider acceptance. Pending socket I/O can delay delivery of that timer.

The plane includes the same timer request (`WAKE_AT`) in the HTTP response it generates after
placing an SDP call, and core keeps it for the held call, so `session_max_secs` applies to browser
calls too. The held call is also bounded by the plane's 3600-second ceiling.

---

## Authentication and identity

The plane states only who each door admits; core authenticates the caller before the plane sees the
request. Every door but the telephony door admits a credential holder, verified by the same key chain
every other plane uses; a token issued for a different resource is refused before any hook, lease or
dial runs. The SDP door's holder may present the short-lived ticket core issued through the mint
door: core issues it single-use, bound to the session's model (`streams:<model>`), keeps the locked
session with it, and hands that session back to the plane with the call that presents it. The mint takes `session.model` from the request body or uses `doors.sdp`. A browser can post
its ticket to `/v1/realtime/calls` without a model query. Key-authenticated offers and plain
realtime sockets take an optional `?model=`. Unknown names return 400 and denied grants
return 403. Gemini checks its caller’s `setup.model` against the entry already admitted for
the door. A rejected setup refuses the session before the plane charges the session fee or
forwards anything upstream: core closes the socket with 1008 and its reason (an unreadable or
empty `setup.model` is invalid, another model on the door is not permitted, and a name no model
on the door answers to is not found). Until the engine that writes that close is deployed, the
caller sees the failure close (1011) instead. The telephony door's caller is a signed sender (below).

A key reaches this plane only through its `allowed_streams` grant, the plane's one grant kind, named
from its root term `streams`: a list names the members the key may open sessions on, `["*"]` grants
every member, and an empty or absent list grants none (deny by default, as on every plane). Every
socket door walks the key under that grant, and the mint asks core whether the presenting key is
granted the session's model under the same grant (`streams:<model>`); a key that is not is refused
(`403` on the mint) before any lease or dial. A key carried over from 1.5.5 holds `allowed_pools`
only, so it opens no stream until the operator grants it `allowed_streams`.

For a direct SDP call with an explicit `session.model`, the plane asks core to confirm the
principal's grant of that member before it reserves a call slot or requests a browser media peer.
A redeemed ticket carries its own member binding. With an implicit default member, the public
member name is unavailable at this point and the host resolves it through its walk.

### Twilio request signatures and replay

Twilio authenticates its Media Streams WebSocket upgrade with a request signature. The telephony door's caller class
is a **signed sender**. The door bills a unit and requires both a route binding to signature
verifiers and a billing group for each verifier. Core leaves the route unmounted if any named
instance lacks a role with a `group` under `auth.role_bindings.<instance>`.

This example binds an already configured `twilio` verifier that asserts no roles to an existing
`voice-telephony` group. The wildcard is the binding for callers that assert no roles. If your
verifier asserts a named role, bind that role to the group. Grant the role access to the stream
model it serves.

```yaml
auth:
  role_bindings:
    twilio:
      "*":
        group: voice-telephony
        allowed_streams: [my-realtime-model]

streams:
  routes:
    "5": { auth_instances: [twilio] }   # GET /twilio/{call_id}
```

On a mounted route, core verifies each request before it reaches the plane. The verifier's own
documentation specifies its settings and the signature header it reads.

**A Twilio signature carries no replay protection.** It covers the URL and parameters only. It has no
timestamp and no one-time value, so the same signed request stays valid for as long as the auth token
does. The plane admits and bills each accepted connection as a separate session.

What an operator can do about it:

- **Keep requests from being captured.** Use `wss://` for the Media Streams URL, and never log the signature header or full request URLs
  where others can read them.
- **Allow-list at the network edge.** Where Twilio publishes the egress ranges for the product you
  use, admit only those sources on the Twilio routes, in your firewall or load balancer.
- **Deduplicate calls where required.** Track the `CallSid` in the application that authorizes
  streaming for the call.
- **Rotate the auth token** if you think a signed request was exposed. Every signature made with the
  old token stops verifying.

---

## The doors

Five doors accept credential holders. The SDP door also accepts the single-use browser ticket. The Twilio door requires a signed-sender binding. The four socket doors use WebSocket upgrades.

| Route | Method | What it does |
|---|---|---|
| `/v1/realtime/client_secrets` | POST | Checks the caller's grant of the session's model, mints the provider's own client secret over core's walk (a unit: the key's limits run, and a gate hook refuses before any provider is dialled; a provider that refuses the mint fails that attempt alone, and core tries the next member), and asks core to seal it in the browser's short-lived, single-use ticket (at most 600 seconds), so neither the long-lived provider key nor the provider's secret reaches a browser. The requested lifetime defaults to 600 seconds, is capped at 600 seconds, and can be shortened by either issuer. |
| `/v1/realtime/calls` | POST | On a route with a media listener, accepts the browser's SDP offer under a key or a ticket issued by core, terminates the media and places a separate provider call. Calls are tracked per caller. A full table refuses new calls (`429`) and keeps live calls. |
| `/v1/realtime/sideband/{call_id}` | GET (upgrade) | The browser session's control socket. It attaches only to a call the same caller's offer placed (otherwise `404`; `429` while that call is still connecting to the provider, worth another try), inherits that call's lock and does not bill mirrored provider usage again. |
| `/v1/realtime` | GET (upgrade) | Plain server-to-server OpenAI Realtime over a socket. |
| `/v1/realtime/gemini/{call_id}` | GET (upgrade) | Gemini Live: a native full-duplex proxy, client socket on one side, the provider's on the other, Busbar metering and governing in the middle. Gemini has no mint or SDP concept, so it gains one route. |
| `/twilio/{call_id}` | GET (upgrade) | Twilio Media Streams telephony. The carrier sends and receives mono 8 kHz G.711 µ-law on either backend. |

Busbar buffers up to 32 MiB for a provider mint response or SDP answer. An oversized response fails the request before a ticket or call is returned.

Busbar reassembles socket messages through the final fragment before applying session settings, counting usage or relaying the event. Each direction can hold up to 32 MiB minus 24 bytes of unfinished payload buffers across up to eight streams. A single message has the same byte limit. Exceeding either limit ends the session. A completed binary message with invalid UTF-8 is dropped. An upstream retry releases fragments from the replaced provider leg.

The 24 bytes leave room for the largest message record header in the default 32 MiB plane output buffer. Rewritten events, additional records and a smaller configured `limits.request_body_max_bytes` can reduce the usable payload size. If a complete answer exceeds the host output limit, the host discards that answer and cancels the session.

**The operator's lock.** On a native OpenAI Realtime socket the lock rides the caller's own first
`session.update`, and goes ahead of any other first frame. OpenAI Realtime rejects a whole update it
cannot apply, so a lock that rode one counts as taken only at the provider's `session.updated`: until
then the next caller frame is preceded by the lock on its own, and an `error` is answered with it. The caller's rejected settings are lost, never the operator's.

**A call with no data channel.** The provider reports a call's usage on its event channel alone. A
browser call whose provider leg carried media but had named no channel by the first checkpoint (10 s)
ends, and the plane logs why. A call that ends earlier without one states `LEDGER_UNREAD`
(`LU_TRUNCATED`).

**Browser sideband.** On a host that can place the browser call, the sideband carries control and
mirrored events. Audio injected directly on the sideband still contributes ingress seconds. A
sideband exposes no new session parameters and cannot rewrite the existing call; ownership is checked
when attaching. If the call allows input format negotiation, Busbar meters sideband audio as PCM16
until the primary provider data channel reports a format in `session.created` or `session.updated`.
Each sideband then uses the latest format Busbar has observed there. Audio can arrive on the sideband
while a format change is awaiting confirmation on the primary channel. The two channels have no
shared delivery order.

An ordinary settings reload preserves live SDP calls, their sideband locks and the existing call
limits when both generations use the same loaded plugin image in one process. Busbar identifies the
configured instance through its deployment ID and a private, non-expiring host record containing a
random marker. Call rows stay in memory until their sessions end or expire. If the host cannot
provide the deployment ID or marker, the new instance opens with its own empty registry. A process
restart, a separately loaded plugin image or an older generation without this support also starts a
separate registry. In those cases a sideband routed to the new registry cannot find an older call.

**Telephony.** On OpenAI Realtime, the lock requests µ-law in both directions. A provider that answers it with an `error` ends the call with diagnostic 7111: the call would otherwise run on the provider's own instructions and audio format. On Gemini Live, the bridge converts caller audio to 16 kHz PCM16 and model audio from 24 kHz PCM16 back to µ-law. It sends setup on carrier start and buffers up to two seconds or 64 media frames until `setupComplete`. Input seconds count the source audio forwarded to the provider. Exceeding the queue closes the call with diagnostic 7117.

- The carrier's `connected` and `start` frames bind the call to a session; nothing of them is sent to the provider.
- The bridge accepts a nonempty `streamSid` of up to 8 KiB of UTF-8 when the call starts.
- A `media` frame's `streamSid` names the call and is read by the plane; only its `media.payload` is sent to the provider.
- Model audio reaches the carrier as `media`. Each nonempty chunk of a named item gets a
  `mark`; its echo confirms playback through that chunk. Busbar tracks each item separately,
  including when their chunks interleave.
- The provider's `input_audio_buffer.speech_started` event clears the carrier's queue and
  suppresses further audio for each interrupted item, including a named assistant message announced by the provider
  whose first audio chunk has yet to arrive. This carrier behavior also applies when
  `interrupt_response: false` lets the provider keep generating its response. For every item with unacknowledged audio
  in content part zero, Busbar requests `conversation.item.truncate` at the last acknowledged
  offset in that part, rounded down to milliseconds. Marks returned after the clear can report
  discarded audio and leave this offset frozen. If all known audio in part zero was acknowledged
  and additional audio from that part is suppressed, Busbar requests the truncate on its matching
  audio-done event. A request records the bridge's decision. Provider acceptance requires a
  separate response.
- A call can track 32 outstanding items whose IDs together occupy up to 8 KiB of UTF-8. These bounds
  limit per-call memory and the size of a single barge-in's truncate batch. An item's slot
  becomes reusable after `response.output_item.done` when its playback and any owed truncate
  have settled. If a new assistant message or named chunk exceeds either bound, Busbar ends the call
  before sending its audio to the carrier.
- Gemini Live interruption clears carrier playback. When a mark is still outstanding, the bridge drops the truncate request and emits diagnostic 7110 with one `truncate on gemini_live` degraded audit row per session. Unplayed audio stays in Gemini’s conversation context.
- A tool call the model makes on a telephony session is filtered, not relayed: the carrier speaks only media, mark and clear.

### Admission and route hooks

Core applies access checks to mounted routes. In 1.6.0, core does not mount a WebSocket route that
gate, rewrite or routing hooks reach (a global hook, the section's `hooks`, or a member set it walks).
It logs the reason at boot and on apply.
Live sessions that are admitted open a metered unit and retain their admission configuration across
refreshes. The client-secret mint checks the caller's member grant before dialing the provider
and asking core for a ticket. The mint also runs as a unit on core's walk, so the key's limits and
gate hooks apply, but it reports no token usage and charges no session fee.

---

## Governance and billing

**Voice has no meter and no budget of its own.** Every turn's usage is reported to core and landed on
the one ledger the other planes use, attributed to the presenting virtual key, so a voice session's
spend appears on the key's usage and the admin usage series exactly like a model call. Each class is
priced against the plane's `streams.rate_card`; a class with no rate is unpriced rather than free
(see [per-plane rate cards](https://github.com/GetBusbar/busbar/blob/main/docs/configuration.md#per-plane-rate-cards-toolsrate_card-agentsrate_card-streamsrate_card-decisionsrate_card)).

A session's duration is a unit of its own, `session_ms`: the whole milliseconds since the far end accepted
the session, on the host's monotonic clock, so it can be priced, limited and budgeted like any other class.
It is reported as a running total that never decreases: whenever any other total moves, on each of core's
timers for the session, and once more when the session ends, with its whole duration. It is counted where
the session fee is: a sideband's time is its call's, which already counts it, and a Live caller's
is reported once its `setup` reached the member (a session refused at its setup reports none).

OpenAI Realtime reports tokens on `response.done`. On Gemini Live, Busbar keeps the latest
`usageMetadata` for the open turn and states it with the session's units as it arrives; a later
report of the same turn never lowers a count already stated (per class, the turn holds the most
its reports counted). When `serverContent.turnComplete` is true, Busbar settles that report once. Usage on the completion frame belongs to the turn ending there. If a turn completes
without a report, Busbar settles its audio and tool counts immediately. Busbar attributes the next
usage report without a completion to that turn, unless another completion intervenes. At session
end, Busbar settles any report still pending. Only the report selected for settlement contributes
provider tokens. A usage report Busbar cannot read is never estimated: nothing is stated for it (the
turn it rides on still ends, and its audio and tool counts still settle), and the session states one
`LEDGER_UNREAD` record to core, reason `LU_UNREADABLE`, once, in the answer that first sees it (the
usage the session does state stands); the plane logs one WARN per dialect and reason per process,
naming both (for example `decode` on `gemini_live`). On a translated session a far frame the reader
refuses marks the session only when it named a usage report (`usageMetadata`); a refused frame that
carried none loses no usage and marks nothing. A relayed session, or a translated one in either
direction (an OpenAI Realtime caller on a Live member, a Live caller on an OpenAI Realtime member),
that ends with a turn open whose report never came (the turn counted audio or tool calls and has no
report, or a completed turn's report is still owed) states one `LEDGER_UNREAD`, reason
`LU_TRUNCATED`, in its final answer; the counts it did read still settle, and a session already
marked is never marked twice. A sideband
meters no far-end report and owes none. A session that states no usage class at all is
marked and counted as unstated by core.

Gemini's reference gives `usageMetadata` no turn identifier and does not specify whether successive
reports cover a turn or the session so far. A standalone report after an already billed completion
starts a new pending report under Busbar's rule. If the provider intended it as a revision, or
reports session-wide totals across turns, the resulting charge can exceed provider usage. If one
turn ends without usage and the next turn sends several reports, its first report can be charged
to the previous turn and its final report charged to the new one.

Core checks the presenting key's budget and each ancestor group's budget. An exhausted applicable
budget prevents admission. A caller with no applicable cap opens an uncapped session. During a
live session, core records the priced cumulative usage the plane exposes. Admitted uplink
audio seconds and opened tool calls contribute while the turn is open. Provider tokens contribute
when their report settles. The pinned host lets an admitted session finish even if this usage
exhausts its budget, so its final cost can exceed the remaining balance. See
[group configuration](https://github.com/GetBusbar/busbar/blob/main/docs/configuration.md#groups).

Session-end control frames use the caller's dialect, including when the far end speaks another
dialect. OpenAI Realtime receives an `error` event, Gemini Live receives `goAway`, and Twilio
receives no control frame. The renderer accepts `budget_exhausted`, `server_draining`,
`credential_revoked`, `session_deadline`, and `policy_blocked`. The OpenAI budget error keeps
`code: "budget_exhausted"` and uses `type: "insufficient_quota"`, matching admission's quota
error type. Gemini's `timeLeft` is the remaining drain window for `server_draining`, otherwise
`"0s"`. The original eight-byte core ending record carries no drain window and renders `"0s"`.
Live socket and call sessions consume core's end-reason signal; actual shutdown and revocation
delivery depends on the engine producers.

Low-balance notices do not produce an in-band frame. The vendored OpenAI GA
`rate_limits.updated` event permits only request and token limits, not monetary budgets;
Gemini Live and Twilio have no monetary-warning event. Core owns the once-per-crossing
audit, metric and export records. A notice leaves the session and its unsettled turn open.

---

## Observability

The plane's front door counts on the shared per-plane request family
(`busbar_plane_requests_total` / `busbar_plane_request_duration_seconds`) with `plane="streams"`.
The outbound provider dial counts on the shared `busbar_upstream_attempts_total` /
`busbar_upstream_failures_total` families and runs under the same circuit breaker as every other
plane's egress. See [Observability](https://github.com/GetBusbar/busbar/blob/main/docs/observability.md) for the shared metric families.

The plane declares plugin diagnostic 7113 and emits it through `Host::log_error` at info
level after writing a session-end control frame into the host output. It is emitted once
for a rendered cut on live sockets and calls, however many frames the cut writes; Twilio has no such frame and emits none.
This number belongs to the plugin's diagnostic namespace (`BUSBAR-<plugin>-7113`),
separate from core's unchanged `BUSBAR-7113` (`PLANE_NEST_CROSS_CLAIM`).

---

## Conformance

The streams plane's tests, and the audio conformance cases of the model plane, live in their own
repositories and run in their own CI. A loopback conformance result is distinct from a real-provider
smoke result. If you are evaluating this plane for a production workload, qualify the dialect,
transport, provider, credential mode and usage accounting together against the release candidate:
the transport's ability to frame or authenticate a connection does not by itself establish provider
interoperability.

### Translation losses

The bridge consumes playback acknowledgements. A mark with an unrecognized name emits one `mark on openai_realtime` degraded audit row per session.
A Twilio echo of a Busbar playback mark updates the position heard on the admitted stream. An echo for another stream is ignored.
Twilio `dtmf` events have no OpenAI Realtime peer and are dropped with diagnostic 7110 and one degraded audit row per session and event type.
The request audit action is `streams.request_unrepresentable`. The bridge records the omitted carrier envelopes (`connected`, `start`), media identity (`media.streamSid`), unrecognized marks (`mark`), keypresses (`dtmf`) and unknown event discriminators (`event`) once each, with text `<path> on openai_realtime`.
Operator-written `tools` and `tool_choice` are omitted on the telephony door and each emits the same warning and audit action once per session.
Gemini Live cannot carry operator-written VAD `threshold`, `create_response`, `eagerness` or `idle_timeout_ms`; each emits diagnostic 7110 and `streams.request_unrepresentable` once per session, with text `<setting> on gemini_live`.
On Gemini Live, an unrecognized carrier mark emits one `mark on gemini_live` degraded audit row per session.
A carrier keypress emits one `dtmf on gemini_live` degraded audit row per session.
An unsolicited Gemini tool call is metered and emits one `function_call from gemini_live` degraded audit row. The carrier receives no tool payload.
Explicit values equal to the OpenAI defaults still count as operator-written; omitted values never warn.
A filtered function call emits one `streams.response_unrepresentable` row per session with text `function_call from openai_realtime`. Its name and arguments stay off the carrier connection.
The carrier cannot render provider text, transcripts or errors. An omitted `delta`, `text`, `transcript` or `error` has the same response action, once per path. A model audio delta with an invalid payload also uses `delta from openai_realtime`.
Response losses use `streams.response_unrepresentable`, with text `<member> from <source dialect>`.

### OpenAI Realtime caller on a Gemini Live member

The OpenAI Realtime door bridges a `gemini_live` member through the plane's event IR. The caller
receives `session.created` (the effective locked session) with the 101, before any provider frame.
The bridge sends the Live `setup` at the first of: the caller's `session.update`, its first input,
a bare `response.create`, or `streams.bridge.configure_secs` (5 s). Caller input sent before
`setupComplete` is held in order (bounded by `streams.bridge`) and flushed at readiness, when the
caller receives a `session.updated` stating the session the member actually took. Caller audio is
resampled from 24 kHz PCM16 to the Live API's 16 kHz; model audio (24 kHz) passes through.
A `conversation.item.create` is Live context only (`clientContent` with `turnComplete: false`): as on
OpenAI Realtime, it asks for no response until the caller's `response.create`.
The session counts once on `busbar_translations_total{from="openai_realtime",to="gemini_live"}`.
OpenAI Realtime rejects a whole `session.update` it cannot apply; the bridge applies one field by
field and drops only what the member cannot carry.

Each loss below raises diagnostic 7110 and one degraded audit row the first time per session and
path, with text `<path> on gemini_live` (request) or `<path> from gemini_live` (response). Where the
caller expects an answer the member cannot give, it also receives an `invalid_request_error`
echoing its `event_id`.

- `voice`, `instructions`, `output_modalities`, `tools`, `turn_detection` and `max_output_tokens` in a `session.update` after the Live `setup`: the Live API fixes them at `setup`, so they are dropped.
- `voice` in a `session.update` before the Live `setup`: Realtime voice names are not Live prebuilt voices, so it is dropped; the member speaks the operator's `session.voice` for `gemini_live`.
- `tool_choice`: the Live API has no tool-choice policy, so it is dropped.
- `tools` other than functions: dropped; function tools become Live function declarations.
- `semantic_vad`, and the VAD `threshold`, `create_response`, `eagerness` and `idle_timeout_ms` settings: the Live API's automatic activity detection has no peer, so they are dropped.
- `noise_reduction`, `speed`, `truncation`, `tracing`, `include` and any other `session.update` member (`session.update.extension`, an audio format the bridge does not convert among them): no Live peer, dropped.
- `client_event`: an event the bridge cannot read is dropped with an `invalid_request_error`.
- `input_audio_buffer.append`: audio that is not valid base64 of whole samples is dropped.
- `input_audio_buffer.commit` with turn detection off: approximated as Live `activityEnd`; the member answers without a `response.create`.
- `input_audio_buffer.clear`: dropped; audio already sent stays in the member's context.
- `conversation.item.truncate`: dropped; unheard audio stays in the member's context.
- `conversation.item.retrieve`: no Live peer. The bridge answers `conversation.item.retrieved` itself with an item it rendered (an open response's, or one of the last `item_ids` closed ones) as it rendered it, without audio (the bridge relays audio and keeps none; an item with audio raises the row). Any other item is dropped with an `invalid_request_error`.
- `conversation.item.delete`: no Live peer; dropped with an `invalid_request_error`.
- `previous_item_id` naming an item other than the last one: Live history is append-only; the item is dropped with an `invalid_request_error`.
- `conversation.item.role` other than `user` or `assistant`: dropped.
- `conversation.item.content` the Live API cannot carry: the item is dropped.
- `conversation.item.id` longer than 8 KiB: the item is carried, but echoed and anchored under an id the bridge mints in its place.
- `response.create.out_of_band` (a `response.create` with `conversation: "none"` or its own `input`): no Live peer; dropped with an `invalid_request_error`.
- `response.create.overrides`: per-response settings have no Live peer and are dropped; the response is still asked for.
- `response.create.greet_first`: a `response.create` (bare, or after caller items) is approximated as Live `clientContent{turnComplete:true}`; `response.created` is sent only when the model's first output arrives.
- `response.cancel`: approximated as a local cancel. The caller receives `response.done` with status `cancelled`, model output is discarded until the member's turn ends, and nothing is sent upstream (the member may keep generating and still bill).
- `response.cancel.idle` (no active response, or another response's id): dropped with an `invalid_request_error`.
- `function_call_output.unknown_call` (a call id the member never asked for, or already answered): dropped.
- `output_audio_buffer.clear`, `session.close` and `transcription_session.update`: no Live peer, dropped.
- `session.input_audio_buffer.append` (any other OpenAI client event the bridge does not model): dropped.
- `serverContent.modelTurn.part` (a model part that is neither text, 24 kHz audio nor a function call, or one the member marks as its reasoning): dropped.
- `serverContent.outputTranscription` arriving with no audio part to attach it to: dropped.
- `groundingMetadata`, `urlContextMetadata` and `sessionResumptionUpdate`: no OpenAI Realtime peer, dropped.
- With turn detection off, the Live `setup` asks for `NO_INTERRUPTION`: the caller's audio never cuts the model off by itself.
- A Live `toolCall` ends the synthesized response (`behavior` is never set on a declaration); later model audio opens a new response.

The bridge ends the session in the caller's dialect: an OpenAI Realtime `error` with code
`bridge_unavailable` (7111) when the member refuses or closes before `setupComplete`,
`session_expired` (7112) when the member closes after a `goAway`, `bridge_queue_overflow` (7117)
when a `streams.bridge` bound is exceeded, and core's own cuts (budget, drain, ceiling) as on a
native socket (7113).

### Gemini Live caller on an OpenAI Realtime member

The Gemini door bridges an `openai_realtime` member through the plane's event IR. The member is
dialled before the caller's first message; the caller hears nothing until its own `setup`, which the
Live API requires first (the bridge has no configure timer for a Live caller). A `setup.model` that
does not name the admitted entry closes the session with `goAway` before anything reaches the member,
and no session fee is charged; the fee is owed once the setup has been sent.

The `setup` becomes one `session.update`, merged under the operator's lock by the native OpenAI
Realtime door's own governed splice: the caller's `systemInstruction` and `tools` are cut exactly as
on either native door (the operator's instructions and tools stand), its `responseModalities` and
`maxOutputTokens` are carried under the ceilings, and its `realtimeInputConfig` becomes the member's
`turn_detection` (`automaticActivityDetection.disabled` is `null`; otherwise `server_vad` with the
caller's padding and silence windows, `activityHandling: NO_INTERRUPTION` turning barge-in off) unless
the operator wrote one. Audio is 24 kHz PCM16 both ways on the member: caller audio is resampled from
the Live API's 16 kHz (24 kHz input passes through), and model audio is sent to the caller as 24 kHz,
as Live sends it. `audio_seconds_in` counts the caller's audio in the caller's own format. The member's
own `session.created` is swallowed; its `session.updated` answering the setup is the caller's
`setupComplete`, and caller input sent before it is held in order (bounded by `streams.bridge`) and
flushed then. The session counts once on
`busbar_translations_total{from="gemini_live",to="openai_realtime"}`.

`activityStart` while a response is in progress cancels it (`response.cancel`) and the caller
receives `serverContent.interrupted`; `activityEnd` becomes `input_audio_buffer.commit` and
`response.create`. `clientContent.turns` become `conversation.item.create` items in order (user text
as `input_text`, 16 kHz user audio as `input_audio`, model text as assistant `output_text`, model
function calls and their responses as `function_call` and `function_call_output`), and
`turnComplete: true` becomes `response.create`; `realtimeInput.text` is a user item and a
`response.create`. Each `toolResponse.functionResponses` entry answering an open call becomes a
`function_call_output` item, followed by one `response.create` (Live continues the turn by itself;
Realtime is asked to). A `response.create` that falls while a response is in progress is sent once,
when that response ends.

The member's output is synthesized as Live server messages: model audio and text as
`serverContent.modelTurn` parts, transcripts as `serverContent.inputTranscription` and (when the
caller's setup asked for `outputAudioTranscription`) `serverContent.outputTranscription`, the
member's detection hearing the caller as `serverContent.interrupted` (the caller stops playing the
model; what a response still in progress says is not sent), a completed function call as `toolCall`
once, at the end of its arguments (counted as one tool call at the member), and each `response.done` as `serverContent.turnComplete` with its usage as
`usageMetadata`. A response that ended in a function call reports its `usageMetadata` alone: the turn
continues with the caller's `toolResponse`. Usage is billed at each `response.done`.

Each loss below raises diagnostic 7110 and one degraded audit row the first time per session and
path, with text `<path> on openai_realtime` (request) or `<path> from openai_realtime` (response).
The Live API has no in-band error, so a Live caller is never sent one.

- `setup.generationConfig.speechConfig`: Live voice names are not Realtime voices; the member speaks the operator's `session.voice` for `openai_realtime`.
- `setup.realtimeInputConfig`: the start and end speech sensitivities and `turnCoverage` have no Realtime peer, or the setting could not be read.
- `setup.inputAudioTranscription`, `setup.contextWindowCompression`, `setup.sessionResumption`, `setup.proactivity`, `setup.enableAffectiveDialog` and any other `setup` member (`setup.extension`): no Realtime peer, dropped.
- `audio.input.format` and `audio.output.format`: an operator-written G.711 format; the bridged member always takes 24 kHz PCM16.
- `setup`: a second `setup` in one session is dropped.
- `realtimeInput.audioStreamEnd`: the member's own detection ends the turn; dropped.
- `realtimeInput.activityEnd`: an activity signal while automatic detection is on; dropped.
- `realtimeInput.audio.rate`: caller audio at a rate other than 16 or 24 kHz; dropped.
- `realtimeInput.video` and `realtimeInput.mediaResolution`: the member takes no video; dropped.
- `clientMessage`: a message the bridge cannot read; dropped whole.
- `clientContent.turns.parts`: a history part the member cannot take (model audio, media, a function call with no name, a function response with no id); dropped.
- `toolResponse.functionResponses.id`: a response with no id, or for a call the member never made or already answered; dropped.
- `error`: an error the member reports after setup (other than its session limit); the Live caller is not told.
- `function_call.arguments`: arguments that are not a JSON object are sent as `{}`.

The bridge ends the session in the caller's dialect, always with Live's `goAway` (`timeLeft: "0s"`,
or the drain window on a drain): when the member refuses or closes before it took the setup (7111),
when it closes after reporting its own session limit (`session_expired`, 7112), when a
`streams.bridge` bound is exceeded (7117), and for core's own cuts (budget, drain, ceiling) as on a
native socket (7113).
