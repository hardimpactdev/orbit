# Project Detect R2

Phase 1 chart approval applies to the scope below. [Numbered chart](detect-r2.mmd) · chart blob `888a9c386f7736a378111b29de19847b7edac325`.


## Phase 1 review

Manual open=false with a fresh worker-time registry snapshot and unchanged policy sources. PHP owns the two-read prefix and projection. Candidate activation requires authenticated native continuation for changed sources and a bound non-native result and failure adapter.

PHP checked at `origin/main` (`3c2770a9d8`) and migration base `f9f06d2cb1`. The latter includes Conn Server 0.7.0 and the `orbit-nats` rename. ADR 0275 owns shared machine and realtime transport contracts. None of the reviewed host primitives implements this operation’s application protocol. The stock proof workflow covers the PHP contract in a disposable Pest fixture with synthetic external boundaries. The full ordinary comparison below remains planned.

## Stock request and worker timing

On both PHP pins, `ProjectMaintenanceController::inspect` authorizes the serving Gateway through the ordinary API, admits `project.detect` and returns HTTP 202. `ProjectMaintenanceIntent::start` checks keyed replay, locks the Project row for local eligibility and records its ID, repository, default branch, configured check, `open` and `admitted_at`. That transaction has neither an App lookup nor any GitHub reads, does not capture an inspection, and passes no durable Project lock key to `StartOperationAction`. The start queues after commit. Scheduled admission has its own check for unfinished maintenance Operations and calls the same method with `open:true`. A manual `--open` also forces the registry path. R2 keeps the 202, optional key/fingerprint and caller surface unchanged and introduces no Project-wide exclusion.

The queued worker claims the start and calls `ProjectMaintenanceProjection::input` when preparing native input. It reads the latest `ProjectInspection` then, captures its manifest map and package sources, and computes `check_due = open || checked_at missing || checked_at.addDay().isPast()` against that worker's clock. Capture this input decision once per actual start attempt. Admission time, provider time and Rust result time cannot substitute for it. The original strict past comparison accepts exact equality. Matching order, null handling and Carbon day arithmetic matter. A registry cache entry's own one-day `fresh` check in the native registry behavior uses a later clock and is a separate rule.

PHP mints the bound repository `contents: read` App token only in the worker. Stock writes a whole Authorization header to the declared per-Operation Swamp vault execution copy. The native shell reads it via stdin. The two stock collector requests are the raw SHA of `commits/{default_branch}` with `Accept: application/vnd.github.sha`, then JSON `git/trees/{commit}?recursive=1`, both with API version `2022-11-28`. Tree object SHA and commit SHA are distinct. Stock collector phase limits are 60 s per request. App discovery and grant requests are separate from these two reads.

`Select the changed sources` loads the checked-in Project policy by ID and checks normalized repository, default branch and configured check. It requires the 40-lowercase-hex commit, parses the recursive tree, refuses truncation, and validates blob path and SHA entries. The selector takes the prescribed manifest and lockfile pairs, adds npm workspace manifests under the source excluding `node_modules` and `vendor`, and requires each source's prescribed files. It builds each source's map in the source-defined path order. The changed set is the sorted union of source keys whose serialized file maps differ, including sources removed by policy. Ordering parity matters because the comparison uses `JSON.stringify`. The selector's public output is `commit`, `manifests`, `changed` and newline-separated `fetch` entries. These are outputs of the actual collector and policy, including when unrelated paths changed at the new head.

Changed sources cause blob reads at the captured SHAs and fresh package inventories for only those sources. Registry work runs when the captured check is due or a source changed, even for a removal that fetches no manifest blob. It reads or refreshes cached package facts and the update selector follows. The unchanged and fresh path produces the manifests capture and skips changed blob reads, package lists, registries and updates. The terminal reader accepts the completed native history with the `Read the manifest SHAs` alternative and reads the manifests capture from `Select the changed sources`. The PHP projector advances `source_commit`, `manifests` and `inspected_at`. With the other captures absent, it keeps `sources`, `registry_checked_at`, `targets` and `blocked` as recorded at projection. It returns counts, `requests: []` and `admitted_group_ids: []`. If settings drifted, stock reports `admission_blocked: project_settings_changed` after the inspection write. The candidate must preserve that order and the atomic projector, including its terminal replay guard.

