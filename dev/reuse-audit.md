# Reuse audit: old Orbit Rust → Orbit Omega crates

Audit date 2026-12-07. It covers the Omega crates as they were in the working tree that day, including the uncommitted route, database, websocket and Instance work. The old Rust Gateway is `apps/gateway-rust/src` on `feat/gateway-rust-migration` (`e3644ad`). The old Rust agent is `apps/agent` on `main` (`588b50c`), with its executor crates in `apps/agent/crates`.

Path prefixes in the tables:

- `gw:` is `apps/gateway-rust/src/` on `feat/gateway-rust-migration`.
- `agent:` is `apps/agent/src/` on `main`.
- `crates:` is `apps/agent/crates/` on `main`.
- `branch:` is `apps/agent/crates/` on `feat/gateway-rust-migration` (`e3644ad`). It is newer than `crates:` (459 Rust files against 333) and is the source for every agent port from now on (AGENTS.md). Section 4 lists what came over from it and what has not yet.
- New paths are relative to `crates/` in this repository.

## Findings

- **The built code copies almost no old Rust.** Its comments cite PHP classes, such as `StoreRouteRequest`, `DatabaseStatements` and `WebSocketAppIssuer`. The new code was ported from the PHP Gateway. What came over from the old Rust:
  - the version pins;
  - the `X-Orbit-Process-ID` unit marker;
  - the route site shape, which `agent/src/executor/route.rs` credits to `gw:route_publication/caddy/routes.rs`;
  - since today, the `.env` merge: `agent/src/executor/instance/env.rs` is a port of `crates:instance/src/env.rs`.
- **About 5,000 of the roughly 15,500 new lines (one third) repeat work the old Rust crates already do.** This is almost all of the agent's work code: roles, Instance, route, database and websocket. The old versions are more complete and much better tested.

  | Area | Old tests | New tests |
  | --- | --- | --- |
  | Host primitives (`crates:host`) vs. the new role runner and roles | 520 | 22 |
  | Incus (`crates:incus`), instance (`crates:instance`) and Git (`crates:git`) vs. the new Instance actions | 232 + 82 + 194 | 13 |
  | PostgreSQL (`crates:host/src/postgres*.rs`) vs. the new database actions | 17 | 5 |
  | Docker (`crates:docker`) vs. the new database role | 76 | 2 |

- **The old Gateway is a sidecar, so its handlers cannot be ported.** It runs on laravel-rust 0.1.2 and uses the PHP Gateway's SQLite schema. PHP admits each request and holds the fence, and the Gateway sends signed receipt plans to the executor. Only its pure rules and renderers can be ported.
- **The old agent executor crates are the big win.** Each primitive is `fn(&System, &Value) -> Result<_, Failure>`, which is close to Omega's `fn(&Context, &Value) -> Result<Value, String>`.
  - `crates:incus` does not depend on `executor-core`.
  - `host`, `docker`, `git` and `instance` use only `relay::output_fits`, `relay::MAX_OUTPUT_BYTES` and `seal::seal` from it. A small shim replaces these.
- **The two agents use different models.** An old primitive makes one resource reach a desired state, and the Gateway combines primitives. In Omega the agent carries out whole actions (AGENTS.md). So port the primitives as library code that the whole actions call. Do not port `executor-core`'s signed orders, journal or relay now.

Verdicts: **port as is** (copy the code with at most a shim), **adapt** (take the rules and code, change the types or I/O), **keep new** (keep the Omega code), **not usable** (bound to PHP, Swamp or laravel-rust).

## 1. Built modules

