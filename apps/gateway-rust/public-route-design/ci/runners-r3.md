# CI Runners R3

Draft for Beast 4225. `GET /api/v1/ci/runners` is the synchronous Web/API runner view, outside the 132 durable calls. The stock contract has no CLI or PHP SDK counterpart. R3 follows parent decision `965b2f5772c71bf065ddb3db30e1c564bce2ad8b` and review blob `947fe8ce496591d443b050d0ef4f5c3203b7fdd6` at `spikes/laravel-rust-queue/ci-runners-r2-parent-review.md`. R2 is preserved at commit `b67ebf7edbfbc0c04aa0f16502a93d4babdc5042`, chart blob `da238b5becf227fa280ef6d491369d9477ddb299` and brief blob `922036e83edc9e5f8d7e85bb9fff79072c34c6d9`. [R3 chart](runners-r3.mmd) · [R2 chart](runners.mmd) · [R2 brief](runners.md) · [Public contract](../../../../docs/reference/ci-runner-view.md)

## Admission and capture order

PHP assigns the request ID, resolves the active WireGuard peer from `REMOTE_ADDR` and applies `RequireNodeAccess` with `ServingNode::Gateway`. The resolver requires exactly one active Gateway Node with an active Gateway role, and the stock authorizer applies its ordinary directed-access and Gateway-authority rules. Refused admission keeps its stock envelope. The normal GET Activity wrapper looks up the caller and prepares the unsaved row. On completion it retains failures and samples successful reads through the existing 60-second key. The Activity observer and configured after-response notice delivery stay on that path. [Route](../../../../apps/gateway/routes/api/ci.php) · [Gateway resolution](../../../../apps/gateway/app/Http/Authorization/ServingNodeResolver.php) · [Activity](../../../../apps/gateway/app/Http/Middleware/RecordCommandActivity.php)

After admission, `ShowCiRunnersAction` captures the public clock for UTC `generated_at`, then selects Nodes with an active `ci-runner` assignment ordered by name. That role predicate is the selection criterion, independent of the Node's own lifecycle. PHP reads GitHub jobs even when the selection is empty. It reads Prometheus only for a nonempty selection, then executes the bulk copies and Metrics fact queries in that order. The empty selection still reaches both bulk queries. GitHub reads its own budget and window clocks inside the collector. [Stock action](../../../../apps/gateway/app/Actions/Ci/ShowCiRunnersAction.php)

## Provider and cache boundaries

`GitHubActionsJobs::read` checks the 60-second `orbit:ci-runners:jobs` answer cache. An array hit hydrates the typed result and bypasses the App and upstream. A miss without App credentials caches the inline `github.app_missing` result. Otherwise query GitHub-App-backed project origins, parse and deduplicate them, and sort the slugs. Rotate discovery from the previous unfinished repository in `orbit:ci-runners:next`. Collect repositories against the 48-hour window and the independent 20-second budget, then sort repository results by slug and jobs descending by `(created_at, job_id)`. Keep the stock unfinished rotation update, inline errors and truncation in the answer. [Repository selection](../../../../apps/gateway/app/Domain/Fleet/FleetReboot.php) · [Collector](../../../../apps/gateway/app/Infrastructure/GitHub/GitHubActionsJobs.php)

Within each repository the first Actions read mints a lazy Actions-only read token. A fresh workflow verdict can independently mint a Contents-only read token, reused within that repository. `GitHubActionsReader` owns Laravel HTTP calls, request deadlines, and provider error handling. Each reached mint reads the App and private key, signs the JWT, gets `/repos/{owner}/{repo}/installation` and posts a repo-scoped permission request to `/app/installations/{id}/access_tokens` when the installation is usable. A 404 while the Actions token is still unset omits the repository, including the first installation GET returning 404. Other caught reader errors yield `github.unavailable` with any accumulated jobs. A workflow Contents file GET with 404 supplies the stock missing-file verdict. [App store](../../../../apps/gateway/app/Domain/GitHub/GitHubAppStore.php) · [Actions reader](../../../../apps/gateway/app/Infrastructure/GitHub/GitHubActionsReader.php)

Use the stock 100-row pages for workflows, filtered runs and latest-attempt jobs. The first run page over GitHub's 1,000-run `created` query cap splits the time window and reads the newer half first. The collector keeps workflow lists and verdicts for one hour and positive hints and completed run-attempt jobs for 49 hours. The budget gates fresh workflow verdicts and uncached jobs, with `now >= deadline` spent. Run pages and retained completed jobs still contribute after the cutoff. The collector reads uncached latest-attempt jobs for reached incomplete runs and flags unread work as truncated. Keep the provider's self-hosted filter and typed timestamp/seconds projection. [Paging and tokens](../../../../apps/gateway/app/Infrastructure/GitHub/GitHubActionsReader.php) · [Workflow filter](../../../../apps/gateway/app/Infrastructure/GitHub/GitHubWorkflowFile.php)

