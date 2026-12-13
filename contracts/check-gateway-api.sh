#!/usr/bin/env bash
# Proves Orbit's Gateway and Conn's Gateway clients agree on the document and the shared fixtures.
#
#   contracts/check-gateway-api.sh                 # every step below
#   contracts/check-gateway-api.sh --no-negative   # steps 1-4: what hosted CI runs
#
# 1. Export: the Orbit Gateway test `served_openapi_is_the_checked_in_document` serves
#    GET /api/v1/openapi.json from the candidate build and writes the body and its
#    X-Orbit-OpenAPI-SHA256 header to a temp file.
# 2. Compare: the served bytes equal docs/openapi.json, and the header, the file's sha256 and the
#    pin in conn-gateway-api/openapi.source are one digest.
# 3. Orbit's side of the fixtures in contracts/: its handlers answer conn-me.json,
#    conn-profiles.json and conn-session.json (host and Instance Conn Servers), the document's
#    examples are conn-session.json's answers, and its replay provisioning answers
#    realtime-auth.json.
# 4. Conn's side: conn-gateway-api generated from the served copy (`--document`) is exactly the
#    checked-in src/, and its tests decode every fixture with the generated types; its shared
#    held-session machine (tests/held_session.rs) reads conn-session.json's held, pending,
#    succeeded, failed, cancelled and refusal answers. conn-orbit's hand-written clients
#    (OrbitProfileClient, the realtime grant request) and its held-session read over that machine
#    decode the same fixtures.
#    The iPhone app's Gateway mock (conn/apps/ios/scripts/thread-inventory-gateway.mjs) answers
#    conn-session.json: its one comparison test runs on the node on PATH.
# 5. Negative (in temp copies, never in the checkout):
#    a. retyping GET /conn/me's profile (`settings_version` a string, `updated_at` an integer)
#       fails the drift gate (`--check`: digest);
#    b. the same edit, pinned and regenerated, fails exactly one test,
#       `conn_me_get_decodes_the_bound_contract`, with its expected diagnostic: the untouched
#       contracts/conn-me.json no longer decodes with ConnMe. A compile error or any other failure
#       fails this step;
#    c. a document that drops a generated operation (conn-me) fails the generator;
#    d. a document that drops the session's 502, pinned and regenerated, fails exactly
#       `conn_environment_session_decodes_every_documented_failure` on the 502 of
#       contracts/conn-session.json.
#
# Nothing is fetched from a Gateway; cargo may download crates unless CARGO_NET_OFFLINE=true.
# Each crate builds from its own directory, so rustup picks its toolchain: Orbit's
# rust-toolchain.toml for the Gateway, conn/ and conn/apps/server/'s (1.99.1) for Conn. Every build
# is --locked against the crate's Cargo.lock.
#
# Cargo: with CI=true (hosted CI) plain `cargo`, jobs left to cargo. Otherwise (Beast, Shark)
# dev/cargo.sh at -j2, which queues on the host's build slots. CHECK_GATEWAY_API_CARGO=<command>
# overrides either.
set -euo pipefail

repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
crate_rel=conn/apps/server/crates/conn-gateway-api
crate="$repo/$crate_rel"
target="${CONN_GATEWAY_API_TARGET:-$repo/target/conn-gateway-api}"
conn_target="${CONN_ROOT_TARGET:-$repo/target/conn-root}"

negative=1
for arg in "$@"; do
  case "$arg" in
    --no-negative) negative=0 ;;
    *) echo "usage: $0 [--no-negative]" >&2; exit 2 ;;
  esac
done

if [ -n "${CHECK_GATEWAY_API_CARGO:-}" ]; then
  cargo_cmd=("$CHECK_GATEWAY_API_CARGO")
  jobs=()
elif [ "${CI:-}" = "true" ]; then
  cargo_cmd=(cargo)
  jobs=()
else
  cargo_cmd=("$repo/dev/cargo.sh")
  jobs=(-j2)
fi
export CARGO_INCREMENTAL=0

