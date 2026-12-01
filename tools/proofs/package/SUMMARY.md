# A standalone Debian package capability for Orbit #4403

On development instance 4225, a real Node executor installed an exact Debian version, reported its installed version and hold state, and removed the named package. Native Swamp run `32881a78-524f-4403-9973-bb8a355a25ea` passed **44/44 assertions** across 42 package and reference checks, readiness and cleanup. All 25 stored mutation receipts verified against the target’s public key. The work is local. Caller coverage is **0 of 19 migrated and 0 of 19 proved end to end**.

| Proof identity | Value |
| --- | --- |
| Upstream main | `2fdece380f431f9a2018857dd5a3c6695593e2d8` |
| Clean tested source | `a5dbda97eb0e2c3b606c238f2264e4b694de6aad` |
| Executor SHA-256 inside the target | `7dbf5ddbce23906517018e0fff51a8c30b092553772e42cc9b665f1618e27a93` |
| Swamp workflow | `pkg4403-proof`, ID `89cdb9e1-56e3-48b4-9aa4-68ceac01effa`, SHA-256 `f3eb6e564d328efc05a25b4e0f5e9106d4bece361147d241fca79fec2170faca` |
| Fixture | Ubuntu 26.04.1 LTS x86_64, apt `3.2.1ubuntu0.1`, dpkg `1.23.7ubuntu1`, python3-apt `3.1.0ubuntu1.1`, NATS `2.15.2`, Swamp `20261114.210101.0-sha.537e03d1` |

## What ran

Swamp drove a private JetStream server, the PHP Gateway order signer and bus publisher, and `orbit-agent execute serve` in a disposable target. The target and reference chroots had independent package databases and archives. Both began with only `proof-neighbor=1.0-1` held. The local index offered `proof-coordinate` at both `1.0-1` and `2.0-1`. The first order selected the older pin.

- The install returned one change. A new signed nonce for the same journal step returned the original result with `repeat=true`. A fresh step at that pin returned zero changes. Five direct reads covered absence, both installed versions, the hold and final absence.
- A matching held pin returned zero changes. A version change and removal while held failed. An unavailable pin failed. Withholding the requested archive produced a signed `package.transaction_failed` receipt on step `14:package`. Restoring it and issuing `15:package` succeeded. An exact downgrade also succeeded.
- The executor refused an implicit install, neighbor upgrade, conflict, file replacement and removal with a reverse dependency. Named removal reported one change, then zero on repeat. Both final dpkg audits were empty. Both targets retained the original held neighbor, and the DUT retained its payload SHA-256 `fec0725da98253e4201218fb5922b6ba8d524b846bf33edf97fb15b6efab2429`. Cleanup reported `left=0`.
- On the reference target, the real PHP APT name validator classified 13 inputs. The pinned Tool planner generated the candidate, install, inventory and simulated-removal commands. The pinned removal workflow supplied the literal dpkg removal argv. Executing those commands produced one install, zero changes on repeat and only the neighbor after removal. The reference exercised this portion of the workflow. Public Tool or Metrics admission, projection and fleet rollout were outside the run.

## What authenticates a receipt

Pinned main verifies the Gateway’s Ed25519 order and correlates the executor’s JSON reply by subject, message ID and body. Earlier run `37145833-f6f0-43a6-8f73-3fd6c72a7037` passed 41 assertions on that unsigned receipt path.

The experimental Cargo feature `package-receipt-attestation` makes the executor load its own key before processing a verified NATS `package.ensure` order. The target generated a separate Ed25519 seed with root ownership and mode `0600`. Only its public pin left the chroot. The executor signed the existing receipt body plus domain, subject, message ID and SHA-256 of the original signed wire. It published the signature in the `Package-Receipt-Ed25519-V1` header on `orbit.receipts.2` and waited for storage before acknowledging the order.

PHP compared live delivery with the copy in `RECEIPTS` and verified all 10 applied and 15 expected failure receipts. Every receipt rejected a changed body, wire order, subject, message ID, signature and verifying key. The stream sequence is storage metadata. The five read replies used stock core NATS. An independent Python verifier can replay all 30 order signatures and 25 receipt signatures from the saved bytes using the fixture pins:

```sh
cd tools/proofs/package
python3 verify.py evidence/native.json 'KWCLGxCDWn9A63pF3W8rvdw3izQc0CHY3yNqSZZPi/A=' '+MzWuho3/7AuhNzzENMiKh/IQFYG+GarOWc1TpErVZk='
```

## Direct source audit of the original eight callers

The PHP registrations are in `apps/gateway/app/Domain/{Metrics,Tools}/direct-operations.php`. The following paths come from source inspection. The reference executions above cover the ordinary Linux APT Tool commands.

