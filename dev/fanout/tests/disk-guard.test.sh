#!/usr/bin/env bash
# Tests for disk/tmpfs checks in fanout-guard.sh, stale target pruning in fanout-prune.sh, tmpfs target refusal
# in dev/cargo.sh with and without build slots, and its reclaim of workspace build caches below the disk floor.
#   bash dev/fanout/tests/disk-guard.test.sh
set -uo pipefail
HERE=$(cd "$(dirname "$0")/.." && pwd)
REPO=$(cd "$HERE/../.." && pwd)
fail=0
check() { if [ "$2" = "$3" ]; then echo "ok   $1"; else echo "FAIL $1: got '$2', want '$3'"; fail=1; fi; }
tmp=$(mktemp -d); trap 'rm -rf "$tmp"' EXIT

# --- 1. fanout-guard.sh disk & /tmp tmpfs checks ---
fake_proc="$tmp/proc"
fake_home="$tmp/home"
mkdir -p "$fake_proc" "$fake_home"
cat >"$fake_proc/meminfo" <<'EOF'
MemTotal:       64000000 kB
MemAvailable:   40000000 kB
SwapTotal:       8000000 kB
SwapFree:        7500000 kB
EOF
echo "1.00 1.20 1.10 1/100 1234" >"$fake_proc/loadavg"
echo "tmpfs /tmp tmpfs rw,nosuid,nodev 0 0" >"$fake_proc/mounts"

run_guard() {
  env HOME="$fake_home" MIGRATION_GUARD_LOCAL=1 MIGRATION_GUARD_PROC="$fake_proc" MIGRATION_GUARD_CORES=12 "$@" \
    bash "$HERE/fanout-guard.sh" shark 2>&1
}

out=$(run_guard MIGRATION_GUARD_DISK_AVAIL_GB=200 MIGRATION_GUARD_TMP_PCT=5); rc=$?
check "guard passes with healthy disk & /tmp" "$rc" 0
check "guard reports free disk in facts" "$(grep -c 'disk 200.0G free (floor 40G)' <<<"$out")" 1
check "guard reports /tmp pct in facts" "$(grep -c '/tmp 5% (limit 60%)' <<<"$out")" 1

out=$(run_guard MIGRATION_GUARD_DISK_AVAIL_GB=15 MIGRATION_GUARD_TMP_PCT=5); rc=$?
check "guard pauses when free disk below 40G floor" "$rc" 1
check "guard states disk floor reason" "$(grep -c 'free disk 15.0G below the 40G floor' <<<"$out")" 1

out=$(run_guard MIGRATION_GUARD_DISK_AVAIL_GB=200 MIGRATION_GUARD_TMP_PCT=75); rc=$?
check "guard pauses when /tmp tmpfs exceeds 60%" "$rc" 1
check "guard states /tmp tmpfs reason" "$(grep -c '/tmp tmpfs 75% full (limit 60%)' <<<"$out")" 1

out=$(run_guard MIGRATION_GUARD_DISK_AVAIL_GB=15 MIGRATION_GUARD_DISK_FLOOR_GB=0 MIGRATION_GUARD_TMP_PCT=75 MIGRATION_GUARD_TMP_MAX_PCT=0); rc=$?
check "guard allows disabling disk and tmp checks with 0" "$rc" 0

# --- 2. fanout-prune.sh safety, age, and LRU pruning ---
p_root="$tmp/prune"
mkdir -p "$p_root/cargo-target/old-branch/debug" \
         "$p_root/cargo-target/fresh-branch/debug" \
         "$p_root/cargo-target/lru-old/debug" \
         "$p_root/cargo-target/lru-newer/debug" \
         "$p_root/orbit-builds/bin" \
         "$p_root/orbit-builds/stale-task/target/debug" \
         "$p_root/orbit-builds/recent-task/target/debug" \
         "$p_root/tmp/dead-s6-target/debug" \
         "$p_root/tmp/not-cargo-target"

dd if=/dev/zero of="$p_root/cargo-target/old-branch/debug/a" bs=1024 count=64 2>/dev/null
dd if=/dev/zero of="$p_root/cargo-target/fresh-branch/debug/a" bs=1024 count=64 2>/dev/null
dd if=/dev/zero of="$p_root/cargo-target/lru-old/debug/a" bs=1024 count=2048 2>/dev/null
dd if=/dev/zero of="$p_root/cargo-target/lru-newer/debug/a" bs=1024 count=2048 2>/dev/null
dd if=/dev/zero of="$p_root/orbit-builds/stale-task/target/debug/a" bs=1024 count=64 2>/dev/null
dd if=/dev/zero of="$p_root/tmp/dead-s6-target/debug/a" bs=1024 count=64 2>/dev/null
touch "$p_root/orbit-builds/bin/nats-server"
touch "$p_root/tmp/not-cargo-target/keep.txt"

