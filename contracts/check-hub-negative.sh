#!/usr/bin/env bash
# Negative proofs over the real catalogue and Conn's real callers, in temp copies only.
#
#   contracts/check-hub-negative.sh --routes FILE      # every proof below
#   contracts/check-hub-negative.sh --routes FILE --only-routes
#   contracts/check-hub-negative.sh --skip-routes [--skip-previous]
#   contracts/check-hub-negative.sh --routes FILE --skip-previous
#   contracts/check-hub-negative.sh --list-previous  # the revisions proof o reads (CI fetches them)
#
# FILE is the router catalogue that the Hub test
# `registered_routes_export_with_admission_and_idempotency` exported in the same run
# (`check-hub-api.sh` passes its own; hosted CI keeps it with `--keep-routes`). Nothing here
# edits the checkout, checks out a revision or makes a worktree: every mutation is a file in a
# temp copy, and a previous revision is read with `git archive` into a temp folder.
#
# j. Required field omitted from an independent fixture: the bound `GET /api/v1/conn/me` answer in
#    a copy of contracts/conn-me.json without `profile.updated_at`. conn-hub-api fails exactly
#    the four tests that read it, and conn-orbit's production caller (OrbitProfileClient, through
#    its contract test) fails exactly `me_and_bind_decode_the_shared_conn_me_contract`.
# k. Wrong success status: the running `instance.wake` answer in a copy of
#    contracts/hub-shared-operations/tests/instance-wake.json as 200 instead of 202.
#    conn-hub-api fails exactly `instance_wake_decodes_the_running_operation_and_its_refusals`, and conn-orbit
#    exactly `wake_reads_the_shared_instance_wake_answers`, on its read of the fixture with the
#    definition. OrbitFleetClient::wake_instance itself still takes a 200 (another 2xx is read as
#    before, by design: `wake_posts_once_to_the_instance_and_returns_the_operation_id`), so the
#    definition, not the production fallback, is what refuses it.
# l. A live route removed from a copy of the real exported catalogue (GET /api/v1/conn/me, which
#    conn-orbit calls): the unmodified copy joins, the edited one fails the inventory with exactly
#    one line. Python only.
# m. A new production call: a copy of the caller gate's inputs (contracts/hub-inventory/
#    callers.py's scanned roots) where OrbitFleetClient gains a POST to an unserved
#    /api/v1/instances/{instance}/hibernate. The unmodified copy passes; the edited one fails with
#    exactly that call. Python only.
# n. A production caller after regeneration: the copy's Rust definition renames the held
#    session's `url` on the wire (`server_url`); the copy's exporter writes its document,
#    conn-hub-api is regenerated from it, and conn-orbit's held-session read
#    (OrbitFleetClient through the shared machine), built on that, refuses the Hub's recorded
#    answer in the untouched contracts/conn-session.json: exactly
#    `held_session::tests::pending_accepted_completed_then_ready`. Conn's production callers read
#    these operations with the Rust definitions, never a generated type, and the held-session
#    read is the one with no legacy fallback, so this is the regeneration that reaches them.
# o. A compatible optional addition on an open shape: every object in the conn-me, conn-session
#    and instance-wake answers gains an unknown optional field (ConnMe, ConnHeldSession and
#    Operation are open: no `additionalProperties: false`). The consumers still read them: this
#    tree's conn-orbit, and the previous ones, built from `git archive` with their own document
#    (and the whole-document pin, openapi.source, they still carried; this tree has none):
#    7f3878be (the last supported code before this change: conn-me, wake and the held session)
#    and 662a67c4 (the held session's first Rust definition). Both keep the shared definitions
#    in a folder of another name (this tree: contracts/hub-shared-operations), so their copies hold
#    all of contracts/ and take this tree's answers in that folder. They need those two commits in the clone
#    (hosted CI fetches just them, named by `--list-previous`); `--skip-previous` runs this tree
#    only and says so.
#
# Each of j, k and n: a compile error, any other failing test or a missing diagnostic fails it. l:
# and m: any exit but 1, a traceback, or any other FAIL line fails it. n: any failure fails it.
set -euo pipefail
# shellcheck source=contracts/check-hub-lib.sh
. "$(dirname "${BASH_SOURCE[0]}")/check-hub-lib.sh"