| New module | Old Rust for the same job | Verdict | Reason, and what the new code lacks |
| --- | --- | --- | --- |
| `proto/src/lib.rs` (actions, subjects, heartbeat) | `crates:orbit-nats/src/{machine,ids,subjects,crypto,seal}.rs` | keep new; adapt later | Unsigned request and reply is enough while auth is a bearer token. Take the signed orders, typed IDs and sealed output when nodes get an identity. |
| `gateway/src/{main,db,heartbeats}.rs` | `gw:main.rs`, `gw:gateway_sqlite_*.rs`, `gw:writable_gateway.rs` | not usable | Bound to laravel-rust and the PHP schema. |
| `gateway/src/api/mod.rs` error envelope | `gw:public_http.rs` (`validation_error`, `payload_too_large`), `gw:activity_http.rs` (`error`) | adapt | The new envelope `{"error":{code,message}}` has no top-level `status` and no `details` with errors per field. Orbit clients and MCP read both. |
| `gateway/src/api/mod.rs` pagination | `gw:activity_list.rs` (limit 1–200, `before_id`) | keep new | Opaque cursors are better than PHP's id paging. |
| `gateway/src/api/mod.rs` Idempotency-Key handling | `gw:public_http.rs` (`idempotency_key`, `operation_fingerprint`, `operation_replay`) | adapt | Missing in the new code. Conn retries `instance:create`, so a retry must replay its answer, not start a second Operation. |
| `gateway/src/operations.rs`, `api/operations.rs` | `gw:operation_show.rs` (`summary`: input kept to scalars of at most 512 bytes, steps, failure detail, `poll_after_seconds`); `gw:families/receipt_plan.rs`, `gw:engine.rs` | adapt (the view only) | The new view shows no steps and returns all of `input`. `receipt_plan` and `engine` are fences that PHP holds, so they are not usable. |
| Bearer auth (`api/mod.rs` `require_token`) | `gw:activity_http.rs` (`allows_serving`, the WireGuard peer check) | keep new | Omega has no WireGuard identity yet. `allows_serving` is the template for `node:access`. |
| `gateway/src/secret.rs` | none (PHP `Str::random`) | keep new | — |
| `api/nodes.rs`, `executor/{ping,node_remove,role}.rs` | `gw:families/node_tool/*` (add, remove, roles, inventory) | not usable | Receipt plans that PHP admits, run over Swamp and SSH. |
| Node bootstrap (`swamp/workflows/workflow-node-bootstrap.yaml`) | `agent:commands/node_bootstrap.rs` (base packages, managed SSH account; 577-line test file), `storage_root.rs`, `ssh_host_key.rs` | adapt (optional) | It would move bootstrap from Python and YAML into tested Rust. The Swamp workflow works today. |
| `executor/roles/{mod,runner}.rs` (`Step`, run) | `crates:host/src/{file,fs,package,unit,account_ensure,probe,lock}.rs` | adapt | The old code has more checks: exact package versions through `dpkg-query`, file owner, mode and xattrs kept on a staged swap, a unit state read back after the change, and bounded HTTP probes. 520 tests against 22. |
| `executor/roles/caddy.rs` | `agent:commands/caddy_package.rs` (pinned package, sysctl for graceful reload), `agent:commands/caddy.rs` (publication lock, reload under the lock) | adapt | The new code has no Caddy publication lock that the route converge and certificate steps share. |
| `executor/roles/runtime.rs` (static PHP, Composer) | `agent:commands/php_build.rs`, `agent:commands/php_build/*`, `agent:commands/recipe/{artifacts,store,sources}.rs` | adapt | The old code checks exact artifacts, keeps rollback copies and checks modules. |
| `executor/roles/database.rs` (PostgreSQL in Docker) | `crates:docker/src/{container,create,image,volume}.rs` (Engine API over the Docker socket) | port as is | The new code runs the `docker` command through scripts. The old crate creates from a pinned image digest and is idempotent. 76 tests. |
| `executor/roles/websocket.rs` (Reverb) | `agent:commands/websocket_runtime.rs` | adapt | The old converge builds a new release, checks the release and the unit before it stops the service, then switches `current`. It keeps the previous release and holds an install lock. 16 tests. |
| `executor/roles/instances.rs` (Incus pool, bridge, project, profile, image) | `crates:incus/src/{project,network,profile,pool,acl}.rs`; `agent:commands/ci_runner.rs` (the same reserved project, bridge, ACL and pool pattern) | port as is | The new code runs the `incus` command through shell scripts. The old crate uses the REST API with ensure and read and has fakes for tests. |
| `api/projects.rs`, `projects/rules.rs`, `db/projects.rs` | none (`gw:families/conn_tasks/project/*` covers maintenance and detection) | keep new | Ported from PHP, which is the right source. |
| `api/projects/processes.rs` (Project processes) | `gw:process_admission.rs`, `gw:process_admission/{node,digest,instance_layout}.rs` | keep new | CRUD and validation come from PHP. The unit rules are in the row for `instance/render.rs`. |
| `api/instances.rs`, `instances/setup_steps.rs`, `operations/instances.rs` | `gw:families/instance/{create,admission,default_readiness,run_steps,environment}.rs` | keep new | The old files are receipt graphs that PHP admits. |
| `executor/instance/{mod,incus}.rs` (container, fetch, checkout, start) | `crates:incus/src/{instance,snapshot,read,exec,api}.rs`; `crates:instance/src/{lib,fetch,checkout,start,stop}.rs`; `crates:git/src/{fetch,checkout}.rs` | port as is (incus, git); adapt (instance) | The new code runs the `incus` and `git` commands and parses their output. The old code uses the REST API with a bounded answer size, finds a repeat and only completes what is missing, and shifts the id map back (`shift.rs`). It also sets up the guarded NIC and ACL. 508 tests against 13. |
| `executor/instance/env.rs` (`.env` merge) | `crates:instance/src/env.rs` | ported | Ported today, with credit to the old file. Add the old `tests.rs` cases for it (77 old tests, 4 new). |
| `executor/instance/render.rs` (web and process units) | `gw:process_admission/node.rs` (`render`, `quote_argument`, `directive_path`, `environment_key`, `valid_mount`); `agent:commands/processes.rs` (`stage`, `activate`) | adapt | The new code writes the unit directly. The old code writes a candidate, checks it with `systemd-analyze verify`, activates it and keeps a backup. |
| `executor/route.rs` (render, candidate, validate, swap, reload) | `gw:route_publication/caddy/routes.rs` (`ordinary`, `service_proxy`, `websocket_handler`, `container_wake`), `gw:route_publication/caddy.rs` (`render_catalog`); `agent:commands/caddy.rs` (lock, reload) | keep new; adapt parts | The new code is the right size for slice 2. Take the lock now. Take `websocket_handler` with `instance:websocket:add`, and the wake handlers with sleep. |
| `api/routes.rs`, `db/routes.rs` | `gw:route_create.rs`, `gw:route_destroy.rs`, `gw:families/core_ops/route_target_set.rs`, `gw:route_publication.rs` | not usable | Admission is bound to PHP. |
| `executor/database.rs` (SQL through `docker exec psql`, SCRAM) | `crates:host/src/postgres.rs` (database, role and grant ensure with `expected_owner`, password from a file, state read back after a change, conflict codes); `gw:families/database/user_create.rs` (`scram`) | adapt | `scram` exists twice: `gw:families/database/user_create.rs:101` and `executor/database.rs:48`. Keep one, with tests. The old ensure functions are idempotent; the new SQL is a single run. 17 tests against 5. |
| `api/databases.rs`, `db/databases.rs` | `gw:families/database/{validation,public_create,public_server_create,user_public}.rs` | keep new | Both follow the same PHP rules. The old version copies Laravel's MessageBag quirks. |
| `api/websockets.rs`, `db/websockets.rs` | `gw:families/core_ops/websocket_admission.rs`, `gw:families/core_ops/websocket_admission/rotation.rs` | keep new | Admission through the PHP worker. Take only the rotation rules when rotate is added. |
| `executor/websocket.rs` (registry publish, Pusher-signed check) | `agent:realtime.rs` (Pusher handshake and auth), `gw:route_publication/caddy/routes.rs` (`auth_signature` matchers) | keep new | Small and does the job. |
| `agent/src/observer/mod.rs` (heartbeat) | `agent:facts.rs`, `agent:packages.rs`, `agent:metrics.rs`, `agent:checkouts.rs` | adapt later | Needed for the Orbit HUD in slice 3 and for richer node state. |

