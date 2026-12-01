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
as_agent env RUST_LOG=info "$B" engine:consume >"$E/engine.log" 2>&1 &
as_agent "$B" bus:tap >"$E/tap.jsonl" 2>"$E/tap.err" &
for _ in $(seq 1 100); do grep -q "engine:consume ready" "$E/engine.log" 2>/dev/null && break; sleep 0.1; done
as_agent env RUST_LOG=info "$B" serve >"$E/serve.log" 2>&1 &
for _ in $(seq 1 100); do (exec 3<>/dev/tcp/127.0.0.1/18431) 2>/dev/null && break; sleep 0.1; done
for _ in $(seq 1 150); do grep -q "nats bus waits for consumer node-2" "$E/target/executor.log" 2>/dev/null && break; sleep 0.1; done
check "the executor joined the private bus and reported" "$(grep -c 'nats bus waits for consumer node-2' "$E/target/executor.log")" 1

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

check "every receipt decoded as the shared Receipt: none terminated as malformed" "$(grep -c 'message terminated' "$E/engine.log")" 0
check "receipts on the bus = receipts the engine consumed" "$(jq -s '[.[] | select(.subject == "orbit.receipts.2")] | length' "$E/tap.jsonl")" "$(grep -c 'receipt subject="orbit.receipts.2"' "$E/engine.log")"

echo "== the executor's view"
grep -E "ufw.ensure_rule|refused" "$E/target/executor.log" | sed 's/^/  executor: /' | head -5
echo "== firewall.allow round trip: $FAILS failed check(s)"
exit $((FAILS > 0))