# The previous consumers: the supported code before this change, and the held session's first.
previous_revs=(7f3878bed24fe5c02fd25d26c75493873c9fd442 662a67c40e324c867389f004a5e3d5d064f6d91d)

routes=
previous=1
only_routes=0
skip_routes=0
usage="usage: $0 [--routes FILE] [--only-routes | --skip-routes] [--skip-previous]"
while [ $# -gt 0 ]; do
  case "$1" in
    --list-previous) printf '%s\n' "${previous_revs[@]}"; exit 0 ;;
    --routes) [ $# -ge 2 ] || { echo "$usage" >&2; exit 2; }
      routes=$2; shift ;;
    --only-routes) only_routes=1 ;;
    --skip-routes) skip_routes=1 ;;
    --skip-previous) previous=0 ;;
    *) echo "$usage" >&2; exit 2 ;;
  esac
  shift
done
if [ "$only_routes" = 1 ] && [ "$skip_routes" = 1 ]; then
  echo "$usage" >&2; exit 2
fi
if [ "$skip_routes" != 1 ]; then
  [ -n "$routes" ] || { echo "$usage" >&2; exit 2; }
  [ -s "$routes" ] || fail "$routes: no catalogue (run check-hub-api.sh with --keep-routes first)"
fi

# Targets: never the checkout's. Cargo hashes a path package by its place in its workspace, not by
# its absolute path, so a copy's crates land on the same artifacts as the checkout's, and a later
# checkout build would take the copy's as fresh. Every build here goes to its own folder under one
# ignored root, target/hub-negative/ (CHECK_HUB_NEGATIVE_TARGET moves it), reused across
# copies and runs: every copy is made (with fresh mtimes) just before it builds, so cargo rebuilds
# the copied crates and only the registry crates are reused. A root inside the checkout that Git
# does not ignore is refused, so a run never leaves a build in `git status`.
negative_targets
conn_target="$negative_root/conn-root"
api_target="$negative_root/conn-hub-api"
run_target="$negative_root/conn-hub-api-gen"
export_target="$negative_root/contracts-export"
for production in "$repo/target" "$repo/target/conn-root" "$repo/target/conn-hub-api" "$repo/contracts/target" \
  "${CONN_ROOT_TARGET:-}" "${CONN_HUB_API_TARGET:-}" "${CONTRACTS_TARGET:-}"; do
  for own in "$conn_target" "$api_target" "$run_target" "$export_target"; do
    [ "$own" != "$production" ] || fail "negative target $own is a production target"
  done
done

work=$(mktemp -d "${TMPDIR:-/tmp}/check-hub-negative.XXXXXX")
trap '[ -n "${KEEP_WORK:-}" ] || rm -rf "$work"' EXIT

