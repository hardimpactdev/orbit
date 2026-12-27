#!/usr/bin/env bash
# Proves Orbit's Hub and Conn's Hub clients agree on the document and the shared fixtures.
#
#   contracts/check-hub-api.sh                     # every step below
#   contracts/check-hub-api.sh --no-negative --keep-routes FILE
#                                                  # steps 0-4, keeping the router catalogue: hosted
#                                                  # CI's API job, which then runs
#                                                  # contracts/check-hub-negative.sh --routes FILE (5j-5o)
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
# 5. Negative (in temp copies, never in the checkout):
#    a. an unrelated edit to the document (a new path, another operation's summary) passes the
#       drift gate (`--check`), and retyping PUT /conn/me/profile's profile (`settings_version` a
#       string, `updated_at` an integer), a generated operation, fails it: src/types.rs is stale;
#    b. the same edit, regenerated, reaches only the PUT's generated type and fails
#       exactly one test, `conn_me_profile_put_decodes_the_bound_and_unbound_contract`, with its
#       expected diagnostic: the untouched contracts/conn-me.json no longer decodes with
#       ConnMeProfile. A compile error or any other failure fails this step;
#    c. a document that drops a generated operation (conn-me-profile) fails the generator, and so
#       does one that drops a `contract` operation (instance-wake);
#    d. a document that drops the session's 502, regenerated, generates the same src/ (byte for
#       byte, and no whole-document pin) and fails exactly
#       `published_conn_environment_session_matches_its_rust_definition` on the statuses;
#    e. the decoder's 502 policy broken (src/held_session.rs maps 502 like any other status) fails
#       exactly `session_failed_502_ends_the_read_as_upstream_failed`;
#    f. the shared Rust definition without its 502 fails exactly the three tests that read it:
#       the published statuses, the 502 decoding and the documented failures;
#    g. contracts/hub-openapi/check-shape.sh: a retyped or added wire field changes exactly
#       its slots in the export (cases 0-5, including KernelObservation), and a definition removed from Rust
#       stops the exporter;
#    h. a document without the wake's 422, regenerated, generates the same src/ and
#       fails exactly `published_instance_wake_matches_its_rust_definition` on the statuses;
#    i. a document whose ConnMe profile retypes `settings_version` to a string, regenerated,
#       generates the same src/ and fails exactly
#       `published_conn_me_schema_matches_the_rust_wire_type`: conn-me is read with the Rust type,
#       so the untouched fixture still decodes and only the schema check catches the drift.
#    Each of b, d-f, h and i: a compile error, any other failing test or a missing diagnostic fails
#    it.
#    j-o. contracts/check-hub-negative.sh on this run's catalogue: a required field omitted
#    from conn-me.json, a 200 for the wake's 202, a live route removed from a copy of the real
#    catalogue, a new unserved call in a production client, the held session's field renamed at
#    its Rust definition and carried through export and regeneration into the production read,
#    and an optional field added on open shapes read by this tree's and the previous consumers.
#    See that script for each case's exact expectation.
#
# Nothing is fetched from a Hub. Step 0 fetches the contracts workspace's crates (unless
# CARGO_NET_OFFLINE=true); other builds may download crates unless CARGO_NET_OFFLINE=true. Step 5g
# (check-shape.sh) is also what hosted CI's contracts job runs, after its own `cargo fetch`.
# Each crate builds from its own directory, so rustup picks its toolchain: Orbit's
# rust-toolchain.toml for the Hub, contracts/, conn/ and conn/apps/server/'s (1.99.1) for the
# exporter and Conn. Every build is --locked against the crate's Cargo.lock.
#
# Cargo: with CI=true (hosted CI) plain `cargo`, jobs left to cargo. Otherwise (Beast, Shark)
# dev/cargo.sh at -j2, which queues on the host's build slots. CHECK_HUB_API_CARGO=<command>
# overrides either.
#
# Steps 3 and 4 build in four separate target folders and read only the checkout and step 1's files, so
# they run as lanes. With CI=true the lanes run side by side; otherwise one at a time, so one check does not
# take every build slot of a shared host. CHECK_HUB_API_PARALLEL=1 or 0 overrides either. Each lane's output is
# printed whole, in a fixed order, and any lane that fails fails the script after all have ended.
set -euo pipefail
# shellcheck source=contracts/check-hub-lib.sh
. "$(dirname "${BASH_SOURCE[0]}")/check-hub-lib.sh"
target="${CONN_HUB_API_TARGET:-$repo/target/conn-hub-api}"
conn_target="${CONN_ROOT_TARGET:-$repo/target/conn-root}"
contracts_target="${CONTRACTS_TARGET:-$repo/contracts/target}"

