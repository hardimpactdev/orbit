#!/usr/bin/env bash
# The firewall.allow round trip, run as root by bin/firewall-e2e.sh inside private network, mount and PID namespaces
# (`unshare --net --mount --pid --fork --mount-proc`): when this script ends, every process it started ends with it. The
# harness side of the namespace holds the private bus (nats-server, the Gateway's pinned v2.15.2, 10.231.0.1:14222) and the
# Rust Gateway (HTTP and MCP on 127.0.0.1:18431, engine:consume, bus:tap), all as the agent user. The target gets its own
# network and mount namespaces (bin/firewall-target.sh) behind one veth pair; nothing here touches the host's network or files.
#   firewall-netns.sh <evidence dir>
set -uo pipefail
E=$1
. "$E/env.sh"
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
FAILS=0
check() { if [[ "$2" == "$3" ]]; then echo "  ok   $1 = $2"; else echo "  FAIL $1 = $2 (expected $3)"; FAILS=$((FAILS + 1)); fi; }
as_agent() { setpriv --reuid="$AGENT_UID" --regid="$AGENT_GID" --init-groups "$@"; }
q() { as_agent sqlite3 "$DB_DATABASE" "$1"; }

ip link set lo up
mkdir -p "$E/target"
unshare --net --mount --fork bash "$HERE/bin/firewall-target.sh" "$E" "$SPIKE_PKG_ROOT" "$SPIKE_AGENT_BIN" "$E/keys/gateway.pub" \
    >"$E/target/out.log" 2>&1 &
for _ in $(seq 1 100); do [[ -s $E/target/pid ]] && break; sleep 0.05; done
TPID=$(cat "$E/target/pid")
ip link add vh type veth peer name vt netns "$TPID"
ip addr add 10.231.0.1/30 dev vh
ip link set vh up
touch "$E/target/go"
for _ in $(seq 1 300); do [[ -e $E/target/ready ]] && break; sleep 0.1; done
[[ -e $E/target/ready ]] || { echo "ABORT: target not ready"; cat "$E/target/out.log"; exit 2; }
M=$(cat "$E/target/root")
in_target() { nsenter --target "$TPID" --net --mount "$@"; }
ufw_state() { in_target chroot "$M" ufw status numbered; }
rules_dump() { in_target chroot "$M" iptables-save -t filter | grep -E '^-A ufw-user-input|^:ufw-user-input' || true; }
snapshot() { ufw_state >"$E/ufw-$1.txt" 2>&1; rules_dump >"$E/iptables-$1.txt" 2>&1; }
reach() { curl -s -o /dev/null -w '%{http_code}' --max-time 2 "http://10.231.0.2:$1/" || true; }

echo "== isolation"
check "target network namespace is its own" "$([[ $(readlink /proc/"$TPID"/ns/net) != $(readlink /proc/$$/ns/net) ]] && echo separate)" separate
check "harness namespace is not the host's" "$([[ $(readlink /proc/$$/ns/net) != "$HOST_NETNS" ]] && echo private)" private
check "target sees only its loopback and veth" "$(in_target ip -o link show | awk -F': ' '{print $2}' | sed 's/@.*//' | sort | tr '\n' ' ')" "lo vt "
check "the target root is an overlay on a private tmpfs" "$(in_target findmnt -no FSTYPE "$M")" overlay

as_agent "$SPIKE_NATS_BIN" -a 10.231.0.1 -p 14222 -js -sd "$E/nats" >"$E/nats.log" 2>&1 &
for _ in $(seq 1 100); do (exec 3<>/dev/tcp/10.231.0.1/14222) 2>/dev/null && break; sleep 0.1; done
export SPIKE_NATS_URL=nats://10.231.0.1:14222
# The Gateway's two processes, restartable for the crash cases: `start_engine LOG [FAULT]`, `start_serve [FAULT]`, `stop PID`.
start_engine() {
    local log=$1 before; before=$(grep -c "engine:consume ready" "$log" 2>/dev/null); before=${before:-0}
    # setpriv directly, not the as_agent function: `$!` must be the Gateway process itself, not a subshell.
    setpriv --reuid="$AGENT_UID" --regid="$AGENT_GID" --init-groups env RUST_LOG=info SPIKE_FAULT="${2:-}" SPIKE_STALL_MS="${3:-3000}" \
        "$B" engine:consume >>"$log" 2>&1 &
    STARTED=$!
    for _ in $(seq 1 100); do [[ $(grep -c "engine:consume ready" "$log" 2>/dev/null) -gt $before ]] && break; sleep 0.1; done
}
start_serve() {
    setpriv --reuid="$AGENT_UID" --regid="$AGENT_GID" --init-groups env RUST_LOG=info SPIKE_FAULT="${1:-}" "$B" serve >>"$E/serve.log" 2>&1 &
    SERVE=$!
    for _ in $(seq 1 100); do (exec 3<>/dev/tcp/127.0.0.1/18431) 2>/dev/null && break; sleep 0.1; done
}
stop() { # only a process of this run's Gateway binary
    [[ $(tr '\0' ' ' </proc/"$1"/cmdline 2>/dev/null) == "$B "* ]] || { echo "ABORT: $1 is not this run's Gateway"; exit 2; }
    kill -TERM "$1"; for _ in $(seq 1 50); do kill -0 "$1" 2>/dev/null || return 0; sleep 0.1; done; kill -KILL "$1"
}
alive() { kill -0 "$1" 2>/dev/null && echo running || echo dead; }
as_agent "$B" bus:tap >"$E/tap.jsonl" 2>"$E/tap.err" &
start_engine "$E/engine.log"; ENGINE=$STARTED
start_serve
for _ in $(seq 1 150); do grep -q "nats bus waits for consumer node-2" "$E/target/executor.log" 2>/dev/null && break; sleep 0.1; done
check "the executor joined the private bus and reported" "$(grep -c 'nats bus waits for consumer node-2' "$E/target/executor.log")" 1