# What the shared core and conn-hub-api build from: the conn/ workspace's manifests, crates and
# vendored crates, the server crates it reaches by path, contracts/hub-shared-operations, the fixtures and the
# document, and the rest of the contracts workspace's members (contracts/hub-operations among them),
# which the exporter builds. No dependency, target or app beyond those.
common_paths=(
  docs/openapi.json contracts/conn-me.json contracts/conn-profiles.json contracts/conn-session.json
  contracts/realtime-auth.json contracts/Cargo.toml contracts/Cargo.lock contracts/rust-toolchain.toml
  contracts/bus-client contracts/bus-proto contracts/github-pr contracts/hub-operations
  contracts/screen-transport contracts/target-notices
  conn/Cargo.toml conn/Cargo.lock conn/rust-toolchain.toml conn/.cargo conn/crates conn/vendor
  conn/apps/server/Cargo.toml conn/apps/server/rust-toolchain.toml
  conn/apps/server/crates/conn-contract conn/apps/server/crates/conn-proto conn/apps/server/crates/conn-ws
)
# The generated client, the shared definitions and the exporter, by this tree's names.
copy_paths=("${common_paths[@]}" "$crate_rel" contracts/hub-shared-operations contracts/hub-openapi)
# previous_crate <rev>: the generated client's folder in a previous revision, which had another name:
# the one server crate with a whole-document pin (openapi.source).
previous_crate() {
  local pins
  pins=$(git -C "$repo" ls-tree -r --name-only "$1" -- conn/apps/server/crates/ | grep '/openapi\.source$') ||
    fail "o: $1 has no generated client"
  [ "$(wc -l <<<"$pins")" = 1 ] || fail "o: $1 has more than one generated client"
  dirname "$pins"
}
# conn_copy <name> [rev]: a copy of copy_paths from this tree, or of the same parts of <rev> (its
# generated client and all of contracts/) through git archive.
# Prints the copy's root. Fresh mtimes (-m), so cargo rebuilds what it copied.
conn_copy() {
  local root="$work/$1" rev=${2:-} path client present=()
  mkdir -p "$root"
  if [ -z "$rev" ]; then
    (cd "$repo" && tar --exclude=target --exclude=node_modules -cf - "${copy_paths[@]}") | (cd "$root" && tar -xmf -)
  else
    client=$(previous_crate "$rev") || exit 1
    for path in "${common_paths[@]}" "$client" contracts; do
      git -C "$repo" cat-file -e "$rev:$path" 2>/dev/null && present+=("$path")
    done
    git -C "$repo" archive --format=tar "$rev" -- "${present[@]}" | (cd "$root" && tar -xmf -)
  fi
  printf '%s\n' "$root"
}
# The tests of conn-orbit's production clients that read the shared fixtures (as in
# check-hub-api.sh step 4, which proves they pass on the checkout).
conn_orbit_fixture_tests=(
  profile::tests::me_and_bind_decode_the_shared_conn_me_contract
  profile::tests::profile_client_decodes_the_shared_profiles_contract
  fleet::tests::wake_reads_the_shared_instance_wake_answers
  realtime::tests::grant_requests_decode_the_shared_realtime_auth_contract
  held_session::tests::pending_accepted_completed_then_ready
  held_session::tests::failed_and_cancelled_operations_are_distinct_ends
)
conn_orbit_in() { # conn_orbit_in <copy root> <log> [test names...]
  local root=$1 log=$2
  shift 2
  CARGO_TARGET_DIR="$conn_target" run_in "$root/conn" test --locked "${jobs[@]}" -p conn-orbit --lib \
    --no-fail-fast -- --exact "$@" >"$log" 2>&1
}
api_in() { # api_in <copy root> <log>
  crate_tests "$1/$crate_rel" "$api_target" --no-fail-fast >"$2" 2>&1
}

