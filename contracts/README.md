# Contracts between Orbit and Conn

Fixtures and pins that both sides test against. Each file has one owner side, but tests on both
sides read it, so a change that breaks either side fails in this repository.

| File | What it pins | Asserted by |
| --- | --- | --- |
| `../docs/openapi.json` | Orbit's Gateway document. The Gateway embeds and serves these bytes at `GET /api/v1/openapi.json`. Conn's `conn-gateway-api` generates from it and pins its sha256 in `conn/apps/server/crates/conn-gateway-api/openapi.source`. | Orbit: `crates/gateway/src/api/gateway.rs` (`served_openapi_is_the_checked_in_document`). Conn: `conn-gateway-api` `--check` and `tests/pin.rs`. Both, end to end: `check-gateway-api.sh`. |
| `conn-me.json` | The unbound and bound answers of `GET /api/v1/conn/me` (the bound one is also the answer of `PUT /api/v1/conn/me/profile`). | Orbit: `crates/gateway/src/api/conn_profiles_tests.rs` (`conn_me_answers_match_the_shared_contract_fixture`). Conn: `conn-gateway-api` `tests/pin.rs` (`ConnMe` for GET bound and unbound, `ConnMeProfile` for PUT) and `conn/crates/conn-orbit/src/profile.rs` (`OrbitProfileClient::me`, `bind_profile`). |
| `conn-profiles.json` | Requests and answers of `POST`/`GET /api/v1/conn/profiles` and `GET`/`PATCH /api/v1/conn/profiles/{profile}/settings`, with the 409 `conn.settings_version_conflict`. | Orbit: `conn_profile_answers_match_the_shared_contract_fixture` (same file). Conn: `tests/pin.rs` (`profile_operations_decode_the_shared_contract`) and `OrbitProfileClient` (`profile_client_decodes_the_shared_profiles_contract`). |
| `conn-session.json` | The answers of `GET /api/v1/conn/environments/{environment}/session` (held, `202` pending `conn.session_hold`, 409 `conn.session_pending`, `conn.environment_unavailable`, `conn.admin_session_expired`, 502 `conn.session_failed`), the succeeded and failed `conn.session_hold` from `GET /api/v1/operations/{id}` (with `error_code`), and the 409 `conn.session_pending` and 502 `conn.revoke_failed` of `DELETE /api/v1/conn/environments/{environment}`. `docs/openapi.json` carries the same answers as its examples. | Orbit: `crates/gateway/src/api/conn_client_tests.rs` (`held_session_answers_match_the_shared_contract_fixture` against both an Instance's and a host Node's Conn Server, `openapi_examples_are_the_shared_session_contract`, `openapi_describes_the_held_session_contract`). Conn: `tests/pin.rs` (`conn_environment_session_decodes_the_held_and_operation_contract`, `conn_environment_session_decodes_every_documented_failure`). |
| `realtime-auth.json` | The replay request of `POST /api/v1/realtime/auth`, a plain and a replay grant, and the 409 `realtime.cursor_unavailable` and 503 `realtime.replay_unavailable` answers. | Orbit: `crates/gateway-core/src/realtime/replay.rs` (the replay half and both refusals as `provision` builds them) and `crates/gateway/src/api/realtime.rs` (the request is accepted; a live grant has the fixture's fields). Conn: `tests/pin.rs` (`RealtimeAuth`) and `conn/crates/conn-orbit/src/realtime.rs` (the follower's `get_grant`). |

The fixtures hold no secrets and no real user data: node `phone`, profile `home`, token
`fixture-token`. Only `updated_at` changes per run; Orbit's tests check it keeps the fixture's
RFC 3339 form. A grant's `token` and `expires_at` are minted per call, so Orbit checks the live
grant's fields and types, not those values; the replay half is checked byte for byte. In
`conn-session.json` an Operation's id, timestamps and row ids and each error `message` are minted
or worded per run: Orbit checks their form and compares every other field and key.

## `check-gateway-api.sh`

Run it after changing `docs/openapi.json`, a fixture here, `conn-gateway-api` or a Conn client
that decodes these routes. Nothing is fetched from a Gateway.

```sh
contracts/check-gateway-api.sh                 # Beast/Shark: dev/cargo.sh -j2, with the negative proofs
CI=true contracts/check-gateway-api.sh --no-negative   # hosted CI: plain cargo, steps 1-4
```