negative=1
keep_routes=
while [ $# -gt 0 ]; do
  case "$1" in
    --no-negative) negative=0 ;;
    --keep-routes) [ $# -ge 2 ] || { echo "usage: $0 [--no-negative] [--keep-routes FILE]" >&2; exit 2; }
      keep_routes=$2; shift ;;
    *) echo "usage: $0 [--no-negative] [--keep-routes FILE]" >&2; exit 2 ;;
  esac
  shift
done

work=$(mktemp -d "${TMPDIR:-/tmp}/check-hub-api.XXXXXX")
trap 'stop_lanes; [ -n "${KEEP_WORK:-}" ] || rm -rf "$work"' EXIT
parallel=0
[ "${CI:-}" != "true" ] || parallel=1
parallel="${CHECK_HUB_API_PARALLEL:-$parallel}"
case "$parallel" in 0 | 1) ;; *) fail "CHECK_HUB_API_PARALLEL must be 0 or 1: $parallel" ;; esac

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

run_lanes "$parallel" "$work" lane_hub_core lane_shared_operations lane_conn_hub_api lane_conn_orbit lane_ios_mock

[ "$negative" = 1 ] || {
  say "negative proofs skipped (--no-negative): 5j-5o run on their own with contracts/check-hub-negative.sh --routes <--keep-routes FILE>"
  say "Hub API contract checks passed"
  exit 0
}

# copy() mirrors CI's sparse checkouts of conn-hub-api: contracts/hub-shared-operations alone,
# without contracts/Cargo.toml. That holds while the crate inherits nothing from that workspace.
if grep -Eq 'workspace *= *true' "$repo/contracts/hub-shared-operations/Cargo.toml"; then
  fail "contracts/hub-shared-operations inherits from contracts/Cargo.toml: copy() and CI's sparse checkouts must include it"
fi

# A copy of the monorepo layout the crate reads: docs/, contracts/'s fixtures and
# hub-shared-operations (its path dependency), the crate, its toolchain file.
copy() { # copy <name> -> the copied crate dir
  local root="$work/$1"
  mkdir -p "$root/docs" "$root/contracts" "$root/conn/apps/server/crates"
  cp "$repo/docs/openapi.json" "$root/docs/"
  cp "$repo/contracts/"*.json "$root/contracts/"
  cp "$repo/conn/apps/server/rust-toolchain.toml" "$root/conn/apps/server/"
  # -m: fresh mtimes, so cargo rebuilds the copied crates in a reused target instead of running a
  # generator or test built for an earlier run's copy.
  (cd "$repo/contracts" && tar --exclude=target -cf - hub-shared-operations) |
    (cd "$root/contracts" && tar -xmf -)
  (cd "$repo/$crate_rel/.." && tar --exclude=target -cf - conn-hub-api) |
    (cd "$root/conn/apps/server/crates" && tar -xmf -)
  printf '%s\n' "$root/$crate_rel"
}
# One target per copy: the generator finds its crate through CARGO_MANIFEST_DIR, which a binary
# built for another copy would point elsewhere. All under the ignored negative root, apart from
# the checkout's own targets.
negative_targets
negative_target="$negative_root/conn-hub-api"

# src_unchanged <step> <copy>: nothing is generated for a `contract` id, so the copy's regenerated
# src/ is byte-identical to the checkout's, and nothing pins the whole document.
src_unchanged() {
  python3 -I - "$crate" "$2" <<'EOF2' ||
import os, sys
before, after = sys.argv[1:3]
before_src, after_src = os.path.join(before, "src"), os.path.join(after, "src")
def files(root):
    return sorted(os.path.relpath(os.path.join(d, f), root) for d, _, fs in os.walk(root) for f in fs)
assert files(before_src) == files(after_src), "the regenerated src/ has other files"
for name in files(before_src):
    a = open(os.path.join(before_src, name), "rb").read()
    b = open(os.path.join(after_src, name), "rb").read()
    assert a == b, f"src/{name} changed for an edit to a contract operation"
for pin in ("openapi.source", os.path.join("tests", "openapi.sha256")):
    assert not os.path.exists(os.path.join(after, pin)), f"the generator wrote {pin}"
EOF2
    fail "$1: regeneration changed generated code or wrote a whole-document pin"
  echo "   regenerated: src/ byte-identical, no whole-document pin written"
}