## Selected ownership boundary

Use the existing PHP start lane for a durable classifier claim on the same queued Operation. First qualify the manual `open=false` caller, the supported policy revision, a compatible Rust result worker, and both the native continuation and prefix failure contracts described below. An unavailable contract or pre-known native scope selects the full stock path before probing and keeps its existing worker-time snapshot. Manual freshness for a classified attempt is established at the input boundary above. A fresh input that crosses a day while the provider responds retains its captured decision, just as stock does. Concurrent inspections still use ordinary projection semantics.

For a classified attempt, PHP owns the App and the scoped credential. Keep the bearer out of the Operation, result, Rust inputs and ordinary logs. The PHP collector must use the exact REST representation, bounded response and policy semantics above and gate both reads against the same captured context. Persist the operation/attempt identity, admitted Project snapshot, policy revision, captured time, `check_due`, previous manifests/sources, and validated head and tree evidence. Keep the first committed head across recovery and derive the tree request from it. Retain the selector outputs by a bounded private reference to the captured evidence, scoped exclusively to the bound owner and attempt. Rust receives the safe selector result and its provenance, never App credentials. A possible network request whose result missed its commit may repeat. Account for that request and any replacement credential grant separately. Nothing may restart the worker clocks on that recovery.

Commit the owner decision and evidence reference under the Operation row lock after rechecking cancellation and deadline, before emitting the wake or submitting a native start. With empty `changed`, Rust owns the bounded terminal-result step. PHP uses its shared inspection projection to atomically store inspection and terminal Operation from the matched result. This requires a non-native binding and a PHP receipt adapter that preserves the projector's bound run check while keeping the result out of the Swamp terminal reader. Lost wake, duplicate receipt and route rollback continue under the recorded owner. The scheduler/reconciler must resume expired classifier leases, replay a durable evidence receipt or nudge its bound owner, and leave the stock start tag and result reader exclusively with native starts. There is no second Operation or reset of the caller key.

Preserve the original pre-start deadline and queue job cap, and anchor run budget to the original started-at instant and stock kind history policy. Detect has no fixed table budget at either pin. Stock uses the 600 s admission budget and then derives run time from native success history, with 1,800 s when no sample exists and a 900 s minimum when learned. The start worker's 150 s cap still applies to classifier and handoff, so calls and any lease retry consume remaining time. Candidate timings do not train stock history. A cancel or expiry that wins before handoff stops further read/finish work and leaves the inspection untouched. A response which arrives after that settlement cannot advance the Operation. After native dispatch may have occurred, only native start recovery and cancellation may settle it. PHP must keep the stock `orbit_start_key=operation:<id>` correlation and look up a lost native start confirmation before contemplating any further submission.

## Native continuation and exact gaps

A valid classifier result with changed sources belongs to the existing native changed-blob, package, registry and update phases. The proposed continuation must accept a typed, authenticated prefix receipt for the same Operation, native input snapshot and policy revision. The captured manifest selection must supply the actual `commit`, `manifests`, `changed` and `fetch` outputs to those phases, with the original `previous` and `check_due`. That entry must reconstruct only the native run's private scratch and credential reference before the changed blob steps, pin the declared workflow/binding, and project through ordinary native history. PHP may transfer the same scoped grant to the operation-bound Swamp execution copy. Rust sees none of it. Neither the schedule's `open=true` nor the known due/missing-stamp path enters this classifier. Their existing workflow starts from its own head read.

The pinned stock workflow has a closed input schema with no imported prefix receipt, an unconditional head/tree collector, and downstream guards and captures keyed to the original step outputs. A complete stock restart after a healthy changed probe would make **four logical content reads** before blob/registry work, two for the probe and two for the authoritative run, in addition to measured App calls and retries. Its second pair can observe a different head and a fresh worker input clock can cross the daily boundary. R2 requires the continuation above to avoid those changes to the observed prefix. A qualifying healthy changed continuation would count **two logical content reads** total before the tail, plus actual blob and registry traffic. A pre-classifier decline counts zero probe reads and the stock pair only. Delays and repeated reads after a lost classifier response are counted separately from unique reads. These are design expectations and carry no proof credit.