With selected Nodes, the Prometheus collector checks `orbit:ci-runners:states` for a raw series array. A hit goes through the same parser with zero Grafana requests. On a miss `GrafanaPrometheusClient::query` first reads stored credentials from the unique Metrics assignment on an active Node. It resolves the WireGuard address if uncached and sends Basic Auth to the client's Grafana datasource discovery GET when the UID is unknown. It takes the first Prometheus UID and sends one instant query through that proxy. The address and UID cache belongs to the client instance. Only the proxy call and its response handling are inside the client reset-on-throw boundary. An exception or missing `data.result` array yields unavailable state and skips the raw-series cache write. A returned array, including an empty one, is cached for ten seconds and parsed. [States cache and parser](../../../../apps/gateway/app/Infrastructure/Metrics/PrometheusCiRunnerStates.php) · [Grafana client](../../../../apps/gateway/app/Infrastructure/Metrics/GrafanaPrometheusClient.php) · [Stored credentials](../../../../apps/gateway/app/Infrastructure/Metrics/NativeMetricsCredentialManager.php)

## PHP places, copies and resources

PHP keeps the stock parser's per-Node observation timestamp, `read_ok` and ordered runner map. Info records produce runner entries with state, service and nullable version. Busy samples apply to those entries by Node and runner key, with false as the default. Count true busy flags from the same normalized entries sent to Rust, only for a present Node state with `read_ok=true`. A successful stale sample still counts. Missing or unsuccessful state yields an empty runner list and zero busy runners. A busy runner can lack a matching GitHub job, and an isolated busy sample without a runner info entry contributes zero. Preserve the observed time and strict `now - observed_at > 60` staleness independently of `ci_runner.state_unavailable`. [Stock parser](../../../../apps/gateway/app/Infrastructure/Metrics/PrometheusCiRunnerStates.php) · [Stock action](../../../../apps/gateway/app/Actions/Ci/ShowCiRunnersAction.php)

The copies SELECT filters to nested Instance runtimes with a workspace owner found in a proof-owned task group or the warm pool. It includes qualifying failing and destroying copies. Keep query order by copy name and group those records by Node for both copy details and occupancy. The stored settings and `ProofCopyHosts` receive the same busy flags and copy count. Missing CI settings leave `total` and `free` null. Proof-only sets `runner_jobs` to zero. `takesCopies` gates free places at zero if the Node is ineligible, and eligible Nodes apply `max(0, places - runner_jobs - proof_copies)`. PHP reads and hashes the release's `hold.py` when it evaluates this gate, then applies the reached role EXISTS queries and recorded nested-hosting rules. The product read sends zero live Incus requests. [Copy and places rules](../../../../apps/gateway/app/Domain/Proof/ProofCopyHosts.php) · [Hold script reader](../../../../apps/gateway/app/Domain/Nodes/CiRunnerStateFiles.php) · [Nested hosting](../../../../apps/gateway/app/Domain/Instances/InstancePlacement.php)

The bulk `node_facts` SELECT filters to Metrics and keys rows by Node. Absent facts yield null `resources`. For a present fact, PHP calls `fromFact` and its stock local agent liveness helper and projects `observed_at`, `possibly_outdated`, CPU and memory pressure, and memory usage. It selects the first `/` disk and projects usage only when both values are present. Node selection, copies and keyed Metrics facts account for three bulk SELECTs. The places eligibility checks, provider-miss SQL, authorization and Activity are additional work. [Metrics fact projection](../../../../apps/gateway/app/Actions/Nodes/ShowNodeMetricsAction.php) · [Liveness](../../../../apps/gateway/app/Domain/NodeFacts/NodeAgentLiveness.php)

## Selected private aggregate

Select the ordinary authorized public GET with the scoped private evaluator enabled and supported typed observations. Empty, stale and partial normal collector results are supported. PHP retains the stock path for an unselected request or an unsupported shape and carries forward any stock source errors. For example, a runner name that PHP converts to an integer array key in a `read_ok` state reaches the stock typed DTO error. Use the existing owner-only Unix ingress with a `0700` directory, `0600` socket, trusted `PhpIngress` and original peer forwarding. Mount the selected aggregate on its private listener and send one request/reply with the PHP-derived peer and request ID, response clock, ordered Node snapshots with authoritative places/copies/resources, normalized runner records, ordered GitHub jobs and inline provider outcomes. PHP retains provider credentials and caches. [Unix listener](../../src/firewall_ingress.rs) · [Private evaluator precedent](../../src/doctor_role.rs)

