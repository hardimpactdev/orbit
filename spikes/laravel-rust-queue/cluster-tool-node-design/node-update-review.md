# Node Update R1 review

The first slice is an explicit apps-root-only patch on an active Linux app-dev host. It has no child Operation and uses two landed host primitives. The chart keeps the record-only response because both paths enter the same public handler. PHP binds the candidate under the Node hold and preserves the existing settings projection. [Optimized chart](node-update.mmd)

## Phase 1 source review

Stock reference is `origin/main` at `3c2770a9d8422540e6dfd48c8af2491ee4e4cd96`. The transport contract is ADR 0275 and #4490 at `f9f06d2cb1917ed750371897a5805e0af5b797fe` on the migration base. The earlier pins below identify the historical design and fixture.

The two landed file actions cover the explicit Linux app-dev apps-root-only candidate. Selection still needs a shared Gateway hold with settings, lifecycle and root writers. Stock can commit record-only members of a combined patch before the asynchronous apps check finishes. Keep combined patches stock-owned. Preserve the existing record event contract across both branches.

## Existing and source pins

PHP and docs are pinned to `e41b21770bcdcebab1299b8476b61246484a48c5`. The table records the exact blobs.

| Source | Blob |
| --- | --- |
| [docs/cli/node/update.mmd](../../../docs/cli/node/update.mmd) | `f872062d58e2c45ceed73c8f3483cb713727e449` |
| [docs/cli/node/update.mdx](../../../docs/cli/node/update.mdx) | `835dfe49727968af8c9a6ccfde6d0328a0bd36fb` |
| [docs/reference/node-settings.md](../../../docs/reference/node-settings.md) | `5743ee62aca3e117e147f598e8d8ffac25ee3ae6` |
| [apps/gateway/routes/api/node.php](../../../apps/gateway/routes/api/node.php) | `ce0a0df16675ebf8b077cd7fd89a204d33b337c1` |
| [apps/gateway/app/Http/Controllers/Api/NodesController.php](../../../apps/gateway/app/Http/Controllers/Api/NodesController.php) | `1719fa4b3b1ff61d270a7e27cece53ef64fb6f59` |
| [apps/gateway/app/Http/Requests/Nodes/UpdateNodeRequest.php](../../../apps/gateway/app/Http/Requests/Nodes/UpdateNodeRequest.php) | `d1bea3be7298776a19e2205e2f2e46063833a7ce` |
| [apps/gateway/app/Actions/Nodes/UpdateNodeAction.php](../../../apps/gateway/app/Actions/Nodes/UpdateNodeAction.php) | `1b2ad9acb5e2ce08d7740e9a74c7e94ff055ea00` |
| [apps/gateway/app/Domain/Nodes/direct-operations.php](../../../apps/gateway/app/Domain/Nodes/direct-operations.php) | `724200e7c8336012bbe342787c8feac86db33000` |
| [apps/gateway/app/Domain/Nodes/NodeSettingsProjection.php](../../../apps/gateway/app/Domain/Nodes/NodeSettingsProjection.php) | `06376233b720948616f54a8f3b34cb7f3da1820b` |
| [apps/gateway/app/Domain/Nodes/NodeSettingsOperationCompletion.php](../../../apps/gateway/app/Domain/Nodes/NodeSettingsOperationCompletion.php) | `a77b9b2fae46799dae323f2f70f906ca04bb933d` |
| [apps/gateway/app/Domain/Operations/NodeWorkAdmission.php](../../../apps/gateway/app/Domain/Operations/NodeWorkAdmission.php) | `963fca5d43b9d80719a5eff48be58455221885f4` |
| [swamp/workflows/workflow-operation-node-update.yaml](../../../swamp/workflows/workflow-operation-node-update.yaml) | `bd2b11729b2579856ab61aca726ac628be0ff2f8` |

## Admission and ownership

PHP owns active-peer identification, target grant, MCP internal dispatch, keyed replay and request validation. The record-only branch can set a name, platform, LAN address, reboot hold, primary agent, CI, nested-fleet or Instance-host setting where applicable. A name change holds both names, and a primary-agent promotion can demote other Nodes. The stock transaction can persist those record fields in a combined asynchronous request before the terminal apps patch. The selected candidate accepts only a standalone explicit apps-root patch. `ProvisionNodeAction` uses the settings action's enrollment helpers under `node.add` and keeps that ownership.

The stock apps branch checks the effective platform and path and records `node.update` with expected direct writer, caller and admitted settings mask. The name lock protects admission; `NodeWorkAdmission` checks automatic converge. Stock admission supplies no `lock_key`. Candidate admission checks for active PHP settings and removal Operations, then binds the Node, path, owner, steps and `node:<id>` hold atomically. Converge and role writers already take that hold. Stock settings preparation and Node removal refuse an active Rust settings hold. Retain ownership for queued start, receipt correlation, reconciliation, expiry and cancellation. The current bridge reference is `093accd6eedc07bcfdb96ca63c2159851449d9c9` plus `277d766d19c37c4e5ff51cd1bb1f6bdce34c636f`. Its native Process results establish the bridge only for their own slices.

## Swamp phases and outcome

| PHP step | Candidate contract |
| --- | --- |
| Create the apps folder | One signed host `file.ensure` directory order. Use the exact validated root and named owner/group, mode 0755. Verify the approved parent path boundary and use a non-link directory target. |
| Check owner and mode | One new signed `file.read` metadata order after the write receipt. Require a directory and matched owner IDs and mode. Numeric identity comes from authoritative admitted account evidence. Exclude Nodes without that evidence before bind. |
| Direct native result | Translate the settled write and verified metadata to the `NodeSettingsOperationCompletion` input and apply only the current Operation's patch members. Preserve `prepared: true`, `node.settings_root_failed`, request metadata and NodeUpdated. A known failure leaves any created folder and keeps the previous apps setting. |

The landed host source is pinned at `589776b56b5e5853f1667364c08dfb16febde56b`; the Row 2 follow-up is `5b44117593c279affd024bc13f31e55b94954a9a`. The candidate uses one fenced directory order and one receipt. PHP reads the account and each existing parent at admission, Rust rechecks those observations before the write, and one final signed read verifies the folder. The stock path has one workflow with two successful steps, zero signed executor orders and zero executor receipts. Durable starts, dispatch retries and public polls have their own counts. [Host file write](../../../apps/agent/crates/host/src/file.rs) · [Host metadata read](../../../apps/agent/crates/host/src/read.rs)

The pinned direct projection also recognizes a `task_host_input_comments` check, but the stock update caller supplies no comments and the pinned workflow has no withdrawal step. Keep that shape outside the selected scope. Future retirement waits for coverage of default-root reset, inactive non-app-dev explicit root, combined record and apps patches, account/path parity, and outstanding old-owner runs.

## Paired comparison

`node-update-explicit-apps-root` uses equivalent already-provisioned disposable Linux app-dev targets, an authorized ordinary peer and a new fixture-owned root under an existing approved parent. Independently record the old settings, account IDs, parent identity and absence of the root. Submit one ordinary keyed PATCH per owner, replay its key, poll both Operations and require `prepared=true` and the same public settings update. Independently stat the directory for type, UID, GID and mode 0755 and confirm the old root and unrelated settings were untouched. Compare PHP workflow steps with candidate order and receipt IDs, record actual owner, count retries separately and time submission to the first terminal read at the same polling interval. The paired run confirmed the result, metadata, keyed replay and cleanup. [Sanitized proof evidence](../swamp/node/update/evidence/nested-gateway-live-pair.json)