The pins also lack a typed no-workflow terminal adapter for collector and selector failures. PHP App mint failures must keep their original start-phase outcomes. A provider read or policy refusal after the claim must use the corresponding stock failed-step identity, redacted failure and terminal result mapping, leaving the last inspection intact. A failed tree parse or missing required path cannot qualify as an unchanged result. A failed read cannot be silently retried by starting a second independent collector and calling its later success equivalent. The binding, native continuation, budget/recovery integration and failure mapping are open prerequisites for activation. Until they exist the ordinary full stock path is the valid owner, selected before any probe.

R2 expands the six main-path rows in R1 to ten. The added rows show the early 202, the durable PHP claim, the separate provider reads and the exact Rust bind. Candidate credit covers the bound unchanged result and elimination of its product Swamp workflow. PHP still owns the provider reads and the inspection write.

## One planned ordinary PHP comparison

Use one equivalent pair of existing isolated synthetic-provider fixtures with the actual policy revision and corresponding Project IDs, matching App scopes and a captured worker clock whose stored registry stamp is fresh. Seed equal retained manifests, package sources, targets and blocked findings. The provider has advanced the default commit with an unrelated path change and keeps every policy source blob SHA. Issue one ordinary authorized keyed manual inspect with `open=false` per leg through PHP. The stock leg takes the workflow at `0517c52b`. The candidate leg uses the matched PHP base and qualified R2 classifier/worker. The fixture supplies the ordinary raw commit and tree response types so both legs produce real selector outputs. Capture the ordinary 202, one Operation per leg, request identity and provider traces to show that content reads start after admission. Measure HTTP response and worker-to-terminal time independently.

Independently verify the admitted Project and worker-time snapshot, exact request path and media types, the tree fetched for the returned commit, and the actual selector resource or receipt containing `commit`, `manifests`, `changed: []` and empty `fetch`. Compare the public summary and the independently read committed inspection. Require the exact new source commit and projected inspection timestamp with the same retained sources, registry timestamp, targets and blocked findings. Require no groups or provisioning. The stock leg expects one native workflow with the remaining phases skipped and the candidate zero product workflows. Both expect two logical content reads, zero blob and registry reads, zero signed Node orders, and the same bounded App grant scope. Record API mint, repeated delivery and transport counts separately. Changed and due branches have no verdict in this comparison. Planned and unrun.

## Source pins

Stock PHP `0517c52bf0120bfbaa7bc8259ae76aa00abf86a4` and matched PHP `12e31ef8ce39ace868fe9f44cd52f7fceba54c3a`. The following blobs match at both pins.

