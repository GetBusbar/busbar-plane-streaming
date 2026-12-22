// SPDX-License-Identifier: Apache-2.0
// The live Agents SDK capture for testing/voice-capture/transcripts/agents-sdk/transcript.jsonl.
// Run it through ../capture-agents-sdk.sh, never directly: that script supplies the secrets in env, the
// scratch directory and the installed SDK. Steps, all from prebuilt CI artifacts (nothing is compiled here):
//   1. the engine .busbar-ref names, resolved once to its sha (busbar-dev-build/<sha>: the test-harness engine and
//      busbar-plugin-pack, linux arm64);
//   2. this repository's plugin image (the build-linux job of HEAD or its nearest ancestor that has one) and the
//      transport-http, transport-ws, store-memory, auth-admin-tokens, auth-header and secret-env images, each from a pipeline whose
//      engine-sha job resolved that same engine sha;
//   3. a throwaway release root seals the seven images as first-party, which the test-harness engine admits through
//      BUSBAR_TEST_HARNESS_FIRST_PARTY_KEY (a dev engine only; a release engine refuses that key);
//   4. busbar runs in a linux/arm64 container with the streams plane, a locked session with get_weather,
//      and a minted busbar key; the OpenAI key is in the container's environment only;
//   5. the OpenAI Agents SDK for JS (RealtimeSession over its WebSocket transport) talks to busbar's realtime door:
//      a tool turn, then a long answer the committed WAV barges in on; every frame both ways is recorded;
//   6. the transcript is scrubbed and checked for credentials, then written to the slot.
import { spawnSync } from 'node:child_process';
import crypto from 'node:crypto';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import util from 'node:util';
import WebSocket from 'ws';
import { RealtimeAgent, RealtimeSession, OpenAIRealtimeWebSocket, tool } from '@openai/agents-realtime';
import { Budget, refuseIfCaptured, refuseInCi, requestDigest, writeSidecar } from './paid-guard.mjs';

const env = (name) => {
    const v = process.env[name];
    if (!v) throw new Error(`${name} is required (capture-agents-sdk.sh supplies it)`);
    return v;
};
const REPO = env('CAPTURE_REPO');
const WORK = env('CAPTURE_WORK');
const OUT = path.join(REPO, 'testing/voice-capture/transcripts/agents-sdk/transcript.jsonl');
// The paid-guard record beside the transcript: the request digest it holds, the usage and the USD estimate.
const SIDECAR = path.join(REPO, 'testing/voice-capture/captures/agents-sdk.json'); // outside transcripts/ (coverage.rs: transcripts only)
let BUDGET; // the paid-guard per-run cap (CAPTURE_MAX_REQUESTS, CAPTURE_MAX_TOKENS, CAPTURE_MAX_USD)
const WAV = path.join(REPO, 'testing/voice-capture/agents-sdk/barge-in.wav');
const GITLAB = process.env.CAPTURE_GITLAB_API ?? 'https://github.com/api/v4';
const IMAGE = process.env.CAPTURE_IMAGE ?? 'ubuntu:24.04';
const TARGET = 'aarch64-unknown-linux-gnu';
const DRY = process.env.CAPTURE_DRY === '1'; // boot busbar and mint the key, but open no session
const SECRETS = ['OPENAI_API_KEY', 'GITLAB_TOKEN'].map((n) => env(n));
const log = (...a) => console.error('[capture]', ...a);

// ---------------------------------------------------------------- artifacts
// Redirects are followed here, not by fetch: an artifact redirects to object storage, and only GitLab's own origin may
// be sent the token.
const gl = async (p, raw = false) => {
    const what = p.replace(/\?.*/, '');
    let url = new URL(`${GITLAB}${p}`);
    for (let hop = 0; hop <= 5; hop++) {
        const own = url.origin === new URL(GITLAB).origin;
        const r = await fetch(url, { headers: own ? { 'PRIVATE-TOKEN': process.env.GITLAB_TOKEN } : {}, redirect: 'manual' });
        if ([301, 302, 303, 307, 308].includes(r.status)) {
            const next = r.headers.get('location');
            if (!next) throw new Error(`GitLab ${r.status} without a Location for ${what}`);
            await r.body?.cancel();
            url = new URL(next, url);
            continue;
        }
        if (!r.ok) throw new Error(`GitLab ${r.status} for ${what}`);
        return raw ? Buffer.from(await r.arrayBuffer()) : r.json();
    }
    throw new Error(`GitLab redirected too many times for ${what}`);
};
const proj = (name) => `/projects/${encodeURIComponent(`GetBusbar/${name}`)}`;
const sha256 = (buf) => crypto.createHash('sha256').update(buf).digest('hex');
const run = (cmd, args, opts = {}) => {
    const r = spawnSync(cmd, args, { encoding: 'utf8', ...opts });
    if (r.status !== 0) throw new Error(`${cmd} ${args[0]} failed: ${(r.stderr || r.stdout || '').slice(-2000)}`);
    return r.stdout;
};
const git = (...a) => run('git', ['-C', REPO, ...a]).trim();