Each crate builds from its own directory, so its `rust-toolchain.toml` and `Cargo.lock` apply:
Orbit's toolchain for the Gateway, 1.99.1 for `conn-orbit` and `conn-gateway-api`. Every build
is `--locked`. With `CI=true` the script calls `cargo` directly (no build slots, no disk floor);
`CARGO_NET_OFFLINE=true` keeps cargo from downloading. `CHECK_GATEWAY_API_CARGO` overrides the
cargo command.

1. Serves `GET /api/v1/openapi.json` from the candidate Gateway (an Orbit test with
   `ORBIT_OPENAPI_EXPORT`) and keeps the body and its `X-Orbit-OpenAPI-SHA256` header.
2. Checks the served bytes equal `docs/openapi.json`, and the header, the file's sha256 and
   `conn-gateway-api`'s pin are one digest.
3. Orbit's handlers and replay provisioning answer the fixtures, and the document's examples are
   `conn-session.json`'s answers (each named test must run and pass).
4. `conn-gateway-api` generated from the served copy is the checked-in `src/`; its tests decode
   every fixture with the generated types; `conn-orbit`'s hand-written clients decode them too;
   the iPhone app's Gateway mock answers `conn-session.json` (the one comparison test of
   `conn/apps/ios/scripts/thread-inventory-gateway.test.mjs`, on the `node` on `PATH`).
   Prints the 30 unsupported ids' count and the 5 Conn still calls (GAP).
5. Negative, in temp copies: retyping GET `/conn/me`'s profile (`settings_version` a string,
   `updated_at` an integer) fails the drift gate; pinned and regenerated, it fails exactly
   `conn_me_get_decodes_the_bound_contract` with ``invalid type: integer `1`, expected a string``,
   and a compile error or any other failing test fails the step; a document without `conn-me`
   fails the generator; a document without the session route's 502, pinned and regenerated,
   fails exactly `conn_environment_session_decodes_every_documented_failure` with
   `undocumented status 502`.

## In CI

`.github/workflows/conn-checks.yml` runs both halves on GitHub-hosted runners when the planner
(`tools/ci-plan/surfaces.py`) selects them:

- **Gateway API contract** for `../docs/openapi.json`, a fixture here or `check-gateway-api.sh`:
  `CI=true contracts/check-gateway-api.sh --no-negative` from the repository root, with Orbit's
  and Conn's pinned toolchains and Node installed, then `python3 monorepo/check.py api-drift`. The negative
  proofs (step 5) run in the full local script only.
- **Contracts workspace and Cargo boundaries** for this workspace, its crates, the boundary
  check, or any `Cargo.toml`/`Cargo.lock`: the checks below, from this folder.

`conn-gateway-api` stays a standalone workspace with its own lockfile. The shared core's
`conn-orbit` and the Server's `conn-server` use its library by path, with `gen` off, so only
`serde` and `serde_json` come with it, and each consuming workspace (core, Desktop, Server) locks
it in its own `Cargo.lock`. Its library sources and manifest select the API job and, through
those graphs, the core, Desktop, iPhone and Server checks. So does every other file in the
crate: the generator (`src/bin/gen.rs`) writes the library's checked-in `src/types.rs` and
`src/ops.rs` from `operations.txt`, `openapi.source` and the `docs/openapi.json` it names, and
Cargo counts its tests, prose and lockfile in the same path package. `docs/openapi.json` selects
those users too. Unrelated prose stays narrow, alone or beside such a change.

None of these files is a release input. The Gateway includes the fixtures only from inline test
modules, so a fixture change runs Orbit's tests but publishes nothing.

## Wire crates

Wire contracts that more than one project in this monorepo builds against. Each crate holds names, subjects, payloads and types, with no transport and no product code. Each lists its source and license in `PROVENANCE.md`.

| Crate | Wire | Used by |
| --- | --- | --- |
| `target-notices` (`orbit-target-notices`) | A managed Conn target's `TARGET_NOTICES` over Orbit NATS | `conn/apps/server` (conn-server) |

`contracts/` is its own Cargo workspace with its own lockfile and toolchain pin. Consumers use a crate as a path dependency and lock it in their own `Cargo.lock`.

### Checks

```sh
cd contracts
cargo fmt --all -- --check
cargo clippy --locked --all-targets -j2 -- -D warnings
cargo test --locked -j2
cd ..
python3 -m unittest contracts/test_check_boundaries.py
python3 contracts/check_boundaries.py   # --offline once the dependencies are fetched
```

`check_boundaries.py` runs `cargo metadata --locked` for the Orbit, contracts, Conn, Conn desktop and Conn Server workspaces. It fails when a lockfile is stale, when a package still comes from the retired orbit-php pin, when a contract crate depends on a product crate or a git source, or when Orbit and Conn reach into each other's tree by path.
