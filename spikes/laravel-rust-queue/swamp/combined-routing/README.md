# Firewall and Activity on one Rust Gateway release

On Beast instance 4225, the ordinary PHP Gateway served a streamed MCP batch containing `firewall-list` and `activity-show`. Both calls returned the same data in all four configurations. The comparison normalized generated request UUIDs. Separate listener logs identified the backend for each call. Every batch left the single seeded Operation intact. [Case observations](activity-observations.json)

| Activity | Firewall | Private Rust listener that received a request |
| --- | --- | --- |
| PHP | PHP | Neither |
| Rust | PHP | Activity |
| Rust | Rust | Activity and Firewall |
| PHP | Rust | Firewall |

All three native workflows used release binary `fecd3f713206fe3ad755cbdb825f3ad0113f1841647b6cf2d44eb60b3c9e1265`. Candidate source and proof harness are pinned at `d6ddee897d66b9824a6813aa3e780d866e62ec7f`. The two harness fixes after `e7fc9a697c` changed fixture setup and readiness checks. Their failed preflight runs are retained in the evidence. [Run IDs, recorded outputs, assertions and hashes](evidence.json)

| Workflow | Native run | What passed |
| --- | --- | --- |
| Activity public routing | `ff1f9b10-ca33-494c-beaf-5f4732701425` | 67 Activity observations against stock PHP and rollback, plus four two-family batches. Both reads recovered when PHP took over with the Activity socket offline. |
| Firewall public routing | `6d644692-e7d1-468d-aaec-4a174ed0db0d` | All four firewall actions over HTTP, direct MCP, search MCP and CLI. Seven control checks and nine rollback and input checks also passed. |
| Firewall worker recovery | `1c584ff6-fcca-44f9-ac65-6fd024678505` | All 15 steps passed. On authenticated NATS the PHP consumer retained the Rust start and receipt across two worker outages. A PHP Process started once during the outage. After rollback PHP removed the firewall rule with Rust offline. Port 8443 went from timeout to 200 and back to timeout. |

The Activity run used two Rust listeners, a single PHP front door and one SQLite database. The firewall public route run used its standalone private engine. The worker run used PHP's durable consumers, a separate Rust worker and one real executor. Each had its own disposable runtime state. No production service or panel was changed. The host firewall fingerprints matched before and after the rehearsals. Fixture processes and data were removed and the native histories were retained under `/home/orbit/activity-proof-history/combined-d6ddee897d/repo` on `nested-gateway`.

On the candidate, Gateway Pest passed 409 tests with 1,386 assertions, CLI Pest passed 72 with 311 and Rust passed 60 tests. Scoped Pint and PHPStan, release Clippy and documentation lint passed. The repository task check stopped at CI planning because `spikes/` is unregistered.

The next firewall release gate is live dashboard updates. PHP broadcasts firewall and Operation changes when a websocket role is active. Rust currently persists the records for polling. The candidate also needs coverage for targets that require PHP's Swamp execution path and a rehearsal under the intended service supervisor and queue configuration.

## Repeat on 4225

Check out the pinned candidate on 4225. Run the two stage scripts from the checkout root. The first builds the release and creates a new native repository. The second stages the same binary and PHP tree for both firewall runs. It rewrites only the workflow bundle paths.

```bash
s=spikes/laravel-rust-queue/swamp
"$s/activity-routing/stage" HEAD /tmp/paired-gateway-build
"$s/combined-routing/stage-firewall"
```

As the nested repository owner `orbit`, use the existing Swamp identity in `/home/orbit/activity-proof-4225/repo`. Run each workflow with a fresh fixture name.

```bash
swamp workflow run activity-family-ingress --json
swamp workflow run fw-family-ingress --input fixture=fw-routing-repeat-pair --json
swamp workflow run fw-worker-routing --input fixture=wr-repeat-pair --json
```