// .busbar-ref names the engine by tag (engine-green) or by sha. The capture runs one exact engine: the tag is
// resolved once here, and every image must come from a pipeline whose engine-sha job resolved the same sha.
const PIN = fs.readFileSync(path.join(REPO, '.busbar-ref'), 'utf8').trim().split(/\s+/)[0];
let ENGINE = '';
async function resolveEngine() {
    if (/^[0-9a-f]{40}$/.test(PIN)) return PIN;
    const sha = (await gl(`${proj('busbar')}/repository/tags/${encodeURIComponent(PIN)}`))?.commit?.id;
    if (!/^[0-9a-f]{40}$/.test(sha ?? '')) throw new Error(`engine tag ${PIN} did not resolve to a commit`);
    return sha;
}
const unzipOne = (zip, suffix, dest) => {
    const list = run('unzip', ['-Z1', zip]).split('\n').filter((n) => n.endsWith(suffix) && n.includes(TARGET));
    if (list.length !== 1) throw new Error(`${zip}: expected one ${TARGET} ${suffix}, found ${list.length}`);
    fs.writeFileSync(dest, run('unzip', ['-p', zip, list[0]], { encoding: 'buffer', maxBuffer: 1 << 30 }));
};

async function engine(bin) {
    const base = `${proj('busbar')}/packages/generic/busbar-dev-build/${ENGINE}`;
    const sums = (await gl(`${base}/SHA256SUMS`, true)).toString();
    for (const [file, as] of [['busbar-testharness-aarch64', 'busbar'], ['busbar-plugin-pack-aarch64', 'busbar-plugin-pack']]) {
        const bytes = await gl(`${base}/${file}`, true);
        const want = sums.split('\n').find((l) => l.trim().endsWith(` ${file}`))?.split(/\s+/)[0];
        if (!want || want !== sha256(bytes)) throw new Error(`${file} does not match busbar-dev-build/${ENGINE} SHA256SUMS`);
        fs.writeFileSync(path.join(bin, as), bytes, { mode: 0o755 });
    }
}

// The engine a pipeline built against: the one resolution its engine-sha job printed (ENGINE_SHA=<sha>,
// busbar-ci templates). A pipeline without a green engine-sha job, or with disagreeing lines, has no known engine.
const engineOf = new Map();
async function pipelineEngine(repo, pipeline) {
    const key = `${repo}#${pipeline}`;
    if (!engineOf.has(key)) {
        let sha = '';
        const job = (await gl(`${proj(repo)}/pipelines/${pipeline}/jobs?per_page=100`))
            .find((j) => j.name === 'engine-sha' && j.status === 'success');
        if (job) {
            const trace = (await gl(`${proj(repo)}/jobs/${job.id}/trace`, true)).toString();
            const seen = new Set([...trace.matchAll(/\bENGINE_SHA=([0-9a-f]{40})\b/g)].map((m) => m[1]));
            if (seen.size === 1) sha = [...seen][0];
        }
        engineOf.set(key, sha);
    }
    return engineOf.get(key);
}

// This repository's image: the first commit from HEAD back with a green build-linux job in a pipeline built at ENGINE.
async function planeImage(dest) {
    const repo = 'busbar-plane-streaming';
    for (const sha of git('log', '--format=%H', '-n', '40').split('\n')) {
        for (const p of await gl(`${proj(repo)}/pipelines?sha=${sha}&per_page=20`)) {
            const job = (await gl(`${proj(repo)}/pipelines/${p.id}/jobs?per_page=100`))
                .find((j) => j.name === 'build-linux' && j.status === 'success');
            if (!job || (await pipelineEngine(repo, p.id)) !== ENGINE) continue;
            const zip = path.join(WORK, 'plane.zip');
            fs.writeFileSync(zip, await gl(`${proj(repo)}/jobs/${job.id}/artifacts`, true));
            unzipOne(zip, 'libbusbar_plane_streams_plugin.so', dest);
            return { sha, job: job.id, pipeline: p.id };
        }
    }
    throw new Error(`no green build-linux job built at engine ${ENGINE} for HEAD or its last 40 ancestors; push and let CI build first`);
}