- `7e2c28a6227de0b051c0b299dd65942b053746cf` `docs/cli/project/maintenance-inspect.mmd`
- `7ffefe8a43c9af385b3ced6f0968bf5c3eb22721` `docs/cli/project/maintenance-inspect.mdx`
- `8247f19a5ae9385c0750a1689e305232a78bedc0` `apps/gateway/routes/api/project.php`
- `fc4b364ebd9672044619f3b44073a7270908cb03` `apps/gateway/app/Http/Controllers/Api/ProjectMaintenanceController.php`
- `26c3f2cb6e3f21266a41e9976a10ae5f59d52b0c` `apps/gateway/app/Domain/Projects/ProjectMaintenanceRequirements.php`
- `59052c0c2e4fc2bb196cb2ea97db62c3c72099d1` `apps/gateway/app/Domain/Projects/ProjectMaintenanceIntent.php`
- `d1a4f4865376f68ff5ae260bf43d8cb81e6caac5` `apps/gateway/app/Domain/Projects/ProjectMaintenanceProjection.php`
- `e073ecb09be5584ead4fcf20bd51070584c2c679` `apps/gateway/app/Domain/Projects/ScheduledProjectMaintenance.php`
- `18f356a5913f4bd7ee7ae580b58f807fbd2bbddd` `apps/gateway/app/Domain/Projects/direct-operations.php`
- `a5980d5033141d104417e8b69d7805980a23890a` `apps/gateway/app/Models/ProjectInspection.php`
- `73aa746b9211fd84094b6bd7ec30e925358f3ecf` `apps/gateway/app/Actions/Operations/StartOperationAction.php`
- `5d650fab6cd11fd2af91660403288ed0e426f6f7` `apps/gateway/app/Domain/Operations/OperationIdempotency.php`
- `b41a3811ddf5cd9c01969cb1e8820dcb8e02c3bb` `apps/gateway/app/Jobs/Operations/StartAdmittedSwampRun.php`
- `9fbc68c5c955a55b9c5aea57b334f8657096f29b` `apps/gateway/app/Infrastructure/Swamp/StartSwampRun.php`
- `d1e414b3b8090830598332aee95ae4463f545b35` `apps/gateway/app/Infrastructure/Swamp/SwampCommandStep.php`
- `6317737948d74256e26cfca6ca3605a7b3befb47` `apps/gateway/app/Infrastructure/Swamp/NativeRunResult.php`
- `c3cc91a1944375a45fba8eed7ce59ef8c7c17ca9` `apps/gateway/app/Infrastructure/GitHub/HttpGitHubApi.php`
- `d051b6b4883990fa628b3bd270808f567b1108c9` `swamp/workflows/workflow-project-maintenance-inspect.yaml`
- `b4b90d7e313030dfa9ca7c265f32ed29d381a8c4` `swamp/extensions/behaviors/operations/project-maintenance/inspect.ts`
- `16f0d43069c0f7dccd8275a25664d81cd4a7755a` `swamp/extensions/behaviors/operations/project-maintenance/metadata.ts`
- `e68b849c3112e34aefaf9695ff6d656099a763a4` `swamp/extensions/behaviors/operations/project-maintenance/projects.json`
- `7157608d2049dd47e6e0960377be8ce076f0abdc` `swamp/extensions/behaviors/_lib/maintenance/inspect.ts`
- `9974311ff289fcda0494e29d0a56669c0d64527a` `swamp/extensions/behaviors/_lib/dependency_results.ts`

The shared ownership files below differ. Their matched PHP Rust-local branches apply to the existing Metrics scope, so a Detect binding needs its own qualified contract.

| Path | Stock blob | Matched blob |
| --- | --- | --- |
| `apps/gateway/app/Actions/Operations/CancelOperationAction.php` | `cdaa47f4e042cbf7e80b8454fba796fa8ddc1ae7` | `8205d4d33d475197809fa270bd89a912ba1b6248` |
| `apps/gateway/app/Actions/Operations/ExpireOperationAction.php` | `fbffb018aa99b7adcce4411bd66837747a551a1e` | `29527f92681f1a5ee362e7b56eb449a9cd60f3dd` |
| `apps/gateway/app/Domain/Operations/DirectOperation.php` | `7ef6cff53603436ae5455c62a5804388b84ef9af` | `25b79bec09403d97c84ac1e6bfd6c4fa5f3eced9` |
| `apps/gateway/app/Domain/Operations/NativeRunCancellation.php` | `33e17ce0295876659f6a9d4dc7c2bf6f070fd318` | `22fe98535f76f5a29ebe88fb8c12811a8eed96aa` |
| `apps/gateway/app/Domain/Operations/OperationRunBudgets.php` | `ed105f72fff569f989adcc5d1817f349d6f19ac8` | `207ad5460f903ac481389d7e2956d1f5c4509c9c` |
| `apps/gateway/app/Domain/Operations/OperationStore.php` | `e5a75b8e4ccc452114c049d4adeaa7196fa9f5ff` | `7a6d2d71b0b8c3bc8acf61d41f93235893a92792` |
| `apps/gateway/app/Jobs/Operations/ReconcileSwampOperations.php` | `9d32535286de9084b67c04cce33581f6d786d3fb` | `df139ed68daca1ba5b03a02c71d7128853c6db4b` |
