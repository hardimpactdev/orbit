#!/usr/bin/env bash
# Proves Orbit's Hub and Conn's Hub clients agree on the document and the shared fixtures.
#
#   contracts/check-hub-api.sh                     # every step below
#   contracts/check-hub-api.sh --keep-routes FILE  # the same, keeping the router catalogue: hosted
#                                                  # CI's API job, for check-hub-negative.sh
#
# monorepo/task-check.sh runs it whenever a Hub API input changed.
#
# 0. Export, offline, before any Hub build: orbit-hub-openapi (contracts/hub-openapi)
#    writes docs/openapi.json's derived slots from the Rust definitions in
#    contracts/hub-shared-operations (conn-environment-session, operation-show, instance-wake,
#    conn-me) and contracts/hub-operations (instance-resolve, project-destination-resolve,
#    remote-control-token) and the component schemas registered alongside them. The contracts
#    workspace's locked crates are fetched first (skipped with CARGO_NET_OFFLINE=true, when they
#    must already be there); every exporter run is offline. The runs start from source: a base
#    with every derived operation and derived schema replaced by a placeholder. Two separate runs
#    from it must give the same bytes, those bytes must be docs/openapi.json, and running the
#    exporter on them changes nothing.
# 1. Serve: the Orbit Hub test `served_openapi_is_the_checked_in_document` serves
#    GET /api/v1/openapi.json from the candidate build and writes the body and its
#    X-Orbit-OpenAPI-SHA256 header to a temp file. In the same test run,
#    `registered_routes_export_with_admission_and_idempotency` writes the real router's catalogue
#    (every registered route with its access, audit, idempotency and MCP tool, extensions and test
#    probes included) to another (ORBIT_ROUTE_EXPORT); `--keep-routes FILE` copies it out.
# 2. Compare: the served bytes equal the fresh export and docs/openapi.json, and the served
#    X-Orbit-OpenAPI-SHA256 header is their sha256. No consumer pins the whole document: Conn's
#    generated src/ is checked against it in step 4, and the TypeScript bridge export, which holds
#    only the operations a panel may call, in CI's panels lane (`monorepo/check.py typescript`).
#    2b. Join: contracts/hub_inventory.py joins that catalogue, the document, the authored
#    inventory (contracts/hub-inventory/) and Conn's real callers (callers.py, required): every
#    documented operation registered and every registered one documented or marked, each with its
#    owner, access, audit, idempotency and MCP or HTTP-only status, and every Hub call in
#    Conn's sources a documented operation or an evidence-backed gap. Counts come from the tree.
# 3. Orbit's side of the fixtures in contracts/: its handlers answer conn-me.json,
#    conn-profiles.json and conn-session.json (host and Instance Conn Servers), the routes it
#    registers from the Rust definitions are the published ones, the document's examples are
#    conn-session.json's answers, the shared Operation record answers the accepted view for every
#    stored input and result, its replay provisioning answers realtime-auth.json, and
#    operation:show answers contracts/hub-shared-operations/tests/operation-show-node-action.json (a
#    node.action's array result, a string input) byte for byte, which orbit-hub-shared-operations'
#    definition reads back unchanged. The script first checks that fixture still holds those shapes.
#    instance:wake and conn:me answer and refuse alike over HTTP and MCP from their Rust
#    definitions, and orbit-hub-shared-operations reads the synthetic
#    contracts/hub-shared-operations/tests/instance-wake.json and conn-me.json with them.
# 4. Conn's side: conn-hub-api generated from the served copy (`--document`) is exactly the
#    checked-in src/ (the 4 `contract` ids come from the Rust definitions; release 2214's ids are
#    a frozen regression fixture, tests/release-2214.txt, not the active coverage, which is 2b's);
#    tests/contract.rs checks the published
#    conn-environment-session, operation-show, instance-wake and conn-me against their Rust
#    definitions and wire types; tests/pin.rs decodes every fixture, conn-me.json and
#    instance-wake.json through the Rust definitions; the shared held-session machine
#    (tests/held_session.rs) reads conn-session.json's held, pending, succeeded, failed, cancelled
#    and refusal answers, and reads the fixture's array result through the definition while a hold
#    with a non-object input or result still ends the read.
#    conn-orbit's hand-written clients (OrbitProfileClient, the realtime grant request, the wake),
#    its contract requests and its held-session read over that machine decode the same fixtures.
#    The iPhone app's Hub mock (conn/apps/ios/scripts/thread-inventory-hub.mjs) answers
#    conn-session.json: its one comparison test runs on the node on PATH.
# The negative proofs run on their own in hosted CI: contracts/check-hub-negative.sh (5j-5o) on the
# catalogue `--keep-routes` keeps, and contracts/hub-openapi/check-shape.sh (5g).
#
# The checkout is only read: every file this writes is in a temp folder or an ignored target folder.
# Nothing is fetched from a Hub. Step 0 fetches the contracts workspace's crates (unless
# CARGO_NET_OFFLINE=true); other builds may download crates unless CARGO_NET_OFFLINE=true.
# Each crate builds from its own directory, so rustup picks its toolchain: Orbit's
# rust-toolchain.toml for the Hub, contracts/, conn/ and conn/apps/server/'s (1.99.1) for the
# exporter and Conn. Every build is --locked against the crate's Cargo.lock.
#
# Cargo: with CI=true (hosted CI) plain `cargo`, jobs left to cargo. Otherwise (Beast, Shark)
# dev/cargo.sh at -j2, which queues on the host's build slots. CHECK_HUB_API_CARGO=<command>
# overrides either.
#
# Steps 3 and 4 build in four separate target folders and read only the checkout and step 1's files, so
# they run as lanes, always one at a time, so one check never takes every build slot of a shared host. Each
# lane's output is printed whole, and any lane that fails fails the script after all have ended.
set -euo pipefail
# shellcheck source=contracts/check-hub-lib.sh
. "$(dirname "${BASH_SOURCE[0]}")/check-hub-lib.sh"
target="${CONN_HUB_API_TARGET:-$repo/target/conn-hub-api}"
conn_target="${CONN_ROOT_TARGET:-$repo/target/conn-root}"
contracts_target="${CONTRACTS_TARGET:-$repo/contracts/target}"

