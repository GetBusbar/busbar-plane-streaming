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
work=$(mktemp -d)

# The row's report.json (busbar.conformance.report/1), written on EVERY exit from Robot's own result file (output.xml),
# never from a tally of ours. The subject cases are bridge.robot and agents.robot. controls.robot feeds the controls
# (ours, control health only): its cases hand the replay checks synthesized broken frames that they must refuse, so
# all of them passing is `graded-red`. There is no reference peer to run the suite against, so `control` is
# `not-run`. With no output.xml (a missing capture, a failed install) every count is 0: the gate grades that `fail`.
report() {
    local rc=$? counts="0 0 0 0 0 none"
    if [[ -s $work/output.xml ]]; then
        counts=$("$work/venv/bin/python" -I -c '
import sys
from robot.api import ExecutionResult
from robot.version import VERSION
result = ExecutionResult(sys.argv[1])
subject = {"PASS": 0, "FAIL": 0, "SKIP": 0}
controls = {"PASS": 0, "FAIL": 0, "SKIP": 0}
for child in result.suite.suites:
    tally = controls if child.source and child.source.name == "controls.robot" else subject
    for test in child.all_tests:
        tally[test.status] = tally.get(test.status, 0) + 1
print(subject["PASS"], subject["FAIL"], subject["SKIP"], controls["PASS"], controls["FAIL"] + controls["SKIP"], VERSION)
' "$work/output.xml") || counts="0 0 0 0 0 none"
    fi
    read -r passed failed skipped cpass cbad robot <<<"$counts"
    jq -n --arg suite "$suite" --arg robot "$robot" \
        --argjson passed "$passed" --argjson failed "$failed" --argjson skipped "$skipped" \
        --argjson cpass "$cpass" --argjson cbad "$cbad" '{
            schema: "busbar.conformance.report/1", kind: "ours", origin: "ours",
            suite: {name: $suite, version: (if $robot == "none" then "" else "robotframework " + $robot end), commit: ""},
            passed: $passed, failed: $failed, skipped: $skipped, total: ($passed + $failed),
            controls: {origin: "ours", control: "not-run",
                negative_control: (if $cpass + $cbad == 0 then "not-run" elif $cbad == 0 then "graded-red" else "not-red" end)}
        }' > "$out/report.json"
    rm -rf "$work"
    return "$rc"
}
trap report EXIT

# These inputs come only from a live Agents SDK capture and the bridge replay export; the suite fails without them.
missing=()
for input in voice-capture/replays/openai/index.json voice-capture/transcripts/agents-sdk/transcript.jsonl; do
    [[ -f "$here/../../$input" ]] || missing+=("testing/$input")
done
if ((${#missing[@]})); then
    printf '%s: FAIL, captured input not committed: %s\n' "$suite" "${missing[@]}" >&2
    exit 1
fi
"${CONFORMANCE_PYTHON:?the conformance job requires its pinned Python}" -I -m venv "$work/venv"
"$work/venv/bin/python" -I -m pip --isolated install --disable-pip-version-check --only-binary=:all: --require-hashes -r "$here/requirements.lock"
OPENAI_AGENTS_DISABLE_TRACING=true "$work/venv/bin/python" -I -m robot --name 'Streams replay (Busbar own check)' --output "$work/output.xml" --log NONE --report NONE \
    "$here/controls.robot" "$here/bridge.robot" "$here/agents.robot"
verdict pass