python3 - "$p_root" <<'PY'
import os, sys, time
root = sys.argv[1]
now = time.time()
def set_age(path, hours):
    t = now - hours * 3600
    for dp, dns, fns in os.walk(path):
        os.utime(dp, (t, t))
        for fn in fns:
            os.utime(os.path.join(dp, fn), (t, t))
    os.utime(path, (t, t))

set_age(os.path.join(root, "cargo-target/old-branch"), 10)
set_age(os.path.join(root, "cargo-target/fresh-branch"), 0.1)
set_age(os.path.join(root, "cargo-target/lru-old"), 3)
set_age(os.path.join(root, "cargo-target/lru-newer"), 2)
set_age(os.path.join(root, "orbit-builds/bin"), 100)
set_age(os.path.join(root, "orbit-builds/stale-task"), 30)
set_age(os.path.join(root, "orbit-builds/recent-task"), 0.1)
set_age(os.path.join(root, "tmp/dead-s6-target"), 2)
set_age(os.path.join(root, "tmp/not-cargo-target"), 48)
PY

# Budget 0.0025G (~2.6MB) forces lru-old (2MB) eviction while keeping lru-newer (2MB) + fresh-branch (64KB)
env MIG_CARGO_TARGET_ROOT="$p_root/cargo-target" \
    MIG_BUILDS_ROOT="$p_root/orbit-builds" \
    MIG_TMP_ROOT="$p_root/tmp" \
    MIG_PRUNE_LOCK="$p_root/prune.lock" \
    MIG_PRUNE_EMERGENCY_FREE_GB=0 \
    bash "$HERE/fanout-prune.sh" --max-age-hours 6 --sync-age-hours 24 --min-age-min 30 --max-target-gb 0.0025 >/dev/null

check "prune removed old-branch target (>6h)" "$( [ -e "$p_root/cargo-target/old-branch" ] && echo exists || echo gone )" gone
check "prune kept fresh-branch target (<30m)" "$( [ -d "$p_root/cargo-target/fresh-branch" ] && echo kept || echo gone )" kept
check "prune evicted lru-old over budget" "$( [ -e "$p_root/cargo-target/lru-old" ] && echo exists || echo gone )" gone
check "prune kept lru-newer within budget" "$( [ -d "$p_root/cargo-target/lru-newer" ] && echo kept || echo gone )" kept
check "prune preserved orbit-builds/bin" "$( [ -f "$p_root/orbit-builds/bin/nats-server" ] && echo kept || echo gone )" kept
check "prune removed stale-task mirror (>24h)" "$( [ -e "$p_root/orbit-builds/stale-task" ] && echo exists || echo gone )" gone
check "prune kept recent-task mirror (<30m)" "$( [ -d "$p_root/orbit-builds/recent-task/target" ] && echo kept || echo gone )" kept
check "prune removed /tmp cargo target" "$( [ -e "$p_root/tmp/dead-s6-target" ] && echo exists || echo gone )" gone
check "prune ignored non-cargo /tmp/*-target" "$( [ -f "$p_root/tmp/not-cargo-target/keep.txt" ] && echo kept || echo gone )" kept

# --- 3. dev/cargo.sh refuses tmpfs /tmp target dir ---
out=$(env MIG_PROC_MOUNTS="$fake_proc/mounts" CARGO_TARGET_DIR="/tmp/bad-target" bash "$REPO/dev/cargo.sh" --version 2>&1); rc=$?
check "dev/cargo.sh refuses CARGO_TARGET_DIR on tmpfs /tmp" "$rc" 2
check "dev/cargo.sh explains tmpfs refusal" "$(grep -c 'RAM-backed tmpfs' <<<"$out")" 1

out=$(env MIG_PROC_MOUNTS="$fake_proc/mounts" bash "$REPO/dev/cargo.sh" check --target-dir=/tmp/bad-target 2>&1); rc=$?
check "dev/cargo.sh refuses --target-dir=/tmp on tmpfs" "$rc" 2

# --- 4. without build slots (no flock), dev/cargo.sh still refuses tmpfs /tmp before running plain cargo ---
noslot_bin="$tmp/noslot-bin"
mkdir -p "$noslot_bin"
for tool in awk dirname getent id uname; do
  tool_path=$(command -v "$tool") && ln -s "$tool_path" "$noslot_bin/$tool"