## 2. Slice items not built yet

| Item (slice) | Old Rust that covers it | Target | Verdict | Reason |
| --- | --- | --- | --- | --- |
| `node:converge`, `node.converge`, `node.role_converge` (2) | `agent:commands/role_prerequisites.rs` (idempotent packages per role, refuses on a path conflict, with a 321-line test file), `agent:commands/recipe.rs`; `gw:families/node_tool/{converge,roles}.rs` | `executor/role.rs`, `api/nodes.rs` | adapt (agent); not usable (gw) | `gw:converge.rs` is a 13-line stub on PHP. On the Gateway side, converge sends `role.add` again for each role. |
| `instance:deploy`, `instance.deploy` (2) | `swamp/ansible/tasks/instance-container-phase.yml` (phases `start`, `probe`, `fetch`, `checkout`, `processes`, `seed`, `check`; the `.git/orbit-deploy-steps` skip; the geometric repack; the default clean); `gw:families/instance/deploy.rs` (dirty and diverged refusals); `gw:families/instance/default_readiness.rs` (`instance.default_seed_in_flight`) | `agent/src/executor/instance/{phases,machine}.rs`, `gateway/src/operations/instances.rs` (`deploy`), `gateway/src/api/instances.rs` (`deploy`, clone refusal) | done | One whole action whose phases skip what is done. Left out: `agent:commands/dev_deploy.rs` (`flock` on a host checkout) and `agent:commands/deploy_step.rs` (redacted step output), which serve host checkouts; the receipt plan; the PHP/nested-fleet/proof-seed phases; Orbit's automatic policy (slice 4). |
| `instance:database:add`, `instance:database:remove` (2) | `gw:families/instance/connection_environment.rs` (writes connection keys into a running dev container); `crates:host/src/dotenv.rs` (`dotenv.ensure` with `at`: staged publish that keeps owner and mode) | `api/instances.rs`, `executor/instance/` | adapt (gw); port as is (dotenv) | `dotenv.ensure` changes only the named keys, which is what DB_* and REVERB_* need. |
| `instance:websocket:add`, `instance:websocket:remove` (2) | `gw:families/instance/alias_intents/attachments.rs`; `gw:route_publication/caddy/routes.rs` (`websocket_handler`); `crates:host/src/dotenv.rs` | `api/instances.rs`, `executor/route.rs` | adapt | Same pattern as the database attach, plus a Reverb proxy on the Route. |
| `process:list/create/start/stop/restart/destroy/logs`, `process.*` (2) | `agent:commands/processes.rs` (status, control, stage, activate, remove, logs; acts only on units and containers with the Process marker), `crates:host/src/{unit,unit_once,unit_parity}.rs`, `agent:logs/journalctl.rs` (cut rule shared with `process.logs`, 14 tests); `gw:process_admission/*` | new `executor/process/`, `api/processes.rs` | port as is (agent); adapt (gw render) | The largest unbuilt block that already has working Rust. `gw:families/core_ops/process_*.rs` are 8-line stubs. |
| `process.install_instance_definitions` (2) | `gw:families/instance/clone/members.rs` (installs disabled, stopped host Processes and timers once the environment is ready) | `operations/processes.rs` (`prepare_instance_processes`), run inside the agent's `instance.create` and `instance.deploy` | done | Records and `removing` marks in the Gateway; the install is a phase of the whole action. |
| `activity:list`, `activity:show` (3) | `gw:activity_list.rs` (filters, limit, order), `gw:activity_http.rs`, `gw:read_audit.rs`, `gw:sanitizer.rs` | new `api/activity.rs`, `db/activities.rs` | adapt | The contract and filters port. Drop the PHP compatibility: PCRE2, `php_json`, PHP array semantics and laravel db. The new Gateway has no activities table and records no Activity yet. |
| `mcp:tools` (4) | `gw:mcp.rs` | new `api/mcp.rs` | adapt | It already does what slice 4 asks: `initialize` version negotiation, `tools/list`, `tools/call` as an inner request, JSON-RPC error codes, 202 for notifications, no SSE. Replace its fixed tool list with the route table. |
| `conn:environment:session`, `conn.session_hold` (4) | `crates:host/src/conn.rs` (`conn.session.issue` and `conn.pairing.issue` through `conn-server`'s CLI, with binary ownership checks and sealed tokens); `gw:families/conn_tasks/conn/public/held_session.rs`, `gw:families/conn_tasks/conn/http.rs` | `executor/conn.rs`, `api/conn.rs` | port as is (agent); adapt (gw) | Replace the sealing with the NATS reply until nodes have keys. |
| `conn.pairing_revoke` (4) | `gw:families/conn_tasks/conn/public/pairing/revoke.rs`, `gw:families/conn_tasks/access_revoke.rs` | `operations/` | adapt | Revision-bound cleanup of a provider's sessions. |
| `env:update`, `instance.sync_environment` (4) | `gw:families/instance/environment.rs` (key rules, size budget, encrypted merge), `gw:families/instance_fleet/instance_sync_environment.rs`; `crates:host/src/dotenv.rs`; `agent:commands/environment.rs` (writes `.env` as the Instance user, follows no links) | `api/env.rs`, `executor/instance/` | adapt (gw); port as is (dotenv) | Replace `laravel::crypt` with the Gateway's own key, such as AES-GCM. |
| `github:token` (4) | `gw:github_app.rs` (RS256 App JWT through `ring`, `repository_token` with permissions), `gw:forge_urls.rs` | new `gateway/src/github.rs` | port as is (minus the settings read) | Pure functions, plus one `reqwest` call. |
| `node:access:add`, `node:access:remove` (4) | `gw:activity_http.rs` (`allows_serving`: gateway role, serving host, edge to the Gateway, edge to the node) | `api/nodes.rs`, `db.rs` | adapt | Port the rule order and store the edges in Omega's SQLite. |

## 3. Shared building blocks

| Building block | Old path | Lands in | Verdict | Reason |
| --- | --- | --- | --- | --- |
| Error and response envelope | `gw:public_http.rs` (`validation_error`, `payload_too_large`), `gw:activity_http.rs` (`error`, `Answer`) | `gateway/src/api/mod.rs` (`ApiError`) | adapt | Add `status` and `details` with errors per field, so MCP and Conn get Orbit's shape. |
| Idempotency and replay | `gw:public_http.rs` (`idempotency_key`, `operation_fingerprint`, `operation_replay`) | `api/mod.rs`, `operations.rs` | adapt | Needed for the Conn `instance:create` retries in slice 4. |
| Pagination | `gw:activity_list.rs` | `api/mod.rs` | keep new | The cursor design is already better. |
| Secret sanitizer | `crates:contract/src/redact.rs` with the golden corpus `agent:../tests/redaction_cases.json`; not `gw:sanitizer.rs` | new `crates/redact` or `proto` | port as is | `redact.rs` uses plain `regex` and is tested against the shared corpus. `sanitizer.rs` needs PCRE2 and PHP array quirks. Use it for Activity, `process:logs` and step output. |
| Operation and receipt types | `crates:orbit-nats/src/{machine,ids,crypto,seal}.rs`; `crates:executor-core/src/order.rs` | `proto` | adapt later | Bring them with node identity: signed orders, nonce and expiry, sealed secret output. |
| Operation view | `gw:operation_show.rs` (`summary`, `public_input`) | `api/operations.rs` | adapt | Steps, trimmed input and failure detail. |
| Caddy route publication | `gw:route_publication/caddy/routes.rs`, `gw:route_publication/caddy.rs`; `agent:commands/caddy.rs` | `agent/src/executor/route.rs` | adapt (parts) | The lock now. The websocket and wake handlers when those features land. |
| Incus wrappers | `crates:incus` (REST client `api.rs`; `instance`, `snapshot`, `project`, `network`, `profile`, `pool`, `acl`, `volume`, `exec`; `fake.rs` for tests); then `branch:incus` (`local`, `image`, `snapshot_rename`, graceful stop, read additions) | `crates/incus`, called from `executor/instance` and `roles/instances.rs` | ported | No `executor-core` dependency. Brought up to the branch on 2026-12-07; see section 4. |
| Host primitives | `crates:host` (`file`, `line`, `dotenv`, `json`, `unit`, `unit_once`, `package`, `account_ensure`, `acl`, `probe`, `postgres`, `trust`, `lock`, `fs`) | `crates/host`, called from `roles/runner.rs`, `executor/instance`, `executor/database.rs` | ported (part) | The lock guard came from `branch:host` on 2026-12-07. The branch's other host work sits on its guest-staging layer; see section 4. |
| Docker | `crates:docker` | `crates/docker`, called from `roles/database.rs` and `executor/processes/docker.rs` | ported | Engine API instead of the `docker` command. Nothing from `branch:docker` yet; see section 4. |
| Git | `crates:git` (`fetch`, `checkout`, `read`); then `branch:git` (`fetch`, `checkout`, `read`, `bundle`, `blob`, `tree`) | `crates/git`, called from `executor/instance` | ported | Its `Guest`/`at` support covers Git inside a container. Brought up to the branch on 2026-12-07; see section 4. |
| Facts, packages, metrics | `agent:facts.rs`, `agent:packages.rs`, `agent:metrics.rs` | `agent/src/observer/` | adapt | Read-only and start no program. Needed for the HUD in slice 3 and for `gateway:status`. |
| Logs | `agent:logs/journalctl.rs`, `agent:logs/mod.rs` | `executor/process` | adapt | One cut rule for `process:logs` and for live tails. |
| SCRAM verifier | `gw:families/database/user_create.rs` (`scram`) | `executor/database.rs` | keep new | Duplicate. Keep one copy and add the old test vectors. |
| GitHub App token | `gw:github_app.rs` | `gateway/src/github.rs` | port as is | See `github:token`. |
| Firewall | `crates:firewall` on `feat/gateway-rust-migration` (`nl`, `nft`, `kernel`, `policy`, `store`), `gw:firewall_policy.rs` | `crates/firewall`, `agent/src/executor/firewall.rs` | ported (slice 5) | The netlink encoder as is; the rule matches and read-back; `FirewallRuleOrder`. Left out: the ufw path, the whole-node policy (enforce and shadow, confirm, generations, `WireGuard` floor). |
| WireGuard hub, peer and peer DNS; private DNS | `agent:commands/{wireguard,wireguard_peer,peer_dns}.rs`; PHP `WireGuardServerConfigRenderer`, `PeerDnsPolicy`, the private DNS listener and catalog; Swamp `node-converge-hub*.yml` | `agent/src/executor/vpn/` | ported (slice 5) | Hub render, keys, peer render and restore, `post_up`, uplink rules and their tests; the listener's answer rules on hickory-server. Left out: the peer transaction and recovery records, the underlay DNS migration, the hub source unit and LAN SSH, `vpn_ordering`. See `dev/vpn-contract.md`. |

## 4. The agent crates on `feat/gateway-rust-migration`

Compared on 2026-12-07 with `git diff origin/main origin/feat/gateway-rust-migration -- apps/agent` (`e3644ad`). Each Omega file was merged three ways (base `crates:`, ours, theirs `branch:`, all through rustfmt first), so Omega's changes stayed: whole actions, the configurable prefix, content handed over in memory, and no signed orders, journal or capability report.

### Ported from the branch

| Old path (`branch:`) | New path | What came over | Tests |
| --- | --- | --- | --- |
| `git/src/{fetch,checkout,read,bundle}.rs`, `git/src/lib.rs` | `git/src/` | fetch mirrors tracking heads and takes a private credential in memory (`fetch_with_private`); fetch and checkout run as a named non-root host account; checkout holds the work tree lock (a `flock` guard that unlocks explicitly) and checks the revision it recreates; the work tree read answers `tracked`, `head_tree`, `index_flags`, `source_identity`, `excludes_file` and untracked pages; a bundle from a repository inside an instance | 96 → 107 |
| `git/src/{blob,tree}.rs` | `git/src/{blob,tree}.rs` | one blob at a revision; one tree page (the untracked pages use it) | in the above |
| `incus/src/local.rs`, `local_tests.rs`, `api.rs` (`envelope`, `stream`) | `incus/src/` | `Local`: one command in a container through the exec websockets; its output stays in memory and never in Incus's log folder | 179 → 193 before `f16c6c1`'s volume tests; 203 pass with them |
| `incus/src/image.rs` | `incus/src/image.rs` | `image_read`: one local image by fingerprint or alias | in the above |
| `incus/src/{instance,snapshot,read,device,exec,fake}.rs` | same | a graceful stop that forces a non-ephemeral instance after its grace; copies that take the snapshot's profiles and isolation (`inherit_snapshot_settings`); `snapshot_rename` and `created_at`; reads of `last_used_at` and an interface's global IPv4 addresses; device `grow_only` and the guarded read-only bind | in the above |
| `host/src/lock.rs` (`FileLock`) | `host/src/lock.rs` | `lock_exclusive` answers a guard that unlocks on drop; closing the file alone leaves the `flock` held while a forked child shares it. The role lock uses it. | 160 → 161 |

Proof (2026-12-07): a throwaway Ubuntu 26.04 Incus container on Beast (`mvrbr0`, its own btrfs pool) ran `nats-server -js`, the Gateway and the agent from this branch's release build. `node:add` to itself succeeded; `node:role:add app-dev` succeeded (the first run stopped at `instance.host_unavailable` until `/var/lib/orbit/instance-pool` existed on the btrfs root); `node:role:add database` installed Docker; `instance:create` of a package Project's `default` (octocat/Hello-World, `master`) took 11.4 s through image, fetch, checkout and seed; a copy on branch `test` took 8.2 s from the seed; `instance:destroy` of the copy removed it. The container and pool were deleted afterwards.

### Left out, and why

| Old path (`branch:`) | Why |
| --- | --- |
| `git/src/{merge,push,snapshot,cleanup,ref_move/*}.rs`, `git/src/reference.rs`, `git/src/config.rs`, `git/src/history.rs`, `git/src/export.rs`, checkout's `guarded_rename` | Conn task work (commit, merge, push, guarded branch rename) and the export scan. No Omega slice uses them; `history.rs` needs `executor-core`. |
| `incus/src/{push,listener}.rs` | Remote Incus migration. Omega moves an Instance as its export over the NATS object store (`executor/instance/transfer.rs`). |
| `incus/src/launch.rs` | Same job as Omega's `incus/src/create.rs` (a stopped container from a local image). |
| `incus/src/{volume_snapshot,list,config,acl_read}.rs`, `features()` | Nested-fleet volume snapshots and listings, the capability report. (`volume` and `volume_read` came to Omega separately, in `f16c6c1`.) |
| `docker/src/{container,api,volume}.rs` changes | They serve the journal: `Attempt`, journaled restart, `replay`, `parity`; `exact_*` reads for the database ACL and Conn work; `unlabelled` for older Orbit volumes (a compatibility path). Omega's docker crate already reads health and parks a replaced container. |
| `docker/src/{process,promtool,pull}.rs` | `analytics.update` Process containers and Prometheus checks; Omega's docker Processes take pinned digests through `image_ensure`. |
| `host/src/{file,dotenv,read,probe,unit,package,account,guest,at,fs}.rs` changes | Each one calls the guest-staging layer (`guest_stage`, `guest_directory`, `guest_file_move`, `guest_metadata`, `private_file`, `conditional`, `file_revision`) or `executor-core`; the probe adds reqwest and network namespaces. Omega's `unit_ensure` already waits for a queued start or stop, and its `package_read` and `new_dependencies` cover the branch's `verify_only`. |
| `host/src/{laravel_cache,phpactor_index,vite_node,php_version,grafana}.rs` | PHP and app tooling, and Grafana, tied to Orbit's PHP side. |
| `firewall/src/{owned,plan}.rs`, `tests/gateway_input.rs` | The ufw path, a port of the Swamp `plan.ts`. |
| `executor-core`, `executor`, `orbit-nats` (`crypto`, `seal`, `machine`) | Signed orders, receipt plans, the journal and the relay (AGENTS.md). |
| `instance/src/{t3,t3_thread,t3_thread.mjs,club,fleet,work}.rs` | Conn T3 threads and nested fleets. |

### Not ported yet, needed by upcoming work

| Old path (`branch:`) | Suggested new path | For |
| --- | --- | --- |
| `firewall/src/{policy,store}.rs` (whole-node policy: generations, enforce and shadow, confirm, the `WireGuard` floor), `firewall/tests/netns.rs`, `firewall/scripts/netns-tests` | `firewall/src/{policy,store}.rs`, `firewall/tests/netns.rs` | Orbit's managed firewall rules after slice 5's operator rules. The netns tests prove the rules with real packets as root in private namespaces. |
| `firewall/src/netread.rs` | `firewall/src/netread.rs`, used by `agent/src/observer/` | Read-only `nf_tables` digest, link, address and route reads and the public `WireGuard` device state over netlink: node facts (slice 3) and VPN checks. |
| `firewall/src/dnat.rs` | `firewall/src/dnat.rs` | Reads a container's exact published port from Docker's DNAT chain, when a firewall rule names a container port. |
| `route/src/csr.rs` (with `tests/fixtures/*.pem`) | `agent/src/executor/tls.rs` | The leaf key and its request in-process through rcgen instead of `openssl` processes; it refuses an encrypted, broken or non-RSA key and keeps it. Adds `aws-lc-rs`. |
| `instance/src/guest_process.rs` | `agent/src/executor/processes/container.rs` | Transient units for one-off guest commands (setup steps, task checks). |
| `instance/src/{stop,env,prepare}.rs` changes | `agent/src/executor/instance/` | Stop with the graceful-then-force order (the incus primitive now has it); `.env` merge rules moved into `executor-core/src/dotenv_merge.rs` on the branch. |
| `host/src/{postgres_*,sql_create,sql_destroy,sql_dump,sql_load,sql_read,sql_user,sql_write,sqlite_read,database_run}.rs` | `host/src/database/` or `agent/src/executor/database/` | `database.create`, `destroy`, `import`, `read` and user grants through sqlx for PostgreSQL and MySQL, and SQLite reads (slice 5 database work; Omega runs SQL through `docker exec psql` today). Adds sqlx and tokio-postgres. |
| `host/src/{valkey,valkey_file}.rs` | `host/src/valkey.rs` | Valkey servers and their ACL users, when Valkey database servers come. |
| `host/src/{systemd_bus,unit_active,unit_failed,unit_executable,unit_guarded_stop,unit_transient,unit_transient_launch,process_unit,process_environment}.rs` | `host/src/unit/` | Unit reads over D-Bus (zbus) instead of `systemctl`, and guarded Process unit publication; for `process.*` and schedules. |
| `host/src/{caddy_publish,directory,directory_publish,conditional,file_revision,file_stat,overwrite}.rs` | `host/src/publish/` | Guarded single-file and folder publication; the basis for the branch's newer `file`, `read` and `dotenv`, and for the Caddy publication lock (`executor/route.rs`). |
| `host/src/{guest_stage,guest_directory,guest_file_move,guest_metadata,guest_dotenv_merge,private_file}.rs` | `host/src/guest/` | Guest file staging under a numeric account; with it the branch's `file.rs`, `read.rs` and `dotenv.rs` can come over. |
| `host/src/{download,executable,file_version,program_version}.rs` | `host/src/download.rs`, `agent/src/executor/tools/` | Digest-pinned HTTPS downloads in-process (today `node/scripts/fetch.sh`) and version checks for tools and runtimes. |
| `host/src/{apt,apt_apply}.rs` | `host/src/apt.rs` | The APT database and source index reads and writes behind `tool:apt-repository:*`. |
| `host/src/{wireguard,private_dns,ipv4_address,ipv4_link,ipv4_route,veth,netns,bridge,bridge_endpoint,tcp_connect}.rs` | `agent/src/executor/vpn/`, `agent/src/observer/` | Native `WireGuard` peer reads, private DNS reads and IPv4 link, address and route changes; cluster and VPN work beyond slice 5. |
| `host/src/{conn_access,local_bearer,guest_conn,guest_conn_message,guest_conn_project,guest_conn_transport,guest_task,guest_check}.rs` | `agent/src/executor/conn/` | Conn sessions, pairing revocation and task checks (slice 4). Their sealing and signed orders stay out; NATS carries the reply. |
| `host/src/{leaf_retire,trust,snapshot,observe}.rs` | `host/src/` | Certificate retirement, trust store, host snapshots and bounded platform reads. |

## Port list (biggest win first)

1. `crates:incus` → `crates/incus`. Replace the `incus` command calls in `executor/instance/{mod,incus}.rs` and `roles/instances.rs`.
2. `crates:host` (`dotenv`, `file`, `fs`, `unit`, `unit_once`, `package`, `probe`, `postgres`, `lock`) → `crates/host`, with a small `relay`/`seal` shim. Make `roles/runner.rs` steps call it.
3. Done: Instance Processes. The `process.*` actions take an `instance_id` and act in the container through `orbit-incus` exec and `orbit-host` files (`agent/src/executor/processes/container.rs`, behind `Programs` and `Files` traits in `unit.rs`). The container lines of the unit follow Orbit's PHP `SystemdProcessRenderer` and `ContainerProcesses::placed`; `process.install_instance_definitions` takes its purge of other units from `crates:instance/src/prepare.rs` and its install-stopped order from `gw:families/instance/clone/members.rs`. The old agent's `processes.rs` has no Incus code (its containers are Docker), and `crates:instance/src/guest_process.rs` (on `feat/gateway-rust-migration`) runs transient units, so neither was copied. Receipt binding, vault environment copies, presets (vite, vp-dev) and Docker Processes stay out.
4. Done: `agent:commands/processes.rs` (systemd part), `agent:logs/journalctl.rs` (one-shot read) and `gw:process_admission/node.rs` (`render`) → `agent/src/executor/process/`. `crates:host/src/unit_once.rs` was left out: its at-most-once order journal, Incus `at` and parity reads belong to the signed-order executor that Omega does not have.
5. `crates:git` (`fetch`, `checkout`) → `crates/git`, used by `executor/instance/mod.rs` and `instance:deploy`. Done: `instance.create` and `instance.deploy` are whole actions (`executor/instance/{phases,machine}.rs`), ported from Orbit's container phases; the seed goes through `next-<commit>` and a rename.
5a. Done: production release containers (slice 2). `swamp/ansible/files/instance-release-phase.py` (Orbit `main`) → `agent/src/executor/instance/release/flow.rs` (its phases and `operation.json` journal, behind a `Releases` trait with a fake); `swamp/scripts/release-container.py` and `instance-release-guest.py` → `release/node.rs` (`candidate`, `wake`, `rest`, `resume`, `retire`, `address`, the guest checkout, shared links, `public/storage` and the content digest); `release-container.py` `capacity_estimate` → `gateway/src/operations/production.rs`; `instance-release-prepare.py` (the shared volume and the unprivileged release containers) → `release/node.rs` and `roles/instances.rs`; `apps/agent/crates/incus/src/{volume,volume_read}.rs` and their tests in `resource_tests.rs` on `feat/gateway-rust-migration` → `crates/incus/src/{volume,volume_read}.rs` (`volume_ensure` gained the empty volume the shared volume needs; `NodeSystem::copies` came with it). That branch's `apps/agent/src/commands/production.rs` is the host-checkout release layout Omega does not have, so it was not ported. `gw:families/instance/rollback.rs` was read for the rollback's checks; its signed receipt plan was not copied, since Omega runs whole actions.
6. `crates:docker` → `crates/docker`, used by `roles/database.rs` and `executor/database.rs`.
7. `crates:host/src/dotenv.rs` → the Instance `.env` writes for `instance:database:add`, `instance:websocket:add` and `env:update`.
8. `crates:contract/src/redact.rs` and its corpus → a shared redaction crate for Activity, logs and step output.
9. `gw:mcp.rs` → `gateway/src/api/mcp.rs`, using the route table (slice 4).
10. `gw:activity_list.rs`, `gw:activity_http.rs` and `gw:read_audit.rs` → `api/activity.rs`, plus Activity recording (slice 3).
11. `gw:github_app.rs` → `gateway/src/github.rs` (slice 4).
12. `agent:commands/websocket_runtime.rs` → `roles/websocket.rs` (a release switch that can roll back).
13. `gw:public_http.rs` envelope and idempotency → `api/mod.rs`.