say "5a. an unrelated edit passes the drift gate; retyping PUT /conn/me/profile's profile (a generated operation) fails it"
edited=$(copy edited)
edited_doc="$edited/../../../../../docs/openapi.json"
cp "$edited_doc" "$work/5a-original.json"
# Unrelated: a new path, and the summary of an operation operations.txt does not list.
python3 -I - "$edited_doc" "$edited/operations.txt" <<'EOF'
import json, re, sys
path, listed = sys.argv[1:3]
doc = json.load(open(path))
ids = set(re.findall(r"[a-z0-9][a-z0-9-]*", " ".join(l.split("#")[0] for l in open(listed))))
health = doc["paths"]["/health"]["get"]
assert health["operationId"] == "hub-health" and "hub-health" not in ids, "hub-health is unrelated"
health["summary"] = "An unrelated summary"
assert "/api/v1/unrelated-probe" not in doc["paths"]
doc["paths"]["/api/v1/unrelated-probe"] = {
    "get": {"operationId": "unrelated-probe", "responses": {"204": {"description": "No content."}}}}
open(path, "w").write(json.dumps(doc, indent=2, ensure_ascii=True) + "\n")
EOF
cmp -s "$edited_doc" "$work/5a-original.json" && fail "5a: the unrelated edit left the document unchanged"
gen "$edited" "$negative_target-edited" --check >"$work/5a-unrelated.log" 2>&1 ||
  { cat "$work/5a-unrelated.log"; fail "an unrelated edit to the document failed --check"; }
echo "   passed (a new path and hub-health's summary): $(tail -n1 "$work/5a-unrelated.log")"
cp "$work/5a-original.json" "$edited_doc"
python3 -I - "$edited_doc" <<'EOF'
import json, sys
path = sys.argv[1]
doc = json.load(open(path))
put = doc["paths"]["/api/v1/conn/me/profile"]["put"]
assert put["operationId"] == "conn-me-profile" and "x-orbit-http-only" not in put, "conn-me-profile is generated"
body = put["responses"]["200"]["content"]["application/json"]
profile = body["schema"]["properties"]["data"]["properties"]["profile"]["oneOf"][0]["properties"]
assert profile["settings_version"]["type"] == "integer" and profile["updated_at"]["type"] == "string"
profile["settings_version"] = {"type": "string"}
profile["updated_at"] = {"type": "integer"}
open(path, "w").write(json.dumps(doc, indent=2, ensure_ascii=True) + "\n")
EOF
if gen "$edited" "$negative_target-edited" --check >"$work/5a.log" 2>&1; then
  fail "a retyped generated operation passed --check"
fi
grep -q "stale generation: $edited/src/types.rs\.\? " "$work/5a.log" && ! grep -q "src/ops.rs" "$work/5a.log" ||
  { cat "$work/5a.log"; fail "5a failed for another reason than a stale src/types.rs"; }
echo "   refused: stale generation: src/types.rs"

say "5b. regenerated, the edit rejects the untouched bound fixture"
gen "$edited" "$negative_target-edited" >"$work/5b-gen.log" 2>&1 || { cat "$work/5b-gen.log"; fail "regeneration failed"; }
types="$edited/src/types.rs"
# The PUT type took the edit. GET /conn/me is read with the Rust definition: nothing is generated
# for it, before or after.
python3 -I - "$crate/src/types.rs" "$types" <<'EOF' || fail "the edit did not reach the generated types as expected"
import re, sys
before, after = (open(p).read() for p in sys.argv[1:3])
def fields(src, name):
    body = re.search(r"pub struct %s \{(.*?)\n\}" % name, src, re.S).group(1)
    return dict(re.findall(r"pub (\w+): ([^,]+),", body))
was, put = fields(before, "ConnMeProfileResponseDataProfile"), fields(after, "ConnMeProfileResponseDataProfile")
assert was["settings_version"] == "i64" and was["updated_at"] == "::std::string::String", was
assert put["settings_version"] == "::std::string::String" and put["updated_at"] == "i64", put
for src in (before, after):
    assert not re.search(r"pub struct ConnMeResponse\b", src), "a type is generated for contract conn-me"
print("   ConnMeProfileResponseDataProfile: settings_version String, updated_at i64; no generated ConnMeResponse")
EOF
if crate_tests "$edited" "$negative_target-edited" --no-fail-fast >"$work/5b.log" 2>&1; then
  fail "an incompatible schema passed the contract tests"