if [[ ${SPIKE_MODE:-} == timing ]]; then
    # Like-for-like timing of one Gateway binary: a warm-up allow, then N repeats with fresh keys (zero changes on the Node).
    N=${SPIKE_TIMING_RUNS:-20}
    ms_now() { local t=${EPOCHREALTIME/./}; echo $((t / 1000)); }  # bash's own clock, in ms
    curl -s -o /dev/null -H 'Content-Type: application/json' -H 'Idempotency-Key: t-warm' -X POST http://127.0.0.1:18431/api/v1/nodes/2/firewall-rules/allow -d '{"port":"8443","protocol":"tcp","source":"10.231.0.1"}'
    sleep 6
    for i in $(seq 1 "$N"); do
        t0=$(ms_now)
        out=$(curl -s -w '\n%{time_total}' -H 'Content-Type: application/json' -H "Idempotency-Key: t-$i" -X POST http://127.0.0.1:18431/api/v1/nodes/2/firewall-rules/allow -d '{"port":"8443","protocol":"tcp","source":"10.231.0.1"}')
        id=$(head -n1 <<<"$out" | jq -r .data.id); t202=$(tail -n1 <<<"$out")
        until [[ $(curl -s http://127.0.0.1:18431/api/v1/operations/$id | jq -r .data.status) =~ ^(succeeded|failed)$ ]]; do sleep 0.01; done
        t1=$(ms_now)
        jq -cn --argjson id "$id" --argjson a "$t202" --argjson t "$((t1 - t0))" --arg seq "$(as_agent sqlite3 "$DB_DATABASE" "select sequence || ':' || status from operations where id = $id")" \
            '{id: $id, admit_ms: ($a * 1000), terminal_ms: $t, sequence_status: $seq}'
    done | tee "$E/timing.jsonl"
    exit 0
fi

API=http://127.0.0.1:18431/api/v1
post() { # key-or-empty body [source-address] → "status body"
    local key=$1 body=$2 from=${3:-127.0.0.1} node=${4:-2}
    curl -s --interface "$from" -H 'Content-Type: application/json' -H 'Accept: application/json' ${key:+-H "Idempotency-Key: $key"} \
        -w '\n%{http_code}' -X POST "$API/nodes/$node/firewall-rules/allow" -d "$body"
}
mcp() { # arguments → the tool result's text, prefixed with its isError
    curl -s -H 'Content-Type: application/json' -X POST http://127.0.0.1:18431/mcp \
        -d "$(jq -cn --argjson a "$1" '{jsonrpc: "2.0", id: 1, method: "tools/call", params: {name: "firewall-allow", arguments: $a}}')" \
        | jq -r '.result | "\(.isError) \(.content[0].text)"'
}
status_of() { tail -n1 <<<"$1"; }
body_of() { sed '$d' <<<"$1"; }
show() { curl -s "$API/operations/$1"; }
wait_terminal() {
    for _ in $(seq 1 300); do
        case $(show "$1" | jq -r .data.status) in succeeded|failed|cancelled|interrupted) return 0 ;; esac
        sleep 0.1
    done
    return 1
}
orders_for() { jq -s --arg op "$1:ensure-0" '[.[] | select(.subject == "orbit.node.2.orders" and .body.payload.operation == $op)] | length' "$E/tap.jsonl"; }
receipts_for() { jq -s --arg op "$1:ensure-0" '[.[] | select(.subject == "orbit.receipts.2" and .body.line.operation == $op)] | length' "$E/tap.jsonl"; }
deadlines_for() { jq -s --argjson op "$1" '[.[] | select(.via == "jetstream" and .subject == "orbit.engine.deadline" and .body.operation == $op)] | length' "$E/tap.jsonl"; }
counts() { echo "ops=$(q 'select count(*) from operations') rules=$(q 'select count(*) from firewall_rules') steps=$(q 'select count(*) from operation_engine_steps') orders=$(jq -s '[.[] | select(.subject == "orbit.node.2.orders")] | length' "$E/tap.jsonl")"; }

echo "== before: the target's own firewall"
snapshot before
check "ufw is active with only SSH allowed" "$(grep -c '^\[' "$E/ufw-before.txt")" 2
check "port 8443 is closed to the harness (dropped)" "$(reach 8443)" 000

echo "== success (HTTP, key k-success)"
R=$(post k-success '{"port":"8443","protocol":"tcp","source":"10.231.0.1","label":"web"}')
check "202" "$(status_of "$R")" 202
OP=$(body_of "$R" | jq -r .data.id)
check "the 202 is the queued Operation" "$(body_of "$R" | jq -c '[.data.kind, .data.status, .data.target_type, .data.input.firewall.rule.comment]')" '["firewall.allow","queued","node_firewall","orbit web"]'
wait_terminal "$OP"; sleep 0.3
S=$(show "$OP")
echo "$S" | jq . >"$E/operation-$OP.json"
check "operation:show: succeeded, backend active, no skip" "$(echo "$S" | jq -c '[.data.status, .data.result, .data.error_code, .data.failed_step]')" '["succeeded",{"backend":"active"},null,null]'
check "operation:show: the engine step" "$(echo "$S" | jq -c '[.data.steps[] | [.name, .job, .status]]')" '[["ensure-0","engine","succeeded"]]'
RULE=$(q "select id from firewall_rules where node_id = 2 and port = '8443'")
check "the rule is active" "$(q "select status || '|' || ifnull(error_code, '-') from firewall_rules where id = $RULE")" "active|-"
check "one order and one receipt for $OP:ensure-0" "$(orders_for "$OP"):$(receipts_for "$OP")" 1:1
ORDER=$(jq -s -c --arg op "$OP:ensure-0" '[.[] | select(.subject == "orbit.node.2.orders" and .body.payload.operation == $op)][0]' "$E/tap.jsonl")
RECEIPT=$(jq -s -c --arg op "$OP:ensure-0" '[.[] | select(.subject == "orbit.receipts.2" and .body.line.operation == $op)][0]' "$E/tap.jsonl")
check "the order: the signed ufw.ensure_rule for Node 2" "$(jq -c '.body.payload | [.action, .node, .target, .input]' <<<"$ORDER")" \
    '["ufw.ensure_rule","2","2",{"action":"allow","port":"8443","protocol":"tcp","source":"10.231.0.1","comment":"orbit web","ensure":"present","retain":false}]'
check "its message id is its nonce" "$(jq -r '.msg_id == .body.payload.nonce' <<<"$ORDER")" true
check "the receipt: applied, one change" "$(jq -c '.body.line | [.status, .changes, .repeat, .action, .target]' <<<"$RECEIPT")" '["applied",1,false,"ufw.ensure_rule","2"]'
check "the receipt's message id is the order's nonce (32 hex)" "$(jq -r .msg_id <<<"$RECEIPT" | grep -xE '[0-9a-f]{32}')" "$(jq -r .body.payload.nonce <<<"$ORDER")"
check "the order expires 8 s after it was signed, within the executor's 10 s" "$(jq -r '(.body.payload.expires_ms - .at_ms) | (. > 7000 and . <= 8000)' <<<"$ORDER")" true
snapshot after-success
check "ufw now holds the rule, commented" "$(grep -c '8443/tcp *ALLOW IN *10.231.0.1 *# orbit web' "$E/ufw-after-success.txt")" 1
check "port 8443 now answers the harness" "$(reach 8443)" 200
diff "$E/ufw-before.txt" "$E/ufw-after-success.txt" >"$E/ufw-diff-success.txt"

echo "== same-key retry (HTTP, then MCP, key k-success): the first Operation, nothing new"
BEFORE=$(counts)
R=$(post k-success '{"port":"8443","protocol":"tcp","source":"10.231.0.1","label":"web"}')
check "HTTP retry: 202 with the same Operation, now succeeded" "$(status_of "$R") $(body_of "$R" | jq -r '"\(.data.id) \(.data.status)"')" "202 $OP succeeded"
M_OUT=$(mcp '{"node":2,"Idempotency-Key":"k-success","port":"8443","protocol":"tcp","source":"10.231.0.1","label":"web"}')
check "MCP retry: the same Operation" "$(cut -d' ' -f1 <<<"$M_OUT") $(cut -d' ' -f2- <<<"$M_OUT" | jq -r .data.id)" "false $OP"
sleep 1
check "no new Operation, rule, step or order" "$(counts)" "$BEFORE"
check "still one order for $OP" "$(orders_for "$OP")" 1
R=$(post k-success '{"port":"8443","protocol":"tcp","source":"10.231.0.2","label":"web"}')
check "the same key with another input: 409 operation.idempotency_conflict" "$(status_of "$R") $(body_of "$R" | jq -r .error.code)" "409 operation.idempotency_conflict"
check "still nothing new" "$(counts)" "$BEFORE"

echo "== repeat with a fresh key (MCP, key k-repeat): a new Operation, zero changes"
M_OUT=$(mcp '{"node":2,"Idempotency-Key":"k-repeat","port":"8443","protocol":"tcp","source":"10.231.0.1","label":"web"}')
OP2=$(cut -d' ' -f2- <<<"$M_OUT" | jq -r .data.id)
check "MCP: a new queued Operation" "$(cut -d' ' -f1 <<<"$M_OUT") $([[ $OP2 != "$OP" ]] && echo new) $(cut -d' ' -f2- <<<"$M_OUT" | jq -r .data.status)" "false new queued"
wait_terminal "$OP2"; sleep 0.3
S=$(show "$OP2"); echo "$S" | jq . >"$E/operation-$OP2.json"
check "succeeded with skipped firewall.rule_exists" "$(echo "$S" | jq -c '[.data.status, .data.result]')" '["succeeded",{"backend":"active","skipped":"firewall.rule_exists"}]'
check "the same rule row, active" "$(q "select count(*) || ':' || max(id) || ':' || max(status) from firewall_rules where node_id = 2 and port = '8443'")" "1:$RULE:active"
check "one order, one receipt: applied with zero changes" "$(orders_for "$OP2"):$(receipts_for "$OP2"):$(jq -s -c --arg op "$OP2:ensure-0" '[.[] | select(.subject == "orbit.receipts.2" and .body.line.operation == $op)][0].body.line | [.status, .changes]' "$E/tap.jsonl")" '1:1:["applied",0]'
snapshot after-repeat
check "ufw unchanged by the repeat" "$(diff -q "$E/iptables-after-success.txt" "$E/iptables-after-repeat.txt" >/dev/null && diff -q "$E/ufw-after-success.txt" "$E/ufw-after-repeat.txt" >/dev/null && echo same)" same

echo "== protected access: already open, no rule, no order"
BEFORE_ORDERS=$(jq -s '[.[] | select(.subject == "orbit.node.2.orders")] | length' "$E/tap.jsonl")
R=$(post "" '{"port":"22"}')
P1=$(body_of "$R" | jq -r .data.id)
check "HTTP 22 from any: 202, succeeded, skipped" "$(status_of "$R") $(body_of "$R" | jq -c '[.data.status, .data.result, .data.sequence]')" '202 ["succeeded",{"backend":"active","skipped":"firewall.rule_exists"},2]'
M_OUT=$(mcp '{"node":2,"Idempotency-Key":"k-ssh","port":"2222","protocol":"tcp"}')
P2=$(cut -d' ' -f2- <<<"$M_OUT" | jq -r .data.id)
check "MCP 2222/tcp (the Node's public SSH port): succeeded, skipped" "$(cut -d' ' -f2- <<<"$M_OUT" | jq -c '[.data.status, .data.result.skipped]')" '["succeeded","firewall.rule_exists"]'
M_OUT=$(mcp '{"node":2,"Idempotency-Key":"k-ssh","port":"2222","protocol":"tcp"}')
check "its same-key retry replays it" "$(cut -d' ' -f2- <<<"$M_OUT" | jq -r .data.id | grep -xE '[0-9]+')" "$P2"
sleep 1
check "no rule, no step, no order for either" "$(q "select count(*) from firewall_rules where port in ('22', '2222')"):$(q "select count(*) from operation_engine_steps where operation_id in ($P1, $P2)"):$(( $(jq -s '[.[] | select(.subject == "orbit.node.2.orders")] | length' "$E/tap.jsonl") - BEFORE_ORDERS ))" 0:0:0
check "their lock was released" "$(q "select count(*) from operations where id in ($P1, $P2) and lock_key is null")" 2

echo "== rejected admission: nothing recorded, nothing sent"
BEFORE=$(counts)
code() { echo "$(status_of "$1") $(body_of "$1" | jq -r .error.code)"; }
check "validation (port 70000, protocol any)" "$(code "$(post "" '{"port":"70000","protocol":"any"}')")" "422 validation.failed"
check "validation details" "$(body_of "$(post "" '{"port":"70000","protocol":"any"}')" | jq -c .error.details)" '{"protocol":["The selected protocol is invalid."],"port":["The port must be from 1 to 65535 or an ordered bounded range."]}'
check "a malformed Idempotency-Key" "$(code "$(post 'bad key!' '{"port":"8443"}')")" "422 validation.failed"
check "not a Linux Node" "$(code "$(post "" '{"port":"8443"}' 127.0.0.1 3)")" "422 firewall.platform_unsupported"
check "no access to Node 2" "$(code "$(post "" '{"port":"8443"}' 127.0.0.2)")" "403 node_access.required"
check "conflicts with the deny on 9000/tcp" "$(code "$(post "" '{"port":"9000","protocol":"tcp"}')")" "409 firewall.rule_conflict"
check "overlaps 8443/tcp from 10.231.0.1" "$(code "$(post "" '{"port":"8443","source":"10.231.0.1"}')")" "409 firewall.rule_overlap"
check "Node 5's firewall is busy" "$(code "$(post "" '{"port":"8443"}' 127.0.0.1 5)")" "409 operation.target_busy"
check "MCP: the same refusal as an error result" "$(mcp '{"node":2,"port":"9000","protocol":"tcp"}' | cut -d' ' -f1) $(mcp '{"node":2,"port":"9000","protocol":"tcp"}' | cut -d' ' -f2- | jq -c '[.status, .error.code]')" 'true [409,"firewall.rule_conflict"]'
sleep 1
check "nothing recorded or sent" "$(counts)" "$BEFORE"

echo "== executor offline, then restored: the deadline resends a fresh order"
EPID=$(cat "$E/target/executor.pid")
[[ $(tr '\0' ' ' </proc/"$EPID"/cmdline) == "/usr/local/bin/orbit-agent execute serve " ]] || { echo "ABORT: $EPID is not the target's executor"; exit 2; }
kill -TERM "$EPID"; for _ in $(seq 1 50); do kill -0 "$EPID" 2>/dev/null || break; sleep 0.1; done
check "the executor is offline" "$(kill -0 "$EPID" 2>/dev/null && echo running || echo stopped)" stopped
R=$(post k-offline '{"port":"9100","protocol":"tcp","source":"10.231.0.1"}')
OP4=$(body_of "$R" | jq -r .data.id)
check "202 queued while the executor is offline" "$(status_of "$R") $(body_of "$R" | jq -r .data.status)" "202 queued"
for _ in $(seq 1 200); do [[ $(deadlines_for "$OP4") -gt 0 && $(orders_for "$OP4") -ge 2 ]] && break; sleep 0.1; done
check "no receipt while offline; the deadline came and a second order went out" "$(receipts_for "$OP4"):$(deadlines_for "$OP4"):$(orders_for "$OP4")" 0:1:2
ORDERS4=$(jq -s -c --arg op "$OP4:ensure-0" '[.[] | select(.subject == "orbit.node.2.orders" and .body.payload.operation == $op)]' "$E/tap.jsonl")
DEADLINE_AT=$(jq -s --argjson op "$OP4" '[.[] | select(.via == "jetstream" and .subject == "orbit.engine.deadline" and .body.operation == $op)][0].at_ms' "$E/tap.jsonl")
check "the second order: a new nonce, sent at the deadline, about 10 s after the first" \
    "$(jq -r --argjson d "$DEADLINE_AT" '(.[0].msg_id != .[1].msg_id) and (.[1].at_ms >= $d - 500) and (.[1].at_ms - .[0].at_ms >= 9500)' <<<"$ORDERS4")" true
check "the first order had expired by then" "$(jq -r '.[0].body.payload.expires_ms < .[1].at_ms' <<<"$ORDERS4")" true
check "the Operation is still running at sends 2" "$(show "$OP4" | jq -r .data.status):$(q "select sends from operation_engine_steps where operation_id = $OP4")" running:2
in_target chroot "$M" /usr/local/bin/orbit-agent execute serve 2>>"$E/target/executor.log" &
wait_terminal "$OP4"; sleep 0.5
S=$(show "$OP4"); echo "$S" | jq . >"$E/operation-$OP4.json"
check "restored: the Operation succeeded and the rule is active" "$(echo "$S" | jq -c '[.data.status, .data.result]'):$(q "select status from firewall_rules where node_id = 2 and port = '9100'")" '["succeeded",{"backend":"active"}]:active'
NONCE1=$(jq -r '.[0].msg_id' <<<"$ORDERS4"); NONCE2=$(jq -r '.[1].msg_id' <<<"$ORDERS4")
check "the expired first order was refused before it ran" "$(jq -s -c --arg op "$OP4:ensure-0" '[.[] | select(.subject == "orbit.receipts.2" and .body.line.operation == $op and .body.line.status == "refused")] | map(.body.line.reason) | unique' "$E/tap.jsonl")" '["expired"]'
check "the deadline's order was valid and applied" "$(jq -s -c --arg n "$NONCE2" '[.[] | select(.subject == "orbit.receipts.2" and .msg_id == $n)] | map(.body.line | [.status, .action])' "$E/tap.jsonl")" '[["applied","ufw.ensure_rule"]]'
check "exactly one receipt made the change" "$(jq -s --arg op "$OP4:ensure-0" '[.[] | select(.subject == "orbit.receipts.2" and .body.line.operation == $op and .body.line.status == "applied" and .body.line.repeat == false and .body.line.changes == 1)] | length' "$E/tap.jsonl")" 1
snapshot after-offline
check "ufw holds 9100/tcp from 10.231.0.1" "$(grep -c '9100/tcp *ALLOW IN *10.231.0.1' "$E/ufw-after-offline.txt")" 1

echo "== failure receipt: the target's ufw is inactive"
in_target chroot "$M" ufw disable >"$E/ufw-disable.log" 2>&1
snapshot before-failure
R=$(post k-fail '{"port":"9443","protocol":"tcp"}')
OP3=$(body_of "$R" | jq -r .data.id)
check "202 queued" "$(status_of "$R") $(body_of "$R" | jq -r .data.status)" "202 queued"
wait_terminal "$OP3"; sleep 0.3
S=$(show "$OP3"); echo "$S" | jq . >"$E/operation-$OP3.json"
check "operation:show: failed at ensure-0 with the executor's code" "$(echo "$S" | jq -c '[.data.status, .data.error_code, .data.failed_step, .data.result, [.data.steps[] | .status]]')" '["failed","firewall.backend_inactive","ensure-0",{"error_code":"firewall.backend_inactive"},["failed"]]'
check "the rule failed with the same code" "$(q "select status || '|' || failed_step || '|' || error_code from firewall_rules where node_id = 2 and port = '9443'")" "failed|ensure-0|firewall.backend_inactive"
check "one order, one receipt: failed firewall.backend_inactive" "$(orders_for "$OP3"):$(receipts_for "$OP3"):$(jq -s -c --arg op "$OP3:ensure-0" '[.[] | select(.subject == "orbit.receipts.2" and .body.line.operation == $op)][0].body.line | [.status, .code]' "$E/tap.jsonl")" '1:1:["failed","firewall.backend_inactive"]'
snapshot after-failure
check "the failed order changed nothing" "$(diff -q "$E/iptables-before-failure.txt" "$E/iptables-after-failure.txt" >/dev/null && echo same)" same
check "the lock is free again" "$(q "select count(*) from operations where lock_key = 'node_firewall:2'")" 0

echo "== the run's deadline: a JetStream message schedule, delivered after the run ended, sends nothing"
for _ in $(seq 1 150); do [[ $(deadlines_for "$OP") -gt 0 ]] && break; sleep 0.1; done
check "the deadline for $OP:ensure-0: scheduled (core), appended to ENGINE (JetStream), consumed by the engine" \
    "$(jq -s -c --argjson op "$OP" '[.[] | select(.via == "core" and (.subject | startswith("orbit.engine.schedule.\($op).ensure-0.")))] | length' "$E/tap.jsonl"):$(deadlines_for "$OP"):$(grep -cE "subject=orbit.engine.deadline operation=$OP$" "$E/engine.log")" 1:1:1
check "a plain Core NATS subscriber does not see the scheduler's append" "$(jq -s --argjson op "$OP" '[.[] | select(.via == "core" and .subject == "orbit.engine.deadline" and .body.operation == $op)] | length' "$E/tap.jsonl")" 0
check "the deadline after the run ended sent nothing: still one order for $OP" "$(orders_for "$OP")" 1

echo "== correlation: order, receipt, rule and Operation per run"
for op in "$OP" "$OP2" "$OP4" "$OP3"; do
    jq -s -c --arg op "$op:ensure-0" '{order: ([.[] | select(.subject == "orbit.node.2.orders" and .body.payload.operation == $op)][0] | {nonce: .msg_id, operation: .body.payload.operation, expires_ms: .body.payload.expires_ms, input: .body.payload.input}),
        receipt: ([.[] | select(.subject == "orbit.receipts.2" and .body.line.operation == $op)][0] | {msg_id, line: .body.line})}' "$E/tap.jsonl"
    as_agent sqlite3 -json "$DB_DATABASE" "select o.id, o.status, o.error_code, o.failed_step, o.result, o.idempotency_key, r.id as rule_id, r.port, r.protocol, r.source, r.status as rule_status, r.error_code as rule_error from operations o left join firewall_rules r on r.id = json_extract(o.input, '$.rule_id') where o.id = $op" | jq -c '.[0]'
done | tee "$E/correlation.jsonl" | sed 's/^/  /'
for f in before after-success after-failure; do echo "  ufw ($f):"; grep -E '^\[|Status' "$E/ufw-$f.txt" | sed 's/^/    /'; done

check "every receipt decoded as the shared Receipt: none terminated as malformed" "$(cat "$E"/engine*.log | grep -c 'message terminated')" 0
check "receipts on the bus = receipts the engine consumed" "$(jq -s '[.[] | select(.subject == "orbit.receipts.2")] | length' "$E/tap.jsonl")" "$(grep -c 'receipt subject="orbit.receipts.2"' "$E/engine.log")"

echo "== durable start and recovery"
in_target chroot "$M" ufw --force enable >>"$E/ufw-disable.log" 2>&1
stored_starts() { jq -s --argjson op "$1" '[.[] | select(.via == "jetstream" and .subject == "orbit.engine.start" and .body.operation == $op)] | length' "$E/tap.jsonl"; }
step_of() { q "select status || ':' || sends || ':' || late from operation_engine_steps where operation_id = $1"; }
run_of() { q "select status || ':' || ifnull(json_extract(state, '\$.swamp_run_id'), '-') from operations where id = $1"; }
id_for_key() { q "select id from operations where idempotency_key = '$1'"; }
ufw_has() { ufw_state | grep -c "^\[.*$1/tcp *ALLOW IN *10.231.0.1"; }
done_case() { # key port → Operation id, after its run ended
    local id; id=$(id_for_key "$1"); wait_terminal "$id"; sleep 0.3; echo "$id"
}

echo "-- D1 lost start event; two reconcilers at once republish it, two engines at once take it"
stop "$ENGINE"
stop "$SERVE"; start_serve start-publish-lost
R=$(post k-d1 '{"port":"9201","protocol":"tcp","source":"10.231.0.1"}')
D1=$(body_of "$R" | jq -r .data.id)
check "202 queued with the run and step committed" "$(status_of "$R"):$(body_of "$R" | jq -r .data.status):$(run_of "$D1"):$(step_of "$D1")" "202:queued:queued:engine-$D1:pending:0:0"
sleep 3.5
check "no start event was stored" "$(stored_starts "$D1")" 0
# Two one-shot reconcilers read the stalled run, then wait at a rendezvous; two engines (their own reconcilers held off) start
# and subscribe; then both reconcilers publish at once, and the one stored event reaches both engines at once.
BAR=$E/barrier; mkdir -p "$BAR"; chmod 0777 "$BAR"
RECONCILERS=()
for i in 1 2; do
    setpriv --reuid="$AGENT_UID" --regid="$AGENT_GID" --init-groups env RUST_LOG=info SPIKE_RECONCILE_BARRIER="$BAR" \
        "$B" engine:reconcile >"$E/reconcile-$i.log" 2>&1 &
    RECONCILERS+=($!)
done
for _ in $(seq 1 100); do [[ $(ls "$BAR" | grep -c '^ready-') -ge 2 ]] && break; sleep 0.1; done
check "both reconcilers read the run as stalled before either published" "$(ls "$BAR" | grep -c '^ready-')" 2
start_engine "$E/engine.log" "" 600000; ENGINE=$STARTED
start_engine "$E/engine2.log" "" 600000; ENGINE2=$STARTED
touch "$BAR/go"
for pid in "${RECONCILERS[@]}"; do
    for _ in $(seq 1 100); do kill -0 "$pid" 2>/dev/null || break; sleep 0.1; done
    kill -0 "$pid" 2>/dev/null && { echo "ABORT: reconciler $pid did not end"; exit 2; }
    wait "$pid"
done
D1=$(done_case k-d1)
check "both reconcilers republished start-$D1" "$(grep -l "reconcile: stalled run operation=$D1 " "$E"/reconcile-[12].log | wc -l)" 2
check "JetStream stored it once; both engines took it" "$(stored_starts "$D1"):$(grep -l "engine event subject=orbit.engine.start operation=$D1\$" "$E/engine.log" "$E/engine2.log" | wc -l)" 1:2
check "one transition won: succeeded, one order at sends 1, the rule in ufw" "$(show "$D1" | jq -r .data.status):$(orders_for "$D1"):$(q "select sends from operation_engine_steps where operation_id = $D1"):$(ufw_has 9201)" "succeeded:1:1:1"
stop "$ENGINE2"; stop "$ENGINE"; start_engine "$E/engine.log"; ENGINE=$STARTED

echo "-- D2 ambiguous acknowledgment: stored once, replays deduplicated or harmless"
stop "$SERVE"; start_serve start-ack-lost
R=$(post k-d2 '{"port":"9202","protocol":"tcp","source":"10.231.0.1"}')
D2=$(body_of "$R" | jq -r .data.id)
check "202 although the acknowledgment was lost" "$(status_of "$R")" 202
D2=$(done_case k-d2)
check "succeeded on the stored event: one stored start, one order" "$(show "$D2" | jq -r .data.status):$(stored_starts "$D2"):$(orders_for "$D2")" "succeeded:1:1"
printf '{"operation":%s}' "$D2" | as_agent "$B" bus:publish orbit.engine.start "start-$D2" >>"$E/publish.log" 2>&1
printf '{"operation":%s}' "$D2" | as_agent "$B" bus:publish orbit.engine.start "start-$D2-after-window" >>"$E/publish.log" 2>&1
sleep 1.5
check "a replay with the same id is not stored again; one with a new id is, and changes nothing" "$(stored_starts "$D2"):$(orders_for "$D2"):$(step_of "$D2"):$(show "$D2" | jq -r .data.sequence)" "2:1:done:1:0:4"

echo "-- D3 crash after the admission commit, before the start event"
stop "$SERVE"; start_serve crash-after-admission-commit
R=$(post k-d3 '{"port":"9203","protocol":"tcp","source":"10.231.0.1"}')
sleep 0.3
D3=$(id_for_key k-d3)
check "the caller got no answer and the Gateway died; the run is committed" "$(status_of "$R"):$(alive "$SERVE"):$(run_of "$D3"):$(step_of "$D3")" "000:dead:queued:engine-$D3:pending:0:0"
start_serve
D3=$(done_case k-d3)
R=$(post k-d3 '{"port":"9203","protocol":"tcp","source":"10.231.0.1"}')
check "recovered: succeeded, one order; the caller's retry replays the same Operation" "$(show "$D3" | jq -r .data.status):$(orders_for "$D3"):$(ufw_has 9203):$(status_of "$R"):$(body_of "$R" | jq -r .data.id)" "succeeded:1:1:202:$D3"

echo "-- D4 crash after the start event, before the 202"
stop "$SERVE"; start_serve crash-after-start-publish
R=$(post k-d4 '{"port":"9204","protocol":"tcp","source":"10.231.0.1"}')
D4=$(id_for_key k-d4)
check "the caller got no answer and the Gateway died" "$(status_of "$R"):$(alive "$SERVE")" "000:dead"
start_serve
D4=$(done_case k-d4)
R=$(post k-d4 '{"port":"9204","protocol":"tcp","source":"10.231.0.1"}')
check "the run went on: succeeded, one stored start, one order; the retry replays it" "$(show "$D4" | jq -r .data.status):$(stored_starts "$D4"):$(orders_for "$D4"):$(status_of "$R"):$(body_of "$R" | jq -r .data.id)" "succeeded:1:1:202:$D4"

echo "-- D5 engine crash after the step was marked sent, before its deadline and order"
stop "$ENGINE"
start_engine "$E/engine.log" crash-after-send-commit; ENGINE=$STARTED
R=$(post k-d5 '{"port":"9205","protocol":"tcp","source":"10.231.0.1"}')
D5=$(body_of "$R" | jq -r .data.id)
for _ in $(seq 1 50); do [[ $(alive "$ENGINE") == dead ]] && break; sleep 0.1; done
check "the engine died with the step sent and nothing published" "$(alive "$ENGINE"):$(step_of "$D5"):$(orders_for "$D5")" "dead:sent:1:0:0"
start_engine "$E/engine.log"; ENGINE=$STARTED
D5=$(done_case k-d5)
check "the reconciler's nudge resent it after its resend time: succeeded with one order at sends 2" "$(show "$D5" | jq -r .data.status):$(orders_for "$D5"):$(step_of "$D5"):$(ufw_has 9205)" "succeeded:1:done:2:0:1"

echo "-- D6 engine crash after recording the receipt, before acknowledging it"
stop "$ENGINE"
start_engine "$E/engine.log" crash-after-receipt-commit; ENGINE=$STARTED
R=$(post k-d6 '{"port":"9206","protocol":"tcp","source":"10.231.0.1"}')
D6=$(body_of "$R" | jq -r .data.id)
for _ in $(seq 1 100); do [[ $(alive "$ENGINE") == dead ]] && break; sleep 0.1; done
check "the engine died with the step done and the run open" "$(alive "$ENGINE"):$(step_of "$D6"):$(show "$D6" | jq -r .data.status)" "dead:done:1:0:running"
start_engine "$E/engine.log"; ENGINE=$STARTED
D6=$(done_case k-d6)
check "the reconciler ended it: succeeded, the rule active" "$(show "$D6" | jq -r .data.status):$(q "select status from firewall_rules where port = '9206'"):$(ufw_has 9206)" "succeeded:active:1"
for _ in $(seq 1 450); do [[ $(step_of "$D6") == done:1:1 ]] && break; sleep 0.1; done
check "the unacknowledged receipt came back after ack_wait and counted as late only" "$(step_of "$D6"):$(show "$D6" | jq -r '"\(.data.status):\(.data.sequence)"')" "done:1:1:succeeded:4"

echo "-- D7 a duplicate receipt, replayed with a new message id"
BEFORE_D1="$(show "$D1" | jq -c '[.data.status, .data.sequence, .data.result]'):$(q "select status from firewall_rules where port = '9201'")"
LATE=$(q "select late from operation_engine_steps where operation_id = $D1")
jq -s -c --arg op "$D1:ensure-0" '[.[] | select(.subject == "orbit.receipts.2" and .body.line.operation == $op and .body.line.status == "applied")][0].body' "$E/tap.jsonl" \
    | as_agent "$B" bus:publish orbit.receipts.2 "dup-$D1" >>"$E/publish.log" 2>&1
for _ in $(seq 1 50); do [[ $(step_of "$D1") == "done:1:$((LATE + 1))" ]] && break; sleep 0.1; done
check "counted late; the Operation and rule unchanged" "$(step_of "$D1"):$(show "$D1" | jq -c '[.data.status, .data.sequence, .data.result]'):$(q "select status from firewall_rules where port = '9201'")" "done:1:$((LATE + 1)):$BEFORE_D1"

echo "-- every recovered run: one order each, despite two engines and the restarts"
for id in "$D1" "$D2" "$D3" "$D4" "$D5" "$D6"; do echo -n "$(orders_for "$id")"; done > "$E/d-orders.txt"
check "orders per run D1..D6" "$(cat "$E/d-orders.txt")" 111111
check "no receipt terminated as malformed in any engine" "$(cat "$E"/engine*.log | grep -c 'message terminated')" 0

echo "== the executor's view"
grep -E "ufw.ensure_rule|refused" "$E/target/executor.log" | sed 's/^/  executor: /' | head -5
echo "== firewall.allow round trip: $FAILS failed check(s)"
exit $((FAILS > 0))
