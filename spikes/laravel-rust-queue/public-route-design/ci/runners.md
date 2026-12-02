# CI runner view R2

[Annotated chart](runners.mmd) · Draft for Instance 4225. `GET /api/v1/ci/runners` is the distinct synchronous web/API snapshot. It uses active CI-role Nodes, recorded capacity, live proof-copy ownership and the latest stored metrics facts. The GitHub adapter reads the configured repositories' self-hosted jobs for 48 hours. On a runner cache miss with active CI Nodes, PHP queries Prometheus through Grafana on the configured Metrics Node. Source failures are part of the HTTP 200 data, including absent runner state, missing App and per-repository GitHub errors.

## Candidate and runtime replacement

First scope is an ordinary Gateway-authorized runner request using the stock collectors, including absent, stale and partial source results. PHP continues to own authority, repository-selection and credential custody, the GitHub job and Prometheus caches, the exact Proof copy eligibility and places rule, and the stored metrics projection. Give the private Rust aggregator typed source snapshots from that call, including authoritative places inputs/results and the unmodified provider error, truncation and timestamp fields. Replace the PHP runner/job joins, current job selection, ordering, medians, counts and response assembly in `ShowCiRunnersAction`. Bind every snapshot to the same admitted request and time origin. Use the existing provider calls once. Keep the 60-second GitHub answer, the 10-second Prometheus cache and the greater-than-60-seconds stale threshold. The GitHub budget bounds fresh workflow file and uncached job reads. Its run paging and timing behavior stay with the existing adapter.

On a GitHub answer-cache hit the PHP collector returns the cached answer. On a miss without App credentials it returns `github.app_missing`. On other misses it may resolve an installation with one GitHub GET and mint with one GitHub POST per required token. The Actions token is lazy per repository and the Contents token is separate for workflow files. Workflow, run and job pagination and cache decisions can add provider calls. PHP owns signing, scoped tokens and HTTP. No credentials enter the Rust aggregate. Cache warmth, configured repositories and pages determine the actual GitHub count.

On a Prometheus state-cache hit there are zero Grafana requests. On a miss with CI Nodes and usable stored credentials, a cold datasource lookup adds one `GET /api/datasources` before one proxied query. An already resolved datasource uses only the query. A failed query clears the client's cached connection selection, and unavailable values retain their stock inline error. Host metrics enrichment reads stored facts and the dedicated local liveness file cache. The existing Proof rule calculates places from validated runner busy counts and copy occupancy in PHP.

The proposed path adds one Gateway-local aggregation request/response. The chart has six numbered steps with both provider caches warm and nine through both cold logical collector branches. The cold GitHub arrow represents variable fan-out, and Grafana's own forwarding is inside the existing proxy. Shared PHP Activity sampling and provider cache updates retain their existing handling. No signed order, Operation or proof dispatch belongs to the CI read contract. These are source and design counts. Candidate measurements remain withheld.

## Proposed ordinary comparison

Use one ordinary WireGuard GET per leg on equivalent state with one CI Node, a busy runner and one live proof copy. Supply fixed stock-adapter fixtures with a stale Prometheus sample, current and completed jobs, and a second repository marked truncated. Compare the full wire snapshot with pair-local time and request ID normalized, including capacity, timestamps relative to the fixture clock, job order, statistics, no-store and inline statuses. Record cache hits, actual upstream requests including token acquisition and Grafana discovery where applicable, the private exchange, and unchanged product-owned durable state and confirm no product dispatch. The comparison is proposed.

## Exact source pins

Stock checkout `1cb521c36259c51b1402d4e42b0bc3e070b19b23`.

| Blob | Path |
| --- | --- |
| `fa67edae41e285d5b723219f9d08a72f4547b0f4` | `apps/gateway/routes/api/ci.php` |
| `0c1814171dd2a328fceb18df6ebfbb48b3fe9ca5` | `apps/gateway/app/Http/Controllers/Api/CiRunnersController.php` |
| `582b277f29c069a43791169d30255acbcf702130` | `apps/gateway/app/Actions/Ci/ShowCiRunnersAction.php` |
| `bcc444eb1e2025756bd78855de7c182f8abf3d5b` | `apps/gateway/app/Infrastructure/Metrics/PrometheusCiRunnerStates.php` |
| `4ed14c10592559a9c29a4e2458b70fe12e9700bd` | `apps/gateway/app/Infrastructure/GitHub/GitHubActionsJobs.php` |
| `63c62f9d8d0b81b0201695f683d91340ef380af6` | `apps/gateway/app/Domain/Proof/ProofCopyHosts.php` |
| `4a99ca56a3b675bd77121f46ea0fba6d21a16c65` | `apps/web/src/api/ci.ts` |
| `ac257fa865fb2b2d5c27b5a25bcbe8342d8ebad8` | `docs/reference/ci-runner-view.md` |
| `03643aa15e7dc67d1564d9d6b58747c4a54e98ca` | `docs/reference/web-app.md` |
| `15f43c9cddde5bf7b296793ec2cebacb593ae407` | `apps/gateway/app/Infrastructure/GitHub/GitHubActionsReader.php` |
| `9b19fb54a170fff955c84c4795eca8477d9b3e0f` | `apps/gateway/app/Infrastructure/Metrics/GrafanaPrometheusClient.php` |
| `0722a42207af2c8425e0711e8ec5cd89d8fa4988` | `apps/gateway/app/Infrastructure/Metrics/NativeMetricsCredentialManager.php` |
| `7d28cd3a5552ca0be5b59977bc53f7d796b1835b` | `apps/gateway/app/Actions/Nodes/ShowNodeMetricsAction.php` |
| `7531b1a76b6f79876850ab65388ffc024ffb9a8b` | `apps/gateway/app/Infrastructure/AgentView/CacheAgentStateView.php` |
| `a964990a1bb2484b259c55bb081fd94a8c64020a` | `apps/gateway/app/Http/Middleware/RecordCommandActivity.php` |