work=$(mktemp -d "${TMPDIR:-/tmp}/check-gateway-api.XXXXXX")
trap '[ -n "${KEEP_WORK:-}" ] || rm -rf "$work"' EXIT

say() { printf '== %s\n' "$*"; }
fail() { printf 'check-gateway-api: %s\n' "$*" >&2; exit 1; }
sha() { sha256sum "$1" | cut -d' ' -f1; }
pin() { sed -n 's/^sha256 = "\(.*\)"$/\1/p' "$1/openapi.source"; }
# run_in <dir> <cargo args...>: cargo from <dir>, so <dir>'s rust-toolchain.toml and Cargo.lock apply.
run_in() {
  local dir=$1
  shift
  (cd "$dir" && "${cargo_cmd[@]}" "$@")
}
gen() { # gen <crate dir> <target> [generator args...]
  local dir=$1 tgt=$2
  shift 2
  CARGO_TARGET_DIR="$tgt" run_in "$dir" run --locked -q "${jobs[@]}" --features gen -- "$@"
}
crate_tests() { # crate_tests <crate dir> <target> [cargo test args...]
  local dir=$1 tgt=$2
  shift 2
  CARGO_TARGET_DIR="$tgt" run_in "$dir" test --locked "${jobs[@]}" "$@"
}
# expect_ran <log> <test names...>: each named test ran and passed, so a renamed test cannot
# silently match nothing.
expect_ran() {
  local log=$1 name
  shift
  for name in "$@"; do
    grep -Eq "^test (.*::)?$name \.\.\. ok$" "$log" || { cat "$log"; fail "$name did not run and pass"; }
    echo "   ok  $name"
  done
}

toolchain() { (cd "$1" && rustup show active-toolchain 2>/dev/null | cut -d' ' -f1) || echo "?"; }
say "cargo: ${cargo_cmd[*]} ${jobs[*]:-}; toolchains: orbit $(toolchain "$repo"), conn $(toolchain "$repo/conn"), conn-gateway-api $(toolchain "$crate")"

say "1. export the served OpenAPI document from the candidate Gateway"
served="$work/served-openapi.json"
orbit_tests=(
  api::gateway::tests::served_openapi_is_the_checked_in_document
  api::conn_profiles_tests::conn_me_answers_match_the_shared_contract_fixture
  api::conn_profiles_tests::conn_me_document_requires_the_contract_fields
  api::conn_profiles_tests::conn_profile_answers_match_the_shared_contract_fixture
  api::realtime::tests::the_shared_replay_request_is_accepted
  api::realtime::tests::realtime_auth_documents_the_replay_cursor_and_grant
  api::realtime::tests::realtime_replay_grants_are_scoped_to_the_bound_profile
  api::conn_client_tests::openapi_describes_the_held_session_contract
  api::conn_client_tests::openapi_examples_are_the_shared_session_contract
  api::conn_client_tests::held_session_answers_match_the_shared_contract_fixture
)
ORBIT_OPENAPI_EXPORT="$served" run_in "$repo" test --locked "${jobs[@]}" -p orbit-gateway --bins -- \
  --exact "${orbit_tests[@]}" >"$work/orbit.log" 2>&1 || { cat "$work/orbit.log"; fail "Orbit's contract tests failed"; }
[ -s "$served" ] || fail "the export test wrote no document"
expect_ran "$work/orbit.log" served_openapi_is_the_checked_in_document

say "2. compare bytes and digests"
cmp "$served" "$repo/docs/openapi.json"
header=$(tr -d '\n' <"$served.sha256")
file=$(sha "$repo/docs/openapi.json")
pinned=$(pin "$crate")
printf '   served header  %s\n   served body    %s\n   docs/openapi   %s\n   pinned         %s\n' \
  "$header" "$(sha "$served")" "$file" "$pinned"
if [ "$header" != "$file" ] || [ "$(sha "$served")" != "$file" ] || [ "$pinned" != "$file" ]; then
  fail "the served document, docs/openapi.json and conn-gateway-api's pin differ"
fi