Rust replaces the PHP per-runner job scans. Walk the incoming ordered job list once and group by exact runner name without folding case, trimming, or joining null names. Keep the first `in_progress` in that order for `current_job`. Among completed jobs count all completions and the three stock failures, `failure`, `timed_out` and `startup_failure`. Accumulate integer queue and run samples, preserve null medians for empty samples and use integer division for even medians. Sum the integer run samples for `busy_seconds`. Apply those projections to each Node's own ordered runner records. When two Nodes report the same name they share that job projection and retain their own Prometheus fields and positions. The Rust evaluator uses the supplied snapshots for this work, with zero database, provider, cache or filesystem rereads. [Per-runner rules](../../../../apps/gateway/app/Actions/Ci/ShowCiRunnersAction.php)

PHP projects the ordered runner result with its public DTOs and the original top-level ordered jobs, including unmatched or unassigned jobs. Retain the other captured fields, provider errors, truncation and timestamps. PHP validates the private reply and renders selected transport or reply errors through the ordinary error envelope. Valid partial provider results still return HTTP 200. Preserve `data`, `meta.request_id`, `X-Orbit-Request-Id` and the stock `Cache-Control` policy, rendered as `no-store, private` in the stock HTTP test. [Controller](../../../../apps/gateway/app/Http/Controllers/Api/CiRunnersController.php) · [Public DTO](../../../../apps/gateway/app/Data/Ci/CiRunnersData.php) · [Header and wire tests](../../../../apps/gateway/tests/Feature/Http/CiRunnersTest.php)

## Proposed single ordinary comparison

Use one ordinary authorized WireGuard `GET /api/v1/ci/runners` per backend on identical isolated state. Use fresh PHP clients and separate equivalent file-cache namespaces. Freeze the response and PHP collector clocks at `2026-11-16T12:00:00Z` at entry. Return the second repository's runs page at exactly `T+20s` by stepping the fixture clock inside the provider HTTP stub. Keep the real request deadline separate and the 48-hour query window fixed at `T`. Test at the stock Laravel HTTP adapter boundary with fixed, method/path/query-checked responses for GitHub and Grafana. Use disposable App signing and stored Grafana credentials, reject unexpected provider calls, and keep the admitted public GET and selected Unix exchange real. [Stock HTTP adapter example](../../../../apps/gateway/tests/Feature/Http/CiRunnersTest.php)

Start with the GitHub answer, unfinished cursor, raw Prometheus series and Activity sample key absent. Seed just `orbit:ci-runners:workflows:acme/beta` with `[22]` at one-hour TTL and `orbit:ci-runners:run-jobs:acme/alpha:80:2` with two normalized completed jobs at 49-hour TTL. Keep Alpha's workflow list, verdict and hint cold. Both project origins use the GitHub App. The two retained `ci-a-1` completions have IDs `801`, `802`, creation times `T-1h`, `T-2h`, queue seconds `10`, `15`, run seconds `40`, `51` and conclusions `failure`, `success`, respectively. The CI-only Node `ci-a` has three places, `proof_only=false`, the current hold digest and `ci_nested_hosting=true`, with the generic `nested_fleet` switch off. Give it one qualifying warm-pool copy and a stored Metrics fact with `/` disk usage observed at `T-30s`. Leave the dedicated agent-view cache empty to make resources `possibly_outdated`. Qualify the disposable state outside request timing.

| Source | Fixed adapter script | Expected requests per leg |
| --- | --- | ---: |
| `acme/alpha` | Actions install/mint, one workflow page for `11`, Contents install/mint, one self-hosted workflow file, one runs page with in-progress run `90` and completed attempt `80:2`. Serve run `90` jobs as 100 rows then two rows, with 98 GitHub-hosted and four self-hosted jobs across the two pages. | 9 |
| `acme/beta` | Actions install/mint, one workflow `22` runs page with one in-progress run. Step to the budget deadline at that reply, leaving Beta truncated with no jobs page. | 3 |
| Grafana | Cold client, one datasource discovery GET and one proxy query with a stale-successful observation at `T-61s`, `read_ok=1`, two info records in reverse name order, one true busy flag for `ci-a-2` and a busy-only key. | 2 |

