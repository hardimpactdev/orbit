#!/bin/sh
# Proves the TypeScript bridge contract matches docs/openapi.json, offline.
#
#   contracts/typescript/check.sh      # needs node 24 and `bun install --frozen-lockfile` here once
#
# 1. The export on disk is the export of docs/openapi.json (bytes), and it exposes
#    exactly operation-show: the document's other operations that publish
#    `"x-orbit-http-only": false` (instance-wake, a write, and conn-me) stay out through the
#    allowlist, not through that flag.
# 2. tsc: the derived types accept the document's examples and reject the shapes tests/types.ts
#    marks with @ts-expect-error, including calling the denied held session.
# 3. node --test: calls go through the bridge's /api/send to https://gateway.orbit; the shared
#    contracts/conn-session.json Operation answers decode; denied and unknown operations never
#    send; incompatible answers are refused without echoing them.
# 4. Negative, in temp copies (never in the checkout):
#    a. nothing pins the whole document: an unrelated edit (a new path, another operation's
#       summary) passes --check, and an edit to operation-show (its summary, or its answer's
#       schema) fails it;
#    b. retyping Operation.created_at to an integer, re-exported, fails tsc exactly on the two
#       document examples in tests/types.ts (the shared conn.session_hold answers);
#    c. an access_token in the Operation schema makes operation-show ineligible: the export refuses;
#    d. a document without operation-show fails the export;
#    e. operation-show without `"x-orbit-http-only": false` (absent, true, or not a boolean) fails
#       the export;
#    f. an export.mjs that lists conn-environment-session as eligible fails the export;
#    g. an export.mjs that lists instance-wake as eligible fails the export on its method. The
#       document publishes that write with `"x-orbit-http-only": false`, so only the GET rule
#       refuses it.
set -eu

here=$(cd "$(dirname "$0")" && pwd)
doc="$here/../../docs/openapi.json"
tsc="$here/node_modules/.bin/tsc"
[ -x "$tsc" ] || { echo "check: run 'bun install --frozen-lockfile' in contracts/typescript first" >&2; exit 1; }
work=$(mktemp -d "${TMPDIR:-/tmp}/ts-bridge-contract.XXXXXX")
trap 'rm -rf "$work"' EXIT
say() { printf '== %s\n' "$*"; }
fail() { printf 'check: %s\n' "$*" >&2; exit 1; }

say "1. export is current"
node "$here/export.mjs" --check ||
  fail "the export is stale. From the repository root run dev/regenerate-gateway-api-pins.sh, or here: bun install --frozen-lockfile, then node export.mjs (AGENTS.orbit.md#gateway-api-pins)"
# Exposure: what the export lets a panel name, against what the document marks callable.
node "$here/tests/exposure.mjs" "$doc" || fail "the export exposes more than operation-show"

say "2. type check"
"$tsc" -p "$here"
echo "   ok"

say "3. runtime"
node --test "$here/tests/bridge.test.mjs" >"$work/test.log" 2>&1 || { cat "$work/test.log"; fail "runtime tests failed"; }
grep -E '^ℹ (pass|fail) ' "$work/test.log" | sed 's/^/   /'

# copy <name>: the package without node_modules (linked) and a mutable copy of the document.
copy() {
  mkdir -p "$work/$1"
  (cd "$here" && tar --exclude=node_modules -cf - .) | (cd "$work/$1" && tar -xf -)
  ln -s "$here/node_modules" "$work/$1/node_modules"
  cp "$doc" "$work/$1/openapi.json"
}
edit() { # edit <copy> <python body using `doc`>
  python3 -I -c "
import json, sys
path = sys.argv[1]
doc = json.load(open(path))
$2
open(path, 'w').write(json.dumps(doc, indent=2, ensure_ascii=True) + '\n')
" "$work/$1/openapi.json"
}
exporter() { node "$work/$1/export.mjs" --document "$work/$1/openapi.json" --out "$work/$1/gateway-bridge.export.ts" "$@"; }

say "4a. an unrelated edit passes --check; an edit to operation-show fails it"
# The checked-in export is the baseline: each case edits a fresh copy of the document only.
for case in 'a new path:doc["paths"]["/api/v1/unrelated-probe"] = {"get": {"operationId": "unrelated-probe", "responses": {"204": {"description": "No content."}}}}' \
            'another operation:doc["paths"]["/api/v1/instances/{instance}/wake"]["post"]["summary"] = "An unrelated summary."'; do
  copy a
  edit a "${case#*:}"
  cmp -s "$doc" "$work/a/openapi.json" && fail "4a (${case%%:*}) left the document unchanged"
  exporter a --check >"$work/a.log" 2>&1 || { cat "$work/a.log"; fail "4a: an unrelated edit (${case%%:*}) failed --check"; }
  echo "   passed (${case%%:*}): $(cat "$work/a.log")"
  rm -rf "$work/a"
done
show='doc["paths"]["/api/v1/operations/{id}"]["get"]'
for case in 'summary:'"$show"'["summary"] = "A changed summary."' \
            'answer schema:doc["components"]["schemas"]["Operation"]["properties"]["created_at"] = {"type": "integer"}'; do
  copy a
  edit a "${case#*:}"
  if exporter a --check >"$work/a.log" 2>&1; then fail "4a: an edit to operation-show (${case%%:*}) passed --check"; fi
  grep -q "is not the export of .*: an exported operation or a component it references changed" "$work/a.log" ||
    { cat "$work/a.log"; fail "4a (${case%%:*}) failed for another reason"; }
  echo "   refused (${case%%:*}): $(cat "$work/a.log")"
  rm -rf "$work/a"