// A dependency image: the newest green build-linux job on the project's default branch whose pipeline was built at
// ENGINE. A job on any other branch or a tag may hold unmerged code, so it is never taken.
async function depImage(repo, lib, dest) {
    const branch = (await gl(proj(repo))).default_branch;
    if (!branch) throw new Error(`${repo} has no default branch`);
    for (let page = 1; page <= 3; page++) {
        const jobs = (await gl(`${proj(repo)}/jobs?scope[]=success&per_page=100&page=${page}`))
            .filter((j) => j.name === 'build-linux' && j.ref === branch && !j.tag);
        for (const job of jobs) {
            if ((await pipelineEngine(repo, job.pipeline.id)) !== ENGINE) continue;
            const zip = path.join(WORK, `${repo}.zip`);
            fs.writeFileSync(zip, await gl(`${proj(repo)}/jobs/${job.id}/artifacts`, true));
            unzipOne(zip, lib, dest);
            return { sha: job.commit.id, job: job.id, pipeline: job.pipeline.id };
        }
    }
    throw new Error(`${repo}: no green build-linux job on ${branch} built at engine ${ENGINE} among its last 300 green jobs`);
}

// ---------------------------------------------------------------- the throwaway first-party seal
const PKCS8_ED25519 = Buffer.from('302e020100300506032b657004220420', 'hex');
const newKey = () => {
    const seed = crypto.randomBytes(32);
    const priv = crypto.createPrivateKey({ key: Buffer.concat([PKCS8_ED25519, seed]), format: 'der', type: 'pkcs8' });
    const pub = Buffer.from(crypto.createPublicKey(priv).export({ format: 'jwk' }).x, 'base64url').toString('hex');
    return { priv, pub };
};
const docker = (args, opts) => run('docker', args, { maxBuffer: 1 << 28, ...opts });
const inBox = (...cmd) => docker(['run', '--rm', '--platform', 'linux/arm64', '-v', `${WORK}:/w`, IMAGE, ...cmd]);

function seal(images) {
    const root = newKey();
    const signer = newKey();
    const sign = (key, file) => fs.writeFileSync(`${file}.sig`, crypto.sign(null, fs.readFileSync(file), key.priv));
    for (const im of images) {
        inBox('/w/bin/busbar-plugin-pack', 'pack', '--lib', `/w/lib/${im.file}.so`, '--name', im.name, '--alias', im.alias,
            '--kind', im.kind, '--version', '1.6.0', '--publisher', 'busbar', '--allow-unsigned', '--out', `/w/unsigned/${im.file}.tar.gz`);
    }
    fs.writeFileSync(path.join(WORK, 'seal/keys.json'),
        JSON.stringify({ version: 1, expires: '2100-01-01T00:00:00Z', signers: [`ed25519:${signer.pub}`] }));
    inBox('/w/bin/busbar-plugin-pack', 'keys-doc', '--spec', '/w/seal/keys.json', '--out', '/w/seal/keys.bytes');
    sign(root, path.join(WORK, 'seal/keys.bytes'));
    inBox('/w/bin/busbar-plugin-pack', 'envelope', '--signed', '/w/seal/keys.bytes', '--key', `ed25519:${root.pub}`,
        '--signature', '/w/seal/keys.bytes.sig', '--out', '/w/seal/keys.env');
    inBox('/w/bin/busbar-plugin-pack', 'release-manifest', '--version', '1', '--expires', '2100-01-01T00:00:00Z',
        '--out', '/w/seal/release.bytes', ...images.map((im) => `/w/unsigned/${im.file}.tar.gz=${TARGET}`));
    sign(signer, path.join(WORK, 'seal/release.bytes'));
    inBox('/w/bin/busbar-plugin-pack', 'envelope', '--signed', '/w/seal/release.bytes', '--key', `ed25519:${signer.pub}`,
        '--signature', '/w/seal/release.bytes.sig', '--out', '/w/seal/release.env');
    for (const im of images) {
        inBox('/w/bin/busbar-plugin-pack', 'seal', `/w/unsigned/${im.file}.tar.gz`, '--keys-doc', '/w/seal/keys.env',
            '--release', '/w/seal/release.env', '--target', TARGET, '--keys', `ed25519:${root.pub}`, '--out', `/w/plugins/${im.file}.tar.gz`);
    }
    return root.pub;
}

