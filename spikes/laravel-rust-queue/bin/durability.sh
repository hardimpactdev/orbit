#!/usr/bin/env bash
# Retry and restart behaviour of the laravel-rust native queue for the overdue alert. Observed values are printed
# beside each expectation; exits non-zero on a failed assertion. Takes about 2 minutes (the framework's lease is 60 s).
PORT=16394 HOOK_PORT=18220 RUN_NAME=native-dur
. "$(dirname "$0")/common.sh"
export SPIKE_NATIVE_DB=$ROOT/native.sqlite
sqlite3 "$SPIKE_NATIVE_DB" "create table rust_failed_jobs (id integer primary key autoincrement not null, job_id varchar(36) not null unique,
  connection varchar not null, queue varchar not null, payload text not null, error text not null, failed_at datetime not null);
  create index rust_failed_jobs_cqf on rust_failed_jobs (connection, queue, failed_at);"
nf() { sqlite3 "$SPIKE_NATIVE_DB" "$1"; }
work_bg() { "$B" queue:work "$@" >>"$ROOT/work.log" 2>&1 & WP=$!; }

echo "== 1. SIGKILL mid-webhook, then a restart after the 60 s lease lapses"
hook --delay 4
php "$BASE/php/harness.php" native-dispatch 1 >/dev/null
work_bg; sleep 1.5; kill -9 "$WP"; wait "$WP" 2>/dev/null
check "reserved after SIGKILL" "$(r zcard "$Q:reserved")" 1
check "attempts after SIGKILL" "$(r hvals "$Q:attempts")" 1
check "activity after SIGKILL" "$(q "select group_concat(status) from activity_log")" running
sleep 3; kill "$H"; wait "$H" 2>/dev/null; hook       # the slow receiver finishes its one delivery, then a fast one
echo "  waiting out the lease..."; sleep 58
timeout 60 "$B" queue:work --stop-when-empty >"$ROOT/work-1b.log" 2>&1; check "restart worker exit" $? 0
check "queue after restart" "$(r llen "$Q")/$(r zcard "$Q:reserved")/$(r hlen "$Q:payloads")" 0/0/0
check "rust_failed_jobs rows" "$(nf "select count(*) from rust_failed_jobs")" 1
echo "  failed error: $(nf "select substr(error,1,140) from rust_failed_jobs")"
check "webhook deliveries (no second run)" "$(lines "$ROOT/hook.log")" 1

echo "== 2. the framework's queue:retry re-queues it; the worker completes it"
"$B" queue:retry all >"$ROOT/retry.log" 2>&1; check "queue:retry exit" $? 0
check "rust_failed_jobs after retry" "$(nf "select count(*) from rust_failed_jobs")" 0
check "queued after retry" "$(r llen "$Q")" 1
timeout 30 "$B" queue:work --stop-when-empty >"$ROOT/work-2.log" 2>&1
check "webhook deliveries" "$(lines "$ROOT/hook.log")" 2
check "activity statuses" "$(q "select group_concat(status) from activity_log order by id")" running,succeeded

echo "== 3. SIGTERM mid-job: the job in hand finishes and is acked, the next one stays waiting"
kill "$H"; wait "$H" 2>/dev/null; : >"$ROOT/hook.log"; q "delete from activity_log"; hook --delay 2
php "$BASE/php/harness.php" native-dispatch 2 >/dev/null
work_bg; sleep 0.8; kill -TERM "$WP"; wait "$WP"; check "worker exit after SIGTERM" $? 0
check "reserved" "$(r zcard "$Q:reserved")" 0
check "waiting" "$(r llen "$Q")" 1
check "activity" "$(q "select group_concat(status) from activity_log")" succeeded
r del "$Q" "$Q:notify" "$Q:payloads" "$Q:attempts" >/dev/null

echo "== 4. Valkey SIGKILL and AOF restart with 5 waiting; broker stopped under a blocked worker; dispatch while down"
kill "$H"; wait "$H" 2>/dev/null; : >"$ROOT/hook.log"; q "delete from activity_log"; : >"$SPIKE_PRODUCER_LOG"; hook
php "$BASE/php/harness.php" native-dispatch 5 >/dev/null
sleep 1.5
kill -9 "$VK"; wait "$VK" 2>/dev/null; start_valkey
check "jobs after broker SIGKILL" "$(r llen "$Q")/$(r hlen "$Q:payloads")" 5/5
work_bg --concurrency 2; sleep 2
kill "$VK"; wait "$VK" 2>/dev/null
php "$BASE/php/harness.php" native-dispatch 1 >"$ROOT/dispatch-down.log" 2>&1; rc=$?
check "PHP after-commit dispatch while down fails" "$([[ $rc -ne 0 ]] && echo yes)" yes
check "producer exit while down" "$(tail -1 "$SPIKE_PRODUCER_LOG" | jq -r .exit)" 1
sleep 3; start_valkey; sleep 2
php "$BASE/php/harness.php" native-dispatch 3 >/dev/null; sleep 4
kill -0 "$WP" 2>/dev/null; check "worker still running after broker restart" $? 0
kill -TERM "$WP"; wait "$WP"
echo "  worker log while down: $(grep -m1 -iE 'redis|connect|refused|error' "$ROOT/work.log" | cut -c1-150)"
check "activity succeeded" "$(q "select count(*) from activity_log where status='succeeded'")" 8
check "webhook deliveries" "$(lines "$ROOT/hook.log")" 8
check "duplicate request_ids" "$(jq -r .request_id "$ROOT/hook.log" | sort | uniq -d | wc -l)" 0
check "signatures verified" "$(jq -r .sig_ok "$ROOT/hook.log" | sort -u)" true

echo "== result: $FAILS failed assertion(s)"
exit $((FAILS > 0))