keep_routes=
while [ $# -gt 0 ]; do
  case "$1" in
    --keep-routes) [ $# -ge 2 ] || { echo "usage: $0 [--keep-routes FILE]" >&2; exit 2; }
      keep_routes=$2; shift ;;
    *) echo "usage: $0 [--keep-routes FILE]" >&2; exit 2 ;;
  esac
  shift
done

work=$(mktemp -d "${TMPDIR:-/tmp}/check-hub-api.XXXXXX")
trap 'stop_lane; [ -n "${KEEP_WORK:-}" ] || rm -rf "$work"' EXIT

gen() { # gen <crate dir> <target> [generator args...]
  local dir=$1 tgt=$2
  shift 2
  CARGO_TARGET_DIR="$tgt" run_in "$dir" run --locked -q "${jobs[@]}" --features gen -- "$@"
}

toolchain() { (cd "$1" && rustup show active-toolchain 2>/dev/null | cut -d' ' -f1) || echo "?"; }
say "cargo: ${cargo_cmd[*]} ${jobs[*]:-}; toolchains: orbit $(toolchain "$repo"), conn $(toolchain "$repo/conn"), conn-hub-api $(toolchain "$crate")"

say "0. export docs/openapi.json from the Rust definitions (offline, before the Hub builds)"
# The exporter's crates are fetched first, explicitly, and every exporter run is offline. With
# CARGO_NET_OFFLINE=true already set, nothing is fetched and the locked crates must be there.
if [ "${CARGO_NET_OFFLINE:-}" != "true" ]; then
  run_in "$repo/contracts" fetch --locked >"$work/fetch.log" 2>&1 ||
    { cat "$work/fetch.log"; fail "fetching the contracts workspace's locked crates failed"; }
