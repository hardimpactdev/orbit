#!/usr/bin/env bash
# Like-for-like timing of firewall.allow on one Rust Gateway build. This replaces the SPIKE_MODE=timing mode of the retired
# bin/firewall-e2e.sh, on the native proofs' fixture (swamp/fixture/fx).
#
# It brings up one disposable fixture, then runs everything in a single entry into the fixture's network:
# - a warm-up allow, which must reach `succeeded` within 30 s;
# - N repeats with fresh keys, each changing nothing on the Node and each bounded to 30 s.
# Every repeat prints its 202 latency, the time from request to terminal (client wall time, polled every 10 ms), and
# the Operation's sequence and status. The last line is the summary.
#
# It fails when any 202, Operation id or terminal `succeeded` is missing, when a bound passes, or when the sample count is
# not N.
#   bin/firewall-bench.sh [N=20] [GATEWAY_BIN]   GATEWAY_BIN times another build, such as an older commit's release binary
set -euo pipefail
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
FX=$HERE/swamp/fixture/fx
N=${1:-20}
[[ $N =~ ^[1-9][0-9]*$ ]] || { echo "N must be a positive number" >&2; exit 2; }
[[ -n ${2:-} ]] && export FX_GATEWAY_BIN=$2
NAME=bench-$$
export PATH="$HERE/swamp/artifacts/bin:$PATH" LD_LIBRARY_PATH="$HERE/swamp/artifacts/lib"
trap '"$FX" down "$NAME" >/dev/null' EXIT
"$FX" up "$NAME" >/dev/null
P=$("$FX" path "$NAME")
"$FX" in "$NAME" -- env N="$N" DB="$P/gateway.sqlite" bash -c '
    set -euo pipefail
    ms() { local t=${EPOCHREALTIME/./}; echo $((t / 1000)); }
    # One allow: prints "<operation id> <202 latency in s>", or fails without a 202 and a numeric id.
    allow() {
        local out code id
        out=$(curl --noproxy "*" -s -w "\n%{http_code} %{time_total}" -H "Content-Type: application/json" -H "Idempotency-Key: $1" \
            -X POST http://127.0.0.1:18431/api/v1/nodes/2/firewall-rules/allow -d "{\"port\":\"8443\",\"protocol\":\"tcp\",\"source\":\"10.231.0.1\"}")
        code=$(tail -n1 <<<"$out" | cut -d" " -f1); id=$(head -n1 <<<"$out" | jq -r .data.id)
        [[ $code == 202 && $id =~ ^[0-9]+$ ]] || { echo "allow $1: HTTP $code, id $id" >&2; return 1; }
        echo "$id $(tail -n1 <<<"$out" | cut -d" " -f2)"
    }
    # Waits at most $2 seconds for the Operation to end, and fails unless it succeeded.
    succeeded() {
        local until=$(( $(ms) + $2 * 1000 )) status
        while :; do
            status=$(curl --noproxy "*" -s "http://127.0.0.1:18431/api/v1/operations/$1" | jq -r .data.status)
            case $status in succeeded) return 0 ;; failed|cancelled|interrupted) echo "operation $1 $status" >&2; return 1 ;; esac
            (( $(ms) < until )) || { echo "operation $1 not terminal in $2 s" >&2; return 1; }
            sleep 0.01
        done
    }
    w=$(allow t-warm); read -r warm _ <<<"$w"; succeeded "$warm" 30
    for i in $(seq 1 "$N"); do
        t0=$(ms); a=$(allow "t-$i"); read -r id admit <<<"$a"; succeeded "$id" 30; t1=$(ms)
        jq -cn --argjson id "$id" --argjson a "$admit" --argjson t "$((t1 - t0))" --arg s "$(sqlite3 "$DB" "select sequence || \":\" || status from operations where id = $id")" \
            "{id: \$id, admit_ms: (\$a * 1000), terminal_ms: \$t, sequence_status: \$s}"
    done' | tee "$P/bench.jsonl"
[[ $(wc -l <"$P/bench.jsonl") -eq $N ]] || { echo "expected $N samples" >&2; exit 1; }
jq -s -c '{n: length, sequence_status: (map(.sequence_status) | unique),
    admit_ms: (map(.admit_ms) | sort | {median: .[length / 2 | floor], p95: .[(length * 0.95 | ceil) - 1]}),
    terminal_ms: (map(.terminal_ms) | sort | {median: .[length / 2 | floor], p95: .[(length * 0.95 | ceil) - 1]})}' "$P/bench.jsonl"