// ---------------------------------------------------------------- busbar
const SESSION_LOCK = {
    instructions: 'You are a terse voice assistant. For a weather question call get_weather, then answer in one short sentence. Asked for a story, tell a long one.',
    tools: [{
        type: 'function', name: 'get_weather', description: 'Get the current weather for a city.',
        parameters: { type: 'object', properties: { city: { type: 'string' } }, required: ['city'] },
    }],
};

function config(images, adminSha) {
    const fetch = images.map((im) => {
        const file = path.join(WORK, 'plugins', `${im.file}.tar.gz`);
        return `    - { url: "https://plugins.invalid/${im.file}.tar.gz", sha256: "${sha256(fs.readFileSync(file))}" }`;
    });
    return `config_version: 1
listen: "0.0.0.0:8080"
admin_listen: "0.0.0.0:8081"
listen_insecure_transport: { accept: [plaintext], reason: "local capture node, published on loopback only" }
admin_listen_insecure_transport: { accept: [plaintext], reason: "local capture node, published on loopback only" }
admin_require_mtls: false
public_url: "http://127.0.0.1:8080"
plugins:
  enabled: true
  dir: /w/plugins
  fetch:
${fetch.join('\n')}
store: { module: memory }
identity-providers:
  admin-tokens: { module: admin-tokens, settings: { sha256: "${adminSha}" } }
auth:
  chain: [keys]
  signing_key: { env: BUSBAR_SIGNING_KEY }
  admin_auth: [admin-tokens]
providers:
  openai-rt:
    api_key: { env: OPENAI_API_KEY }
streams:
  models:
    capture: { provider: openai-rt, protocol: openai_realtime, upstream_model: gpt-realtime }
  doors: { realtime: capture }
  session:
    voice: { openai_realtime: marin }
    instructions: ${JSON.stringify(SESSION_LOCK.instructions)}
    turn_detection: { type: server_vad, threshold: 0.5, prefix_padding_ms: 300, silence_duration_ms: 500, create_response: true, interrupt_response: true }
    tools: ${JSON.stringify(SESSION_LOCK.tools)}
  session_max_secs: 300
  context_window_tokens: 16384
  max_output_tokens: 1024
`;
}

const logsOf = (name) => { const r = spawnSync('docker', ['logs', name], { encoding: 'utf8', maxBuffer: 1 << 26 }); return `${r.stdout ?? ''}${r.stderr ?? ''}`.slice(-20000); };
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

async function boot(rootPub, adminToken, name) {
    const signing = inBox('/w/bin/busbar', '--generate-signing-key').match(/^[0-9a-f]{64}$/m)?.[0];
    if (!signing) throw new Error('busbar --generate-signing-key printed no key');
    LIVE.push(signing); // scrubbed from any boot or mint error from here on
    const childEnv = { ...process.env, BUSBAR_SIGNING_KEY: signing, BUSBAR_TEST_HARNESS_FIRST_PARTY_KEY: rootPub };
    // Values travel in the docker client's environment (`-e NAME` with no value), never on argv.
    docker(['run', '-d', '--name', name, '--platform', 'linux/arm64', '-p', '127.0.0.1::8080', '-p', '127.0.0.1::8081',
        '-v', `${WORK}:/w`, '-e', 'OPENAI_API_KEY', '-e', 'BUSBAR_SIGNING_KEY', '-e', 'BUSBAR_TEST_HARNESS_FIRST_PARTY_KEY',
        IMAGE, '/w/bin/busbar', '-c', '/w/config.yaml', '--providers', '/w/providers.yaml',
        ...(process.env.CAPTURE_LOG ? ['--log', process.env.CAPTURE_LOG] : [])], { env: childEnv }); // CAPTURE_LOG: a log filter for one run
    const port = (p) => docker(['port', name, `${p}/tcp`]).trim().split('\n')[0].split(':').pop();
    const data = port(8080);
    const admin = port(8081);
    for (let i = 0; ; i++) {
        try {
            if ((await fetch(`http://127.0.0.1:${data}/healthz`)).ok) break;
        } catch { /* not yet */ }
        if (i > 120) throw new Error(`busbar did not serve:\n${scrub(logsOf(name))}`);
        await sleep(500);
    }
    const r = await fetch(`http://127.0.0.1:${admin}/api/v1/admin/keys`, {
        method: 'POST',
        headers: { Authorization: `Bearer ${adminToken}`, 'Content-Type': 'application/json' },
        body: JSON.stringify({ name: 'agents-sdk-capture', allowed_streams: ['capture'], expires_in: '1h' }),
    });
    const minted = await r.json().catch(() => ({}));
    if (!r.ok || !minted.token) throw new Error(`mint refused: ${r.status} ${scrub(JSON.stringify(minted))}`);
    return { data, token: minted.token };
}

