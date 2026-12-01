# Instance migration chart inventory

Chart preparation on Beast `gateway-rust-spike` 4225 starts from `2a8fecfcc3090e996cd60df88af48b29e6522399`. The PHP chart and control-plane reference is `0517c52bf0120bfbaa7bc8259ae76aa00abf86a4`. The effective registry was read by bootstrapping the pinned Gateway with in-memory SQLite and array cache, then reading `OperationKinds::definitions()`, `DirectOperation::definitions()` and `EngineKinds::Definitions`. The AI Router, Vault and Conn contribution providers were loaded. The 25 durable kind names match the saved migration-panel index pinned at `2fdece380f431f9a2018857dd5a3c6695593e2d8`. The panel's separate public API index has 60 `instance:` route names. That set includes reads, synchronous writes, other families' operations and multiple entry points to the same durable kind. The live panel was unavailable to this thread during reconciliation.

| Chart group | Kind | Registration | Pinned execution and primary entry to trace |
|---|---|---|---|
| Create and registration | `instance.create` | Instances | Instance API and internal coordinators; Swamp or PHP engine, including a composed plan |
| Create and registration | `instance.complete` | Instances | Instance completion API, Conn and lifecycle callers; Swamp or PHP engine, follows create selection, has a composed plan |
| Create and registration | `instance.fleet` | Gateway jobs | Internal nested-fleet readiness, PHP engine follows create selection |
| Create and registration | `instance.finalize` | Gateway jobs | Conn reservation finalization and lifecycle coordination; PHP engine follows create selection, has a composed plan |
| Create and registration | `instance.register` | Instances | Instance API, host checkout and optional definitions; Swamp |
| Create and registration | `instance.unregister` | Instances | Instance API, retire record while keeping host checkout; Swamp |
| Copy and removal | `instance.clone` | Instances | Instance clone API, internal compositions and cleanup; Swamp |
| Copy and removal | `instance.transfer` | Instances | Instance transfer API; Swamp |
| Copy and removal | `instance.restore` | Instances | Instance restore API; Swamp |
| Copy and removal | `instance.migrate` | InstanceMigration | Instance migrate API; Swamp |
| Copy and removal | `instance.seed_copy` | Instances | Internal proof-seed copy through `ProofSeeds`; Swamp |
| Copy and removal | `instance.destroy` | Instances | Instance API and internal lifecycle callers; Swamp or PHP engine |
| Release and power | `instance.deploy` | Instances | Manual and automatic deployment admission; Swamp including production-release branch |
| Release and power | `instance.rollback` | Instances | Rollback API; Swamp including production-release branch |
| Release and power | `instance.sleep` | InstancePower | Power API and internal lifecycle callers; Swamp |
| Release and power | `instance.wake` | InstancePower | Power API and internal lifecycle callers; direct agent resume or Swamp depending on runtime state |
| Release and power | `instance.start` | InstancePower | Internal start and Conn coordinator child; Swamp |
| Release and power | `instance.server_switch` | InstancePower | Server-switch API; Swamp |
| Environment and host support | `instance.env_import` | Instances | Environment import API; Swamp |
| Environment and host support | `instance.sync_environment` | Instances | Environment sync API; Swamp including production environment sync branch |
| Environment and host support | `instance.connection_environment` | Instances | Ordinary `env:sync` selects this kind for a container runtime; Swamp |
| Environment and host support | `instance.mail_update` | InstanceMail | Instance mail API; Swamp |
| Environment and host support | `instance.node_service_detach` | Instances | Node service target API; Swamp |
| Environment and host support | `instance.php_index` | Instances | Internal PHP symbol indexing refresh; Swamp |
| Environment and host support | `instance.run_steps` | Instances | Instance setup API; Swamp. Register can reuse setup projection for its own run. |

## Shared PHP boundaries

Public routes start in `apps/gateway/routes/api/{instance,instance-power,instance-mail,env}.php` behind the existing peer and Node checks. Confirm the MCP tool and CLI command in the generated manifest before drawing caller lanes, and follow Conn, proof and other internal callers through their actual admission. `StartOperationAction`, `OperationStore` and `SwampDispatch` own idempotency, transactional Operation records, version binding and the worker selection through the existing start path. Instance lifecycle work also checks power, work admission, target locks and Route publication holds where each operation requires them. PHP engine routing checks configured kinds, Node action and feature reports and the selected plan. `EngineKinds` binds the composed or predating plan for create, complete and finalize. Fleet, complete and finalize follow create for engine routing. Follow the actual parent and child records and terminal projection rather than treating a Swamp stage as a durable child operation.

For Existing, pin the public and engine documents independently where both exist. Instance create and destroy already have separate container engine charts. Check the history of the relevant file and preserve earlier decisions and blobs. Relevant history includes the reviewed clone/create/complete charts (`bd4eed98bb`), the initial PHP create engine (`49948b6d55`), composed destroy (`25faf0ac97`), work-state reads (`70258d076a`), Route withdrawal in instance destroy (`ba44747248`), and composed fleet readiness (`0152bed594`). ADR 0271 defines the PHP engine and primitive composition. Read each pinned PHP binding, the direct workflow and its projection before choosing the ordinary path. Source inspection and a rendered chart provide no runtime proof.

