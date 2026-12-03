# Gateway worker supervision and queue recovery

Native workflow `gateway-supervisor-routing` passed on Beast instance 4225 on both the combined Firewall/Activity source and its dashboard-notification successor. The later run applied the candidate's notice-table migration before serving requests. Each run passed ten steps, including five native assertions and cleanup. [Per-step expectations, stdout, artifact versions, digests and failed preflights](evidence.json)

| Candidate | Source | Native run |
| --- | --- | --- |
| Combined Firewall/Activity | `d6ddee897d66` | `cfa5c66d-7378-4016-a652-65b2d84e7a4c` |
| With dashboard notifications | `46688d5f36a5` | `879eb818-f28f-469e-b67f-ddaa611696b0` |

On the dashboard candidate, ordinary PHP HTTPS admitted Rust-owned `firewall.allow` #2. Its JetStream start redelivered while the worker was stopped. After the route switched back to PHP and Horizon drained, PHP accepted `process.start` #3. The target received no order until Horizon returned. The queued job UUID `2cb080d9-00d8-4eed-84f7-627c25b2c5cb` survived a graceful Valkey restart, with the same serialized Operation ID in database 1. Horizon completed that job on `gateway/operation-starts`. Its single signed order started the target service once while #2 remained queued.

Once the executor was paused, Rust resumed and published one allow order for #2. Killing the worker with SIGKILL caused the private systemd manager to start a new process after two seconds. Its PID changed from 252 to 265 and its restart count rose from zero to one. The resumed executor reported one applied receipt, #2 succeeded, its keyed retry returned #2 and the target served HTTP 200. Both JetStream ACK backlogs drained. With Rust stopped again, PHP `firewall.remove` #4 completed through Horizon, the target removed both address-family rules and port 8443 timed out. The three distinct admissions each produced one Operation and one target order. The keyed retries reused their original IDs.

The Gateway manager ran four service units as `orbit` in the fixture. PHP sent its real systemd readiness notification. Laravel Horizon used the shipped queue configuration, registered connection lookup and documented restricted `gateway-queue` permissions. A separate local admin credential inspected Valkey settings. A preliminary fixture with its default user disabled lost a queued job during AOF replay on Valkey 9.0.4. The accepted runs used Orbit's documented password-protected default admin, which matches `ValkeyAcl::file()`. The Gateway had one authenticated PHP subscriber for machine-bus work. [Gateway queue configuration and ACLs](../../../../docs/reference/gateway-queue.md)

This was a private systemd manager and adapted units on one nested Gateway. Valkey bound to namespace loopback with AOF and no eviction. FPM/Caddy and NATS ran in the private harness. The run covered graceful Valkey restart and forced Rust process loss. Deployed release activation, reboot, multi-node failover, power loss, queue backlog under load and the host's service installation remain open. Dashboard subscriber assertions belong to the separate dashboard proof.

## Reproduce on 4225

Use the release executable built from the given source. The stage script creates a fresh `/home/orbit/sup-proof` and refuses a pre-existing directory. The native workflow accepts an unused fixture name with the `wr-sup` prefix.

```bash
proof=spikes/laravel-rust-queue/swamp/supervisor-routing
"$proof/stage" 46688d5f36a575a6aef37711a60bdb46fd0b048a /path/to/that/release/executable
"$proof/swamp" workflow validate gateway-supervisor-routing --json
"$proof/swamp" workflow run gateway-supervisor-routing --input fixture=wr-sup-review --json
```

The two accepted Swamp histories remain under `/home/orbit/supervisor-proof-history/<run-id>/repo` on `nested-gateway`. The stage tree, temporary release copy, fixture credentials, queues, scopes and processes were removed. The nested host's IPv4, IPv6 and UFW configuration fingerprints matched before and after both runs.
