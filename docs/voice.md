# Voice

Busbar fronts live, full-duplex voice and realtime sessions: the streaming plane, beside the model
plane, MCP and A2A. A caller opens a session against Busbar exactly as it reaches any other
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
| Browser WebRTC media | On a host with a media carrier, the browser connects to Busbar. Busbar places a separate call to the provider and bridges media between the two calls. |
| Browser call sideband | The application connects to Busbar’s sideband socket to exchange control messages for an existing brokered call. |
| Native WebSocket session | The caller connects to Busbar. Busbar opens a WebSocket to the provider and relays messages, including audio, in both directions. |

The core revision in `.busbar-ref` starts without a browser media carrier. See
[SDP media and host support](#sdp-media-and-host-support) for the requirements for browser calls.

### Output gates and media

The SDP call path does not yet support output screening. A call marked by core as
requiring an output gate is refused before either media peer is opened, with policy
reason `streams.output_gate_sdp_unsupported`. On a host with a media carrier, calls without an
output gate can use the media path. The plane does not advertise output projection support
until session screening is complete, so core also refuses output-gate attachment at load.

Session output screening must cover complete response items: text items, transcript
items and whole tool calls. Audio plays before its transcript is available; it cannot
be screened before playback or recalled after a later policy block. A policy block
must stop subsequent events and media, not merely hide the transcript.

## What the plane is

`streams:` is the streaming plane's one top-level section, beside `pools:` / `tools:` / `agents:`.
Unlike `tools:` and `agents:` it is not a named-definition registry: a deployment has exactly one
live-voice posture, the **locked session** every live session opens with, plus a few ceilings. The
section is read strictly: a key the plane does not model is refused at load, naming its path.

The plane speaks three caller dialects:

- **OpenAI Realtime**: a plain realtime socket, the browser's ephemeral secret, the SDP offer of a
  WebRTC call and its sideband socket.
- **Gemini Live**: a native full-duplex WebSocket proxy.
- **Twilio Media Streams**: telephony, bridged to OpenAI Realtime.

It dials the member of `streams.models` the session names. The OpenAI Realtime and Twilio doors
need a provider whose `protocol` is `openai_realtime`; the Gemini door needs `gemini_live`. A member
whose provider speaks the other realtime dialect is refused at the door before any dial.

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
| `models` | map | none | The plane's own members: each entry is one model (`provider`, optional `model` wire name, or an inline connection, in core's member grammar), served on this plane only. `session.model` must name one of them: a model declared only in another plane's block is refused at load, naming `streams.models`. |
| `session` | object | the locked session defaults below | The session every live session opens with. It is the plane's flat session configuration with these keys only: `model`, `modalities`, `instructions`, `voice`, `input_audio_format`, `output_audio_format`, `turn_detection`, `tools`, `tool_choice`, `max_output_tokens`. The plane translates them into each provider's wire format. |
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
  session:
    model: my-realtime-model        # a member of `streams.models`
    voice: marin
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
ceilings. Input transcription is refused by removing its configuration, because the plane does not
meter the separate transcription model. The native OpenAI and Gemini doors drop an uplink frame
whose audio they cannot meter and log a bounded diagnostic. The Twilio bridge ends the call if
it cannot read the event envelope or its media payload. It ignores an otherwise valid media
payload unless the event names the admitted stream. OpenAI response limits are clamped to
the provider's supported range of 1 to 4096 tokens.

`streams:` carries no credential field. The realtime provider is its own `providers:` entry, whose
`protocol` is `openai_realtime` or `gemini_live` (this plane's words; the model plane's `openai` and
`gemini` entries are not reachable from `streams:`; `twilio_media_streams` is a caller-side word,
read on the telephony door and never dialled, so it is not a provider protocol and an entry stating
it is refused), with its own `base_url`. The member named by `streams.session.model` selects
the provider entry. Core applies an explicit outbound `auth` binding when configured. For an
API-key provider with the binding omitted, the dialect declaration supplies the default
presentation: bearer for OpenAI Realtime, or the `x-goog-api-key` header for Gemini Live.