fi
exactly_failed 5b "$work/5b.log" conn_me_profile_put_decodes_the_bound_and_unbound_contract \
  'CONTRACT conn-me-profile bound: ConnMeProfile refused contracts/conn-me.json: status 200: invalid type: integer `1`, expected a string'

say "5c. a document that drops a generated or a contract operation fails the generator"
# drop <name> <path> <method> <generator message>
drop() {
  local name=$1 path=$2 method=$3 message=$4 dir
  dir=$(copy "$name")
  python3 -I - "$dir/../../../../../docs/openapi.json" "$path" "$method" <<'EOF'
import json, sys
file, path, method = sys.argv[1:4]
doc = json.load(open(file))
del doc["paths"][path][method]
if not doc["paths"][path]:
    del doc["paths"][path]
open(file, "w").write(json.dumps(doc, indent=2, ensure_ascii=True) + "\n")
EOF
  if gen "$dir" "$negative_target-$name" >"$work/5c-$name.log" 2>&1; then
    cat "$work/5c-$name.log"; fail "a document without $method $path generated"
  fi
  grep -qF "$message" "$work/5c-$name.log" || { cat "$work/5c-$name.log"; fail "5c ($name) failed for another reason"; }
  echo "   refused: $message"
}
drop dropped /api/v1/conn/me/profile put "the document does not serve conn-me-profile;"
drop dropped-wake "/api/v1/instances/{instance}/wake" post \
  "the document does not serve instance-wake, which Conn reads with its Rust definition"

say "5d. without the session's 502, the published statuses no longer match the Rust definition"
no502=$(copy no502)
python3 -I - "$no502/../../../../../docs/openapi.json" <<'EOF2'
import json, sys
path = sys.argv[1]
doc = json.load(open(path))
responses = doc["paths"]["/api/v1/conn/environments/{environment}/session"]["get"]["responses"]
assert responses["502"], "the session documents a 502"
del responses["502"]
open(path, "w").write(json.dumps(doc, indent=2, ensure_ascii=True) + "\n")
EOF2
gen "$no502" "$negative_target-no502" >"$work/5d-gen.log" 2>&1 || { cat "$work/5d-gen.log"; fail "regeneration failed"; }
src_unchanged 5d "$no502"
if crate_tests "$no502" "$negative_target-no502" --no-fail-fast >"$work/5d.log" 2>&1; then
  fail "a document without the session's 502 passed the contract tests"
fi
exactly_failed 5d "$work/5d.log" published_conn_environment_session_matches_its_rust_definition \
  'CONTRACT conn-environment-session: published statuses [200, 202, 403, 404, 409], Rust definition [200, 202, 403, 404, 409, 502]'


say "5e. the decoder's 502 policy broken, the held-session read no longer ends as UpstreamFailed"
policy=$(copy policy)
edit_rs "$policy/src/held_session.rs" $'            502 => HoldError::UpstreamFailed { code },\n' ''
if crate_tests "$policy" "$negative_target-policy" --no-fail-fast >"$work/5e.log" 2>&1; then
  fail "a decoder without its 502 policy passed the contract tests"
fi
exactly_failed 5e "$work/5e.log" session_failed_502_ends_the_read_as_upstream_failed \
  'CONTRACT conn-environment-session 502: conn.session_failed must end the read as UpstreamFailed, got Refused { stage: Session, status: 502, code: ErrorCode("conn.session_failed") }'

say "5f. the shared Rust definition without its 502 fails the published statuses and the decoder"
definition=$(copy definition)
python3 -I - "$definition/../../../../../contracts/hub-shared-operations/src/conn_environment_session.rs" <<'EOF2' ||
import sys
path = sys.argv[1]
src = open(path).read()
start = src.index("        Response {\n            status: 502,")
end = src.index("        },\n", src.index("            headers: &[],\n", start)) + len("        },\n")
cut = src[start:end]
assert src.count(cut) == 1 and "codes: &[SESSION_FAILED]," in cut, cut
open(path, "w").write(src[:start] + src[end:])
EOF2
  fail "5f: the 502 response of the definition was not removed"
if crate_tests "$definition" "$negative_target-definition" --no-fail-fast >"$work/5f.log" 2>&1; then
  fail "a definition without the session's 502 passed the contract tests"
