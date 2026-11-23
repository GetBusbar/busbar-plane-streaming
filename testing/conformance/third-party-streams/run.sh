#!/usr/bin/env bash
set -euo pipefail

suite=streams-third-party-conformance
out=${CONFORMANCE_OUT:?the conformance job supplies its verdict directory}
here=$(cd "$(dirname "$0")" && pwd)
mkdir -p "$out"
verdict() { jq -n --arg suite "$suite" --arg status "$1" '{suite:$suite, armed:true, status:$status}' > "$out/verdict.json"; }
verdict fail
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
"${CONFORMANCE_PYTHON:?the conformance job requires its pinned Python}" -I -m venv "$work/venv"
"$work/venv/bin/python" -I -m pip --isolated install --disable-pip-version-check --only-binary=:all: --require-hashes -r "$here/requirements.lock"
OPENAI_AGENTS_DISABLE_TRACING=true "$work/venv/bin/python" -I -m robot --name 'Streams third-party conformance' --output NONE --log NONE --report NONE \
    "$here/controls.robot" "$here/bridge.robot" "$here/agents.robot"
verdict pass
