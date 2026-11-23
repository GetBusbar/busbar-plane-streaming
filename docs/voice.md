# Streams and realtime audio

Busbar fronts live, full-duplex voice and realtime sessions: the streams plane. A caller opens a session against Busbar exactly as it reaches any other
audience-checked surface: a key at the door, then a governed open that runs the same admission gate,
the same fail-closed metering discipline and the same audit trail every other plane runs, before a
single audio frame moves. Busbar mints the ephemeral credential a browser needs, or sits between a
telephony carrier or a realtime client and the provider as a thin proxy. Either way Busbar never
becomes a second place tool definitions and instructions live: the locked session is the operator's.

The streams plane is not code in this repository. It is a `kind: plane` plugin, built from
GetBusbar/busbar-plane-streaming, that the default build links and that can also be dropped in as a
signed plugin (see [Plugins](https://github.com/GetBusbar/busbar/blob/main/docs/plugins.md)). The plane states what bytes mean and reports usage;
Busbar's core authenticates, admits, meters, prices, audits and runs every socket. This page is the
operator's reference: what `streams:` gets you, its grammar, the doors it mounts, how a session is
metered, and what the deployment must compose around it.

Cross-references: [Circuit breaker](/docs/circuit-breaker/) · [Configuration](/docs/configuration/) ·
[Observability](/docs/observability/) · [Hooks](/docs/hooks/) · [Operations](/docs/operations/).

---

## Media and control paths

<figure class="doc-diagram">
<img src="/docs/diagrams/realtime-media-control.svg" alt="Direct WebRTC audio flows between browser and provider; Busbar brokers and controls the session separately. Other transports use their configured bridge." loading="lazy" />
<figcaption><a href="/docs/diagrams/realtime-media-control.svg" download>Download SVG</a></figcaption>
</figure>

Do not assume all audio traverses Busbar in the same way on every door. The browser WebRTC door
terminates the browser's media at Busbar (which dials the provider on its own call) and exposes the
control channel as a separate sideband socket; the socket doors proxy frames both ways. Check each
door below for session mutation, usage and reconnect behaviour. Protocol or loopback tests are not
evidence of qualification against a real provider account.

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

For a support line, set `streams.session.model` to the name of a configured `streams.models` member and give the caller that member in `allowed_streams`. The operator sets the session model. A model name in a client message does not grant another member or switch the locked session. The mint checks that grant before issuing a ticket, SDP uses the ticket's model and lock, and sideband attaches to the same caller's existing call. The signed Twilio door still requires its configured signature verifier.

| Socket door | OpenAI Realtime backend | Gemini Live backend |
| --- | --- | --- |
| OpenAI Realtime | Native | Translated through the event bridge (below) |
| Gemini Live | Translated through the event bridge (below) | Native |
| Twilio Media Streams | 8 kHz µ-law passthrough | 16 kHz PCM input, 24 kHz PCM output |

The session configuration and usage have a plane-owned intermediate representation (IR). On the Twilio bridge, audio and playback acknowledgements have mappings. A keypad digit has no equivalent OpenAI Realtime event: the first such loss in a session produces a warning and an `AUDIT_DEGRADED` record with action `streams.request_unrepresentable` and detail `dtmf on openai_realtime`. A repeated digit does not produce another warning for that path. A missing dialect pairing is a refusal before dialing, never permission to drop an entire conversation.

### A deployment with no `public_url` fronts nothing

The plane publishes its doors against the deployment's top-level `public_url`. With none (or an
invalid one) the plane is not given a base to claim and mounts nothing. `streams:` content with no
`public_url` is a posture nothing can reach.

---

## Configuration

### The `streams:` section

| Key | Type | Default | What it is |
|---|---|---|---|
| `models` | map | none | Streams entries, each naming a provider and optionally an `upstream_model`. Clients may select an entry by either name. |
| `doors` | map | none | The default entry for each enabled door. Use `realtime`, `gemini`, `twilio` and `sdp`. The last controls client secrets, calls and sideband together. |
| `session` | object | the locked session defaults below | The shared instructions, modalities, audio formats, turn detection, tools, tool choice and output limit. The optional `voice` map names one voice per served provider protocol. |
| `session_max_secs` | integer (seconds) | 3600 (the plane ceiling) | Hard wall-clock ceiling of one session. Absent means the plane's own ceiling of 3600 s (`D_SESSION_CEILING_S`, the longest session OpenAI Realtime allows), which the engine enforces. A larger value, a negative one and `0` are refused. |
| `bridge` | object | the defaults below | Per-session bounds of an OpenAI Realtime caller bridged to a Gemini Live member. `configure_secs` (5): how long the bridge waits for the caller's first `session.update`, input or bare `response.create` before it sends the Live `setup` on the lock alone. `held_audio_ms` (2000), `held_events` (64), `held_bytes` (4194304): caller input held between `setup` and `setupComplete`. `text_items` (32), `text_bytes` (65536): text items held while a response is active. `calls` (64): open tool calls. `item_ids` (1024): caller item ids remembered per session, the oldest forgotten first (never an error). Exceeding any of the first six ends the session with diagnostic 7117. Each is an operator setting, not a vendor limit; `0` is refused. |
| `context_window_tokens` | integer | `32768` | Context-window ceiling. |
| `max_output_tokens` | integer | `4096` | Per-response output ceiling. Must be **below** `context_window_tokens`; `0` is refused. |

**Locked session defaults.** When you write no `session:` (or omit `turn_detection` within it):
server-side voice-activity detection, threshold `0.5`, 300 ms prefix padding, **500 ms** silence,
`create_response: true`, `interrupt_response: true`. An explicit `turn_detection: null` disables VAD.
`modalities` is `[audio]` or `[text]` (a realtime session answers in one). Gemini Live has no
tool-choice policy field: omit `tool_choice` for a Gemini model (an explicit policy is refused rather
than silently ignored).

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

Caller updates cannot replace the locked instructions, tools, voice, modality, tool choice or
ceilings. Input transcription is refused by removing its configuration, because the plane does not
meter the separate transcription model. Unsupported or malformed uplink audio is dropped with a
bounded diagnostic. OpenAI response limits are clamped to the provider's supported range of 1 to 4096
tokens.

`streams:` carries no credential field. The realtime provider is its own `providers:` entry, whose
`protocol` is `openai_realtime` or `gemini_live` (this plane's words; the model plane's `openai` and
`gemini` entries are not reachable from `streams:`; `twilio_media_streams` is a caller-side word,
read on the telephony door and never dialled, so it is not a provider protocol and an entry stating
it is refused), with its own `base_url` and its own outbound
credential binding (`auth`). Each door selects an entry in `streams.models`, which names its provider.
How the key is presented upstream is that binding's, not the plane's: OpenAI Realtime takes a
bearer, and a Gemini Live provider's binding names the `x-goog-api-key` header.

The browser's WebRTC media listener is core route configuration (`routes.<id>.media`, the `ip:port`
the browser's media arrives on), not part of `streams:`; with none configured the SDP door refuses
every offer. A settings bag from an earlier release that carried `streams.media.listen` is converted
once at load.

Like every plane section, `streams:` accepts the reserved core-owned keys (`hooks`, `rate_card`,
`fees`): see [Reserved names](https://github.com/GetBusbar/busbar/blob/main/docs/configuration.md#reserved-names). Its billable classes are
`audio_tokens_in`, `audio_tokens_out`, `text_tokens_in`, `text_tokens_out`, `audio_seconds_in`,
`tool_calls`, `image_tokens_in`, `video_tokens_in` and a per-session count (`per_session`, core's fee unit priced by `fees.per_session`).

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

### Twilio request signatures and replay

Twilio holds no Busbar key, so a request from Twilio (the Media Streams WebSocket upgrade, or a
signed webhook) is authenticated by its request signature instead. The telephony door's caller class
is a **signed sender**: the door is not served until core configuration binds it to the auth
instances that verify the signature, and once bound core verifies every request before the plane sees
a byte:

```yaml
streams:
  routes:
    "5": { auth_instances: [twilio] }   # GET /twilio/{call_id}
```

A missing, wrong or re-targeted signature is refused before the request reaches the plane. Which auth
plugin verifies it, the header it reads and how it is configured, is that plugin's own documentation.
A session on the telephony door opens a unit and is billed like every other socket door.

**A Twilio signature carries no replay protection.** It covers the URL and parameters only. It has no
timestamp and no one-time value, so the same signed request stays valid for as long as the auth token
does. Anyone who captures one (the upgrade URL with its header, or a webhook body with its header)
can send it again, and it verifies again. Busbar does not deduplicate Twilio requests: it does not
refuse a second request with the same `CallSid` or `MessageSid`. A replayed connection is a new
session of its own, and it is admitted and billed as one.

What an operator can do about it:

- **Keep requests from being captured.** Serve the Twilio routes over TLS only (`wss://` and
  `https://` in the TwiML and the console), and never log the signature header or full request URLs
  where others can read them.
- **Allow-list at the network edge.** Where Twilio publishes the egress ranges for the product you
  use, admit only those sources on the Twilio routes, in your firewall or load balancer.
- **Deduplicate on the call or message id.** If a replayed call or message would cost you money or
  cause harm, reject a repeated `CallSid` / `MessageSid` in front of Busbar or in the application
  Twilio calls. Busbar does not do this for you.
- **Rotate the auth token** if you think a signed request was exposed. Every signature made with the
  old token stops verifying.

---

## The doors

Six doors, all behind the same audience and key check. The four socket doors are WebSocket upgrades.

| Route | Method | What it does |
|---|---|---|
| `/v1/realtime/client_secrets` | POST | Checks the caller's grant of the session's model, mints the provider's own client secret over core's walk (a unit: the key's limits run, and a gate hook refuses before any provider is dialled), and asks core to seal it in the browser's short-lived, single-use ticket (at most 600 seconds), so neither the long-lived provider key nor the provider's secret reaches a browser. |
| `/v1/realtime/calls` | POST | Takes the browser's SDP offer (a key or the ticket core issued) and answers it; Busbar terminates the media and places its own call to the provider. Calls are tracked per caller, and a full table refuses new calls (`429`) rather than evicting live ones. |
| `/v1/realtime/sideband/{call_id}` | GET (upgrade) | The browser session's control socket. It attaches only to a call the same caller's offer placed (otherwise `404`), inherits that call's lock and does not bill mirrored provider usage again. |
| `/v1/realtime` | GET (upgrade) | Plain server-to-server OpenAI Realtime over a socket. |
| `/v1/realtime/gemini/{call_id}` | GET (upgrade) | Gemini Live: a native full-duplex proxy, client socket on one side, the provider's on the other, Busbar metering and governing in the middle. Gemini has no mint or SDP concept, so it gains one route. |
| `/twilio/{call_id}` | GET (upgrade) | Twilio Media Streams telephony. The carrier sends and receives mono 8 kHz G.711 µ-law on either backend. |

**Browser sideband.** Because the browser's media terminates at Busbar, the sideband carries control
and mirrored events; audio injected directly on the sideband still contributes ingress seconds. A
sideband exposes no new session parameters and cannot rewrite the existing call; ownership is checked
when attaching.

**Telephony.** On OpenAI Realtime, the lock requests µ-law in both directions. On Gemini Live, the bridge converts caller audio to 16 kHz PCM16 and model audio from 24 kHz PCM16 back to µ-law. It sends setup on carrier start and buffers up to two seconds or 64 media frames until `setupComplete`. Input seconds count the source audio forwarded to the provider. Exceeding the queue closes the call with diagnostic 7117.

- The carrier's `connected` and `start` frames bind the call to a session; nothing of them is sent to the provider.
- A `media` frame's `streamSid` names the call and is read by the plane; only its `media.payload` is sent to the provider.
- Model audio reaches the carrier as `media`, each chunk followed by a `mark`; the marks the carrier echoes say how much of the model's item the caller heard.
- OpenAI Realtime's `input_audio_buffer.speech_started` (barge-in) reaches the carrier as `clear`, and the provider is sent `conversation.item.truncate` for the item the carrier was playing, at the audio the caller heard (`audio_end_ms`), so the model's conversation holds only what was played. None of that item's later audio reaches the carrier.
- Gemini Live interruption clears carrier playback. When a mark is still outstanding, the bridge drops the truncate request and emits diagnostic 7110 with one `truncate on gemini_live` degraded audit row per session. Unplayed audio stays in Gemini’s conversation context.
- A tool call the model makes on a telephony session is filtered, not relayed: the carrier speaks only media, mark and clear.

### Every door runs the governed open

Before any provider is dialed or any ticket issued, core runs the plane's stated intent through the
same sequence every plane uses: the operator's hook gate and tap (attached to the `streams` section
through `streams.hooks`), then admission and a metering lease, then the dial. A reject at any step
refuses the request with nothing leased and no live session left behind. A session retains the
configuration it was admitted under across refreshes.

---

## Governance and billing

**Voice has no meter and no budget of its own.** Every turn's usage is reported to core and landed on
the one ledger the other planes use, attributed to the presenting virtual key, so a voice session's
spend appears on the key's usage and the admin usage series exactly like a model call. Each class is
priced against the plane's `streams.rate_card`; a class with no rate is unpriced rather than free
(see [per-plane rate cards](https://github.com/GetBusbar/busbar/blob/main/docs/configuration.md#per-plane-rate-cards-toolsrate_card-agentsrate_card-streamsrate_card-decisionsrate_card)).

A turn's usage is the provider's own report. On OpenAI Realtime, each `response.done` usage closes its
turn. On Gemini Live, a turn bills its last `usageMetadata` report once, when `serverContent.turnComplete`
ends it (a report that comes right after `turnComplete` belongs to that turn, and a session that ends
mid-turn bills its open turn's last report). Gemini does not document whether `usageMetadata` covers one
turn, a running total within the turn, or the whole session so far, and no recorded session has shown it
yet. If it covers the whole session, this rule over-bills. A turn with no report, followed by a turn that
reports running totals, is also billed that next turn's first report.

The session's ceiling is the tightest remaining budget across the key's own bucket and every ancestor
group. A caller with nothing capped opens an uncapped session; a caller whose tightest bucket is
already spent is denied at the reserve; a caller with budget opens. A budget is a hard ceiling for a
live session: the session is cut at the usage report whose priced usage dries any budget limit of the
key's group chain, so it overshoots by at most that one report, and what it used is metered and
settled. A budget limit that declares `on_exhaustion: finish` lets the sessions on it run on after it
dries (see [groups](https://github.com/GetBusbar/busbar/blob/main/docs/configuration.md#groups)).
`session_max_secs` additionally closes a session at a wall-clock ceiling, `finish` or not.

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
plane's egress. See [Observability](/docs/observability/) for the shared metric families.

The plane declares plugin diagnostic 7113 and emits it through `Host::log_error` at info
level after writing a session-end control frame into the host output. It is emitted once
for a rendered cut on live sockets and calls; Twilio has no such frame and emits none.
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
The session counts once on `busbar_translations_total{from="openai_realtime",to="gemini_live"}`.
OpenAI Realtime rejects a whole `session.update` it cannot apply; the bridge applies one field by
field and drops only what the member cannot carry.

Each loss below raises diagnostic 7110 and one degraded audit row the first time per session and
path, with text `<path> on gemini_live` (request) or `<path> from gemini_live` (response). Where the
caller expects an answer the member cannot give, it also receives an `invalid_request_error`
echoing its `event_id`.

- `voice`, `instructions`, `output_modalities`, `tools`, `turn_detection` and `max_output_tokens` in a `session.update` after the Live `setup`: the Live API fixes them at `setup`, so they are dropped.
- `tool_choice`: the Live API has no tool-choice policy, so it is dropped.
- `tools` other than functions: dropped; function tools become Live function declarations.
- `semantic_vad`, and the VAD `threshold`, `create_response`, `eagerness` and `idle_timeout_ms` settings: the Live API's automatic activity detection has no peer, so they are dropped.
- `noise_reduction`, `speed`, `truncation`, `tracing`, `include` and any other `session.update` member (`session.update.extension`): no Live peer, dropped.
- `input_audio_buffer.commit` with turn detection off: approximated as Live `activityEnd`; the member answers without a `response.create`.
- `input_audio_buffer.clear`: dropped; audio already sent stays in the member's context.
- `conversation.item.truncate`: dropped; unheard audio stays in the member's context.
- `conversation.item.retrieve` and `conversation.item.delete`: no Live peer; dropped with an `invalid_request_error`.
- `previous_item_id` naming an item other than the last one: Live history is append-only; the item is dropped with an `invalid_request_error`.
- `conversation.item.role` other than `user` or `assistant`: dropped.
- `conversation.item.content` the Live API cannot carry: the item is dropped.
- `response.create.out_of_band` (a `response.create` with `conversation: "none"` or its own `input`): no Live peer; dropped with an `invalid_request_error`.
- `response.create.overrides`: per-response settings have no Live peer and are dropped; the response is still asked for.
- `response.create.greet_first`: a bare `response.create` is approximated as Live `clientContent{turnComplete:true}`; `response.created` is sent only when the model's first output arrives.
- `response.cancel`: approximated as a local cancel. The caller receives `response.done` with status `cancelled`, model output is discarded until the member's turn ends, and nothing is sent upstream (the member may keep generating and still bill).
- `response.cancel.idle` (no active response, or another response's id): dropped with an `invalid_request_error`.
- `function_call_output.unknown_call` (a call id the member never asked for, or already answered): dropped.
- `output_audio_buffer.clear`, `session.close` and `transcription_session.update`: no Live peer, dropped.
- `session.input_audio_buffer.append` (any other OpenAI client event the bridge does not model): dropped.
- `serverContent.modelTurn.part` (a model part that is neither text, 24 kHz audio nor a function call): dropped.
- `serverContent.outputTranscription` arriving with no audio part to attach it to: dropped.
- `groundingMetadata`, `urlContextMetadata` and `sessionResumptionUpdate`: no OpenAI Realtime peer, dropped.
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
Realtime is asked to).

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
- `clientContent.turns.parts`: a history part the member cannot take (model audio, media, a function call with no name); dropped.
- `toolResponse.functionResponses.id`: a response for a call the member never made, or already answered; dropped.
- `error`: an error the member reports after setup (other than its session limit); the Live caller is not told.
- `function_call.arguments`: arguments that are not a JSON object are sent as `{}`.

The bridge ends the session in the caller's dialect, always with Live's `goAway` (`timeLeft: "0s"`,
or the drain window on a drain): when the member refuses or closes before it took the setup (7111),
when it closes after reporting its own session limit (`session_expired`, 7112), when a
`streams.bridge` bound is exceeded (7117), and for core's own cuts (budget, drain, ceiling) as on a
native socket (7113).
