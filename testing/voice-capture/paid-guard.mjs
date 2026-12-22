// SPDX-License-Identifier: Apache-2.0
// The paid-capture guard (W-PAID-GUARD; owner rulings 30 Nov and 1 Dec): a call to a paid provider happens once, from the
// owner's Mac with the Keychain key, and its transcript is then replayed forever. Every live capture driver uses it:
//   - refuseInCi: a capture never runs in CI (CI holds no paid key; busbar-ci's paid-guard self-check refuses any job that
//     names one or a live paid endpoint);
//   - requestDigest + refuseIfCaptured: the transcript is content-addressed by the digest of what the capture sends; when
//     the committed sidecar already holds that digest, or a transcript exists with no sidecar, the run is refused unless
//     CAPTURE_FORCE=1;
//   - Budget: a per-run cap on requests (responses the provider starts), tokens and estimated USD; the first event past a
//     cap aborts the run (the driver closes the socket);
//   - writeSidecar: the committed record of the digest, the usage and the estimate beside the transcript.
import crypto from 'node:crypto';
import fs from 'node:fs';

export class PaidCaptureRefused extends Error {}

export function refuseInCi(env = process.env) {
    for (const v of ['CI', 'GITLAB_CI', 'CI_JOB_ID']) {
        if (env[v]) throw new PaidCaptureRefused(`a paid capture never runs in CI (${v} is set): run it once from the Mac`);
    }
}

// sha256 over every part in order, each length-prefixed so no two inputs share a digest.
export function requestDigest(parts) {
    const h = crypto.createHash('sha256');
    for (const p of parts) {
        const b = Buffer.isBuffer(p) ? p : Buffer.from(typeof p === 'string' ? p : JSON.stringify(p), 'utf8');
        h.update(`${b.length}:`);
        h.update(b);
    }
    return h.digest('hex');
}

export function refuseIfCaptured(transcript, sidecar, digest, env = process.env) {
    if (env.CAPTURE_FORCE === '1') return;
    if (fs.existsSync(sidecar)) {
        const held = JSON.parse(fs.readFileSync(sidecar, 'utf8')).request_digest;
        if (held === digest) {
            throw new PaidCaptureRefused(`${transcript} already holds request ${digest.slice(0, 16)}: replay it (CAPTURE_FORCE=1 re-captures)`);
        }
    } else if (fs.existsSync(transcript)) {
        throw new PaidCaptureRefused(`${transcript} exists with no capture record: replay it (CAPTURE_FORCE=1 re-captures)`);
    }
}

// USD per 1M tokens. Defaults are gpt-realtime list prices, cached input charged at the full rate (an over-estimate);
// CAPTURE_RATES (JSON, same keys) overrides them for another model.
const RATES = { text_in: 4, audio_in: 32, image_in: 5, text_out: 16, audio_out: 64 };

// The rates a CAPTURE_RATES value states. A rate that is not a number would make the estimate NaN, which is over no cap,
// and a misspelled key would price nothing: both refuse the run.
function rateOverrides(text) {
    if (!text) return {};
    let rates;
    try {
        rates = JSON.parse(text);
    } catch {
        throw new PaidCaptureRefused('CAPTURE_RATES is not JSON');
    }
    if (rates === null || typeof rates !== 'object' || Array.isArray(rates)) {
        throw new PaidCaptureRefused('CAPTURE_RATES must be a JSON object');
    }
    for (const [key, rate] of Object.entries(rates)) {
        if (!Object.hasOwn(RATES, key)) {
            throw new PaidCaptureRefused(`CAPTURE_RATES names ${key}: its keys are ${Object.keys(RATES).join(', ')}`);
        }
        if (!(Number.isFinite(rate) && rate > 0)) {
            throw new PaidCaptureRefused(`CAPTURE_RATES ${key} must be a positive number`);
        }
    }
    return rates;
}

export class Budget {
    constructor(env = process.env) {
        const num = (name, dflt) => {
            const v = env[name] === undefined ? dflt : Number(env[name]);
            if (!Number.isFinite(v) || v <= 0) throw new PaidCaptureRefused(`${name} must be a positive number`);
            return v;
        };
        this.maxRequests = num('CAPTURE_MAX_REQUESTS', 8);
        this.maxTokens = num('CAPTURE_MAX_TOKENS', 50000);
        this.maxUsd = num('CAPTURE_MAX_USD', 1);
        this.rates = { ...RATES, ...rateOverrides(env.CAPTURE_RATES) };
        this.requests = 0;
        this.usage = { text_in: 0, audio_in: 0, image_in: 0, text_out: 0, audio_out: 0 };
    }

    tokens() {
        return Object.values(this.usage).reduce((a, b) => a + b, 0);
    }

    usd() {
        return Object.entries(this.usage).reduce((a, [k, n]) => a + (n * (this.rates[k] ?? 0)) / 1e6, 0);
    }

    // One provider frame (a Realtime server event, or a Responses/Chat body). Throws past a cap.
    observe(event) {
        if (event?.type === 'response.created') this.requests += 1;
        const u = event?.type === 'response.done' ? event.response?.usage : undefined;
        if (u) {
            const din = u.input_token_details ?? {};
            const dout = u.output_token_details ?? {};
            const audioIn = din.audio_tokens ?? 0;
            const imageIn = din.image_tokens ?? 0;
            const audioOut = dout.audio_tokens ?? 0;
            this.usage.audio_in += audioIn;
            this.usage.image_in += imageIn;
            this.usage.text_in += Math.max(0, (u.input_tokens ?? 0) - audioIn - imageIn);
            this.usage.audio_out += audioOut;
            this.usage.text_out += Math.max(0, (u.output_tokens ?? 0) - audioOut);
        }
        this.check();
    }

    check() {
        if (this.requests > this.maxRequests) throw new PaidCaptureRefused(`cap: ${this.requests} requests > CAPTURE_MAX_REQUESTS ${this.maxRequests}`);
        if (this.tokens() > this.maxTokens) throw new PaidCaptureRefused(`cap: ${this.tokens()} tokens > CAPTURE_MAX_TOKENS ${this.maxTokens}`);
        if (this.usd() > this.maxUsd) throw new PaidCaptureRefused(`cap: est. USD ${this.usd().toFixed(4)} > CAPTURE_MAX_USD ${this.maxUsd}`);
    }

    summary() {
        return {
            requests: this.requests,
            usage: this.usage,
            usd_estimate: Number(this.usd().toFixed(4)),
            caps: { requests: this.maxRequests, tokens: this.maxTokens, usd: this.maxUsd },
        };
    }
}

export function writeSidecar(sidecar, digest, budget, note) {
    const record = { request_digest: digest, captured_on: new Date().toISOString().slice(0, 10), note, ...budget.summary() };
    fs.writeFileSync(sidecar, JSON.stringify(record, null, 2) + '\n');
}