// ---------------------------------------------------------------- scrub and check
let LIVE = [...SECRETS];
function scrub(text) {
    for (const s of LIVE) if (s) text = text.split(s).join('[REDACTED]');
    return text.replace(/sk-[A-Za-z0-9_-]{16,}/g, '[REDACTED]').replace(/Bearer\s+[A-Za-z0-9._~+\/=-]+/gi, 'Bearer [REDACTED]');
}
// The Rust schema check's marks and key shapes (plane-streams-plugin/tests/voice_capture.rs CREDENTIAL_MARKS and
// KEY_SHAPES) plus the live values.
const MARKS = ['key=', 'x-goog-api-key', 'access_token=', 'authorization', 'bearer ', 'api_key', 'api-key'];
const KEY_SHAPE = /(?<![A-Za-z0-9_-])(?:sk-[A-Za-z0-9_-]|ek_[A-Za-z0-9_-]|AIza[A-Za-z0-9_-]{30})/;
function assertClean(text) {
    const lower = text.toLowerCase();
    for (const s of LIVE) if (s && text.includes(s)) throw new Error('a live credential value is in the transcript');
    const mark = MARKS.find((m) => lower.includes(m));
    if (mark) throw new Error(`the transcript carries a credential mark (${mark}); not written`);
    if (KEY_SHAPE.test(text)) throw new Error('the transcript carries a provider key shape; not written');
}

// ---------------------------------------------------------------- the session
function wavPcm(file) {
    const b = fs.readFileSync(file);
    if (b.toString('ascii', 0, 4) !== 'RIFF' || b.toString('ascii', 8, 12) !== 'WAVE') throw new Error(`${file} is not a WAV`);
    let at = 12;
    let fmt;
    while (at + 8 <= b.length) {
        const id = b.toString('ascii', at, at + 4);
        const len = b.readUInt32LE(at + 4);
        if (id === 'fmt ') fmt = { ch: b.readUInt16LE(at + 10), rate: b.readUInt32LE(at + 12), bits: b.readUInt16LE(at + 22) };
        if (id === 'data') {
            if (!fmt || fmt.ch !== 1 || fmt.rate !== 24000 || fmt.bits !== 16) throw new Error(`${file} must be mono 24 kHz PCM16`);
            return b.subarray(at + 8, at + 8 + len);
        }
        at += 8 + len + (len & 1);
    }
    throw new Error(`${file} has no data chunk`);
}

// Every frame of the session, kept outside converse so a failed session still reports what it spent.
const ROWS = [];

// The cost evidence: the OpenAI session and response ids and the usage each response.done reported.
function spend() {
    const done = ROWS.filter((r) => r.dir === 'server' && r.event.type === 'response.done').map((r) => r.event.response ?? {});
    const session = ROWS.find((r) => r.dir === 'server' && r.event.type === 'session.created')?.event.session?.id ?? 'none';
    const sum = (pick) => done.reduce((a, d) => a + (pick(d.usage ?? {}) ?? 0), 0);
    log(`OpenAI session ${session}; responses ${done.map((d) => `${d.id}:${d.status}`).join(', ') || 'none'}`);
    log(`OpenAI usage reported: input ${sum((u) => u.input_tokens)} (text ${sum((u) => u.input_token_details?.text_tokens)}, `
        + `audio ${sum((u) => u.input_token_details?.audio_tokens)}, cached ${sum((u) => u.input_token_details?.cached_tokens)}), `
        + `output ${sum((u) => u.output_tokens)} (text ${sum((u) => u.output_token_details?.text_tokens)}, `
        + `audio ${sum((u) => u.output_token_details?.audio_tokens)})`);
}