fi
# export_doc <base> <exporter args...>: the checkout's exporter on <base> and the checkout's fixtures.
export_doc() {
  local base=$1
  shift
  CARGO_NET_OFFLINE=true CARGO_TARGET_DIR="$contracts_target" run_in "$repo/contracts" \
    run --locked -q "${jobs[@]}" -p orbit-hub-openapi -- --base "$base" --fixtures "$repo/contracts" "$@"
}
# scrub <in> <out> [names...]: <in> with every derived operation (it carries x-orbit-http-only) and
# the named component schemas (all of them when none are named) replaced by a placeholder. Keys
# keep their place, so the exporter can only refill them from the Rust definitions.
scrub() {
  python3 -I - "$@" <<'EOF'
import json, sys
src, out, names = sys.argv[1], sys.argv[2], sys.argv[3:]
placeholder = {"x-check-hub-api-scrubbed": True}
doc = json.load(open(src))
ops = 0
for item in doc["paths"].values():
    for method, op in item.items():
        if isinstance(op, dict) and "x-orbit-http-only" in op:
            item[method] = placeholder
            ops += 1
schemas = doc["components"]["schemas"]
for name in names or list(schemas):
    assert name in schemas, name
    schemas[name] = placeholder
assert ops, "the document holds no derived operation"
open(out, "w").write(json.dumps(doc, indent=2, ensure_ascii=True) + "\n")
EOF
}
# Which schemas are derived: the ones the exporter refills in a base where every schema is a
# placeholder. The hand-written ones stay placeholders there.
scrub "$repo/docs/openapi.json" "$work/probe-base.json"
export_doc "$work/probe-base.json" --out "$work/probe.json" >"$work/export.log" 2>&1 ||
  { cat "$work/export.log"; fail "the exporter failed on a base without any schema"; }
mapfile -t derived_schemas < <(python3 -I - "$work/probe.json" <<'EOF'
import json, sys
doc = json.load(open(sys.argv[1]))
placeholder = {"x-check-hub-api-scrubbed": True}
for item in doc["paths"].values():
    assert placeholder not in item.values(), "a derived operation was not refilled"
for name, schema in doc["components"]["schemas"].items():
    if schema != placeholder:
        print(name)
EOF
)
[ "${#derived_schemas[@]}" -gt 0 ] || fail "the exporter derived no component schema"
# The source base: docs/openapi.json without anything the exporter owns. Two separate runs from it.
scrub "$repo/docs/openapi.json" "$work/source-base.json" "${derived_schemas[@]}"
cmp -s "$work/source-base.json" "$repo/docs/openapi.json" && fail "scrubbing the derived slots changed nothing"
for run in 1 2; do
  export_doc "$work/source-base.json" --out "$work/export-$run.json" >>"$work/export.log" 2>&1 ||
    { cat "$work/export.log"; fail "the exporter failed on the source base"; }
done
fresh="$work/export-1.json"
[ -s "$fresh" ] || fail "the exporter wrote no document"
cmp -s "$fresh" "$work/export-2.json" || fail "two exporter runs from the source base wrote different bytes"
if ! cmp -s "$fresh" "$repo/docs/openapi.json"; then
  export_doc "$repo/docs/openapi.json" --check || true
  fail "docs/openapi.json is not the exporter's output: (cd contracts && cargo run --locked -p orbit-hub-openapi -- --write), then dev/regenerate-hub-api-pins.sh"
fi
# Running it on its own output changes nothing.
export_doc "$fresh" --check >>"$work/export.log" 2>&1 || { cat "$work/export.log"; fail "the export is not a fixed point"; }
echo "   derived: $(grep -c x-orbit-http-only "$fresh") operations, schemas ${derived_schemas[*]}"
echo "   two runs from the source base (derived slots scrubbed), same bytes, equal to docs/openapi.json: $(sha "$fresh")"

say "1. export the served OpenAPI document from the candidate Hub"
served="$work/served-openapi.json"
orbit_tests=(
  api::hub::tests::served_openapi_is_the_checked_in_document
  api::conn_profiles_tests::conn_me_answers_match_the_shared_contract_fixture
  api::conn_profiles_tests::conn_me_document_requires_the_contract_fields
  api::conn_profiles_tests::conn_profile_answers_match_the_shared_contract_fixture
  api::realtime::tests::the_shared_replay_request_is_accepted
  api::realtime::tests::realtime_auth_documents_the_replay_cursor_and_grant
  api::realtime::tests::realtime_replay_grants_are_scoped_to_the_bound_profile
  api::conn_client_tests::openapi_describes_the_held_session_contract
  api::conn_client_tests::openapi_examples_are_the_shared_session_contract
  api::conn_client_tests::held_session_answers_match_the_shared_contract_fixture
  api::conn_client_tests::defined_operations_are_the_published_ones
  api::wake_and_me_tests::wake_and_me_registrations_keep_their_routes_tools_and_switch
  api::wake_and_me_tests::wake_and_me_tools_list_their_frozen_inputs
  api::wake_and_me_tests::instance_wake_answers_and_replays_alike_over_http_and_mcp
  api::wake_and_me_tests::instance_wake_refuses_the_same_callers_over_http_and_mcp
  api::wake_and_me_tests::instance_wake_lifecycle_refusals_match_over_http_and_mcp
  api::wake_and_me_tests::conn_me_answers_and_refuses_alike_over_http_and_mcp
  api::tests::route_inventory_tests::registered_routes_export_with_admission_and_idempotency
)
# The same build exports the real router's catalogue (every registered route, extensions and test
# probes included) for the join below.
routes="$work/routes.json"
ORBIT_OPENAPI_EXPORT="$served" ORBIT_ROUTE_EXPORT="$routes" run_in "$repo" test --locked "${jobs[@]}" \
  -p orbit-hub --bins -- --exact "${orbit_tests[@]}" >"$work/orbit.log" 2>&1 ||
  { cat "$work/orbit.log"; fail "Orbit's contract tests failed"; }
