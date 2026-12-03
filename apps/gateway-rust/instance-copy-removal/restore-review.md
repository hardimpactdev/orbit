# instance.restore

## Phase 1 audit

Reviewed against mission main `f9f06d2cb1` (#4490). This section supersedes capability claims at the historical draft pin. Delegated chart approval covers the documented scoped sequence and its qualification gates.

**Scope.** One interrupted host-checkout removal with PostgreSQL owned connections and one saved retiring Route; excludes containers, unregister, Schedules and SQLite.

**Landed contracts.** Database convergence (#4431) and MySQL/PostgreSQL snapshots (#4432) are landed. Confirm required features on the actual participating Nodes before selecting the Rust owner.

**Remaining dependencies.** PostgreSQL catalog availability read and OID/name-matched fence clearance transaction; staged Caddy validation and exact promotion for general publication.

Use `orbit_nats::machine` for machine orders and receipts, `orbit_nats::subjects` for canonical bus names and `orbit_nats::events` for existing NATS notices. Preserve existing PHP event surfaces and persist the worker owner with the Operation and steps. Keep stock timeout, cancellation and reconciliation semantics.

**Stock proof.** [Swamp workflow](../swamp/instance/restore/proof.yaml) and [fixture contract](../swamp/instance/restore/CASE.md). Planned pending isolated fixture driver and native validation.

## Prior review

R2 draft for parent review. Historical approval status at the draft pin. [Optimized sequence](restore.mmd).

**Recovery boundary.** PHP compares the original destroy snapshots and native progress with the live removal, owned connections, Route and checkout observer fact. It rejects unsettleable or destructive attempts before any restore effect. The SQL journal is keyed by the actual database OID and matching name. There is no removal UUID predicate in its DELETE. Closing/opening databases and settlement of a timed-out destroy fall outside restore. A publication that physically succeeded can serve even if later journal cleanup fails.

**Lineage and calls.** One new restore Operation targets the existing Instance. The failed destroy is related by `removal_id`. Stock starts one `operation-instance-restore` run, invokes the admin client once per planned server, calls one `operation-route-create` workflow child with child input kind `route.create`, the **restore** Operation ID and parent run binding, then invokes the admin client once more per server. For one PostgreSQL server this is two SSH/admin calls plus the Route child's actual per-Node work. The native selector is `restore/Republish the Route`, with successful run termination covering the following clear. The child never admits a second Route Operation. Rust needs one read and one committed clear receipt per planned server if the proposed contracts exist, plus counted publisher orders and readbacks. The Gateway-local signature and TLS observations have no signed Node order.

**Capability boundary.** No PostgreSQL catalog read for the admitted names with `datallowconn`, or transaction that rechecks names and clears matching `orbit_admin.database_removal_fences` rows, exists at the spike pin. Open #4431 offers database/role/grant object convergence. Open #4432 offers dump/restore. Neither contract implements this read or targeted transaction. Main's additional host and Git primitives do not supply them. The PostgreSQL case is ineligible at this pin. Before any CSR or republish, require both typed database contracts for every captured server and the complete publication plan for its serving Nodes. Once qualified, server reads and independent publisher observations may overlap. Join the initial checks before the first Route mutation. After publication is ready, each cleanup transaction repeats the availability check, joins the journal to the live catalog on OID and name, and clears only the admitted names. Project the restore only after every transaction commits. Use the covered Route publisher for matching private site resources. Hold general publication pending candidate validation as caddy, exact validated-file promotion and the stock reload failure state. [SQL contract](../../../apps/gateway/app/Domain/DatabaseServers/DatabaseStatements.php) · [Database PR](https://github.com/hardimpactdev/orbit/pull/4431) · [Snapshot PR](https://github.com/hardimpactdev/orbit/pull/4432) · [Private publisher](../route-create-review.md)

**One proposed native case.** Begin each disposable leg at a recorded, settled failed host removal after withdrawal, with a matching online checkout fact, all deleting steps skipped, one retiring private Route, a retained PostgreSQL database accepting connections, its matching journal row and an unrelated sentinel row. Verify this starting evidence and absence of the site's bytes before submitting the normal restore request. Compare 202, the successful restore ID, original removal/Instance/Route IDs, abandoned removal and member, active published Route and active Instance. Independently read the database marker, both journal keys, checkout HEAD and .env digest, and the same marker via trusted HTTPS. Require only the matching journal entry gone. Keep each server receipt and the Route child/step lineage. The ordinary PHP writer supplies the baseline for this case.

In stock admission, `OperationStore::create` checks Node work admission and records the version, child versions, caller/request identity and target. `StartOperationAction` checks overlapping engine Route writers before admitting Route holds. An overlap with a fenced engine Route update/removal can refuse immediately. Other held publication Nodes can leave the Operation waiting until promotion. Membership in the captured participant list alone grants no permission to mutate every resource on those Nodes. [Admission](../../../apps/gateway/app/Actions/Operations/StartOperationAction.php) · [Store](../../../apps/gateway/app/Domain/Operations/OperationStore.php) · [Write fence](../../../apps/gateway/app/Domain/Operations/RouteWriteNodes.php) · [Publication holds](../../../apps/gateway/app/Domain/Operations/RoutePublicationHolds.php)

## Raw sources and history

R1 commit `deecbd139aff70c0af197e86374c0b1043586910`, chart `d53f7aede8e125042e9c5ceb5bb347225fb4958b`, brief `4f321221e2602ef0242d0a05366467d916acb649`.

Stock PHP and charts at `0517c52bf0120bfbaa7bc8259ae76aa00abf86a4`. Existing sources remain at their original paths. The current label on each raw chart is recorded below.

- [restore.mmd](../../../docs/cli/instance/restore.mmd) · `d545244476e37439a206ff91095fd677aa07dd1a` (draft)

Original host-removal restore draft: `fab98bec62e3934e6beb01ef4cb91ef8cd704c59` · `d545244476e37439a206ff91095fd677aa07dd1a`.

The last stock edit to the primary raw chart is `fab98bec62e3934e6beb01ef4cb91ef8cd704c59` · `d545244476e37439a206ff91095fd677aa07dd1a`. This kind has no separate PHP engine binding at the stock pin.

PHP implementation and native execution at `0517c52bf0120bfbaa7bc8259ae76aa00abf86a4`.

- [StartInstanceRestoreAction.php](../../../apps/gateway/app/Actions/Instances/StartInstanceRestoreAction.php) · `b6e72b5a2f8d402b70ff059cf0a639c7679d89c2`
- [InstanceRestoreProjection.php](../../../apps/gateway/app/Domain/Instances/InstanceRestoreProjection.php) · `d5b3c2e3102a0b91cf5a24dd74b9848fbd650dc3`
- [DatabaseStatements.php](../../../apps/gateway/app/Domain/DatabaseServers/DatabaseStatements.php) · `2e33f6e5f96afb686bfada586eff51932cc67c63`
- [workflow-operation-route-create.yaml](../../../swamp/workflows/workflow-operation-route-create.yaml) · `01d0a546c7db669261efe350e071655ab1cbfc60`
- [workflow-operation-instance-restore.yaml](../../../swamp/workflows/workflow-operation-instance-restore.yaml) · `fb7b98f9e474733dd03657b8e91dad68c3ac4350`

Executor comparison uses `2a8fecfcc3090e996cd60df88af48b29e6522399`, action catalog blob `aec3d59b7150ed5d7ed63412c2cccde20aa4f755`. The isolated branch began at the parent inventory `b18b3ea16b43c90e869173f6111710377258dc62`. Local main `589776b56b5e5853f1667364c08dfb16febde56b` predates the [upstream main inspected here](https://github.com/hardimpactdev/orbit/tree/3aba384349d2bb6c848e1dc2b8aba528b18d943f). Source availability and open PRs do not establish a deployed Node feature report. [Spike catalog](../../../apps/agent/crates/executor-core/src/action.rs) · [Common inventory](../instance-review.md)

For the proposed case, use equivalent disposable placements under stock PHP and the candidate behind ordinary PHP ingress. Swamp drives and observes both legs. Retain the native run and child IDs, immutable inputs, Operation IDs and versions, worker and executor build/feature reports, actual signed sends (including retries), matched receipts, skipped steps and terminal resource observations. Time admission and terminal polling separately on one clock. Count PHP workflow and target invocations independently from JetStream calls. This draft contains no run or timing measurements.