For Optimized, draw the proposed durable Rust worker and keep the real PHP front door for public calls. Keep the actual internal caller lane for a child or caretaker. Reuse the Route publisher review and verified Route steps where the contract matches, including the serving-Node hold, Gateway signer, ordered Caddy change and observations. The same-hostname target-set and general Caddy publication drafts still document a validation/promotion gap. Reuse the Process member-installer review for register or complete where traced, including its reload and filesystem gaps. PHP can drive the future stock Swamp leg. The candidate chart must name the actor that performs each real step and label any executor capability or composed child it still needs.

Check actions and options against `apps/agent/crates/executor-core/src/action.rs`, the host implementation and reported features at the spike pin. Include the exact input or feature missing, and cite any distinct newer main revision or open PR. Previous Route native runs used executor source `78bce7ff12126d5fce1b2d4ff2fdbcbf836558c9`. Main's locally known ref is `589776b56b5e5853f1667364c08dfb16febde56b`. Check the containing commit and binary/report support before claiming availability. In the proposed native proof, one ordinary case per operation measures observable outcome, counts actual signed calls and correlated receipts, and records the relevant durable result. For internal kinds, use the real caller or parent with assertions on the child's own record. Runtime counts and timings remain unmeasured.

Render the two raw sources with the pinned `docs/flow.js` and run the canonical flow checks in scratch. Preserve earlier source filenames and pins for comparison. Give each operation a separate chart, review brief, commit and blob pins. All revisions are drafts for parent review and then the user's individual decision.

## Environment and host support drafts

The lead checkout is `/srv/workspace`, branch `spike/route-create-chart`. Each brief pins the Existing source and defines one planned native case. The seven Existing charts rendered in the same Orbit renderer, and all 114 Optimized steps opened their annotations. Scratch `bin/docs-flows` and `bin/check-flows` passed. Connection Environment passed parent design review with the listed gaps. The two environment revisions retain their earlier pins in the briefs. Native evidence is pending for every kind in this table.

| Kind | Source and brief | Commit | Optimized blob | Brief blob |
|---|---|---|---|---|
| `instance.env_import` | [R2 chart](instance-environment-support/env-import.mmd) · [Brief](instance-environment-support/env-import-review.md) | `8f3f6ef4205c2705d9a18534b44ee2f31b4602a5` | `a8978daffbefd2c335a401a5397bc44b8a032703` | `e4ba0497dc12915dac74d658effc292504308e5a` |
| `instance.sync_environment` | [R2 chart](instance-environment-support/sync-environment.mmd) · [Brief](instance-environment-support/sync-environment-review.md) | `95bfb98fe493879feead7d6ed352bd1a5658cbc9` | `c2126b76cca6ec0c3c84a44ef3560d3242d4d222` | `415e055d1f39cab893029740a4b137e1c2ca93a8` |
| `instance.connection_environment` | [Chart](instance-environment-support/connection-environment.mmd) · [Brief](instance-environment-support/connection-environment-review.md) | `624eb16e8282a74579332c21e709e543eeebb9fe` | `b308808447a72153bee9e153becdbc7d497d8a14` | `c7788f7c3d8b9cb88990cb9f4d14b0eb063106ba` |
| `instance.mail_update` | [Chart](instance-environment-support/mail-update.mmd) · [Brief](instance-environment-support/mail-update-review.md) | `e29a6186cb06cb438b957d91470a445daf77ca8f` | `3d280b1a4499aaf7b52fd605b2377d0bd4e7bbda` | `b521a8d7100630e837c861831bd02d5c5c7f3166` |
| `instance.node_service_detach` | [Chart](instance-environment-support/node-service-detach.mmd) · [Brief](instance-environment-support/node-service-detach-review.md) | `4bec614a99c3e985766fd76936f00d308e7ab4a8` | `8b3d437927d5e27702b83432ee37bd930b33c9d0` | `e9487679e474f316118012d302f375ae8628a0f5` |
| `instance.php_index` | [Chart](instance-environment-support/php-index.mmd) · [Brief](instance-environment-support/php-index-review.md) | `daa30b4844d88b36d37218981d0c043023203044` | `51438296f6ae2d076f821154018f7622c2d5ffbd` | `20f21c0ec0dd1b8b44265e6bf66eb1748bec16e9` |
| `instance.run_steps` | [Chart](instance-environment-support/run-steps.mmd) · [Brief](instance-environment-support/run-steps-review.md) | `27077a3606a48b42a6de82ccaf727edcb99466c9` | `1f174e7e6c6cf3e168f1f9ae59add83fcee181d3` | `56cbe8b405a94c48037197c9e341bf45ccc99d17` |
