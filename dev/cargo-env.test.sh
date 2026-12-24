#!/usr/bin/env bash
# Exercise the Linux wrapper with only the tools named here, independent of the host's linker.
set -euo pipefail
cd "$(dirname "$0")/.."
python3 - <<'PY'
import tomllib
with open("Cargo.toml", "rb") as manifest:
    packages = tomllib.load(manifest)["profile"]["dev"]["package"]
assert packages["*"]["debug"] is False
for crate in ("libsqlite3-sys", "miniz_oxide", "sha2", "regex-automata", "ed25519-dalek"):
    assert packages[crate]["opt-level"] == 2, crate
PY

sandbox=$(mktemp -d)
trap 'rm -rf "$sandbox"' EXIT
mkdir "$sandbox/bin" "$sandbox/other"
for tool in bash dirname uname flock nproc mkdir date basename sha256sum cut python3; do
  ln -s "$(command -v "$tool")" "$sandbox/bin/$tool"
done
cat >"$sandbox/bin/cargo" <<'SH'
#!/bin/bash
set -eu
[[ $RUSTFLAGS == "$EXPECTED_RUSTFLAGS" ]]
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
    EXPECTED_RUSTFLAGS="-C target-cpu=native$1" EXPECTED_SQLITE="${2:--DSQLITE_ENABLE_FTS5 -DSQLITE_DEFAULT_MEMSTATUS=0}" \
    EXPECTED_CWD="${3:-$PWD}" EXPECTED_ARGS="test${4:+ ${*:4}}" "${sqlite_env[@]}" \
    bash "$wrapper" test "${@:4}"
}
check_flags ""
check_flags "" "" "$PWD/contracts" --locked -p orbit-gateway-openapi -- --nocapture
check_flags "" "" "$PWD/contracts" --package=orbit-gateway-openapi
check_flags "" "" "$PWD" --manifest-path Cargo.toml -p orbit-gateway-openapi
check_flags "" "" "$PWD" -p orbit-gateway-openapi --manifest-path=contracts/Cargo.toml
check_flags "" "" "$PWD" -p orbit-gateway-openapi -p orbit-agent
check_flags "" "" "$PWD" --workspace -p orbit-gateway-openapi
check_flags "" "" "$PWD" -- -p orbit-gateway-openapi
ln -s cargo "$sandbox/bin/mold"
check_flags ""
ln -s ../bin/mold "$sandbox/other/ld.mold"
check_flags " -C link-arg=-fuse-ld=mold"
ln -s mold "$sandbox/bin/ld.mold"
linker=" -C link-arg=-fuse-ld=mold -C link-arg=-B$sandbox/bin"
check_flags "$linker"
sqlite_env=()
(cd conn && check_flags "$linker" unset)
(cd conn/apps/server && check_flags "$linker" "-DSQLITE_WITHOUT_ZONEMALLOC -DSQLITE_DEFAULT_MEMSTATUS=0")
echo "Cargo profiles, workspace selection, SQLite flags and all four Linux linker cases passed"