if [ "$only_routes" != 1 ]; then
  say "j. a required field omitted from conn-me.json fails the decoders and the production caller"
  omitted=$(conn_copy omitted)
  edit_json "$omitted/contracts/conn-me.json" 'del doc["bound"]["data"]["profile"]["updated_at"]'
  api_in "$omitted" "$work/j-api.log" && fail "conn-me.json without updated_at passed conn-hub-api's tests"
  exactly_failed j/conn-hub-api "$work/j-api.log" \
    "conn_me_get_decodes_the_bound_contract conn_me_profile_put_decodes_the_bound_and_unbound_contract conn_me_types_refuse_broken_contract_answers published_conn_me_schema_matches_the_rust_wire_type" \
    'CONTRACT conn-me bound: conn_me refused contracts/conn-me.json: status 200: missing field `updated_at`' \
    'CONTRACT conn-me-profile bound: ConnMeProfile refused contracts/conn-me.json: status 200: missing field `updated_at`' \
    'CONTRACT ConnMe: the Rust type takes the sample'
  conn_orbit_in "$omitted" "$work/j-orbit.log" "${conn_orbit_fixture_tests[@]}" &&
    fail "conn-me.json without updated_at passed conn-orbit's caller tests"
  exactly_failed j/conn-orbit "$work/j-orbit.log" profile::tests::me_and_bind_decode_the_shared_conn_me_contract \
    'bound /conn/me/profile decodes: InvalidResponse { path: "/me/profile" }'

  say "k. the running wake answered 200, not 202, is refused by the decoder and the production caller"
  status=$(conn_copy status)
  edit_json "$status/contracts/hub-shared-operations/tests/instance-wake.json" \
    'assert doc["accepted"]["status"] == 202; doc["accepted"]["status"] = 200'
  api_in "$status" "$work/k-api.log" && fail "a 200 wake passed conn-hub-api's tests"
  exactly_failed k/conn-hub-api "$work/k-api.log" instance_wake_decodes_the_running_operation_and_its_refusals \
    'CONTRACT instance-wake accepted: Err(UndocumentedStatus(200))'
  conn_orbit_in "$status" "$work/k-orbit.log" "${conn_orbit_fixture_tests[@]}" &&
    fail "a 200 wake passed conn-orbit's caller tests"
  exactly_failed k/conn-orbit "$work/k-orbit.log" fleet::tests::wake_reads_the_shared_instance_wake_answers \
    'instance_wake::decode(status, body.to_string().as_bytes())'
fi

if [ "$skip_routes" != 1 ]; then
  say "l. a live route removed from a copy of the real catalogue fails the inventory join"
  inventory() { python3 -I "$repo/contracts/hub_inventory.py" check --catalogue "$1" --require-callers; }
  cp "$routes" "$work/routes.json"
  set +e; inventory "$work/routes.json" >"$work/l-base.log" 2>&1; code=$?; set -e
  [ "$code" = 0 ] || { cat "$work/l-base.log"; fail "l: the unmodified copy of the catalogue does not join (exit $code)"; }
  python3 -I - "$work/routes.json" <<'EOF' || fail "l: GET /api/v1/conn/me is not exactly once in the catalogue"
import json, sys
path = sys.argv[1]
doc = json.load(open(path))
hits = [r for r in doc["routes"] if (r["method"], r["path"]) == ("GET", "/api/v1/conn/me")]
assert len(hits) == 1 and hits[0]["id"] == "conn-me" and not hits[0]["test_only"], hits
doc["routes"].remove(hits[0])
open(path, "w").write(json.dumps(doc, indent=2) + "\n")
EOF
  set +e; inventory "$work/routes.json" >"$work/l.log" 2>&1; code=$?; set -e
  expect_lines l "$work/l.log" "$code" 1 'FAIL documented but not registered: GET /api/v1/conn/me (conn-me)' FAIL
fi

if [ "$only_routes" != 1 ]; then
  say "m. a new Hub call in a production client, not in the caller inventory, fails the caller gate"
# A copy of what contracts/hub-inventory/callers.py reads: its scanned roots (tracked and new,
# unignored files: no target, node_modules or build output), its data and the document.
callers_copy="$work/callers"
mkdir -p "$callers_copy"
mapfile -t caller_roots < <(python3 -I -c 'import json, sys; print("\n".join(json.load(open(sys.argv[1]))["roots"]))' \
  "$repo/contracts/hub-inventory/callers.json")
git -C "$repo" ls-files -z --cached --others --exclude-standard -- "${caller_roots[@]}" docs/openapi.json \
  contracts/hub-inventory "$crate_rel/operations.txt" "$crate_rel/tests/release-2214.txt" |
  (cd "$repo" && tar --null -T - -cf -) | (cd "$callers_copy" && tar -xmf -)