say "3. Orbit answers the shared fixtures"
expect_ran "$work/orbit.log" "${orbit_tests[@]:1}"
run_in "$repo" test --locked "${jobs[@]}" -p orbit-gateway-core --lib -- --exact \
  realtime::replay::tests::replay_answers_match_the_shared_contract_fixture >"$work/core.log" 2>&1 ||
  { cat "$work/core.log"; fail "Orbit's replay fixture test failed"; }
expect_ran "$work/core.log" replay_answers_match_the_shared_contract_fixture

say "4. Conn decodes them: generated types from the served copy, and the hand-written clients"
gen "$crate" "$target" --check --document "$served"
echo "   conn-gateway-api src/ is generated from the served document"
crate_tests "$crate" "$target" >"$work/gateway-api.log" 2>&1 ||
  { cat "$work/gateway-api.log"; fail "conn-gateway-api's tests failed"; }
expect_ran "$work/gateway-api.log" \
  digest_matches_orbits_document \
  every_release_2214_operation_is_generated_or_unsupported \
  conn_me_get_decodes_the_unbound_contract \
  conn_me_get_decodes_the_bound_contract \
  conn_me_profile_put_decodes_the_bound_and_unbound_contract \
  conn_me_types_refuse_broken_contract_answers \
  profile_operations_decode_the_shared_contract \
  realtime_auth_asks_for_replay_and_decodes_the_grant \
  conn_environment_session_decodes_the_held_and_operation_contract \
  conn_environment_session_decodes_every_documented_failure \
  held_200_returns_the_validated_session \
  pending_202_follows_the_operation_then_reads_again \
  session_pending_409_retries_within_one_deadline \
  failed_and_cancelled_operations_end_the_read \
  refusals_are_terminal_and_kept_apart
echo "   unsupported (not generated, mapped in CONTRACT.md):" \
  "$(grep -c '^unsupported ' "$crate/operations.txt") ids, of them still called by Conn code:"
sed -n 's/^unsupported \([^ ]*\) *# GAP: \(.*\)$/     GAP \1: \2/p' "$crate/operations.txt"

conn_orbit_tests=(
  profile::tests::me_and_bind_decode_the_shared_conn_me_contract
  profile::tests::me_refuses_a_contract_answer_without_the_node_name
  profile::tests::profile_client_decodes_the_shared_profiles_contract
  realtime::tests::grant_requests_decode_the_shared_realtime_auth_contract
  held_session::tests::pending_accepted_completed_then_ready
  held_session::tests::repeated_session_pending_retries_every_2_s
  held_session::tests::failed_and_cancelled_operations_are_distinct_ends
  held_session::tests::refusals_keep_their_status_and_code_and_are_not_retried
)
CARGO_TARGET_DIR="$conn_target" run_in "$repo/conn" test --locked "${jobs[@]}" -p conn-orbit --lib -- \
  --exact "${conn_orbit_tests[@]}" >"$work/conn-orbit.log" 2>&1 ||
  { cat "$work/conn-orbit.log"; fail "conn-orbit's contract tests failed"; }
expect_ran "$work/conn-orbit.log" "${conn_orbit_tests[@]##*::}"

# The iPhone app's Gateway mock answers conn-session.json too. Only its comparison test runs here,
# so a fixture-only change proves the mock without the iOS checks; those run the whole file.
ios_test=apps/ios/scripts/thread-inventory-gateway.test.mjs
ios_name='held-session answers match the shared contract fixture (contracts/conn-session.json)'
command -v node >/dev/null || fail "node is required for $ios_test"
(cd "$repo/conn" && node --test --test-reporter=tap \
  --test-name-pattern='^held-session answers match the shared contract fixture ' "$ios_test") \
  >"$work/ios-gateway.log" 2>&1 || { cat "$work/ios-gateway.log"; fail "the iOS Gateway mock's contract test failed"; }
grep -qxF "ok 1 - $ios_name" "$work/ios-gateway.log" && grep -qx '# pass 1' "$work/ios-gateway.log" &&
  grep -qx '# fail 0' "$work/ios-gateway.log" ||
  { cat "$work/ios-gateway.log"; fail "$ios_name did not run and pass alone"; }
