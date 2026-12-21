#!/bin/sh
# Proves that a change to a Rust wire type or definition reaches docs/openapi.json through the
# exporter, or stops it for the intended reason. Each case edits a temp copy of the contracts
# workspace and the document; the checkout is never written. Offline.
#
#   contracts/gateway-openapi/check-shape.sh      # Beast/Shark: through dev/cargo.sh
#   CHECK_SHAPE_CARGO=cargo contracts/gateway-openapi/check-shape.sh
#
# 1. Retyping HeldSession.expires_at (Option<String> -> Option<i64>) fails --check on exactly
#    ConnHeldSession's expires_at type; --write then changes only that value, to
#    ["integer", "null"], and a second --write leaves the bytes as they are.
# 2. A new OperationRecord field fails --check on exactly its property and Operation's required
#    list, the shared component every Operation answer in the document names.
# 3. Removing operation:show from OPERATIONS stops the exporter (exit 2): the document still
#    holds the derived operation, which no definition owns any more.
# 4. Retyping conn:me's BoundProfile.settings_version (i64 -> String) fails --check on exactly
#    ConnMe's settings_version type; the hand-written PUT /conn/me/profile answer stays as it is.
# 5. Retyping the kernel security flag (orbit-hub-operations) changes only the derived component
#    shared by Node and NodeMaintenanceReceipt. Neither hand-written parent changes.
#
# When the build or run itself cannot happen (dev/cargo.sh refuses, a timeout, a missing command, a kill from
# outside), the script stops with that exit status instead of failing a case: monorepo/check.py reports it as a
# setup failure, not a failed proof.
set -eu

here=$(cd "$(dirname "$0")" && pwd)
contracts=$(cd "$here/.." && pwd)
repo=$(cd "$contracts/.." && pwd)
if [ -n "${CHECK_SHAPE_CARGO:-}" ]; then
  cargo=$CHECK_SHAPE_CARGO
elif [ -x "$repo/dev/cargo.sh" ] && [ -z "${CI:-}" ]; then
  cargo="$repo/dev/cargo.sh"
else
  cargo=cargo
fi
# Build next to the checkout's target, so dependencies are not built again.
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$contracts/target/check-shape}"
export CARGO_NET_OFFLINE=true
work=$(mktemp -d "${TMPDIR:-/tmp}/gateway-openapi-shape.XXXXXX")
trap 'rm -rf "$work"' EXIT
say() { printf '== %s\n' "$*"; }
fail() { printf 'check-shape: %s\n' "$*" >&2; exit 1; }

# copy <case>: the contracts workspace (no target) and docs/openapi.json, as the checkout has them.
copy() {
  mkdir -p "$work/$1/contracts" "$work/$1/docs"
  (cd "$contracts" && tar --exclude=./target --exclude=./typescript --exclude='./__pycache__' -cf - .) |
    (cd "$work/$1/contracts" && tar -xf -)
  cp "$repo/docs/openapi.json" "$work/$1/docs/openapi.json"
  # Cargo keeps a workspace member's dep-info relative to the workspace, and tar keeps mtimes:
  # without this, one case could run the binary another case built.
  find "$work/$1/contracts" -name '*.rs' -exec touch {} +
}
# export <case> <args>: run the copy's exporter on the copy's document. The exporter's own statuses (0, 1 for drift,
# 2 for a refused document) are returned; a setup status (setup_exit) stops the script with it.
export_() {
  export_status=0
  (cd "$work/$1/contracts" && $cargo run --locked -q -p orbit-gateway-openapi -- \
    --base "$work/$1/docs/openapi.json" --fixtures "$work/$1/contracts" "$2") \
    >"$work/$1.out" 2>&1 || export_status=$?
  if setup_exit "$export_status" "$work/$1.out"; then
    cat "$work/$1.out" >&2
    printf 'check-shape: case %s could not build or run the exporter (exit %s): a setup failure, not a proof\n' \
      "$1" "$export_status" >&2
    exit "$export_status"
  fi
  return "$export_status"
}
# setup_exit <status> <output>: 11 (dev/cargo.sh: disk below its floor), 124 (timeout), 126 and 127 (cannot execute,
# not found), 129, 130, 137 and 143 (SIGHUP, SIGINT, SIGKILL, SIGTERM from outside). The exporter also exits 2 for a
# refused document (case 3), so 2 counts only when dev/cargo.sh itself refused before cargo ran.
setup_exit() {
  case "$1" in
    11 | 124 | 126 | 127 | 129 | 130 | 137 | 143) return 0 ;;
    2)
      case "$cargo" in
        dev/cargo.sh | */dev/cargo.sh) grep -q '^dev/cargo.sh: refusing' "$2" ;;
        *) return 1 ;;
      esac
      ;;
    *) return 1 ;;
  esac
}
# edit <file> <python body using `s`>
edit() {
  python3 -I -c "
import sys
path = sys.argv[1]
s = open(path).read()
before = s
$2
assert s != before, 'edit did not apply'
open(path, 'w').write(s)
" "$1"
}
drift() { grep '^  [-+~]/' "$work/$1.out" | sed 's/^  //' || true; }