Like every plane section, `streams:` accepts the reserved core-owned keys `hooks`, `rate_card` and
`fees`. See [Reserved names](https://github.com/GetBusbar/busbar/blob/main/docs/configuration.md#reserved-names).

Its billable classes are `audio_tokens_in`, `audio_tokens_out`, `text_tokens_in`, `text_tokens_out`,
`audio_seconds_in`, `tool_calls`, `image_tokens_in`, `video_tokens_in` and a per-session count
(`session`). A successful native OpenAI, Gemini or Twilio upstream socket also reports the
reserved `per_session` fee marker at one. Core settles the configured `fees.per_session`
from this cumulative marker. Repeated checkpoints keep the value at one. A mirrored sideband
incurs no additional marker. The pinned SDP transport supplies no positive acknowledgement
of remote answer application, so SDP reports only its ordinary accepted-session count.

### SDP media and host support

The SDP route needs a host media carrier to accept the browser's offer and bridge the call. The
production bootstrap in the core revision pinned by `.busbar-ref` starts without that carrier, so
the HTTP route can be present while SDP offers fail at media setup. The pinned route grammar
rejects `streams.routes.<id>.media`.

When converting legacy `streams.media.listen`, the plane removes the setting from its canonical
settings and emits a `CORE_CFG(ROUTE_MEDIA)` migration record. The pinned migration reports that
it has no key for the record and leaves the listener out of the settled configuration. Browser SDP
and its sideband require a host that supplies the media carrier.

### Session deadlines

The listener applies the plane's advertised 3600-second WebSocket ceiling (`D_SESSION_CEILING_S`)
from the upgrade request, including the dial and handshake. A configured `session_max_secs` also
requests a timer after provider acceptance. Pending socket I/O can delay delivery of that timer.

The plane includes the same timer request (`WAKE_AT`) in the HTTP response it generates after
placing an SDP call. The pinned core drops that request on the HTTP response path. A host with
the same response handling and a media carrier can therefore keep a live call beyond the configured
duration. Its held-carrier loop has a separate 3600-second limit from the start of that loop.

---

## Authentication and identity

The plane states only who each door admits; core authenticates the caller before the plane sees the
request. Every door but the telephony door admits a credential holder, verified by the same key chain
every other plane uses; a token issued for a different resource is refused before any hook, lease or
dial runs. The SDP door's holder may present the short-lived ticket core issued through the mint
door: core issues it single-use, bound to the session's model (`streams:<model>`), keeps the locked
session with it, and hands that session back to the plane with the call that presents it. The mint
needs `streams.session.model` set: with no model there is nothing a ticket could be bound to, and
the mint answers `502 mint_failed`. The telephony door's caller is a signed sender (below).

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
| `/v1/realtime/client_secrets` | POST | Mints the provider credential and asks core for a single-use browser ticket. The requested lifetime defaults to 600 seconds, is capped at 600 seconds, and can be shortened by either issuer. |
| `/v1/realtime/calls` | POST | With a host media carrier, accepts the browser's SDP offer under a key or a ticket issued by core, terminates the media and places a separate provider call. Calls are tracked per caller. A full table refuses new calls (`429`) and keeps live calls. |
| `/v1/realtime/sideband/{call_id}` | GET (upgrade) | The browser session's control socket. It attaches only to a call the same caller's offer placed (otherwise `404`), inherits that call's lock and does not bill mirrored provider usage again. |
| `/v1/realtime` | GET (upgrade) | Plain server-to-server OpenAI Realtime over a socket. |
| `/v1/realtime/gemini/{call_id}` | GET (upgrade) | Gemini Live: a native full-duplex proxy, client socket on one side, the provider's on the other, Busbar metering and governing in the middle. Gemini has no mint or SDP concept, so it gains one route. |
| `/twilio/{call_id}` | GET (upgrade) | Twilio Media Streams telephony, bridged to OpenAI Realtime. The session is locked to 8 kHz G.711 µ-law both ways, so audio passes straight through with no resample. |

Busbar buffers up to 32 MiB for a provider mint response or SDP answer. An oversized response fails the request before a ticket or call is returned.

Busbar reassembles socket messages through the final fragment before applying session settings, counting usage or relaying the event. Each direction can hold up to 32 MiB minus 24 bytes of unfinished payload buffers across up to eight streams. A single message has the same byte limit. Exceeding either limit ends the session. A completed binary message with invalid UTF-8 is dropped. An upstream retry releases fragments from the replaced provider leg.

The 24 bytes leave room for the largest message record header in the default 32 MiB plane output buffer. Rewritten events, additional records and a smaller configured `limits.request_body_max_bytes` can reduce the usable payload size. If a complete answer exceeds the host output limit, the host discards that answer and cancels the session.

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

**Telephony.** The telephony door carries the carrier's envelope to and from OpenAI Realtime events, and
only a member whose provider speaks OpenAI Realtime serves it (a Gemini Live member is declined).
What crosses, in each direction:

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
- A tool call the model makes on a telephony session is filtered, not relayed: the carrier speaks only media, mark and clear.

### Admission and route hooks

Core applies access checks to mounted routes. The pinned core leaves WebSocket routes unmounted
when a route hook is bound through `streams.hooks`. It logs the reason at boot and on apply.
Live sessions that are admitted open a metered unit and retain their admission configuration across
refreshes. The client-secret mint checks the caller's member grant before dialing the provider
and asking core for a ticket. The mint opens no metered unit.

---

## Governance and billing

**Voice has no meter and no budget of its own.** Every turn's usage is reported to core and landed on
the one ledger the other planes use, attributed to the presenting virtual key, so a voice session's
spend appears on the key's usage and the admin usage series exactly like a model call. Each class is
priced against the plane's `streams.rate_card`; a class with no rate is unpriced rather than free
(see [per-plane rate cards](https://github.com/GetBusbar/busbar/blob/main/docs/configuration.md#per-plane-rate-cards-toolsrate_card-agentsrate_card-streamsrate_card-decisionsrate_card)).

OpenAI Realtime reports tokens on `response.done`. On Gemini Live, Busbar keeps the latest
`usageMetadata` for the open turn. When `serverContent.turnComplete` is true, Busbar settles that
report once. Usage on the completion frame belongs to the turn ending there. If a turn completes
without a report, Busbar settles its audio and tool counts immediately. Busbar attributes the next
usage report without a completion to that turn, unless another completion intervenes. At session
end, Busbar settles any report still pending. Only the report selected for settlement contributes
provider tokens or, if unreadable, a byte-based output-text estimate. Core receives separate cumulative
amounts for provider-reported and estimated output text.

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
for a rendered cut on live sockets and calls; Twilio has no such frame and emits none.
This number belongs to the plugin's diagnostic namespace (`BUSBAR-<plugin>-7113`),
separate from core's unchanged `BUSBAR-7113` (`PLANE_NEST_CROSS_CLAIM`).

---

## Conformance

The streaming plane's tests, and the audio conformance cases of the model plane, live in their own
repositories and run in their own CI. A loopback conformance result is distinct from a real-provider
smoke result. If you are evaluating this plane for a production workload, qualify the dialect,
transport, provider, credential mode and usage accounting together against the release candidate:
the transport's ability to frame or authenticate a connection does not by itself establish provider
interoperability.

### Translation losses

A Twilio echo of a Busbar playback mark updates the position heard on the admitted stream.
An echo for another stream is ignored. Marks outside the playback-mark format have no OpenAI
Realtime peer and produce diagnostic 7110 and one degraded audit row per session and event type.
Twilio `dtmf` events have no OpenAI Realtime peer and are dropped with diagnostic 7110 and one degraded audit row per session and event type.
The request audit action is `streams.request_unrepresentable`, with text `mark on openai_realtime` or `dtmf on openai_realtime`.
Operator-written `tools` and `tool_choice` are omitted on the telephony door and each emits the same warning and audit action once per session.
Gemini Live cannot carry operator-written VAD `threshold`, `create_response`, `eagerness` or `idle_timeout_ms`; each emits diagnostic 7110 and `streams.request_unrepresentable` once per session, with text `<setting> on gemini_live`.
Explicit values equal to the OpenAI defaults still count as operator-written; omitted values never warn.
The Twilio bridge filters provider tool events before writing to the carrier. These filtered events generate no response-loss audit row.