done

say "4b. a retyped field fails type checking on the document's examples"
copy b
edit b 'doc["components"]["schemas"]["Operation"]["properties"]["created_at"] = {"type": "integer"}'
exporter b >/dev/null
if (cd "$work/b" && "$tsc" -p .) >"$work/b.log" 2>&1; then fail "a retyped schema type checked"; fi
lines=$(grep 'error TS' "$work/b.log" | sed -n 's/^\([^(]*\)(\([0-9]*\),[0-9]*): error TS1360: .*/\1:\2/p' | sort -u | tr '\n' ' ')
expected="tests/types.ts:$(grep -n 'conn_session_hold_succeeded.value satisfies' "$here/tests/types.ts" | cut -d: -f1) tests/types.ts:$(grep -n 'conn_session_hold_failed.value satisfies' "$here/tests/types.ts" | cut -d: -f1) "
[ "$lines" = "$expected" ] && [ "$(grep -c 'error TS' "$work/b.log")" = 2 ] ||
  { cat "$work/b.log"; fail "4b expected exactly [${expected% }] to fail, got [${lines% }]"; }
echo "   tsc refused exactly: ${lines% }"
grep -m1 -A1 'error TS' "$work/b.log" | sed 's/^/     /'

say "4c. a secret-shaped field makes operation-show ineligible"
copy c
edit c 'doc["components"]["schemas"]["Operation"]["properties"]["access_token"] = {"type": "string"}'
if exporter c >"$work/c.log" 2>&1; then fail "an operation with access_token was exported"; fi
grep -q "operation-show is not eligible for the scoped bridge: answer carries access_token" "$work/c.log" ||
  { cat "$work/c.log"; fail "4c failed for another reason"; }
echo "   refused: $(cat "$work/c.log")"

say "4d. a document without operation-show fails the export"
copy d
edit d 'del doc["paths"]["/api/v1/operations/{id}"]'
if exporter d >"$work/d.log" 2>&1; then fail "a document without operation-show exported"; fi
grep -q "does not serve operation-show" "$work/d.log" || { cat "$work/d.log"; fail "4d failed for another reason"; }
echo "   refused: $(cat "$work/d.log")"

say "4e. operation-show must publish x-orbit-http-only false"
show='doc["paths"]["/api/v1/operations/{id}"]["get"]'
for case in 'absent:del '"$show"'["x-orbit-http-only"]' \
            'marked:'"$show"'["x-orbit-http-only"] = True' \
            'not a boolean:'"$show"'["x-orbit-http-only"] = "false"'; do
  want=${case%%:*}
  copy e
  edit e "${case#*:}"
  if exporter e >"$work/e.log" 2>&1; then fail "operation-show exported with x-orbit-http-only $want"; fi
  grep -q "operation-show is not eligible for the scoped bridge: .*x-orbit-http-only.*" "$work/e.log" &&
    grep -q "$want" "$work/e.log" || { cat "$work/e.log"; fail "4e ($want) failed for another reason"; }
  echo "   refused: $(cat "$work/e.log")"
  rm -rf "$work/e"
done

say "4f. listing the held session as eligible fails the export"
copy f
sed 's/^const ELIGIBLE = \["operation-show"\];$/const ELIGIBLE = ["operation-show", "conn-environment-session"];/' \
  "$here/export.mjs" >"$work/f/export.mjs"
grep -q '"conn-environment-session"\];$' "$work/f/export.mjs" || fail "4f could not list the session as eligible"
if exporter f >"$work/f.log" 2>&1; then fail "conn-environment-session was exported as eligible"; fi
grep -q "conn-environment-session is not eligible for the scoped bridge: marked x-orbit-http-only" "$work/f.log" ||
  { cat "$work/f.log"; fail "4f failed for another reason"; }
echo "   refused: $(cat "$work/f.log")"

say "4g. listing the wake, a write, as eligible fails the export"
copy g
python3 -I -c '
import json, sys
op = json.load(open(sys.argv[1]))["paths"]["/api/v1/instances/{instance}/wake"]["post"]
assert op["operationId"] == "instance-wake" and op["x-orbit-http-only"] is False, op.get("x-orbit-http-only")
' "$work/g/openapi.json" || fail "4g: the document no longer publishes POST instance-wake with x-orbit-http-only false"
sed 's/^const ELIGIBLE = \["operation-show"\];$/const ELIGIBLE = ["operation-show", "instance-wake"];/' \
  "$here/export.mjs" >"$work/g/export.mjs"
grep -q '"instance-wake"\];$' "$work/g/export.mjs" || fail "4g could not list the wake as eligible"
if exporter g >"$work/g.log" 2>&1; then fail "instance-wake was exported as eligible"; fi
grep -qx "export: instance-wake is POST; the pilot exports reads only" "$work/g.log" ||
  { cat "$work/g.log"; fail "4g failed for another reason"; }
echo "   refused (published x-orbit-http-only false): $(cat "$work/g.log")"

say "typescript bridge contract checks passed"