callers() { python3 -I "$repo/contracts/hub-inventory/callers.py" check --root "$callers_copy"; }
set +e; callers >"$work/m-base.log" 2>&1; code=$?; set -e
[ "$code" = 0 ] || { cat "$work/m-base.log"; fail "m: the unmodified copy fails the caller gate (exit $code)"; }
edit_rs "$callers_copy/conn/crates/conn-orbit/src/fleet.rs" \
  $'    /// Requests Orbit to wake a stopped Instance and returns the Operation UUID.\n' \
  $'    /// Asks Orbit to hibernate an Instance: a route the Hub does not serve.\n    pub async fn hibernate_instance(&self, instance_id: i64) -> ProfileResult<Value> {\n        let request = HubRequest::post(format!("/instances/{instance_id}/hibernate")).at_root();\n        list_rows(&*self.transport, request).await\n    }\n\n    /// Requests Orbit to wake a stopped Instance and returns the Operation UUID.\n'
line=$(grep -n 'HubRequest::post(format!("/instances/{instance_id}/hibernate"))' "$callers_copy/conn/crates/conn-orbit/src/fleet.rs" | cut -d: -f1)
set +e; callers >"$work/m.log" 2>&1; code=$?; set -e
expect_lines m "$work/m.log" "$code" 1 \
  "FAIL undocumented Hub call: POST /api/v1/instances/{}/hibernate at conn/crates/conn-orbit/src/fleet.rs:$line" FAIL

say "n. the held session's url renamed at its Rust definition, exported and regenerated, breaks the production read"
# The whole chain from the definition: the copy's exporter writes the copy's document from it, the
# copy's conn-hub-api is regenerated from it, and conn-orbit's held-session read, built
# on that crate, reads the Hub's recorded answers (contracts/conn-session.json, untouched).
regen=$(conn_copy regenerated)
edit_rs "$regen/contracts/hub-shared-operations/src/wire.rs" \
  $'    #[cfg_attr(feature = "schema", schemars(extend("format" = "uri")))]\n    pub url: String,\n' \
  $'    #[cfg_attr(feature = "schema", schemars(extend("format" = "uri")))]\n    #[serde(rename = "server_url")]\n    pub url: String,\n'
CARGO_NET_OFFLINE=true CARGO_TARGET_DIR="$export_target" run_in "$regen/contracts" run --locked -q "${jobs[@]}" \
  -p orbit-hub-openapi -- --base "$regen/docs/openapi.json" --fixtures "$regen/contracts" --out "$work/n-openapi.json" \
  >"$work/n-export.log" 2>&1 || { cat "$work/n-export.log"; fail "n: the copy's exporter failed"; }
python3 -I - "$work/n-openapi.json" <<'EOF2' || fail "n: the export does not carry the renamed field"
import json, sys
held = json.load(open(sys.argv[1]))["components"]["schemas"]["ConnHeldSession"]
assert "server_url" in held["required"] and "url" not in held["properties"], held["required"]
EOF2
cp "$work/n-openapi.json" "$regen/docs/openapi.json"
CARGO_TARGET_DIR="$run_target" run_in "$regen/$crate_rel" run --locked -q "${jobs[@]}" --features gen >"$work/n-gen.log" 2>&1 ||
  { cat "$work/n-gen.log"; fail "n: regeneration failed"; }
conn_orbit_in "$regen" "$work/n-orbit.log" "${conn_orbit_fixture_tests[@]}" &&
  fail "n: conn-orbit on a renamed held-session field passed its caller tests"
exactly_failed n/conn-orbit "$work/n-orbit.log" held_session::tests::pending_accepted_completed_then_ready \
  'held after the Operation: Hub { code: "conn.session_malformed", message: "Session answer with status 200 is malformed:'

