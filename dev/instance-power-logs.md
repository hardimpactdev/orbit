# Slice 5 agent work: sleep, wake, transfer and logs (contracts for the Gateway)

The agent side is built and proven; the Gateway endpoints come after the laravel-rust move (`dev/laravel-rust-move.md`). Every action below is a normal `ActionRequest` on `<prefix>.agent.<node>.action` (`{id, kind, params}`) and answers an `ActionResult` (`{id, ok, output, error}`). Errors are strings; a stable code, when there is one, starts the string (`instance.container_stopped: ...`).

## Sleep and wake

| Kind | Params | Output |
| --- | --- | --- |
| `instance.sleep` | `{"instance_id": u64, "address"?: str}` | `{"sleep": "frozen"\|"stopped", "plan": "ready"\|"skipped", "reason": str\|null, "processes", "mapping_bytes", "ram_bytes", "swap_bytes", "residual_anon_bytes", "residual_file_bytes", "total_us", "reclaim_us", "swap_subtree"}` |
| `instance.wake` | `{"instance_id": u64, "web"?: bool (default true), "ready_seconds"?: 1..300 (default 30), "address"?, "dev_env"?}` | `{"wake": "resumed"\|"booted", "restore": "complete"\|"partial"\|"skipped"\|"not_needed", "reason", "processes", "pages_read", "pages_failed", "restore_us", "total_us"}` |

`instance.activity` is a call (`orbit_proto::rpc::InstanceActivity`), not an order: `{"instance_ids": [u64]}` (at most 1,000) answers `{"last_visit": {"<id>": unix_seconds}, "sleeping": [id]}`. The agent reads Caddy's `GET /metrics` on the admin socket (`caddy_http_requests_total{host=...}`, `metrics.per_host`) and dates a visit by the read that saw a host's count grow; a drop is a new baseline.

Errors the Gateway acts on: `instance.container_sleep_incomplete` (the container is unavailable and keeps its state: send `instance.wake`), `instance.container_frozen_unmanaged`, `instance.container_freeze_failed`, `instance.web_unready` (the sites stay on `wake.sock`), `instance.restore_readers_busy`. Both actions are safe to repeat; the agent holds one lock per Instance.

### Local wake

A development site dials `{file./var/lib/<prefix>/caddy/upstreams/route-<id>}`. Sleep writes `unix//run/<prefix>/wake.sock` into it (`caddy::Caddy::swap_upstream`, no reload), then freezes. The agent serves `wake.sock` (`crates/agent/src/wake`): it finds the Instance by `Host`, shares one wake per Instance, runs the same wake as `instance.wake` under the Instance's order hold and power lock, writes the container address back into the file, proxies the held visits, and sends `orbit_proto::PowerNotice` on `<prefix>.agent.<node>.power` (the Gateway answers `PowerNoticeReply`). A development visit waits until the wake ends; a production visit waits 10 s, then gets `503` with `Retry-After: 30`.

Idle policy is the Gateway's (`operations::idle`, `ORBIT_HIBERNATION_*`): one `instance.activity` call per node per sleep interval, sleep after 1 hour without a visit or an own Operation, a never-sleep list, switch off by default.

Files on the node: the upstream files above, sleep state in `/var/lib/<prefix>/agent/power/<id>`, and an `instance.env` kept for a sleeping Instance in `/var/lib/<prefix>/agent/dev-env/<id>.json`. `instance.destroy` removes them.

## Transfer

The archive is the container's `incus export --instance-only --compression zstd`. It travels through the JetStream object store bucket `<prefix>-transfers` (`orbit_proto::subject::transfer_bucket`, max age 1 day), so the NATS server needs JetStream and room for one export (at most 16 GiB). The node needs `zstd` and a project that allows backups; the app-dev role sets up both. The Gateway waits up to 2 hours for an export or an import (`TRANSFER_ACTION_TIMEOUT`), since the agent gives each move up to an hour.

| Kind | Node | Params | Output |
| --- | --- | --- | --- |
| `instance.transfer_export` | source | `{"instance_id", "transfer"}` | `{"transfer", "sha256", "bytes"}` |
| `instance.transfer_import` | destination | `{"instance_id", "transfer", "sha256", "bytes", "web": {"root", "application"}\|null, "conn"?}` | `{"container", "address"}` |
| `instance.transfer_restore` | source | `{"instance_id", "transfer"}` | `{"container", "address"}` |

`transfer` is 8 to 64 letters, digits, `-` or `_` (use the Operation id). Export stops the container (a frozen one is started first) and drops its sleep state; it stays on the source, stopped. Import refuses an existing container (`instance.transfer_destination_exists`), checks SHA-256 and size (`instance.transfer_archive_mismatch`), imports into the destination's pool, writes this node's bridge gateway and Mailpit port into the container (egress runtime and apt files, FrankenPHP with `web`, mail proxy services) while it is stopped (every boot of a development container writes the egress and mail files for its node too), starts it, deletes the object, and deletes only its own container when the start fails. Restore starts the source container and deletes the object; it answers once the container has an address, before its units finish starting.

Gateway flow, as Orbit's `instance:transfer` chart with Swamp replaced by NATS:

1. Admission as Orbit's (both nodes `app-dev`, distinct, Instance active and development, no other lifecycle work).
2. `instance.transfer_export` on the source. Downtime starts.
3. `instance.transfer_import` on the destination.
4. `instance.start` on the destination (units rendered with the destination's values; the bridge gateway and proxy may differ).
5. `route.caddy_converge` on the destination with the new `upstream` and `wake`, then on the source without the site. Record the new node and address.
6. `instance.destroy` on the source.

A failure in steps 3 to 5 runs `instance.transfer_restore` on the source (and `instance.destroy` on the destination when step 3 succeeded). Not moved: snapshots (a default's seed snapshots: retake with `instance.seed`) and the node's Git mirror (the next fetch remakes it).

## Logs

| Kind | Params | Output |
| --- | --- | --- |
| `instance.logs` | `{"instance_id", "application", "flavor": "development"\|"production", "lines": 1..1000}` (production: the live release, `storage` through the shared volume) | `{"lines", "logs"}`: newest lines of `storage/logs/laravel.log` (or the newest `laravel-*.log`) from at most the last 256 KiB, each cut to 8 KiB and redacted, newline-joined |
| `log.streams_apply` | `{"streams": [{"id", "lines", "source"}]}` | `{"streams": [{"id", "state": "running"\|"ending"\|"ended", "reason"?}], "refused": [{"id", "reason"}]}` |

`process.logs` stays as it is. Stream sources: `{"type": "instance", "instance_id", "application", "flavor"}` (the agent reads the container's root folder; links resolve inside the container) and `{"type": "process", "process_id", "name"}` (the unit must carry the Process marker). Stream ids are 32 lowercase hex characters. At most 16 streams; invalid entries are refused one by one.

`log.streams_apply` carries the whole list the node should serve. The Gateway sends it when a viewer opens, renews or closes a stream, and at least every 15 seconds while any stream is open; after 60 seconds without a list the agent ends every stream with `list_unavailable`. A stream the list still names after it ended is not read again; its end is sent again.

Events go to `<prefix>.logs.<node>.<stream>` (`orbit_proto::subject::log_stream`), each a JSON frame of at most 10,000 bytes (Reverb's cap, so the Gateway can relay a frame as it is):

- `{"event": "log.lines", "data": {"stream", "sequence", "lines", "dropped", "skipped", "first_done"?}}`: `sequence` starts at 1; `first_done: true` marks the end of the first lines.
- `{"event": "log.ended", "data": {"stream", "reason"}}`: `source_unavailable` or `list_unavailable`.

The Gateway subscribes to `<prefix>.logs.<node>.*`, redacts again against stored environment values, and relays to the viewer (Orbit's `live-logs.md`: leases, renew every 20 s, `closed`, `expired`, `revoked`, `agent_left`).

## Ported from old Orbit

| Old (hardimpactdev/orbit) | New |
| --- | --- |
| `apps/agent/crates/power/src/{lib,plan,pool,wake,incus,tests}.rs` and fixtures | `crates/power/src/` |
| `apps/agent/crates/contract/src/redact.rs`, `apps/agent/tests/redaction_cases.json` | `crates/redact/src/lib.rs`, `crates/redact/tests/redaction_cases.json` |
| `apps/agent/src/logs/journalctl.rs` (follow part) | `crates/agent/src/executor/logs/journal.rs` (cut rule shared with `processes/journal.rs`) |
| `apps/agent/src/logs/laravel.rs` | `crates/agent/src/executor/logs/laravel.rs` (opens inside the container root) |
| `apps/agent/src/logs/limits.rs`, `events.rs` | `crates/agent/src/executor/logs/{limits,events}.rs` |
| `apps/agent/src/logs/controller.rs`, `mod.rs` | `crates/agent/src/executor/logs/{controller,mod}.rs` (list by action, events on NATS) |
| `apps/agent/src/commands/application_log.rs` | folded into `instance.logs` through the Laravel tail |
| `apps/agent/src/commands/hibernation.rs` (`times`, marker) | `crates/agent/src/caddy/metrics.rs` (`instance.activity` call) |
| `gw:route_publication/caddy/routes.rs` (`container_wake`, `activation`) | `crates/agent/src/wake` (`wake.sock`) |
| `gw:families/instance/transfer.rs` (digest-bound relay, 16 GiB) | `crates/agent/src/executor/instance/transfer.rs` (container export over the object store) |
| `feat/gateway-rust-migration`: `apps/agent/crates/power/src/{incus,lib,tests}.rs` (project-scoped operation wait, `Incus::at`, the stopped-and-same-container check after a swap-full stop, `has_frozen_limits`) | `crates/power/src/{incus,lib,tests}.rs` |
| `feat/gateway-rust-migration`: `apps/agent/crates/contract/src/redact.rs` (bare GitHub tokens, wrapped error-box pieces, JWTs, `redact_credentials`) and its corpus cases | `crates/redact/src/lib.rs`, `crates/redact/tests/redaction_cases.json` |

Left out: the branch's `SleepGuest`, `BoundIncus`, `sleep_bound` and `SLEEP_TARGET_CHANGED` (the Gateway pinned the guest's project, name and UUID in a signed order; Omega's agent reads the guest and sleeps it in one action under its per-Instance lock, and its Gateway records no Incus UUID); the branch's `firewall` fact in `apps/agent/src/facts.rs` (it reports the whole-node nftables policy status file and the ufw backend flag, both left out of Omega's firewall); the power crate's legacy Python helper discard and its executor-core journal tests (Omega has no signed-order executor); the nested-fleet "never stop" rule (Omega has no nested project); the Docker log source (Omega has no Docker Processes); Schedule log sources (out of scope); `hibernation.rs` dependency prune and restore (host checkouts only); `commands/instances.rs` Laravel route inspection (not needed by these actions); `instance.complete` and `instance.restore` (their node work is `instance.start`, `route.caddy_converge` and the database actions, which exist); `instance.mail_update` (needs the node Mailpit endpoint and forwarders, not built in Omega).
