#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Live capture of transcripts/agents-sdk/transcript.jsonl (README "Agents SDK slot"). Needs docker (linux/arm64), node, npm.
# Secrets come from env (OPENAI_API_KEY, GITLAB_TOKEN) or the macOS keychain; never argv, never written to the repo.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
work=$(mktemp -d "${CAPTURE_TMP:-${TMPDIR:-/tmp}}/agents-sdk-capture.XXXXXX")
trap 'docker run --rm -v "$work:/w" ubuntu:24.04 rm -rf /w/bin /w/lib /w/unsigned /w/plugins /w/seal >/dev/null 2>&1 || true; rm -rf "$work"' EXIT
if [[ -z ${OPENAI_API_KEY:-} ]]; then OPENAI_API_KEY=$(security find-generic-password -s "${CAPTURE_OPENAI_ITEM:-openai-ci-capture}" -a ci -w); fi
if [[ -z ${GITLAB_TOKEN:-} ]]; then GITLAB_TOKEN=$(security find-generic-password -s "${CAPTURE_GITLAB_ITEM:-gitlab-sa-token:automation}" -w); fi
export OPENAI_API_KEY GITLAB_TOKEN CAPTURE_WORK=$work CAPTURE_REPO=$(cd "$here/../.." && pwd)
cp "$here/agents-sdk/package.json" "$here/agents-sdk/package-lock.json" "$here/agents-sdk/capture.mjs" "$here/paid-guard.mjs" "$work/"
npm ci --prefix "$work" --ignore-scripts --no-audit --no-fund --loglevel=error >&2
node "$work/capture.mjs"