say "0. the checkout's document is current"
copy 0
export_ 0 --check || { cat "$work/0.out"; fail "docs/openapi.json is not the exporter's output"; }
echo "   ok"

say "1. a retyped wire field changes exactly its schema"
copy 1
edit "$work/1/contracts/gateway-operations/src/wire.rs" \
  's = s.replace("pub expires_at: Option<String>,", "pub expires_at: Option<i64>,", 1)'
if export_ 1 --check; then fail "a retyped expires_at passed --check"; fi
got=$(drift 1)
want="~/components/schemas/ConnHeldSession/properties/expires_at/type/0"
[ "$got" = "$want" ] || { cat "$work/1.out"; fail "1 expected drift [$want], got [$got]"; }
echo "   --check refused: $got"
export_ 1 --write || { cat "$work/1.out"; fail "--write failed"; }
cp "$work/1/docs/openapi.json" "$work/1.first"
export_ 1 --write || { cat "$work/1.out"; fail "second --write failed"; }
cmp -s "$work/1.first" "$work/1/docs/openapi.json" || fail "a second --write changed the bytes"
export_ 1 --check || { cat "$work/1.out"; fail "the written document is not current"; }
python3 -I -c '
import json, sys
a, b = (json.load(open(p)) for p in sys.argv[1:3])
t = b["components"]["schemas"]["ConnHeldSession"]["properties"]["expires_at"]["type"]
assert t == ["integer", "null"], t
b["components"]["schemas"]["ConnHeldSession"]["properties"]["expires_at"]["type"] = ["string", "null"]
assert a == b, "--write changed more than expires_at"
' "$repo/docs/openapi.json" "$work/1/docs/openapi.json" || fail "1: the write is not exactly the retype"
echo "   --write: expires_at is [\"integer\", \"null\"], nothing else changed, twice the same bytes"

say "2. a new wire field changes the shared Operation component"
copy 2
edit "$work/2/contracts/gateway-operations/src/wire.rs" \
  's = s.replace("    pub created_at: String,\n", "    pub created_at: String,\n    /// Attempts so far.\n    pub attempts: u32,\n", 1)'
if export_ 2 --check; then fail "a new Operation field passed --check"; fi
got=$(drift 2 | tr '\n' ' ')
want="~/components/schemas/Operation/required +/components/schemas/Operation/properties/attempts "
[ "$got" = "$want" ] || { cat "$work/2.out"; fail "2 expected drift [$want], got [$got]"; }
echo "   --check refused: ${got% }"

say "3. a definition removed from Rust leaves no stale operation"
copy 3
edit "$work/3/contracts/gateway-operations/src/lib.rs" \
  's = s.replace("    &operation_show::OPERATION,\n", "", 1)'
status=0
export_ 3 --check || status=$?
[ "$status" = 2 ] || { cat "$work/3.out"; fail "3 expected exit 2, got $status"; }
grep -q 'operations~1{id}/get: carries x-orbit-http-only but no definition owns it' "$work/3.out" ||
  { cat "$work/3.out"; fail "3 failed for another reason"; }
echo "   refused: $(cat "$work/3.out")"

say "4. a retyped conn:me field changes exactly its schema"
copy 4
edit "$work/4/contracts/gateway-operations/src/wire.rs" \
  's = s.replace("    pub settings_version: i64,\n", "    pub settings_version: String,\n", 1)'
if export_ 4 --check; then fail "a retyped settings_version passed --check"; fi
got=$(drift 4)
want="~/components/schemas/ConnMe/properties/profile/properties/settings_version/type"
[ "$got" = "$want" ] || { cat "$work/4.out"; fail "4 expected drift [$want], got [$got]"; }
echo "   --check refused: $got"

say "5. the Node and receipt kernel field has one wire type"
copy 5
edit "$work/5/contracts/hub-operations/src/kernel.rs" \
  's = s.replace("pub security_update_available: Option<bool>,", "pub security_update_available: Option<i64>,", 1)'
if export_ 5 --check; then fail "a retyped security_update_available passed --check"; fi
got=$(drift 5)
want="~/components/schemas/KernelObservation/properties/security_update_available/type/0"
[ "$got" = "$want" ] || { cat "$work/5.out"; fail "5 expected drift [$want], got [$got]"; }
echo "   --check refused: $got"

say "gateway-openapi shape checks passed"