async function converse(port, token, meta) {
    const rows = ROWS;
    const t0 = Date.now();
    const ms = () => Date.now() - t0;
    const seen = []; // server event types, in order
    const waiters = [];
    let socket; // the provider socket, closed by the first frame past a paid-guard cap
    let capped; // that cap's error: every wait, now and later, fails with it
    const record = (dir, raw) => {
        const event = JSON.parse(typeof raw === 'string' ? raw : raw.toString('utf8'));
        rows.push({ dir, t_ms: ms(), event });
        if (dir === 'server') {
            seen.push(event);
            try {
                BUDGET.observe(event);
            } catch (e) {
                capped ??= e;
                socket?.terminate();
                for (const w of waiters.splice(0)) w.reject(capped);
                return;
            }
            for (const w of [...waiters]) if (w.test(event)) { waiters.splice(waiters.indexOf(w), 1); w.resolve(event); }
        }
    };
    const until = (test, what, timeout = 60000) => {
        if (capped) return Promise.reject(capped);
        const hit = seen.find(test);
        if (hit) return Promise.resolve(hit);
        return new Promise((resolve, reject) => {
            const w = { test, resolve, reject };
            waiters.push(w);
            setTimeout(() => { if (waiters.includes(w)) reject(new Error(`timed out waiting for ${what}`)); }, timeout);
        });
    };
    const after = (n) => (test) => (e) => seen.indexOf(e) >= n && test(e);

    const transport = new OpenAIRealtimeWebSocket({
        // The SDK's own Node connect (ws, the bearer and its common headers), with a tap that sees each server frame
        // before the SDK does and each client frame as the SDK writes it.
        createWebSocket: async ({ url, apiKey }) => {
            const ws = new WebSocket(url, { headers: { Authorization: `Bearer ${apiKey}`, ...transport.getCommonRequestHeaders() } });
            socket = ws;
            ws.addEventListener('message', (m) => record('server', m.data));
            const send = ws.send.bind(ws);
            ws.send = (data, ...rest) => { record('client', data); return send(data, ...rest); };
            return ws;
        },
    });
    const getWeather = tool({
        name: 'get_weather',
        description: 'Get the current weather for a city.',
        parameters: { type: 'object', properties: { city: { type: 'string' } }, required: ['city'], additionalProperties: false },
        strict: true,
        execute: async ({ city }) => JSON.stringify({ city, condition: 'sunny', temperature_c: 21 }),
    });
    const agent = new RealtimeAgent({ name: 'capture', instructions: SESSION_LOCK.instructions, tools: [getWeather] });
    const session = new RealtimeSession(agent, {
        transport,
        model: 'gpt-realtime',
        config: {
            outputModalities: ['audio'],
            audio: {
                input: {
                    format: { type: 'audio/pcm', rate: 24000 },
                    turnDetection: { type: 'server_vad', threshold: 0.5, prefixPaddingMs: 300, silenceDurationMs: 500, createResponse: true, interruptResponse: true },
                },
                output: { format: { type: 'audio/pcm', rate: 24000 }, voice: 'marin' },
            },
        },
    });
    const sdkErrors = [];
    session.on('error', (e) => sdkErrors.push(String(e?.error?.message ?? e?.error ?? e)));
    let interrupted = 0;
    session.on('audio_interrupted', () => { interrupted += 1; });

    meta(`WebSocket connect ws://127.0.0.1:${port}/v1/realtime?model=capture (busbar token as the SDK's bearer)`);
    await session.connect({ apiKey: token, url: `ws://127.0.0.1:${port}/v1/realtime?model=capture` });
    await until((e) => e.type === 'session.updated', 'session.updated');

    // Turn 1: the tool. The SDK runs get_weather, sends its output and asks for the answer.
    meta('turn 1: text question; the model calls get_weather, the SDK answers it and the model replies');
    let mark = seen.length;
    session.sendMessage('What is the weather in Paris right now?');
    const call = await until(after(mark)((e) => e.type === 'response.done' &&
        e.response?.output?.some((o) => o.type === 'function_call')), 'the function call');
    if (call.response.output.find((o) => o.type === 'function_call').name !== 'get_weather') throw new Error('the model called another tool');
    mark = seen.indexOf(call) + 1;
    await until(after(mark)((e) => e.type === 'response.done' && e.response?.status === 'completed'), 'the spoken answer', 90000);

    // Turn 2: a long answer; once its audio starts, the user talks over it (server VAD: speech_started, the SDK truncates).
    meta('turn 2: text request for a long story; the committed WAV (macOS say, 24 kHz PCM16) is streamed in over the answer');
    mark = seen.length;
    session.sendMessage('Tell me a long story about a lighthouse keeper.');
    await until(after(mark)((e) => e.type === 'response.output_audio.delta'), 'the story audio', 90000);
    const pcm = wavPcm(WAV);
    const silence = Buffer.alloc(24000 * 2 * 1.5); // 1.5 s of silence after speech, so VAD stops the turn
    const audio = Buffer.concat([pcm, silence]);
    const chunk = 24000 * 2 / 10; // 100 ms
    const speechMark = seen.length;
    for (let i = 0; i < audio.length; i += chunk) {
        const slice = audio.subarray(i, i + chunk);
        session.sendAudio(slice.buffer.slice(slice.byteOffset, slice.byteOffset + slice.byteLength));
        await sleep(100);
    }
    const started = await until(after(speechMark)((e) => e.type === 'input_audio_buffer.speech_started'), 'speech_started', 30000);
    mark = seen.indexOf(started) + 1;
    const reply = await until(after(mark)((e) => e.type === 'response.done' && e.response?.status === 'completed'),
        'the reply to the barge-in', 90000);
    const tail = seen.indexOf(reply);
    await sleep(500);
    session.close();
    await sleep(300);
    meta('session closed by the client');
    if (seen.slice(0, tail + 1).some((e) => e.type === 'error')) throw new Error(`the server sent an error: ${scrub(JSON.stringify(seen.find((e) => e.type === 'error')))}`);
    if (sdkErrors.length) throw new Error(`SDK errors: ${scrub(sdkErrors.join('; '))}`);
    if (!interrupted) throw new Error('the SDK never reported audio_interrupted');
    if (!rows.some((r) => r.dir === 'client' && r.event.type === 'conversation.item.truncate')) throw new Error('the SDK sent no truncate');
    if (!rows.some((r) => r.dir === 'client' && r.event.item?.type === 'function_call_output')) throw new Error('the SDK sent no tool output');
    return rows;
}