say "o. an optional field added on open shapes: this tree's and the previous consumers still read it"
# add_optional <copy root> <its shared definitions' folder>: this tree's answers (the newest
# producer's), each object with one more field.
add_optional() {
  local root=$1 definitions=$2 file
  cp "$repo/contracts/conn-me.json" "$repo/contracts/conn-session.json" "$root/contracts/"
  cp "$repo/contracts/hub-shared-operations/tests/instance-wake.json" "$root/$definitions/tests/"
  for file in "$root/contracts/conn-me.json" "$root/contracts/conn-session.json" \
    "$root/$definitions/tests/instance-wake.json"; do
    edit_json "$file" '
added = 0
def walk(value):
    global added
    if isinstance(value, list):
        for child in value:
            walk(child)
    elif isinstance(value, dict):
        # An answer object ({"data": {...}}) and its profile gain a field no consumer knows.
        if isinstance(value.get("data"), dict):
            value["data"]["x_check_optional"] = "added"
            added += 1
            if isinstance(value["data"].get("profile"), dict):
                value["data"]["profile"]["x_check_optional"] = "added"
        for child in list(value.values()):
            walk(child)
walk(doc)
assert added, "no answer with data"'
  done
}
python3 -I - "$repo/docs/openapi.json" <<'EOF' || fail "o: the shapes are not open"
import json, sys
schemas = json.load(open(sys.argv[1]))["components"]["schemas"]
for name in ("ConnMe", "ConnHeldSession", "Operation"):
    assert schemas[name].get("additionalProperties", True) is not False, name
print("   open: ConnMe, ConnHeldSession, Operation (no additionalProperties: false)")
EOF
consumers=(tree)
if [ "$previous" = 1 ]; then
  for rev in "${previous_revs[@]}"; do
    git -C "$repo" cat-file -e "$rev^{commit}" 2>/dev/null ||
      fail "o: $rev is not in this clone (a shallow checkout?): git fetch --depth=1 origin $rev, or pass --skip-previous and run it locally"
    consumers+=("$rev")
  done
fi
for consumer in "${consumers[@]}"; do
  if [ "$consumer" = tree ]; then
    dir=$(conn_copy optional-tree)
    add_optional "$dir" contracts/hub-shared-operations
  else
    dir=$(conn_copy "optional-${consumer:0:8}" "$consumer")
    definitions=("$dir"/contracts/*-operations)
    [ "${#definitions[@]}" = 1 ] && [ -d "${definitions[0]}" ] ||
      fail "o: $consumer has no single folder of shared definitions"
    add_optional "$dir" "${definitions[0]#"$dir/"}"
  fi
  # The consumer's own held-session, conn-me and wake caller tests, as many of them as it has.
  tests=()
  for name in "${conn_orbit_fixture_tests[@]}"; do
    grep -rqF "fn ${name##*::}(" "$dir/conn/crates/conn-orbit/src" && tests+=("$name")
  done
  [ "${#tests[@]}" -gt 0 ] || fail "o: $consumer has none of the caller tests"
  conn_orbit_in "$dir" "$work/o-$consumer.log" "${tests[@]}" ||
    { cat "$work/o-$consumer.log"; fail "o: $consumer's conn-orbit refused an optional addition"; }
  # A previous consumer still carries its whole-document pin (openapi.source); this tree has none.
  if [ "$consumer" != tree ]; then
    pin="$dir/$(previous_crate "$consumer")/openapi.source"
    label="pin $(sed -n 's/^sha256 = "\(.\{12\}\).*/\1/p' "$pin")"
  else
    label="document $(sha "$dir/docs/openapi.json" | cut -c1-12)"
  fi
  # Grouped, so tools/ci-plan/gate_names.py does not read the filter's words as test names.
  { expect_ran "$work/o-$consumer.log" "${tests[@]##*::}"; } | sed "s/^   ok /   ok ($consumer, $label) /"
done
[ "$previous" = 1 ] || say "o: previous consumers SKIPPED (--skip-previous): run without it where the history is present"
fi

# Nothing built or copied here may show in the checkout's `git status`.
spilled=$(git -C "$repo" ls-files --others --exclude-standard -- contracts target conn docs | grep -E '(^|/)target[^/]*/' || true)
[ -z "$spilled" ] || fail "build output outside ignored folders: $(head -n3 <<<"$spilled")"

say "Hub negative proofs passed"