echo "   ok  $ios_name"

[ "$negative" = 1 ] || { say "negative proofs skipped (--no-negative)"; say "gateway API contract checks passed"; exit 0; }

# A copy of the monorepo layout the crate reads: docs/, contracts/, the crate, its toolchain file.
copy() { # copy <name> -> the copied crate dir
  local root="$work/$1"
  mkdir -p "$root/docs" "$root/contracts" "$root/conn/apps/server/crates"
  cp "$repo/docs/openapi.json" "$root/docs/"
  cp "$repo/contracts/"*.json "$root/contracts/"
  cp "$repo/conn/apps/server/rust-toolchain.toml" "$root/conn/apps/server/"
  # -m: fresh mtimes, so cargo rebuilds the copied crate in a reused target instead of running a
  # generator built for an earlier run's copy.
  (cd "$repo/$crate_rel/.." && tar --exclude=target -cf - conn-gateway-api) |
    (cd "$root/conn/apps/server/crates" && tar -xmf -)
  printf '%s\n' "$root/$crate_rel"
}
repin() { sed -i "s/^sha256 = .*/sha256 = \"$(sha "$1/../../../../../docs/openapi.json")\"/" "$1/openapi.source"; }
# One target per copy: the generator finds its crate through CARGO_MANIFEST_DIR, which a binary
# built for another copy would point elsewhere.
negative_target="$target-negative"

say "5a. retyping GET /conn/me's profile fails the drift gate"
edited=$(copy edited)
python3 -I - "$edited/../../../../../docs/openapi.json" <<'EOF'
import json, sys
path = sys.argv[1]
doc = json.load(open(path))
get = doc["paths"]["/api/v1/conn/me"]["get"]["responses"]["200"]["content"]["application/json"]
profile = get["schema"]["properties"]["data"]["properties"]["profile"]["oneOf"][0]["properties"]
assert profile["settings_version"]["type"] == "integer" and profile["updated_at"]["type"] == "string"
profile["settings_version"] = {"type": "string"}
profile["updated_at"] = {"type": "integer"}
open(path, "w").write(json.dumps(doc, indent=2, ensure_ascii=True) + "\n")
EOF
if gen "$edited" "$negative_target-edited" --check >"$work/5a.log" 2>&1; then
  fail "an edited document passed --check"
fi
grep -q "the Gateway document changed" "$work/5a.log" || { cat "$work/5a.log"; fail "5a failed for another reason"; }
echo "   refused: $(grep -o 'the Gateway document changed' "$work/5a.log")"

say "5b. pinned and regenerated, the edit rejects the untouched bound fixture"
repin "$edited"
gen "$edited" "$negative_target-edited" >"$work/5b-gen.log" 2>&1 || { cat "$work/5b-gen.log"; fail "regeneration failed"; }
types="$edited/src/types.rs"
# The GET type took the edit; the PUT type, a separate schema, did not.
python3 -I - "$types" <<'EOF' || fail "the edit did not reach the generated types as expected"
import re, sys
src = open(sys.argv[1]).read()
def fields(name):
    body = re.search(r"pub struct %s \{(.*?)\n\}" % name, src, re.S).group(1)
    return dict(re.findall(r"pub (\w+): ([^,]+),", body))
get, put = fields("ConnMeResponseDataProfile"), fields("ConnMeProfileResponseDataProfile")
assert get["settings_version"] == "::std::string::String" and get["updated_at"] == "i64", get
assert put["settings_version"] == "i64" and put["updated_at"] == "::std::string::String", put
print("   ConnMeResponseDataProfile: settings_version String, updated_at i64; PUT type unchanged")
EOF
if crate_tests "$edited" "$negative_target-edited" --no-fail-fast >"$work/5b.log" 2>&1; then
  fail "an incompatible schema passed the contract tests"
fi
# Cargo reports a failed test as `error: test failed, ...` (or, with --no-fail-fast, `error: N target(s)
# failed:`); every other error line is a build or infrastructure failure.
if grep -E '^error(\[E[0-9]+\])?:|could not compile' "$work/5b.log" |
  grep -Evq '^error: (test failed, to rerun pass|[0-9]+ targets? failed:)'; then
  cat "$work/5b.log"; fail "5b failed on a build or infrastructure error, not on the contract"
