#!/usr/bin/env bash
# Exercise the Linux wrapper with only the tools named here, independent of the host's linker.
set -euo pipefail
cd "$(dirname "$0")/.."
python3 - <<'PY'
import tomllib
for path in ("Cargo.toml", "contracts/Cargo.toml", "apps/remote-control/Cargo.toml"):
    with open(path, "rb") as manifest:
        dev = tomllib.load(manifest)["profile"]["dev"]
    assert dev["debug"] == "line-tables-only", path
    assert dev["package"]["*"]["debug"] is False, path
with open("Cargo.toml", "rb") as manifest:
    packages = tomllib.load(manifest)["profile"]["dev"]["package"]
for crate in ("libsqlite3-sys", "miniz_oxide", "sha2", "regex-automata", "ed25519-dalek"):
    assert packages[crate]["opt-level"] == 2, crate
PY

sandbox=$(mktemp -d)
trap 'rm -rf "$sandbox"' EXIT
mkdir "$sandbox/bin" "$sandbox/other"
for tool in bash dirname uname flock nproc mkdir date basename sha256sum cut python3; do
  ln -s "$(command -v "$tool")" "$sandbox/bin/$tool"
done
case "$(uname -m)" in
  x86_64) target_var="CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS" ;;
  aarch64 | arm64) target_var="CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS" ;;
  *) target_var="" ;;
esac
cat >"$sandbox/bin/cargo" <<'SH'
#!/bin/bash
set -eu
[[ ${RUSTFLAGS-unset} == "$EXPECTED_RUSTFLAGS" ]]
if [ -n "${TARGET_VAR:-}" ]; then
  [[ ${!TARGET_VAR-unset} == "$EXPECTED_TARGET_RUSTFLAGS" ]]