fi
exactly_failed 5f "$work/5f.log" \
  "conn_environment_session_decodes_every_documented_failure published_conn_environment_session_matches_its_rust_definition session_failed_502_ends_the_read_as_upstream_failed" \
  'CONTRACT conn-environment-session: published statuses [200, 202, 403, 404, 409, 502], Rust definition [200, 202, 403, 404, 409]' \
  'CONTRACT conn-environment-session 502: conn.session_failed must end the read as UpstreamFailed, got UnexpectedStatus { stage: Session, status: 502 }' \
  'CONTRACT conn-environment-session session_failed: undocumented status 502'

say "5g. deliberate wire changes reach the export, or stop it (contracts/hub-openapi/check-shape.sh)"
shape_env=()
[ -z "${CHECK_HUB_API_CARGO:-}" ] || shape_env+=("CHECK_SHAPE_CARGO=$CHECK_HUB_API_CARGO")
[ "${#jobs[@]}" = 0 ] || shape_env+=(CARGO_BUILD_JOBS=2)
env "${shape_env[@]}" "$repo/contracts/hub-openapi/check-shape.sh" >"$work/5g.log" 2>&1 ||
  { cat "$work/5g.log"; fail "check-shape.sh failed"; }
for case in 0 1 2 3 4 5; do
  grep -q "^== $case\. " "$work/5g.log" || { cat "$work/5g.log"; fail "check-shape.sh did not run case $case"; }
done
grep -qx '== hub-openapi shape checks passed' "$work/5g.log" || { cat "$work/5g.log"; fail "check-shape.sh did not pass"; }
sed -n 's/^\(   .*\)$/\1/p' "$work/5g.log"

say "5h. without the wake's 422, the published statuses no longer match the Rust definition"
no422=$(copy no422)
python3 -I - "$no422/../../../../../docs/openapi.json" <<'EOF2'
import json, sys
path = sys.argv[1]
doc = json.load(open(path))
post = doc["paths"]["/api/v1/instances/{instance}/wake"]["post"]
# A write that publishes x-orbit-http-only false: the flag does not exempt it from the check.
assert post["operationId"] == "instance-wake" and post["x-orbit-http-only"] is False
assert post["responses"]["422"], "the wake documents a 422"
del post["responses"]["422"]
open(path, "w").write(json.dumps(doc, indent=2, ensure_ascii=True) + "\n")
EOF2
gen "$no422" "$negative_target-no422" >"$work/5h-gen.log" 2>&1 || { cat "$work/5h-gen.log"; fail "regeneration failed"; }
src_unchanged 5h "$no422"
if crate_tests "$no422" "$negative_target-no422" --no-fail-fast >"$work/5h.log" 2>&1; then
  fail "a document without the wake's 422 passed the contract tests"
fi
exactly_failed 5h "$work/5h.log" published_instance_wake_matches_its_rust_definition \
  'CONTRACT instance-wake: published statuses [202, 403, 404, 409], Rust definition [202, 403, 404, 409, 422]'

say "5i. a ConnMe field retyped in the document no longer matches the Rust wire type"
retyped=$(copy retyped)
python3 -I - "$retyped/../../../../../docs/openapi.json" <<'EOF2'
import json, sys
path = sys.argv[1]
doc = json.load(open(path))
get = doc["paths"]["/api/v1/conn/me"]["get"]
assert get["responses"]["200"]["content"]["application/json"]["schema"]["properties"]["data"] == \
    {"$ref": "#/components/schemas/ConnMe"}, "GET /conn/me answers the ConnMe component"
profile = doc["components"]["schemas"]["ConnMe"]["properties"]["profile"]["properties"]
assert profile["settings_version"]["type"] == "integer"
profile["settings_version"]["type"] = "string"
open(path, "w").write(json.dumps(doc, indent=2, ensure_ascii=True) + "\n")
EOF2
gen "$retyped" "$negative_target-retyped" >"$work/5i-gen.log" 2>&1 || { cat "$work/5i-gen.log"; fail "regeneration failed"; }
src_unchanged 5i "$retyped"
if crate_tests "$retyped" "$negative_target-retyped" --no-fail-fast >"$work/5i.log" 2>&1; then
  fail "a document with a retyped ConnMe passed the contract tests"
fi
exactly_failed 5i "$work/5i.log" published_conn_me_schema_matches_the_rust_wire_type \
  'CONTRACT ConnMe.profile.settings_version: published as string, Rust takes another type'

say "5j-5o. the real catalogue and Conn's real callers (contracts/check-hub-negative.sh)"
"$repo/contracts/check-hub-negative.sh" --routes "$routes"

say "Hub API contract checks passed"