Make the four live self-hosted rows `905` and `904` in progress on `ci-a-1` at `T-60s`, `906` in progress on case-distinct `CI-A-1` at `T-90s`, and `903` queued and unassigned at `T-120s`. Put `905` and `906` on page one and `904` and `903` on page two. The ordered job IDs are `905, 904, 906, 903, 801, 802`. The Node has runner order `ci-a-1`, `ci-a-2`, one busy runner, one copy, one free place and stale state with no inline runner error. `ci-a-1` uses current job `905` and has two completions, one failure, medians 12 and 45, and 91 busy seconds. Busy `ci-a-2` has an empty job projection. Alpha returns complete and Beta truncated. Compare the full ordered body and `Cache-Control`, fixed observation times, and request-ID agreement within each leg. Verify unchanged product records, zero Operations, orders, jobs dispatched or runtime Swamp, and fixture cleanup.

Check the post-request outer GitHub answer and raw Prometheus writes, Alpha's workflow list and verdict plus its positive hint, and the unfinished cursor set to `acme/beta`. The two seeded inner cache entries are hits. Report Activity's independent sample against the initially empty key. Keep Reverb unconfigured in this isolated fixture and account separately for Activity notice preparation and realtime discovery.

## Counts and limits

Record one public GET per backend. Expect 12 GitHub HTTP calls at the scripted adapter boundary, including three installation GET/POST mint pairs and the latest-jobs pagination, plus two Grafana calls. Track the two inner cache hits separately. Count three bulk SELECTs apart from role eligibility, auth, Activity, credential and provider SQL. In this `takesCopies` fixture the CI-only nested-hosting branch reaches three role EXISTS queries. The proposed private exchange count is zero for stock and one for selected. The pair covers the pinned cache and transport branches, including the budget cutoff, with independent observations of the relevant cache keys and SQL. Live provider latency and the 1,000-run split are beyond the scripted fixture.

Count `J` ordered jobs, `R` eligible runner observations and distinct runner names separately. With `J=6`, `R=2` and two distinct names, the stock full-list matching predicate visits 12 job entries and selected grouping visits six. Those are visits at the named matching/grouping stage. Per-runner stock statistics passes, median sorting, public serialization and byte counts are separate work. Measurements remain pending. Chart panels describe the control flow.

R3 renders 30 numbered panels. Steps 4–20 expose the stock capture sequence and its conditional provider work. Steps 21–24 keep PHP places and resource projection before the selected aggregate and replace repeated full-list job matching. A selected request with warm provider caches visits 16 distinct panels through the response, up from six in R2. The configured notice adds one panel.

## Exact source pins