[ -s "$served" ] || fail "the export test wrote no document"
expect_ran "$work/orbit.log" served_openapi_is_the_checked_in_document registered_routes_export_with_admission_and_idempotency
[ -s "$routes" ] || fail "the route export test wrote no catalogue"
python3 -I - "$routes" <<'EOF2' || fail "$routes is not the router's catalogue"
import json, sys
doc = json.load(open(sys.argv[1]))
assert doc["schema"] == "orbit-hub-routes/1", doc.get("schema")
assert doc["routes"] and all(r["method"] and r["path"].startswith("/") for r in doc["routes"])
print("   catalogue: %d registered routes" % len(doc["routes"]))
EOF2
[ -z "$keep_routes" ] || cp "$routes" "$keep_routes"

say "2. compare bytes and digests"
cmp "$served" "$fresh" || fail "the Hub does not serve the exporter's output"
cmp "$served" "$repo/docs/openapi.json"
header=$(tr -d '\n' <"$served.sha256")
digest=$(sha "$fresh")
printf '   served header  %s\n   served body    %s\n   fresh export   %s\n   docs/openapi   %s\n' \
  "$header" "$(sha "$served")" "$digest" "$(sha "$repo/docs/openapi.json")"
for value in "$header" "$(sha "$served")" "$(sha "$repo/docs/openapi.json")"; do
  [ "$value" = "$digest" ] ||
    fail "the served document, its X-Orbit-OpenAPI-SHA256 header, the export and docs/openapi.json differ"
done

say "2b. join the router's catalogue, the document, the inventory and Conn's real callers"
# Every documented operation is registered and every registered one is documented or marked, with
# its access, audit and idempotency; every Hub call in Conn's sources is a documented operation
# or an evidence-backed gap (contracts/hub-inventory/). The counts come from the tree, not from
# this script.
python3 -I "$repo/contracts/hub_inventory.py" check --catalogue "$routes" --require-callers \
  >"$work/inventory.log" 2>&1 || { cat "$work/inventory.log"; fail "the Hub inventory does not join"; }
sed 's/^/   /' "$work/inventory.log"

say "3. Orbit answers the shared fixtures"
expect_ran "$work/orbit.log" "${orbit_tests[@]:1}"
# operation-show-node-action.json holds real stored shapes, not placeholders: a teardown whose
# result is a non-empty array and an answer whose input and result are strings. Its tests below
# assert on those values, so an emptied fixture fails here before it could pass them vacuously.
node_actions="$repo/contracts/hub-shared-operations/tests/operation-show-node-action.json"
python3 -I - "$node_actions" <<'EOF' || fail "$node_actions lost its node.action shapes"
import json, sys
doc = json.load(open(sys.argv[1]))
assert sorted(doc) == ["scalar_input", "teardown"], sorted(doc)
for case in doc.values():
    assert case["status"] == 200 and case["answer"]["data"]["kind"] == "node.action", case
teardown = doc["teardown"]["answer"]["data"]
assert isinstance(teardown["input"], dict), teardown["input"]
assert isinstance(teardown["result"], list) and teardown["result"], teardown["result"]
scalar = doc["scalar_input"]["answer"]["data"]
assert isinstance(scalar["input"], str) and isinstance(scalar["result"], str), scalar
print("   operation-show-node-action.json: teardown result an array of %d, scalar_input input and result strings"
      % len(teardown["result"]))