done
printf '#!/bin/sh\nprintf "%%s|" "$#" "$@"\nexit 7\n' >"$noslot_bin/cargo"
chmod +x "$noslot_bin/cargo"
echo "/dev/sda1 /tmp ext4 rw 0 0" >"$tmp/disk-mounts"
bash_bin=$(command -v bash)
run_noslot() { env PATH="$noslot_bin" MIG_PROC_MOUNTS="$1" "$bash_bin" "$REPO/dev/cargo.sh" "${@:2}"; }

out=$(run_noslot "$fake_proc/mounts" build --target-dir /tmp/bad-target 2>&1); rc=$?
check "dev/cargo.sh without flock refuses --target-dir on tmpfs /tmp" "$rc" 2
check "dev/cargo.sh without flock skips cargo after the tmpfs refusal" "$(grep -c 'no build slots' <<<"$out")" 0

out=$(run_noslot "$tmp/disk-mounts" build --target-dir /tmp/ok "a b" "" 2>/dev/null); rc=$?
check "dev/cargo.sh without flock runs plain cargo off tmpfs" "$out" "5|build|--target-dir|/tmp/ok|a b||"
check "dev/cargo.sh without flock keeps cargo's exit status" "$rc" 7

out=$(run_noslot "$fake_proc/mounts" 2>/dev/null); rc=$?
check "dev/cargo.sh without flock passes zero arguments" "$out" "0|"
check "dev/cargo.sh without flock keeps the zero-argument exit status" "$rc" 7

# --- 5. a --target-dir after `--` belongs to the program cargo runs, so dev/cargo.sh passes it through ---
out=$(run_noslot "$fake_proc/mounts" run -- --target-dir /tmp/output --target-dir=/tmp/output "" 2>/dev/null); rc=$?
check "dev/cargo.sh ignores --target-dir after --" "$out" "6|run|--|--target-dir|/tmp/output|--target-dir=/tmp/output||"
check "dev/cargo.sh keeps cargo's exit status after --" "$rc" 7

out=$(run_noslot "$fake_proc/mounts" run --target-dir /tmp/output -- --target-dir /tmp/output 2>&1); rc=$?
check "dev/cargo.sh refuses --target-dir on tmpfs before --" "$rc" 2

out=$(run_noslot "$fake_proc/mounts" run --target-dir=/tmp/output -- x 2>&1); rc=$?
check "dev/cargo.sh refuses --target-dir= on tmpfs before --" "$rc" 2

out=$(run_noslot "$fake_proc/mounts" run --target-dir -- --target-dir=/tmp/output 2>/dev/null); rc=$?
check "dev/cargo.sh stops at -- even right after --target-dir" "$out" "4|run|--target-dir|--|--target-dir=/tmp/output|"
check "dev/cargo.sh keeps cargo's exit status at --target-dir --" "$rc" 7