The stock paths below match both `1cb521c36259c51b1402d4e42b0bc3e070b19b23` and `12e31ef8ce39ace868fe9f44cd52f7fceba54c3a`. The existing Unix listener resolves at `14c3cb29ca0b9101d8733bc1a7384fc4470b145e` and the private evaluator precedent at `d533945141943ed7b6b4305f56361bd957ecebec`.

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
| `26b2ab3fa17e4b8eb8847e7d823588d375d568ec` | `apps/gateway/app/Http/Middleware/EnsureRequestId.php` |
| `a50b7631a54074fc6e5dbf17bbc3acf7ece0de42` | `apps/gateway/app/Http/Middleware/RequireActiveWireGuardPeer.php` |
| `373804d2c929db6ab5d784bf02a4fc04a3d10d30` | `apps/gateway/app/Http/Middleware/RequireNodeAccess.php` |
| `a62ea5ce1f08493062127134ac98b05975004170` | `apps/gateway/app/Http/Authorization/ServingNodeResolver.php` |
| `080f33a1c44ac6a786a41fece5987b3f4ca163b2` | `apps/gateway/app/Domain/Nodes/NodeAccessAuthorizer.php` |
| `82983984f965e270b68c8c6c309e397739b26ffd` | `apps/gateway/app/Domain/Activity/ActivityBroadcastObserver.php` |
| `a65f0ccf5d705bd942c462b9465b5f48ee4f8eae` | `apps/gateway/app/Domain/Activity/ActivityBroadcaster.php` |
| `71101e429e7edcc9edb3a8a9b8b4c49d2563be12` | `apps/gateway/app/Domain/Broadcasting/RecordEventBroadcaster.php` |
| `7423be594b851f0af52e552dfaebc988ce12eb36` | `apps/gateway/app/Domain/Broadcasting/RealtimeConnection.php` |
| `d5c5c368689132b9dc2e5c1bfd6baeebedf12bde` | `apps/gateway/bootstrap/app.php` |
| `7329dff60d7e0474bb3c2abf5640a9a75d80757c` | `apps/gateway/app/Data/Ci/CiRunnersData.php` |
| `3dcc08b38c5e996cbb1232ad48d8e2a5535ed4d5` | `apps/gateway/app/Data/Ci/CiJobListData.php` |
| `f80662b490c5f491d05784fc41f3f20333e899ce` | `apps/gateway/app/Data/Ci/CiJobData.php` |
| `014a666330a904526ff41b695301e0975d5ef7ea` | `apps/gateway/app/Data/Ci/CiNodeData.php` |
| `6a1bc276388f3f4b0241061ada7b7a565cd67307` | `apps/gateway/app/Data/Ci/CiRepositoryData.php` |
| `68e8b10c9a9d4e78e10293d7aa0811a09bd8448e` | `apps/gateway/app/Data/Ci/CiRunnerData.php` |
| `089057933954b23e9f6b40a99fe996515645f3cb` | `apps/gateway/app/Data/Ci/CiRunnerStateData.php` |
| `77c490485fc2fdad85edef64d079eba55d345cbf` | `apps/gateway/app/Data/Ci/CiRunnerStatsData.php` |
| `21f9f770cf350f49c70631f7974794b712c7c510` | `apps/gateway/app/Data/Ci/CiCurrentJobData.php` |
| `322fb453b10896c413f17654437a15b35fd16785` | `apps/gateway/app/Data/Ci/CiPlacesData.php` |
| `a6660378816620206007b82b4d1d0b42b53864d0` | `apps/gateway/app/Data/Ci/CiNodeResourcesData.php` |
| `a37e88b3adedcd6798c725e73a8504437129931e` | `apps/gateway/app/Data/Ci/CiProofCopyData.php` |
| `630d41ae659634abe5cef8a014f88ef02719ea6b` | `apps/gateway/app/Data/Nodes/NodeMetricsData.php` |
| `fdf911e23a8d912a539de963aa9ecc6768ac792e` | `apps/gateway/app/Domain/Fleet/FleetReboot.php` |
| `0bcf031538a21395dbd0c20973d4530d98f5a4bf` | `apps/gateway/app/Domain/GitHub/GitHubAppStore.php` |
| `45fc02c0a7bd64b39397755835a2c1239ab8db4f` | `apps/gateway/app/Domain/GitHub/GitHubRepository.php` |
| `3e18b595b9cf49a19d3eb461ffc46131231a3130` | `apps/gateway/app/Infrastructure/GitHub/GitHubAppJwt.php` |
| `59aef4c18758f682ed15d7274aa4d9ad43b75c20` | `apps/gateway/app/Infrastructure/GitHub/GitHubWorkflowFile.php` |
| `ce73f1d4a1c496b80da2ba2fd940b5b9796b28e2` | `apps/gateway/app/Domain/Instances/InstancePlacement.php` |
| `81639361884d85652f35bd7c174fc0c0b6e28e4f` | `apps/gateway/app/Models/ProofWarmCopy.php` |
| `73471b2ca8a95d3c57ba1bdf3203860f3590a2ed` | `apps/gateway/app/Domain/Nodes/Storage/NodeSettingsNormalizer.php` |
| `6644e4f34f7aeff921f3a69ac4694aa5ca005c59` | `apps/gateway/app/Data/Nodes/NodeCiData.php` |
| `a84667c7ee1690b3beec193429e979b04a39c7c4` | `apps/gateway/app/Domain/Nodes/CiRunnerStateFiles.php` |
| `6e8c7357fec1733b2cab654384b2d77ccd2be648` | `apps/gateway/resources/ci-runner/hold.py` |
| `bf67ef5c716da889f62f5af0b81fbbeea461fb6a` | `apps/gateway/app/Domain/NodeFacts/NodeAgentLiveness.php` |
| `309da8ac832dd49ecffbe20a2b0342b8697dda61` | `apps/gateway/app/Domain/Nodes/ManagedNodeEligibility.php` |
| `ca769badab251211136992c455f697d08745d062` | `apps/gateway/app/Domain/Settings/SettingRepository.php` |
| `a4153fe4efa9e277559807b49610793395509b09` | `apps/gateway/app/Infrastructure/Processes/CommandDeadline.php` |
| `910400019cd13fe6fc4e5b8498eb677a5cd5b7ee` | `apps/gateway/tests/Feature/Http/CiRunnersTest.php` |
| `daaf42ac97d971d172cbfdba54fe2ca162e5d985` | `spikes/laravel-rust-queue/src/firewall_ingress.rs` |
| `0f9abbb2a9cd77ca250d4619fe0fa44108117e13` | `spikes/laravel-rust-queue/src/doctor_role.rs` |