fi
failed=$(sed -n 's/^test \(.*\) \.\.\. FAILED$/\1/p' "$work/5b.log" | sort | tr '\n' ' ')
expected_failure="conn_me_get_decodes_the_bound_contract "
expected_message='CONTRACT conn-me bound: ConnMe refused contracts/conn-me.json: status 200: invalid type: integer `1`, expected a string'
[ "$failed" = "$expected_failure" ] || { cat "$work/5b.log"; fail "5b expected exactly [${expected_failure% }] to fail, got [${failed% }]"; }
grep -qF "$expected_message" "$work/5b.log" || { cat "$work/5b.log"; fail "5b failed without the expected diagnostic"; }
grep -Eq '^test result: FAILED\. [0-9]+ passed; 1 failed;' "$work/5b.log" ||
  { cat "$work/5b.log"; fail "5b: the failing test binary is not the contract tests"; }
echo "   failed exactly: ${failed% }"
echo "   diagnostic:     $expected_message"

say "5c. a document that drops a generated operation fails the generator"
dropped=$(copy dropped)
python3 -I - "$dropped/../../../../../docs/openapi.json" <<'EOF'
import json, sys
path = sys.argv[1]
doc = json.load(open(path))
del doc["paths"]["/api/v1/conn/me"]
open(path, "w").write(json.dumps(doc, indent=2, ensure_ascii=True) + "\n")
EOF
repin "$dropped"
if gen "$dropped" "$negative_target-dropped" >"$work/5c.log" 2>&1; then
  cat "$work/5c.log"; fail "a document without conn-me generated"
fi
grep -q "the document does not serve conn-me" "$work/5c.log" || { cat "$work/5c.log"; fail "5c failed for another reason"; }
echo "   refused: $(grep -o 'the document does not serve conn-me' "$work/5c.log")"

say "5d. without the session's 502, the generated failure branch rejects the fixture"
no502=$(copy no502)
python3 -I - "$no502/../../../../../docs/openapi.json" <<'EOF2'
import json, sys
path = sys.argv[1]
doc = json.load(open(path))
del doc["paths"]["/api/v1/conn/environments/{environment}/session"]["get"]["responses"]["502"]
open(path, "w").write(json.dumps(doc, indent=2, ensure_ascii=True) + "\n")
EOF2
repin "$no502"
gen "$no502" "$negative_target-no502" >"$work/5d-gen.log" 2>&1 || { cat "$work/5d-gen.log"; fail "regeneration failed"; }
grep -q 'ERROR_STATUSES: &.static \[u16\] = &\[403, 404, 409\];' "$no502/src/ops.rs" ||
  fail "the regenerated session operation still lists 502"
if crate_tests "$no502" "$negative_target-no502" --no-fail-fast >"$work/5d.log" 2>&1; then
  fail "a document without the session's 502 passed the contract tests"
fi
if grep -E '^error(\[E[0-9]+\])?:|could not compile' "$work/5d.log" |
  grep -Evq '^error: (test failed, to rerun pass|[0-9]+ targets? failed:)'; then
  cat "$work/5d.log"; fail "5d failed on a build or infrastructure error, not on the contract"
fi
failed=$(sed -n 's/^test \(.*\) \.\.\. FAILED$/\1/p' "$work/5d.log" | sort | tr '\n' ' ')
expected_failure="conn_environment_session_decodes_every_documented_failure "
expected_message='CONTRACT conn-environment-session session_failed: undocumented status 502'
[ "$failed" = "$expected_failure" ] || { cat "$work/5d.log"; fail "5d expected exactly [${expected_failure% }] to fail, got [${failed% }]"; }
grep -qF "$expected_message" "$work/5d.log" || { cat "$work/5d.log"; fail "5d failed without the expected diagnostic"; }
echo "   failed exactly: ${failed% }"
echo "   diagnostic:     $expected_message"

say "gateway API contract checks passed"