EOF
core_tests=(
  realtime::replay::tests::replay_answers_match_the_shared_contract_fixture
  api::operations::tests::the_shared_record_answers_the_accepted_view_for_every_stored_shape
  api::operations::tests::operation_show_answers_the_shared_node_action_fixtures
)
lane_hub_core() {
  say "3. hub-core: replay answers and Operation records"
  run_in "$repo" test --locked "${jobs[@]}" -p orbit-hub-core --lib -- --exact "${core_tests[@]}" \
    >"$work/core.log" 2>&1 || { cat "$work/core.log"; fail "Orbit's replay and Operation record tests failed"; }
  expect_ran "$work/core.log" "${core_tests[@]##*::}"
}
# The shared definitions read every stored shape the Hub answers, the wake's synthetic
# answers and conn-me.json.
operations_tests=(
  operation_show_reads_every_stored_shape
  both_are_published_operations
  wake_answers_the_running_operation
  wake_refusals_keep_their_status_and_code
  conn_me_reads_the_shared_fixture
  conn_me_refuses_broken_answers
)
lane_shared_operations() {
  say "3. orbit-hub-shared-operations reads the fixtures"
  CARGO_NET_OFFLINE=true CARGO_TARGET_DIR="$contracts_target" run_in "$repo/contracts" test --locked "${jobs[@]}" \
    -p orbit-hub-shared-operations --test session_contract --test write_extension_contract -- --exact \
    "${operations_tests[@]}" >"$work/operations.log" 2>&1 ||
    { cat "$work/operations.log"; fail "orbit-hub-shared-operations' fixture tests failed"; }
  expect_ran "$work/operations.log" "${operations_tests[@]}"
}

# 4. Conn decodes them: generated types from the served copy, and the hand-written clients.
lane_conn_hub_api() {
  say "4. conn-hub-api: generated types from the served copy"
  gen "$crate" "$target" --check --document "$served"
  echo "   conn-hub-api src/ is generated from the served document"
  crate_tests "$crate" "$target" >"$work/hub-api.log" 2>&1 ||
    { cat "$work/hub-api.log"; fail "conn-hub-api's tests failed"; }
  expect_ran "$work/hub-api.log" \
    every_release_2214_operation_is_generated_or_unsupported \
    builds_requests \
    every_route_authenticates_the_wireguard_peer \
    conn_me_get_decodes_the_unbound_contract \
    conn_me_get_decodes_the_bound_contract \
    conn_me_profile_put_decodes_the_bound_and_unbound_contract \
    conn_me_types_refuse_broken_contract_answers \
    profile_operations_decode_the_shared_contract \
    realtime_auth_asks_for_replay_and_decodes_the_grant \
    realtime_show_decodes_the_discovery_answer \
    conn_environment_session_decodes_the_held_and_operation_contract \
    conn_environment_session_decodes_every_documented_failure \
    published_conn_environment_session_matches_its_rust_definition \
    published_operation_show_matches_its_rust_definition \
    published_instance_wake_matches_its_rust_definition \
    published_conn_me_matches_its_rust_definition \
    every_contract_operation_is_checked_against_the_document \
    published_session_schemas_match_the_rust_wire_types \
    published_conn_me_schema_matches_the_rust_wire_type \
    instance_wake_decodes_the_running_operation_and_its_refusals \
    request_shapes_come_from_the_rust_definitions \
    held_200_returns_the_validated_session \
    pending_202_follows_the_operation_then_reads_again \
    session_pending_409_retries_within_one_deadline \
    session_pending_forever_times_out_at_the_overall_deadline \
    caller_limit_shortens_the_deadline_and_bounds_every_request \
    a_slow_request_times_out_against_the_deadline_with_the_operation_id \
    repeated_operations_are_paced_and_bounded_only_by_the_deadline \
    a_202_repeating_the_succeeded_operation_is_malformed \
    failed_and_cancelled_operations_end_the_read \
    refusals_are_terminal_and_kept_apart \
    session_failed_502_ends_the_read_as_upstream_failed \
    unlisted_codes_end_the_read_by_their_status \
    unknown_operation_states_end_the_read \
    identity_checks_hold_for_operation_and_environment \
    malformed_answers_are_refused_without_their_content \
    secrets_never_reach_debug_display_or_errors \
    the_machine_refuses_calls_out_of_order \
    a_hold_with_a_non_object_input_or_result_ends_the_read
  generated=$(grep -Evc '^(#|$|contract |unsupported )' "$crate/operations.txt")
  defined=$(grep -c '^contract ' "$crate/operations.txt")
  unsupported=$(grep -c '^unsupported ' "$crate/operations.txt")
  echo "   operations.txt: $generated generated, $defined defined in Rust (contract), $unsupported unsupported"
  contract_ids=$(sed -n 's/^contract \([^ ]*\).*/\1/p' "$crate/operations.txt" | sort | tr '\n' ' ')
  [ "$contract_ids" = "conn-environment-session conn-me instance-wake operation-show " ] ||
    fail "operations.txt reads [${contract_ids% }] with the Rust definitions, not the four migrated operations"
  # Release 2214's ids are a frozen regression fixture (tests/release-2214.txt), which
  # every_release_2214_operation_is_generated_or_unsupported checks above; the active coverage is
  # step 2b's inventory, so no count is fixed here. The release 2214 ids that Conn code still calls
  # (GAP; each owner and call site is in 2b's caller lines):
  gaps=$(sed -n 's/^unsupported \([^ ]*\) *# GAP: \(.*\)$/     GAP \1: \2/p' "$crate/operations.txt")
  echo "   historical GAP (release 2214 ids Conn code still calls, not coverage): $(grep -c . <<<"$gaps")"
  printf '%s\n' "$gaps"
}

