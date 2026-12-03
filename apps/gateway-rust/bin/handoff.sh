#!/usr/bin/env bash
# PHP → laravel-rust handoff: the Gateway's DB::afterCommit runs `alert:dispatch` with the alert JSON on stdin, and the
# framework's own `queue:work` delivers it. Exits non-zero on a failed assertion.
PORT=16393 HOOK_PORT=18210 RUN_NAME=handoff
. "$(dirname "$0")/common.sh"
hook

echo "== rollback: no producer call, no queued job, no webhook"
php "$BASE/php/harness.php" native-rollback >/dev/null
check "producer calls" "$(lines "$SPIKE_PRODUCER_LOG")" 0
check "queued jobs" "$(r llen "$Q")" 0
check "payloads" "$(r hlen "$Q:payloads")" 0
timeout 30 "$B" queue:work --stop-when-empty >"$ROOT/work-rollback.log" 2>&1
check "webhook deliveries" "$(lines "$ROOT/hook.log")" 0

echo "== commit: one producer call after commit, one native job, one signed delivery with the same request_id"
php "$BASE/php/harness.php" native-dispatch 1 >/dev/null
check "producer calls" "$(lines "$SPIKE_PRODUCER_LOG")" 1
check "producer exit" "$(jq -r .exit "$SPIKE_PRODUCER_LOG")" 0
check "queued jobs" "$(r llen "$Q")" 1
check "native payload job name" "$(r hvals "$Q:payloads" | jq -r .job)" orbit.operation_overdue_alert
want=$(jq -r .request_id "$SPIKE_PRODUCER_LOG")
check "payload request_id" "$(r hvals "$Q:payloads" | jq -r .data.payload.request_id)" "$want"
timeout 30 "$B" queue:work --stop-when-empty >"$ROOT/work-commit.log" 2>&1; check "worker exit" $? 0
check "webhook deliveries" "$(lines "$ROOT/hook.log")" 1
check "delivered request_id" "$(jq -r .request_id "$ROOT/hook.log")" "$want"
check "signature" "$(jq -r .sig_ok "$ROOT/hook.log")" true
check "queue empty" "$(r llen "$Q")/$(r hlen "$Q:payloads")/$(r zcard "$Q:reserved")" 0/0/0
echo "  producer: $(cat "$SPIKE_PRODUCER_LOG")"
echo "  worker:   $(grep -o 'orbit.operation_overdue_alert .*' "$ROOT/work-commit.log" | tail -1)"

echo "== result: $FAILS failed assertion(s)"
exit $((FAILS > 0))