| Kind | Admission and routed work |
| --- | --- |
| `metrics.enable` | `AdmitMetricsRoleAction` captures the eligible Linux role owner. `operation-metrics-enable` calls `metrics-docker` for unpinned `docker.io` and `openssl`, then configures containers, exporters and publication. A role record or PHP pool marker alone performs no package install. |
| `metrics.exporter_enable` | `AdmitMetricsExporterAction` records the preference. With a serving Metrics owner, `metrics-exporter-node` requests `prometheus-node-exporter` present and handles separate downloads, units and checks. Without an owner the preference is recorded and the workflow skips Node changes. |
| `tool.apt_repository_add` | `AddAptRepositoryAction` sends repository intent with an empty Tool list through `operation-tool-converge`. Ansible verifies the source key, writes keyring, source and preferences, and refreshes the scoped index. |
| `tool.apt_repository_remove` | `RemoveAptRepositoryAction` checks repository use. The same workflow removes the named source, keyring and preferences. Installed package removal has a separate route. |
| `tool.converge` | `StartToolConvergeAction` and `ToolConvergeIntent` select memberships. `node-converge-tools.yml` publishes sources first. `node-converge-tool.yml` reads each eligible Tool, resolves drift and verifies the write. Protected and Conn Server memberships are excluded from that loop. Release Tools have their own phase. |
| `tool.install` | `StartToolOperationAction` admits manager, ownership, repository and version. `operation-tool-write-209` observes, selects the candidate, installs and verifies. Ordinary APT takes an exact coordinate. |
| `tool.update` | The same write workflow evaluates current state, pin or constraint and hold before applying a candidate. The workflow retains version selection. |
| `tool.remove` | `operation-tool-remove-209` checks installed state, hold and dependency plans, then calls `dpkg --remove -- <name>` for APT. Relinquishing an unowned membership clears the record. |

Conn Server membership updates leave the running service alone. Release Tools use `tool.release` and a checksummed release archive, version directory and executable link. Composer, Vite+, Homebrew and macOS have separate manager contracts. The observer already reads dpkg status and holds, and `tool.apt-inventory` already probes manager inventory. Existing file, systemd and Docker capabilities cover different host resources.

## Additional callers identified by Neon

The updated issue pins the 19-caller map to `2fdece380f43`. Neon identified these eleven additional callers. Orbit project 78 report 115 supplies the branch boundaries below. A branch name alone does not establish a package write. The parent recorded the signed standalone evidence in project reports 116 and 117. [Issue #4403](https://github.com/hardimpactdev/orbit/issues/4403)

| Additional caller | Branch context from the mapping |
| --- | --- |
| `cluster.router_set` | Router edge selection and rollback can take different paths. Package action is conditional. |
| `instance.clone` | Follow the selected child workflows and cleanup. Parent membership alone does not establish an install. |
| `instance.deploy` | Boot, resume, build and install are distinct branches. A build or application dependency may use a different manager. |
| `metrics.disable` | Teardown has separate service, publication and package decisions. |
| `metrics.exporter_disable` | Exporter removal depends on policy and the serving Metrics topology. |
| `node.add` | Bootstrap and enrollment have different prerequisites. The exact package action depends on the selected path. |
| `node.base_inventory` | Inventory reads and sample freshness are the relevant boundary. A stale observation alone does not establish a mutation. |
| `node.converge` | Role, platform and selected phases determine which host work runs. |
| `node.role_add` | Role and platform distinguish host work from a record-only transition. |
| `node.role_converge` | Requirements depend on the selected role and platform. |
| `node.role_relocate` | Placement, role-specific work and record-only transitions require separate treatment. |

The branch details in this table are mapping context. No caller migration or end-to-end caller proof is credited for any of the 19.

## Limits and checks

The new host contract admits one literal Debian name. Presence requires an exact version. It reads installed state with the observer’s dpkg status rules. Mutations use the system Python APT bindings to inspect and commit the same transaction under the frontend lock. The transaction refuses additional package changes, held writes and installed-neighbor Replaces. This is intentionally narrower than a conventional APT install that may add dependencies.

The synthetic packages contained only data files and came from an explicitly trusted local index. Real package scripts, triggers, external repository authentication, production Node key provisioning and rotation, and public caller integration remain unproved. The chroots used a read-only system software tree. APT logged fixture-specific warnings about its pseudo-terminal, optional config directories and local archive sandbox. The command statuses, dpkg read-backs and audit results are in the packet.

The final feature build passed 1,161 Rust library tests across five crates with 25 ignored. Release Clippy passed for the four affected contract and executor crates, including all targets. The PHP signer suite passed 18 tests and 92 assertions. The default release build and the 46-action catalogue check passed. The initial agent suite had 709 passes, 24 failures and 22 ignored under umask `0007`. Clean pinned main reproduced the exact 24 failures, including the dpkg-deb fixture. Under `0022`, both agent suites had 733 passes and 22 ignored. The earlier five-crate rerun before attestation had 1,159 passes and 25 ignored.

The case packet includes the exact native expressions, command outputs, artifact IDs and versions, binary and fixture hashes, signed exchanges and original history digests. The test packet retains every initial failure name and the baseline comparison. [Native evidence](evidence/native.json) · [Test evidence](evidence/tests.json)