fi
[[ $CARGO_BUILD_JOBS == 2 && $CARGO_INCREMENTAL == 0 ]]
[[ ${LIBSQLITE3_FLAGS-unset} == "$EXPECTED_SQLITE" ]]
[[ $PWD == "$EXPECTED_CWD" && "$*" == "$EXPECTED_ARGS" ]]
SH
chmod +x "$sandbox/bin/cargo"
wrapper=$PWD/dev/cargo.sh
sqlite_env=(LIBSQLITE3_FLAGS=-DSQLITE_ENABLE_FTS5)
check_flags() {
  env -i PATH="$sandbox/bin:$sandbox/other" HOME="$sandbox" MIG_SLOT_DIR="$sandbox/slots" \
    MIG_TMP_ROOT="$sandbox" MIG_CARGO_MIN_DISK_GB=0 CARGO_BUILD_JOBS=2 RUSTFLAGS="-C target-cpu=native" \
    TARGET_VAR="$target_var" EXPECTED_TARGET_RUSTFLAGS=unset \
    EXPECTED_RUSTFLAGS="-C target-cpu=native$1" EXPECTED_SQLITE="${2:--DSQLITE_ENABLE_FTS5 -DSQLITE_DEFAULT_MEMSTATUS=0}" \
    EXPECTED_CWD="${3:-$PWD}" EXPECTED_ARGS="test${4:+ ${*:4}}" "${sqlite_env[@]}" \
    bash "$wrapper" test "${@:4}"
}
check_target_flags() {
  local extra_env=()
  [ -n "${1:-}" ] && extra_env+=("$1")
  env -i PATH="$sandbox/bin:$sandbox/other" HOME="$sandbox" MIG_SLOT_DIR="$sandbox/slots" \
    MIG_TMP_ROOT="$sandbox" MIG_CARGO_MIN_DISK_GB=0 CARGO_BUILD_JOBS=2 \
    TARGET_VAR="$target_var" EXPECTED_RUSTFLAGS="${2}" EXPECTED_TARGET_RUSTFLAGS="${3}" \
    EXPECTED_SQLITE="${4:--DSQLITE_DEFAULT_MEMSTATUS=0}" \
    EXPECTED_CWD="$PWD" EXPECTED_ARGS="test" "${extra_env[@]}" \
    bash "$wrapper" test
}
check_flags ""
check_flags "" "" "$PWD/contracts" --locked -p orbit-hub-openapi -- --nocapture
check_flags "" "" "$PWD/contracts" --package=orbit-hub-openapi
check_flags "" "" "$PWD" --manifest-path Cargo.toml -p orbit-hub-openapi
check_flags "" "" "$PWD" -p orbit-hub-openapi --manifest-path=contracts/Cargo.toml
check_flags "" "" "$PWD" -p orbit-hub-openapi -p orbit-agent
check_flags "" "" "$PWD" --workspace -p orbit-hub-openapi
check_flags "" "" "$PWD" -- -p orbit-hub-openapi
ln -s cargo "$sandbox/bin/mold"
check_flags ""
ln -s ../bin/mold "$sandbox/other/ld.mold"
check_flags " -C link-arg=-fuse-ld=mold"
ln -s mold "$sandbox/bin/ld.mold"
linker=" -C link-arg=-fuse-ld=mold -C link-arg=-B$sandbox/bin"
check_flags "$linker"
# Explicit global RUSTFLAGS that already sets -fuse-ld= is never double-appended.
env -i PATH="$sandbox/bin:$sandbox/other" HOME="$sandbox" MIG_SLOT_DIR="$sandbox/slots" \
  MIG_TMP_ROOT="$sandbox" MIG_CARGO_MIN_DISK_GB=0 CARGO_BUILD_JOBS=2 \
  RUSTFLAGS="-C link-arg=-fuse-ld=mold -C link-arg=-B/opt/orbit-runtime/bin" \
  TARGET_VAR="$target_var" EXPECTED_TARGET_RUSTFLAGS=unset \
  EXPECTED_RUSTFLAGS="-C link-arg=-fuse-ld=mold -C link-arg=-B/opt/orbit-runtime/bin" \
  EXPECTED_SQLITE="-DSQLITE_DEFAULT_MEMSTATUS=0" \
  EXPECTED_CWD="$PWD" EXPECTED_ARGS="test" \
  bash "$wrapper" test
# Without global RUSTFLAGS, mold is scoped to the native Linux GNU target and stays idempotent.
if [ -n "$target_var" ]; then
  mold_value="-C link-arg=-fuse-ld=mold -C link-arg=-B$sandbox/bin"
  check_target_flags "" unset "$mold_value"
  check_target_flags "$target_var=-C target-cpu=native" unset "-C target-cpu=native $mold_value"
  check_target_flags "$target_var=-C link-arg=-fuse-ld=mold -C link-arg=-B/opt/orbit-runtime/bin" unset \
    "-C link-arg=-fuse-ld=mold -C link-arg=-B/opt/orbit-runtime/bin"
fi
# LIBSQLITE3_FLAGS is also idempotent when already present.
sqlite_env=(LIBSQLITE3_FLAGS="-DSQLITE_DEFAULT_MEMSTATUS=0")
check_flags "$linker" "-DSQLITE_DEFAULT_MEMSTATUS=0"
sqlite_env=()
(cd conn && check_flags "$linker" unset)
(cd conn/apps/server && check_flags "$linker" "-DSQLITE_WITHOUT_ZONEMALLOC -DSQLITE_DEFAULT_MEMSTATUS=0")
sqlite_env=(LIBSQLITE3_FLAGS="-DSQLITE_WITHOUT_ZONEMALLOC -DSQLITE_DEFAULT_MEMSTATUS=0")
(cd conn/apps/server && check_flags "$linker" "-DSQLITE_WITHOUT_ZONEMALLOC -DSQLITE_DEFAULT_MEMSTATUS=0")
echo "Cargo profiles, workspace selection, SQLite flags and all Linux linker cases passed"