# --- 6. below the disk floor, dev/cargo.sh reclaims the repository's disposable build caches ---
# A floor no disk meets keeps every run below it, so each run prunes what it may and still exits 11.
ws_n=0
make_ws() {
  ws_n=$((ws_n + 1))
  ws="$tmp/ws-$ws_n"
  mkdir -p "$ws/crates/app/src" "$ws/conn/apps/server" "$ws/contracts"
  git -C "$ws" init -q
  printf 'target/\n' >"$ws/.gitignore"
  printf 'target/\n' >"$ws/conn/.gitignore"
  printf '**/target\n' >"$ws/conn/apps/server/.gitignore"
  printf '/target\n' >"$ws/contracts/.gitignore"
  echo 'pub fn f() {}' >"$ws/crates/app/src/lib.rs"
  echo notes >"$ws/notes.txt"
  for d in target/gateway-negative target/conn-gateway-api target/conn-root target/release target/debug/deps \
           target/debug/incremental conn/apps/server/target/release conn/apps/server/target/debug/incremental \
           conn/apps/server/target/debug/deps contracts/target/debug/incremental; do
    mkdir -p "$ws/$d"
    echo x >"$ws/$d/artifact"
  done
  git -C "$ws" add .gitignore conn contracts crates
}
exists() { [ -e "$ws/$1" ] || [ -L "$ws/$1" ] && echo kept || echo gone; }
run_reclaim() {
  # Runs in a tracked crate folder of the fake checkout; extra env assignments come first, then cargo's arguments.
  local -a envs=()
  while [ $# -gt 0 ] && [[ "$1" == *=* ]]; do envs+=("$1"); shift; done
  (cd "${RUN_DIR:-$ws/crates/app}" && env MIG_CARGO_WORKSPACE_ROOT="$ws" MIG_CARGO_MIN_DISK_GB=999999 \
    MIG_SLOT_DIR="$tmp/slots" MIG_PROC_MOUNTS="$tmp/disk-mounts" ${envs[@]+"${envs[@]}"} bash "$REPO/dev/cargo.sh" "$@" 2>&1)
}

make_ws
out=$(run_reclaim build); rc=$?
check "reclaim still refuses when the floor stays unmet" "$rc" 11
check "reclaim keeps the refusal message" "$(grep -c 'refusing build' <<<"$out")" 1
check "reclaim names what it pruned" \
  "$(grep -c 'pruned disposable build caches in .*target/gateway-negative, target/conn-gateway-api, target/conn-root, target/release' <<<"$out")" 1
for d in target/gateway-negative target/conn-gateway-api target/conn-root target/release target/debug/incremental \
         conn/apps/server/target/release conn/apps/server/target/debug/incremental contracts/target/debug/incremental; do
  check "reclaim pruned $d" "$(exists "$d")" gone
done
for d in target/debug/deps/artifact conn/apps/server/target/debug/deps/artifact crates/app/src/lib.rs notes.txt .gitignore; do
  check "reclaim kept $d" "$(exists "$d")" kept
done

# Release builds keep release/ (`--` ends cargo's own arguments); a named target folder is kept whole.
for args in "build --release" "build -r" "build --profile release" "build --profile=release-lto" "bench" \
            "+nightly bench" "-v bench" "-vv --locked --offline bench" "--color always bench" \
            "--config build.jobs=1 -Z unstable-options bench" "test --profile bench" "test --profile=bench"; do
  make_ws
  # shellcheck disable=SC2086
  run_reclaim $args >/dev/null
  check "reclaim keeps target/release for '$args'" "$(exists target/release)" kept
  check "reclaim keeps conn server release/ for '$args'" "$(exists conn/apps/server/target/release)" kept
  check "reclaim still prunes incremental for '$args'" "$(exists target/debug/incremental)" gone
done
make_ws
run_reclaim run -- --release >/dev/null
check "reclaim ignores --release after --" "$(exists target/release)" gone
for args in "test -p bench" "test --bench bench" "+nightly test bench" "test --profile dev"; do
  make_ws
  # shellcheck disable=SC2086
  run_reclaim $args >/dev/null
  check "reclaim prunes target/release for '$args'" "$(exists target/release)" gone
done

make_ws
run_reclaim "CARGO_TARGET_DIR=$ws/target/gateway-negative" build >/dev/null
check "reclaim keeps CARGO_TARGET_DIR" "$(exists target/gateway-negative/artifact)" kept
check "reclaim prunes beside CARGO_TARGET_DIR" "$(exists target/conn-root)" gone
make_ws
run_reclaim build --target-dir "$ws/target/conn-root" >/dev/null
check "reclaim keeps --target-dir" "$(exists target/conn-root/artifact)" kept
check "reclaim prunes beside --target-dir" "$(exists target/conn-gateway-api)" gone
make_ws
run_reclaim build "--target-dir=$ws/target" >/dev/null
check "reclaim keeps everything inside --target-dir=" "$(exists target/release)$(exists target/debug/incremental)" keptkept
check "reclaim prunes other workspaces beside --target-dir=" "$(exists conn/apps/server/target/release)" gone

make_ws
out=$(run_reclaim MIG_CARGO_WORKSPACE_PRUNE=0 build); rc=$?
check "MIG_CARGO_WORKSPACE_PRUNE=0 still refuses" "$rc" 11
check "MIG_CARGO_WORKSPACE_PRUNE=0 prunes nothing" "$(exists target/gateway-negative)$(exists target/debug/incremental)" keptkept
check "MIG_CARGO_WORKSPACE_PRUNE=0 prints no prune line" "$(grep -c 'pruned disposable' <<<"$out")" 0

# Safety: the working folder, a live process's folder, symlinks and tracked files are never pruned.
make_ws
RUN_DIR="$ws/target/debug/incremental" run_reclaim build >/dev/null
check "reclaim keeps the folder it runs in" "$(exists target/debug/incremental/artifact)" kept
make_ws
(cd "$ws/target/conn-root" && exec sleep 30) &
sleeper=$!
run_reclaim build >/dev/null
kill "$sleeper" 2>/dev/null; wait "$sleeper" 2>/dev/null
check "reclaim keeps a folder a live process uses" "$(exists target/conn-root/artifact)" kept
check "reclaim prunes beside a live folder" "$(exists target/gateway-negative)" gone
make_ws
mkdir -p "$tmp/outside-$ws_n"
echo keep >"$tmp/outside-$ws_n/artifact"
rm -rf "$ws/target/gateway-negative"
ln -s "$tmp/outside-$ws_n" "$ws/target/gateway-negative"
git -C "$ws" add -f target/release/artifact
run_reclaim build >/dev/null
check "reclaim keeps a symlinked cache" "$(exists target/gateway-negative)" kept
check "reclaim never follows a symlink" "$( [ -f "$tmp/outside-$ws_n/artifact" ] && echo kept || echo gone )" kept
check "reclaim keeps a folder with a tracked file" "$(exists target/release/artifact)" kept
check "reclaim prunes the next candidate" "$(exists target/conn-root)" gone
make_ws
git -C "$ws" rm -q --cached .gitignore
printf '' >"$ws/.gitignore"
run_reclaim build >/dev/null
check "reclaim keeps a folder git does not ignore" "$(exists target/gateway-negative)" kept

# A build in the checkout holds its lock shared while cargo runs: pruning skips the checkout instead of racing it.
ws_lock_of() { printf '%s/slots/workspace-%s.lock' "$tmp" "$(printf '%s' "$(cd "$1" && pwd -P)" | sha256sum | cut -c1-64)"; }
make_ws
ws_lock=$(ws_lock_of "$ws")
mkdir -p "$tmp/slots"
(exec 9>>"$ws_lock" && flock -s 9 && exec sleep 30) &
holder=$!
for _ in $(seq 50); do [ -e "$ws_lock" ] && ! flock -n -x "$ws_lock" true && break; sleep 0.1; done
out=$(run_reclaim build); rc=$?
kill "$holder" 2>/dev/null; wait "$holder" 2>/dev/null
check "reclaim under a held checkout lock still refuses" "$rc" 11
check "reclaim under a held checkout lock prunes nothing" \
  "$(exists target/gateway-negative)$(exists target/release)$(exists target/debug/incremental)" keptkeptkept
check "reclaim names the busy checkout" "$(grep -c 'another build in .* is running; not pruning' <<<"$out")" 1
run_reclaim build >/dev/null
check "reclaim prunes once the checkout lock is free" "$(exists target/gateway-negative)" gone
check "the checkout lock stays outside the checkout" "$(git -C "$ws" status --porcelain --ignored | grep -c lock)" 0

# The build holds that lock shared while cargo runs, and cargo does not inherit it (a daemon it starts must not keep
# it). Without getent, the real home's cargo stays off PATH, so the stand-in cargo runs.
make_ws
ws_lock=$(ws_lock_of "$ws")
lock_bin="$tmp/lock-bin"
mkdir -p "$lock_bin" "$tmp/lock-home"
printf '#!/bin/sh\nexit 2\n' >"$lock_bin/getent"
printf '#!/bin/sh\nif flock -n -x "%s" true; then echo unlocked; else echo locked; fi\nls -l /proc/$$/fd | grep -c "workspace-.*[.]lock"\n' \
  "$ws_lock" >"$lock_bin/cargo"
chmod +x "$lock_bin/getent" "$lock_bin/cargo"
out=$(cd "$ws/crates/app" && env PATH="$lock_bin:$PATH" HOME="$tmp/lock-home" MIG_REAL_HOME="$tmp/lock-home" \
  MIG_CARGO_WORKSPACE_ROOT="$ws" MIG_CARGO_MIN_DISK_GB=1 MIG_SLOT_DIR="$tmp/slots" RUSTC_WRAPPER=none \
  bash "$REPO/dev/cargo.sh" build 2>/dev/null)
check "cargo runs under the shared checkout lock without inheriting it" "$(tr '\n' ' ' <<<"$out")" "locked 0 "
check "the checkout lock is free after the build" "$(flock -n -x "$ws_lock" true && echo free || echo held)" free

# At or above the floor, nothing is pruned.
make_ws
run_reclaim MIG_CARGO_MIN_DISK_GB=1 --version >/dev/null 2>&1
check "reclaim does nothing above the floor" "$(exists target/gateway-negative)$(exists target/debug/incremental)" keptkept

exit "$fail"
