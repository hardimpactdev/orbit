# Contracts between Orbit and Conn

Fixtures and pins that both sides test against. Each file has one owner side, but tests on both
sides read it, so a change that breaks either side fails in this repository.

| File | What it pins | Asserted by |
| --- | --- | --- |
| `../docs/openapi.json` | Orbit's Hub document. The Hub embeds and serves these bytes at `GET /api/v1/openapi.json`. `hub-openapi` writes its slots for the operations defined in `hub-shared-operations` and `hub-operations` (see [Hub operations defined in Rust](#hub-operations-defined-in-rust)); the rest is edited by hand. Conn's `conn-hub-api` generates from it, and the TypeScript bridge exports its panel-callable slice into `typescript/hub-bridge.export.ts`. Neither pins the whole document's sha256. | Exporter: `orbit-hub-openapi --check`. Orbit: `crates/hub/src/api/hub.rs` (`served_openapi_is_the_checked_in_document`). Conn: `conn-hub-api` `--check`, `tests/pin.rs` and `tests/contract.rs`. All of them, end to end: `check-hub-api.sh`. |
| `conn-me.json` | The unbound and bound answers of `GET /api/v1/conn/me` (the bound one is also the answer of `PUT /api/v1/conn/me/profile`). | Orbit: `crates/hub/src/api/conn_profiles_tests.rs` (`conn_me_answers_match_the_shared_contract_fixture`) and `wake_and_me_tests.rs` (`conn_me_answers_and_refuses_alike_over_http_and_mcp`). Definition: `hub-shared-operations` `tests/write_extension_contract.rs` (`conn_me_reads_the_shared_fixture`). Conn: `conn-hub-api` `tests/pin.rs` (the `conn_me` definition for GET bound and unbound, the generated `ConnMeProfile` for PUT), `tests/contract.rs` (`published_conn_me_schema_matches_the_rust_wire_type`) and `conn/crates/conn-orbit/src/profile.rs` (`OrbitProfileClient::me`, `bind_profile`). |
| `conn-profiles.json` | Requests and answers of `POST`/`GET /api/v1/conn/profiles` and `GET`/`PATCH /api/v1/conn/profiles/{profile}/settings`, with the 409 `conn.settings_version_conflict` and a `threadTabs` write. | Orbit: `conn_profile_answers_match_the_shared_contract_fixture` (same file). Conn: `thread_tabs_decode_and_encode_the_shared_contract`, `tests/pin.rs` (`profile_operations_decode_the_shared_contract`) and `OrbitProfileClient` (`profile_client_decodes_the_shared_profiles_contract`). |
| `conn-session.json` | The answers of `GET /api/v1/conn/environments/{environment}/session` (held, `202` pending `conn.session_hold`, 409 `conn.session_pending`, `conn.environment_unavailable`, `conn.admin_session_expired`, 502 `conn.session_failed`), the succeeded and failed `conn.session_hold` from `GET /api/v1/operations/{id}` (with `error_code`), and the 409 `conn.session_pending` and 502 `conn.revoke_failed` of `DELETE /api/v1/conn/environments/{environment}`. `docs/openapi.json` carries the same answers as its examples. | Orbit: `crates/hub/src/api/conn_client_tests.rs` (`held_session_answers_match_the_shared_contract_fixture` against both an Instance's and a host Node's Conn Server, `openapi_examples_are_the_shared_session_contract`, `openapi_describes_the_held_session_contract`, `defined_operations_are_the_published_ones`). Exporter: the examples are read from this file. Conn: `tests/pin.rs` (`conn_environment_session_decodes_the_held_and_operation_contract`, `conn_environment_session_decodes_every_documented_failure`), `tests/held_session.rs` and `conn-orbit`'s held-session tests. |
| `hub-shared-operations/tests/instance-wake.json` | Synthetic answers of `POST /api/v1/instances/{instance}/wake`: the `202` running `instance.wake` Operation and its 409 and 422 refusals. | Definition: `tests/write_extension_contract.rs` (`wake_answers_the_running_operation`, `wake_refusals_keep_their_status_and_code`). Conn: `conn-hub-api` `tests/pin.rs` (`instance_wake_decodes_the_running_operation_and_its_refusals`) and `conn-orbit`'s wake (`wake_reads_the_shared_instance_wake_answers`). |
| `insights-dashboard.json` | A wire sample of `GET /api/v1/insights/dashboard` for a caller with a grant to one node: known, partly known and unknown values, typed references and the state of each source. `docs/api/insights/dashboard.mdx` shows it, and `docs/openapi.json` has it as the example of the operation. | Orbit: `crates/hub/src/api/insights.rs` (`the_wire_sample_is_the_one_in_the_docs_and_fits_the_schema`), and `assert_documented` holds the live answers of the Dashboard proofs to the same schema. |
| `insights-routes.json` | A wire sample of `GET /api/v1/insights/routes` for a caller that reaches three Routes: one that was not scraped for most of an hour, one that is completely known and one that is not counted. `docs/api/insights/routes.mdx` shows it, and `docs/openapi.json` has it as the example of the operation. | Orbit: `crates/hub/src/api/insights/routes.rs` (`the_wire_sample_of_the_routes_is_the_one_in_the_docs_and_fits_the_schema`, `the_wire_sample_of_the_routes_adds_up`), and `assert_fits` holds the live answers of the proofs to the same schema. |
| `insights-activity.json` | A wire sample of `GET /api/v1/insights/activity` with a missed scrape and a command that was used for the first time. `docs/api/insights/activity.mdx` shows it. | Orbit: `crates/hub/src/api/insights/runs.rs` (`the_wire_samples_of_what_ran_are_the_ones_in_the_docs_and_fit_the_schema`, `the_wire_samples_of_what_ran_add_up`). |
| `insights-schedules.json` | A wire sample of `GET /api/v1/insights/schedules` for a caller that reaches one schedule that runs every minute and one that runs once a day. `docs/api/insights/schedules.mdx` shows it. | Orbit: `crates/hub/src/api/insights/runs.rs` (`the_wire_samples_of_what_ran_are_the_ones_in_the_docs_and_fit_the_schema`, `the_wire_samples_of_what_ran_add_up`). |
| `insights-processes.json` | A wire sample of `GET /api/v1/insights/processes` for a caller that reaches a Process in an Instance and one with the same name in an Instance that sleeps. `docs/api/insights/processes.mdx` shows it. | Orbit: `crates/hub/src/api/insights/processes.rs` (`the_wire_sample_of_the_processes_is_the_one_in_the_docs_and_adds_up`), and `assert_fits` holds the live answers of the proofs to the same schema. |
| `insights-pull-requests.json` | A wire sample of `GET /api/v1/insights/pull-requests` for a caller that reaches two repositories: one that is completely known and one that was connected within the window. `docs/api/insights/pull-requests.mdx` shows it. | Orbit: `crates/hub/src/api/insights/pull_requests_tests.rs` (`the_wire_sample_is_what_the_hub_answers_and_the_one_in_the_docs`), and `assert_fits` holds every answer of its tests to the schema. |
| `insights-ci.json` | A wire sample of `GET /api/v1/insights/ci` while GitHub's rate limit applies: a partly known last hour, a workflow that did not run in most hours a runner that did not work and one that no listing told of. `docs/api/insights/ci.mdx` shows it, and `docs/openapi.json` has it as the example of the operation. | Orbit: `crates/hub/src/api/insights/ci.rs` (`the_wire_samples_of_ci_are_the_ones_in_the_docs_and_fit_the_schema`, `the_wire_sample_of_ci_adds_up`), and `assert_fits` holds the live answers of the tests to the same schema. |
| `ci-jobs.json` | A wire sample of `GET /api/v1/ci/jobs`: a job that waits, one that runs, one that was run again and one without a name. `docs/api/github/ci-jobs.mdx` shows it, and `docs/openapi.json` has it as the example. | The same tests. |
| `ci-inventory.json` | A wire sample of `GET /api/v1/ci/inventory`: a listing that the rate limit refused, a runner online, one offline and one whose node is not certain. `docs/api/github/ci-inventory.mdx` shows it, and `docs/openapi.json` has it as the example. | The same tests. |
| `insights-databases.json` | A wire sample of `GET /api/v1/insights/databases` for a caller that reaches one PostgreSQL server with two databases and one Valkey server, which does not tell its slow queries by database. For most of an hour one was not scraped. `docs/api/insights/databases.mdx` shows it. | Orbit: `crates/hub/src/api/insights/databases.rs` (`the_wire_sample_of_the_databases_is_the_one_in_the_docs_and_fits_the_schema`, `the_wire_sample_of_the_databases_adds_up`), and `assert_fits` holds the live answers of the proofs to the same schema. |
| `realtime-auth.json` | The replay request of `POST /api/v1/realtime/auth`, a plain and a replay grant, one with a ticket for the message bus, and the 409 `realtime.cursor_unavailable` and 503 `realtime.replay_unavailable` answers. For clients of the bus: `GET /api/v1/realtime` beside NATS (`bus_show`), both answers of a later Hub with the bus alone (`bus_only_show`, `bus_only_grant`), and the 403 refusals of a device. Today's Hub always answers with the NATS fields too. | Orbit: `crates/hub-core/src/realtime/replay.rs` (the replay half and both refusals as `provision` builds them) and `crates/hub/src/api/realtime.rs` (the request is accepted; a live grant has the fixture's fields). Conn: `tests/pin.rs` (`RealtimeAuth`) and `conn/crates/conn-orbit/src/realtime.rs` (the follower's `get_grant`) and `realtime/bus_tests.rs` (the follower on the bus). |

The fixtures hold no secrets and no real user data: node `phone`, profile `home`, token
`fixture-token`. Only `updated_at` changes per run; Orbit's tests check it keeps the fixture's
RFC 3339 form. A grant's `token` and `expires_at` are minted per call, so Orbit checks the live
grant's fields and types, not those values; the replay half is checked byte for byte. In
`conn-session.json` an Operation's id, timestamps and row ids and each error `message` are minted
or worded per run: Orbit checks their form and compares every other field and key.

## Retired names

`check_naming_audit.py` checks every tracked path, symbolic links included, and the text of every tracked file. It refuses a retired product name (Gateway, Station, Commander, Technician, Factory, T3 and the identifiers made from them), and it fails when the product stops defining or writing a current Orbit Agent or Conn identifier. CI's `lint` job runs it first on every pull request, and `monorepo/check.py run` and `monorepo/task-check.sh` run it on every change, whatever the change selects.

- **A refused name:** use the current one from [AGENTS.md](../AGENTS.md#names).
- **`ALLOWED`** in the script holds what is true wherever it appears, such as HTTP 502, as whole identifiers, and files that are a record as a whole, such as the migrations that ran before the names changed. That list takes no migration written after the names changed.
- **`naming-exceptions.json`** holds every other use that stays: per reason, each file with the exact symbols and how often it has them. One use more fails, in a listed file as in a new one. When you remove some, run `python3 contracts/check_naming_audit.py --shrink`, which only lowers counts. When you move a listed file, move its key by hand. Raise a count by hand only when the use belongs under that reason.

[naming-handoff.md](naming-handoff.md) has the fallbacks that wait for the fleet and the documents outside this repository.

## Remote Control screen protocol

[screen-transport](screen-transport/src/lib.rs) is the one Rust definition of the screen protocol shared by [Remote Control](../apps/remote-control/README.md) and [conn-client](../conn/crates/conn-client/README.md): the JSON messages, `mods` bits, Unix-socket and WebSocket framing, limits and close codes. The helper's Swift copy is held to it by [fixtures/protocol-vectors.json](screen-transport/fixtures/protocol-vectors.json): the Rust tests round-trip every vector and the helper's `ProtocolParityTests` decode the viewer's messages and encode its own. A vector-only change runs both.

It also defines the optional `udp_v1` hello extension, one-time bind, video datagrams and WebSocket feedback shared by [Remote Control](../apps/remote-control/README.md) and [conn-client](../conn/crates/conn-client/README.md). Each datagram carries a 44-byte header and up to 1,184 bytes of a tagged keyframe or delta. A WebSocket `udp_ready` message associates a stream of frame IDs with a config epoch and decoder record. The client sends `udp_nack` for missing ranges or whole frames and `udp_report` for completed frames. The service sends `udp_stop` before resuming WebSocket video.

## Device relay

[device_relay](hub-shared-operations/src/device_relay.rs) defines the relay a Mac with Simulators on serves on its WireGuard address: port 3790, the `read`, `operate` and `agent` scopes, the path of the five typed requests (inventory, session, action, screenshot, close) and the path below which people reach the engine's listed streams. It is no Hub route and forwards nothing else. Orbit reads it as `orbit_proto::device_relay` and Conn as `conn_hub_api::contract::device_relay`. The Hub signs its tokens (`devices:node-token`); `orbit_proto::remote_control::verify_device` checks them. An agent in a Linux Instance sends the same frames over HTTP to its host's services door, which holds the connection and the token: [Devices for agents](../docs/concepts/instance-devices.mdx).

## Conn Server sidecar (`/api/orbit/*`)

Conn Server's loopback sidecar routes (`/api/orbit/events`, `/api/orbit/work`, `/api/orbit/threads/{thread_id}/{usage,line-diff,runs/{run_id},export,children}`, and `POST /api/orbit/annotations/deliver`, defined in `conn/apps/server/crates/conn-server/src/routes/orbit.rs` and documented in `conn/apps/server/docs/orbit-sidecar.md`) are consumed across the product boundary without a shared Cargo dependency, except for the reason a run failed: `crates/agent/src/conn_relay/` reads them, `crates/proto/src/conn.rs` decodes them, and `crates/ext-tasks/src/teardown.rs` enforces unsaved-work safety from `/api/orbit/work`. Changes to `/api/orbit/*` answers or how task threads launch must check all three Orbit consumers.

[turn_failure](hub-shared-operations/src/turn_failure.rs) defines that reason once. Conn Server's provider mappers decide it from the provider's structured error (`conn-provider-support/src/turn_failure.rs`) and sends it as `errorReason` in the `turn_failed` event and the run's state. Orbit reads it as `orbit_proto::conn::TurnFailureReason` and keeps it. Only `transient()` decides what Orbit may retry. A missing or unknown word reads as `unknown`, so peers of different releases never cause a retry.

## Hub operations defined in Rust

Rust defines ten Hub operations shared through the exporter.
`conn:environment:session` (`conn-environment-session`), `operation:show` (`operation-show`),
`instance:wake` (`instance-wake`, a write, also an MCP tool), `conn:me` (`conn-me`, also an MCP
tool), `instance:resolve` (`instance-resolve`, a read with the required query parameter `domain`,
also a read-only MCP tool), `project:destination:resolve` (`project-destination-resolve`, a read
with the required query parameters `environment_id` and `path`, also a read-only MCP tool),
`remote-control:token` (`remote-control-token`), `remote-control:node-token`
(`remote-control-node-token`), `devices:node-token` (`devices-node-token`, with the required
query parameter `scope`) and `devices:node-list` (`devices-node-list`). The three token routes use
HTTP only to keep connect tokens out of MCP transcripts, and the list because only a vouched
Instance gets an answer. In `docs/openapi.json` the exporter owns these operations and their derived
schemas, including `ConnHeldSession`, `ConnMe`, `InstanceResolution`, `ProjectDestination`,
`RemoteControlToken`, `NodeRemoteControlStatus`, `NodeRemoteControlTerminalStatus`, `DeviceToken`, `AgentDeviceNode`, `AgentDeviceNodes`, `NodeDevices`, `DevicePlatformStatus`,
`Operation`, `OperationEnvelope`, `OperationStatus` and `ErrorResponse`.

The first four, which Conn reads directly, are in `hub-shared-operations` with the shared primitives
(`Operation`, `Reply`, `ErrorCode`, the error body and `wire::Data`). The last six, the task
read's Hub facts and the Node observations are in `hub-operations`, which builds on those
primitives. No Conn workspace resolves `hub-operations` (`check_boundaries.py` refuses it), so a
Hub-only contract change builds no Conn client.

The exporter also derives `KernelObservation` from the wire type in `hub-operations`.
`orbit_proto::state` re-exports that type for agent reports, Node snapshots and maintenance
receipts. Only the exporter enables `schema`. The hand-written `Node` and `NodeMaintenanceReceipt`
schemas reference the component through an optional, nullable `kernel` field. Their operations,
MCP tools and access checks stay with the existing handlers. The exporter test reads
[`node-kernel.json`](hub-openapi/tests/node-kernel.json) to check that readers accept
omissions and unknown fields and that a partial observation writes unknown values as null.

| Who | Owns or does |
| --- | --- |
| Orbit, `hub-shared-operations` (`orbit-hub-shared-operations`) | The definitions: method, path, parameters, access, answers by status, error codes, fixed headers and the wire types. No HTTP client or server. Orbit owns this crate, like the rest of the Hub API. |
| Orbit, `hub-operations` (`orbit-hub-operations`) | The Hub's own definitions and wire types, on `hub-shared-operations`' primitives: `instance-resolve`, `project-destination-resolve`, `remote-control-token`, `remote-control-node-token`, `devices-node-token`, `devices-node-list`, the task read's Hub facts and the Node observations. Orbit only. |
| Orbit, `hub-openapi` (`orbit-hub-openapi`) | The exporter. It writes the operations' path items and their wire types' component schemas into `docs/openapi.json` and leaves every other byte alone. No consumer depends on it. |
| Orbit's Hub (`crates/hub`, `crates/hub-core`, `crates/hub-instances`, `crates/hub-projects`, `crates/ext-conn`) | Registers the ten routes at the definitions' method and path and builds their answers from the same types. It still serves `docs/openapi.json` as checked in. |
| Conn, `conn-hub-api` | Reads the held session and `operation-show` with the definitions in `src/held_session.rs`, and `src/contract.rs` gives `conn-orbit` the wake's and `conn-me`'s method, path and access. Nothing is generated for the defined operations (`contract` lines in `operations.txt`). The generator still writes the other generated operations, and the `unsupported` lines keep release 2214's ids decided (`tests/release-2214.txt` is that frozen list; the active coverage is the [Hub inventory](hub-inventory/README.md)). `tests/contract.rs` checks the published document against every definition. |
| Conn, `typescript/` | Exports `operation-show` for web panels from the published document. It does not read Rust. Its allowlist names `operation-show` alone: `conn-me` and the wake also publish `"x-orbit-http-only": false` but stay out, and its exporter refuses any write. |

These are the inputs to a publication: the definitions and wire types in `hub-shared-operations` and `hub-operations`,
the hand-written rest of `docs/openapi.json` (the exporter's `--base`), and the examples' fixtures
here (`conn-session.json`). `schemars` is pinned exactly (`=1.0.4`) because its output becomes
the document's bytes. The exporter needs no Hub build and no network once the contracts
workspace's locked crates are on disk (`cargo fetch --locked` from `contracts/`). From a base
whose derived slots are emptied it writes the same bytes on every run, and running it on its own
output changes nothing.

The published digest of `docs/openapi.json` is its sha256, which the Hub serves in
`X-Orbit-OpenAPI-SHA256`. No consumer pins it: `conn-hub-api`'s `src/` and
`typescript/hub-bridge.export.ts` hold only the operations they use, so an edit to any other
operation changes neither, and concurrent document edits do not conflict on a digest.

To change one of these operations:

1. Edit the definition or the wire type in `hub-shared-operations` or `hub-operations`, and the Hub's handler if
   the answer changes.
2. From `contracts/`, run `cargo run --locked -p orbit-hub-openapi -- --write`. Then regenerate
   the consumers with `dev/regenerate-hub-api-pins.sh` (see
   [Hub API pins](../AGENTS.md#hub-api-pins)): it regenerates `conn-hub-api`'s
   `src/` and the TypeScript export, and changes nothing when no operation they use changed.

At handoff, Orbit checks the export, the Hub and both clients with `contracts/check-hub-api.sh`.
In hosted CI, `contracts/hub-openapi/check-shape.sh` (step 5g) proves that a deliberate wire
change reaches exactly its slots in the document.

Never edit those slots by hand in `docs/openapi.json`. `--check` lists every differing JSON pointer.

**What is compatible.** The definitions are stricter than the generated decoders were:

- An error code must be one that the definition lists for its status. A well-formed but unlisted code still ends the read by its status and is never retried.
- `progress` phases need `phase`, `state` (any string) and `seconds` (a number or `null`).
- `poll_after_seconds` must be a non-negative integer or `null`.

`operation-show` assumes no type for an Operation's `input` or `result`: each is required and may
be any JSON value, `null` included. Most kinds store objects, but a `node.action` may store an
array result (`instance.destroy`'s teardown report) or a string input.
`hub-shared-operations/tests/operation-show-node-action.json` holds two such answers, and the
Hub, the definition, Conn and the TypeScript bridge all read it. Only Conn's held-session read
narrows the types, and only for the `conn.session_hold` Operation it follows: `input` must be an
object, `result` an object or `null`, and each phase state one it knows. Anything else ends that
read as malformed (`CONTRACT.md` in `conn-hub-api`).

The Hub already answered that way (see `conn-hub-api`'s `CONTRACT.md`). Each side builds
the definition from this tree, so a Hub and a Conn built from the same commit always agree.
Across releases, any change that adds, removes or retypes a status, code or field is a breaking
change to that operation. Make it in one combined commit and regenerate both clients.

**Rollback.** Revert the combined commit (for a merged pull request, its merge commit with
`git revert -m 1`). That restores the definitions, the document and both generated clients together. To go
back further, revert the later combined commits first, newest first, so that each intermediate
tree stays consistent. Then run the `check-hub-api.sh` of the resulting tree, not of the
current one: the export (step 0) and the Rust definitions exist only from the commit that added
the exporter (`hub-openapi`, first named `gateway-openapi`; `hub-shared-operations` was
`gateway-operations`). Before that commit, `docs/openapi.json` was edited by hand, and that tree's
script starts at the served document and compares only `conn-hub-api`'s pin, the
`openapi.source` that trees from before the whole-document pins were dropped still carry. To
inspect an older contract without reverting, read it from the
history, for example `git show <commit>:docs/openapi.json` and
`git show <commit>:conn/apps/server/crates/conn-gateway-api/openapi.source` (`conn-hub-api`'s
name in those trees).

To roll back just one Hub, redeploy its previous release
([Hub rollback](../docs/api/hub/release-rollback.mdx)). It serves its own embedded
document, so a Conn built against the newer one keeps reading it as long as no status, code or
field it relies on was removed.

## `check-hub-api.sh`

`monorepo/task-check.sh` selects this check at handoff when `docs/openapi.json`, a
definition in `hub-shared-operations` or `hub-operations`, the exporter, a fixture here, the Hub
inventory, `conn-hub-api` or a Conn client that decodes these routes changed. Run it directly to
repeat it alone. It only reads the checkout, so uncommitted changes are safe: what it writes is in a
temp folder or an ignored target folder. Nothing is fetched from a Hub.

```sh
contracts/check-hub-api.sh                 # dev/cargo.sh uses the host's build slots and job budget
# hosted CI: plain cargo, then negative proofs 5j-5o on the catalogue step 1 exported
CI=true contracts/check-hub-api.sh --keep-routes "$RUNNER_TEMP/routes.json"
CI=true contracts/check-hub-negative.sh --routes "$RUNNER_TEMP/routes.json"
```

Both scripts source `check-hub-lib.sh` (the cargo command and the shared assertions).

Each crate builds from its own directory, so its `rust-toolchain.toml` and `Cargo.lock` apply.
The Hub uses Orbit's toolchain. The exporter (`contracts/`), `conn-orbit` and
`conn-hub-api` use 1.99.1. Every build is `--locked`. With `CI=true` the script calls `cargo`
directly (no build slots, no disk floor). `CARGO_NET_OFFLINE=true` keeps cargo from downloading.
`CHECK_HUB_API_CARGO` overrides the cargo command.

Regeneration and verification run the same generator from `conn/apps/server/crates/conn-hub-api/`.
Positive checks reuse each workspace's native `target/` there, in `conn/` for `conn-orbit`,
in `contracts/` for the exporter and shared fixtures, and at the repository root for the Hub.
An existing `CARGO_TARGET_DIR` applies unless the workspace has an explicit override
(`CONN_HUB_API_TARGET`, `CONN_ROOT_TARGET` or `CONTRACTS_TARGET`). Negative proofs build separately.

0. Fetches the contracts workspace's locked crates, then runs the exporter offline before
   anything builds the Hub. With `CARGO_NET_OFFLINE=true` it fetches nothing, and the crates
   must already be there. The runs start from source: a copy of `docs/openapi.json` with every
   derived operation and derived schema replaced by a placeholder. Two separate runs from it must
   give the same bytes, those bytes must equal `docs/openapi.json`, and the exporter's `--check`
   on them must pass.
1. Serves `GET /api/v1/openapi.json` from the candidate Hub (an Orbit test with
   `ORBIT_OPENAPI_EXPORT`) and keeps the body and its `X-Orbit-OpenAPI-SHA256` header. The same
   test run exports the real router's catalogue (`ORBIT_ROUTE_EXPORT`, the test
   `api::tests::route_inventory_tests::registered_routes_export_with_admission_and_idempotency`): every registered route with its
   access, audit, idempotency and MCP tool, extensions and test probes marked. `--keep-routes FILE`
   copies it out for `check-hub-negative.sh`.
2. Checks that the served bytes equal the fresh export and `docs/openapi.json`. The header, the
   export's sha256 must be one digest. No consumer pins that digest.
   Then it joins the catalogue, the document, the inventory and Conn's callers:
   `python3 -I hub_inventory.py check --catalogue <catalogue> --require-callers` must exit 0
   (see [the Hub inventory](hub-inventory/README.md)). Every documented operation is
   registered, every registered one is documented or marked, and every Hub call in Conn's
   sources is a documented operation or an evidence-backed gap. The counts it prints come from the
   tree; the script fixes none. The caller counts are a source scan, not traffic: served ids with a
   call in shipped Conn code and in Orbit's own clients (a nested fleet's local Hub apart),
   ids that only an allowlist arm or a generated client declares, and test-only code, each kept
   apart. Every call to no served operation is printed with its status, file and owner:
   retirement candidates (the release 2214 GAP ids), deferred iPhone push
   calls, the Desktop toolbar's repair and the test-only panels read. A served id with no in-tree
   client is reported as reached from outside the tree (an operator's HTTP or MCP client, a panel),
   never as unused.
3. Orbit's handlers and replay provisioning answer the fixtures. The routes the Hub
   registers from the definitions are the published ones, and the document's examples are
   `conn-session.json`'s answers. The shared Operation record answers the accepted view for every
   stored input and result (`the_shared_record_answers_the_accepted_view_for_every_stored_shape`).
   The step first checks that `hub-shared-operations/tests/operation-show-node-action.json` still
   holds a teardown with a non-empty array result and an answer with a string input and result.
   The Hub then answers both byte for byte
   (`operation_show_answers_the_shared_node_action_fixtures` in `orbit-hub-core`), and the
   definition reads them back unchanged (`operation_show_reads_every_stored_shape` in
   `orbit-hub-shared-operations`). The wake and `conn-me` answer and refuse alike over HTTP and MCP
   (`wake_and_me_tests.rs`), and the definitions read `instance-wake.json` and `conn-me.json`
   (`write_extension_contract.rs`). Each named test must run and pass.
4. Checks that `conn-hub-api` generated from the served copy is the checked-in `src/`. Its
   tests must all run and pass, by name:
   - `tests/pin.rs` decodes every fixture; `conn-me.json` and `instance-wake.json` go through
     the Rust definitions.
   - `tests/contract.rs` compares the document with the definitions:
     `published_conn_environment_session_matches_its_rust_definition`,
     `published_operation_show_matches_its_rust_definition`,
     `published_instance_wake_matches_its_rust_definition`,
     `published_conn_me_matches_its_rust_definition`,
     `every_contract_operation_is_checked_against_the_document`,
     `published_session_schemas_match_the_rust_wire_types` and
     `published_conn_me_schema_matches_the_rust_wire_type`.
   - `tests/held_session.rs` drives the shared held-session machine through every answer.
     `a_hold_with_a_non_object_input_or_result_ends_the_read` reads the fixture's array result
     through the definition and ends a hold whose input or result is not an object.

   `conn-orbit`'s hand-written clients, its wake and its held-session read decode the fixtures. The
   iPhone app's Hub mock answers `conn-session.json` (the one comparison test of
   `conn/apps/ios/scripts/thread-inventory-hub.test.mjs`, on the `node` on `PATH`). The step
   prints how many ids are generated, defined in Rust and unsupported, checks that the `contract`
   ids are the four above, and counts and lists the historical GAP ids: release 2214 ids that
   are unsupported and that Conn code still calls (0 at this tree, counted from `operations.txt`;
   it was 5 before `conn-thread-record` and `conn-pairing-show` were found, then 7 until 2B-7
   retired `conn-pairing-create` and `conn-pairing-show`, then 5 until 2D-3 removed managed mode's
   four `conn-managed-*` calls, then 1 until 2D-7 removed the thread title upload). Release
   2214's 46 ids are a frozen regression fixture (`conn-hub-api`'s `tests/release-2214.txt`,
   checked by `every_release_2214_operation_is_generated_or_unsupported`), not the active
   coverage, which is step 2's join.

### Negative proofs

They run in hosted CI, not in `check-hub-api.sh`. Step 5g is `hub-openapi/check-shape.sh`: a retyped
or new wire field fails `--check` on exactly its slots, `--write` changes only those and repeats byte
for byte, and a definition removed from Rust stops the exporter. Case 4 retypes `ConnMe`'s
`settings_version`. Case 5 retypes `KernelObservation.security_update_available` and checks that only
its derived component changes.

Steps 5j to 5o are `check-hub-negative.sh --routes <catalogue>`, on the catalogue that
`check-hub-api.sh --keep-routes` kept. Each mutation is a temp copy: of the `conn/` workspace's crates and
manifests, the server crates they reach by path, `contracts/` and the document (about 8 MB, no
dependencies or targets), or for m of the caller gate's scanned roots. A previous revision is
read with `git archive`, never checked out. Every one of its builds
goes to its own folder under `target/hub-negative/` (`CHECK_HUB_NEGATIVE_TARGET` moves
it; a folder inside the checkout that Git does not ignore is refused), never to the checkout's
targets: cargo hashes a path crate by its place in its workspace, so a copy built in the
checkout's target would be taken for the checkout's crate. Nothing in the checkout is edited,
and the run fails if it leaves build output that `git status` would show.
- j. `conn-me.json`'s bound answer without the required `profile.updated_at`.
  `conn-hub-api` fails exactly the four tests that read it (the GET and PUT decodes, the
  broken-answer check and the published schema), and `conn-orbit`'s
  `me_and_bind_decode_the_shared_conn_me_contract` fails where `OrbitProfileClient` reads the
  PUT: `InvalidResponse { path: "/me/profile" }`.
- k. The running wake answered `200` instead of `202` in `instance-wake.json`. Exactly
  `instance_wake_decodes_the_running_operation_and_its_refusals` (`UndocumentedStatus(200)`)
  and `conn-orbit`'s `wake_reads_the_shared_instance_wake_answers` fail. The production
  `wake_instance` still takes a `200` by design (an undocumented 2xx is read as before), so the
  definition is what refuses it.
- l. A copy of the real exported catalogue joins; the same copy without `GET /api/v1/conn/me`,
  which `conn-orbit` calls, exits 1 with exactly
  `FAIL documented but not registered: GET /api/v1/conn/me (conn-me)`.
- m. A copy of the caller gate's inputs passes `hub-inventory/callers.py check --root`;
  with a new `OrbitFleetClient::hibernate_instance` that posts to the unserved
  `/api/v1/instances/{instance}/hibernate`, it exits 1 with exactly
  `FAIL undocumented Gateway call: POST /api/v1/instances/{}/hibernate at conn/crates/conn-orbit/src/fleet.rs:<line>`.
- n. The held session's `url` renamed on the wire (`server_url`) in the copy's Rust definition.
  The copy's exporter writes its document, `conn-hub-api` is regenerated from it,
  and `conn-orbit`'s held-session read, built on that, refuses the Hub's recorded answer
  (untouched `conn-session.json`): exactly `held_session::tests::pending_accepted_completed_then_ready`,
  with `conn.session_malformed`. Conn's callers read the four migrated operations with the
  definitions, never a generated type, and the held-session read has no legacy fallback, so this
  is the regeneration that reaches a production caller.
- o. Every answer object in `conn-me.json`, `conn-session.json` and `instance-wake.json` (and
  each bound profile) gains an unknown field. `ConnMe`, `ConnHeldSession` and `Operation` are
  open (no `additionalProperties: false`), and the consumers still read every answer: this
  tree's `conn-orbit` and the previous ones, built from `git archive` with their own document
  (and the `openapi.source` pin they still carried):
  `7f3878be` (the supported code before this change: `conn-me`, the wake and the held session)
  and `662a67c4` (the held session's first Rust definition). Without those two commits in the
  clone the step fails (`--list-previous` names them); `--skip-previous` runs this tree only and prints that the cross-version run is still
  owed.

In j, k and n, a compile error, any other failing test or a missing diagnostic fails the
step. In l and m, any exit but 1, a traceback or another `FAIL` line fails it. In o, any
failure fails it.

## In CI

`.github/workflows/conn-checks.yml` runs these jobs on GitHub-hosted runners when the planner
(`tools/ci-plan/surfaces.py`) selects them:

- **Hub API contract** for `../docs/openapi.json`, a fixture here, the gate scripts
  (`check-hub-*.sh`), the inventory, the router's catalogue export test (in the test-only
  `crates/hub/src/api/tests/`), `hub-shared-operations`, `hub-operations`, `conn-hub-api`, or one of
  `conn-orbit`'s readers that 5j, 5k, 5n and 5o build and run (`fleet.rs`, `gateway.rs`,
  `held_session.rs` and `held_session/`, `profile.rs`, `realtime.rs`): `CI=true contracts/check-hub-api.sh
  --keep-routes "$RUNNER_TEMP/routes.json"` from the repository root, with Orbit's,
  the contracts workspace's and Conn's pinned toolchains and Node installed, then, as its own
  step, `contracts/check-hub-negative.sh --routes "$RUNNER_TEMP/routes.json"` (5j to 5o),
  then `python3 monorepo/check.py api-drift --catalogue "$RUNNER_TEMP/routes.json"`. Before the
  negative step the job fetches just 5o's two previous consumers (`--depth=1`, by the revisions
  `check-hub-negative.sh --list-previous` prints), not the whole history. Step 0 runs the exporter offline, so the contracts workspace's locked
  crates must be on the runner first. The script runs `cargo fetch --locked` unless
  `CARGO_NET_OFFLINE=true`.
- **TypeScript bridge contract** for `typescript/`, `../docs/openapi.json` or
  `conn-session.json`: `python3 monorepo/check.py typescript` in the panels lane. It runs only
  there. Its step 1 checks the export is current, and step 4a that an unrelated document edit
  passes while an edit to `operation-show` fails. Step 1 also checks
  that the export exposes `operation-show` alone, and its 4g lists the wake as eligible and
  expects the exporter to refuse it as a write.
- **Contracts workspace and Cargo boundaries** for this workspace, its crates, the boundary
  check, any `Cargo.toml`/`Cargo.lock`, or a fixture a contract crate's tests read
  (`conn-session.json`, `conn-me.json`): the checks below, from this folder. This job also runs
  `hub-openapi/check-shape.sh` (step 5g) after `cargo fetch --locked`.

`conn-hub-api` stays a standalone workspace with its own lockfile. The shared core's
`conn-orbit` and the Server's `conn-server` use its library by path, with `gen` off, so only
`serde` and `serde_json` come with it, and each consuming workspace (core, Desktop, Server) locks
it in its own `Cargo.lock`. Its library sources and manifest select the API job and, through
those graphs, the core, Desktop, iPhone and Server checks. So does every other file in the
crate: the generator (`src/bin/gen.rs`) writes the library's checked-in `src/types.rs` and
`src/ops.rs` from `operations.txt` and `docs/openapi.json`, and Cargo counts its tests, prose
and lockfile in the same path package. `docs/openapi.json` alone selects only the API job: when an
operation the crate uses changes, its regenerated `src/` is in the same diff and selects the users. Unrelated prose stays narrow, alone or beside such a change.

None of these files is a release input. The Hub includes the fixtures only from inline test
modules, so a fixture change runs Orbit's tests but publishes nothing.

## Wire crates

Wire contracts that more than one project in this monorepo builds against. Each crate holds names, subjects, payloads and types, with no transport and no product code. Each lists its source and license in `PROVENANCE.md`.

| Crate | Wire | Used by |
| --- | --- | --- |
| `target-notices` (`orbit-target-notices`) | A managed Conn target's `TARGET_NOTICES` over Orbit NATS | None since 2D-3 removed conn-server's managed mode |
| `hub-shared-operations` (`orbit-hub-shared-operations`) | The Hub's `conn-environment-session`, `operation-show`, `instance-wake` and `conn-me`: definitions and wire types. Also the `threadTabs` profile section, with the limits and safety rules both sides check (`thread_tabs`) | Orbit's Hub, and `conn-hub-api` (and through it `conn-orbit` and `conn-server`) |
| `hub-operations` (`orbit-hub-operations`) | The Hub's `instance-resolve`, `project-destination-resolve`, `remote-control-token` and `remote-control-node-token`, the task read's Hub facts and the Node observations: definitions and wire types | Orbit's Hub and agent (through `orbit-proto`) only; no Conn workspace |
| `hub-openapi` (`orbit-hub-openapi`) | The exporter that writes both crates' operations into `../docs/openapi.json` | No crate: run it as a binary |

`contracts/` is its own Cargo workspace with its own lockfile and toolchain pin. Consumers use a crate as a path dependency and lock it in their own `Cargo.lock`.

### Checks

```sh
cd contracts
cargo fmt --all -- --check
../dev/cargo.sh clippy --locked --all-targets -- -D warnings
../dev/cargo.sh test --locked
cd ..
python3 -m unittest contracts/test_check_boundaries.py
python3 contracts/check_boundaries.py   # --offline once the dependencies are fetched
```

`check_boundaries.py` runs `cargo metadata --locked` for the Orbit, Remote Control, contracts, Conn, Conn desktop and Conn Server workspaces. It fails when a lockfile is stale, when a package still comes from the retired orbit-php pin, when a contract crate depends on a product crate or a git source, when Orbit and Conn reach into each other's tree by path, or when a Conn workspace resolves `orbit-hub-operations`.