// ---------------------------------------------------------------- main
async function main() {
    for (const d of ['bin', 'lib', 'unsigned', 'plugins', 'seal']) fs.mkdirSync(path.join(WORK, d), { recursive: true });
    // paid-guard: never in CI; once per request digest (what the session sends: the locked session, the node config,
    // the conversation script, the barge-in audio and the SDK lock); capped per run.
    refuseInCi();
    const digest = requestDigest([SESSION_LOCK, config.toString(), converse.toString(), fs.readFileSync(WAV),
        fs.readFileSync(path.join(WORK, 'package-lock.json')), 'openai_realtime https://api.openai.com']);
    if (!DRY) refuseIfCaptured(OUT, SIDECAR, digest);
    BUDGET = new Budget();
    log(`request ${digest.slice(0, 16)}; caps ${JSON.stringify(BUDGET.summary().caps)}`);
    ENGINE = await resolveEngine();
    log(`engine ${PIN} = ${ENGINE}`);
    await engine(path.join(WORK, 'bin'));
    const plane = await planeImage(path.join(WORK, 'lib/streams.so'));
    log(`plane image: build-linux job ${plane.job} (pipeline ${plane.pipeline}) at ${plane.sha}`);
    const images = [{ file: 'streams', name: 'busbar-plane-streams', alias: 'streams', kind: 'plane' }];
    const deps = [
        ['busbar-transport-http', 'libbusbar_transport_http_plugin.so', 'transport-http', 'http', 'transport'],
        ['busbar-transport-ws', 'libbusbar_transport_ws_plugin.so', 'transport-ws', 'ws', 'transport'],
        ['busbar-store-memory', 'libbusbar_store_memory_plugin.so', 'store-memory', 'memory', 'store'],
        ['busbar-auth-admin-tokens', 'libbusbar_auth_admin_tokens_plugin.so', 'auth-admin-tokens', 'admin-tokens', 'auth'],
        // The OpenAI Realtime dialect's default outbound presentation is a bearer, which core asks an auth plugin for.
        ['busbar-auth-header', 'libbusbar_auth_header_plugin.so', 'auth-header', 'header', 'auth'],
        ['busbar-secret-env', 'libbusbar_secret_env_plugin.so', 'secret-env', 'env', 'secret'],
    ];
    const provenance = [`busbar-plane-streaming@${plane.sha.slice(0, 12)}`];
    for (const [repo, lib, file, alias, kind] of deps) {
        const got = await depImage(repo, lib, path.join(WORK, `lib/${file}.so`));
        log(`${repo}: build-linux job ${got.job} (pipeline ${got.pipeline}) at ${got.sha}`);
        provenance.push(`${repo}@${got.sha.slice(0, 12)}`);
        images.push({ file, name: repo, alias, kind });
    }
    const rootPub = seal(images);
    const adminToken = crypto.randomBytes(24).toString('hex');
    LIVE.push(adminToken);
    fs.writeFileSync(path.join(WORK, 'config.yaml'), config(images, sha256(Buffer.from(adminToken))));
    fs.writeFileSync(path.join(WORK, 'providers.yaml'), 'openai-rt:\n  protocol: openai_realtime\n  base_url: https://api.openai.com\n');
    // Named before boot, so the finally removes the container even when boot, health or the mint fails.
    const container = `busbar-agents-sdk-capture-${process.pid}`;
    let node;
    try {
        node = await boot(rootPub, adminToken, container);
        LIVE.push(node.token);
        log(`busbar serves on 127.0.0.1:${node.data}; key minted`);
        if (DRY) return log('CAPTURE_DRY=1: stopping before the session');
        const notes = [];
        const sdk = JSON.parse(fs.readFileSync(path.join(path.dirname(fileURLToPath(import.meta.url)), 'node_modules/@openai/agents-realtime/package.json'), 'utf8')).version;
        const meta = (note) => notes.push(note);
        meta(`LIVE CAPTURE ${new Date().toISOString().slice(0, 10)}: OpenAI Agents SDK for JS @openai/agents-realtime ${sdk} (RealtimeSession, WebSocket transport) -> busbar ${ENGINE.slice(0, 12)} (${PIN}) realtime door -> OpenAI gpt-realtime. Plugins: ${provenance.join(', ')}. Recorded at the SDK socket; credentials scrubbed. Re-capture: testing/voice-capture/capture-agents-sdk.sh`);
        const rows = await converse(node.data, node.token, meta);
        // Notes first (t_ms 0), then the frames in the order the socket saw them.
        const lines = [...notes.map((note) => JSON.stringify({ dir: 'meta', t_ms: 0, note })),
            ...rows.map((r) => JSON.stringify(r))];
        const text = scrub(lines.join('\n') + '\n');
        assertClean(text);
        fs.mkdirSync(path.dirname(OUT), { recursive: true });
        fs.writeFileSync(OUT, text);
        fs.mkdirSync(path.dirname(SIDECAR), { recursive: true });
        writeSidecar(SIDECAR, digest, BUDGET, `@openai/agents-realtime ${sdk} -> busbar ${ENGINE.slice(0, 12)} -> OpenAI gpt-realtime`);
        log(`wrote ${OUT}: ${rows.length} frames, ${text.length} bytes`);
    } catch (e) {
        // The node's own account of the failure, scrubbed, before the container goes.
        console.error(scrub(logsOf(container)).split('\n').filter((l) => !l.includes('plugin validated')).slice(-200).join('\n'));
        throw e;
    } finally {
        if (ROWS.length) spend();
        if (BUDGET) log(`paid-guard: ${JSON.stringify(BUDGET.summary())}`);
        if (process.env.CAPTURE_KEEP_LOG === '1') {
            // Beside WORK, not in it: the launcher removes WORK when this process ends.
            const kept = path.join(process.env.CAPTURE_TMP || os.tmpdir(), `${container}.log`);
            fs.writeFileSync(kept, scrub(logsOf(container)), { mode: 0o600 });
            log(`kept the busbar log at ${kept}`);
        }
        spawnSync('docker', ['rm', '-f', container], { stdio: 'ignore' });
    }
}

main().catch((e) => {
    // An SDK or socket error event is an object, not an Error: print its fields, scrubbed.
    console.error('[capture] FAILED:', scrub(e instanceof Error ? String(e.stack ?? e) : util.inspect(e, { depth: 4 })));
    process.exit(1);
});