conn_orbit_tests=(
  profile::tests::me_and_bind_decode_the_shared_conn_me_contract
  profile::tests::me_refuses_a_contract_answer_without_the_node_name
  profile::tests::me_reads_older_and_newer_hub_answers
  profile::tests::me_refusals_and_unknown_answers_keep_their_errors
  profile::tests::profile_client_decodes_the_shared_profiles_contract
  fleet::tests::wake_posts_once_to_the_instance_and_returns_the_operation_id
  fleet::tests::wake_reads_tolerant_operation_answers
  fleet::tests::wake_refusals_and_unknown_answers_are_not_retried
  fleet::tests::wake_and_wait_follows_the_operation_until_it_ends
  fleet::tests::wake_reads_the_shared_instance_wake_answers
  hub::tests::contract_requests_follow_their_rust_definitions
  realtime::tests::grant_requests_decode_the_shared_realtime_auth_contract
  held_session::tests::pending_accepted_completed_then_ready
  held_session::tests::repeated_session_pending_retries_every_2_s
  held_session::tests::failed_and_cancelled_operations_are_distinct_ends
  held_session::tests::refusals_keep_their_status_and_code_and_are_not_retried
)
lane_conn_orbit() {
  say "4. conn-orbit: the hand-written clients"
  CARGO_TARGET_DIR="$conn_target" run_in "$repo/conn" test --locked "${jobs[@]}" -p conn-orbit --lib -- \
    --exact "${conn_orbit_tests[@]}" >"$work/conn-orbit.log" 2>&1 ||
    { cat "$work/conn-orbit.log"; fail "conn-orbit's contract tests failed"; }
  expect_ran "$work/conn-orbit.log" "${conn_orbit_tests[@]##*::}"
}

# The iPhone app's Hub mock answers conn-session.json too. Only its comparison test runs here,
# so a fixture-only change proves the mock without the iOS checks; those run the whole file.
ios_test=apps/ios/scripts/thread-inventory-hub.test.mjs
ios_name='held-session answers match the shared contract fixture (contracts/conn-session.json)'
lane_ios_mock() {
  say "4. the iPhone app's Hub mock"
  command -v node >/dev/null || fail "node is required for $ios_test"
  (cd "$repo/conn" && node --test --test-reporter=tap \
    --test-name-pattern='^held-session answers match the shared contract fixture ' "$ios_test") \
    >"$work/ios-hub.log" 2>&1 || { cat "$work/ios-hub.log"; fail "the iOS Hub mock's contract test failed"; }
  grep -qxF "ok 1 - $ios_name" "$work/ios-hub.log" && grep -qx '# pass 1' "$work/ios-hub.log" &&
    grep -qx '# fail 0' "$work/ios-hub.log" ||
    { cat "$work/ios-hub.log"; fail "$ios_name did not run and pass alone"; }
  echo "   ok  $ios_name"
}

run_lanes "$work" lane_hub_core lane_shared_operations lane_conn_hub_api lane_conn_orbit lane_ios_mock

say "Hub API contract checks passed"
