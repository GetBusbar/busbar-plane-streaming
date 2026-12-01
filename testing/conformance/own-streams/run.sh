#!/usr/bin/env bash
set -euo pipefail

# Busbar's own check, not third-party conformance: Robot files of ours replay captures we recorded; Robot Framework, openai-python
# and the OpenAI Agents SDK are only the instruments (origin ours).
suite=streams-replay
out=${CONFORMANCE_OUT:?the conformance job supplies its verdict directory}
here=$(cd "$(dirname "$0")" && pwd)
mkdir -p "$out"
verdict() { jq -n --arg suite "$suite" --arg status "$1" '{suite:$suite, armed:true, status:$status}' > "$out/verdict.json"; }
verdict fail
# These inputs come only from a live Agents SDK capture and the bridge replay export; the suite fails without them.
missing=()
for input in voice-capture/replays/openai/index.json voice-capture/transcripts/agents-sdk/transcript.jsonl; do
    [[ -f "$here/../../$input" ]] || missing+=("testing/$input")
done
if ((${#missing[@]})); then
    printf '%s: FAIL, captured input not committed: %s\n' "$suite" "${missing[@]}" >&2
    exit 1
fi
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
"${CONFORMANCE_PYTHON:?the conformance job requires its pinned Python}" -I -m venv "$work/venv"
"$work/venv/bin/python" -I -m pip --isolated install --disable-pip-version-check --only-binary=:all: --require-hashes -r "$here/requirements.lock"
OPENAI_AGENTS_DISABLE_TRACING=true "$work/venv/bin/python" -I -m robot --name 'Streams replay (Busbar own check)' --output NONE --log NONE --report NONE \
    "$here/controls.robot" "$here/bridge.robot" "$here/agents.robot"
verdict pass
