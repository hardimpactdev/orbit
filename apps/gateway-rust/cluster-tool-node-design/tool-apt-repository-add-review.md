# APT repository Add R1 review

Initial publication of one signed APT source with no referring packages. Existing Homebrew nodes need the separate readable-prefix consequence to qualify. [Optimized chart](tool-apt-repository-add.mmd)

## Existing and source pins

PHP and docs use source `3c2770a9d8422540e6dfd48c8af2491ee4e4cd96`. The table records the exact blobs.

| Source | Blob |
| --- | --- |
| [docs/cli/tool/apt-repository-add.mmd](../../../docs/cli/tool/apt-repository-add.mmd) | `c44cdcfcd8864b9ac76ca0c9b9da3287fc2b24ba` |
| [docs/cli/tool/apt-repository-add.mdx](../../../docs/cli/tool/apt-repository-add.mdx) | `0dde6625e854d611de978cfbf99eb799a932d7e7` |
| [docs/reference/tools.md](../../../docs/reference/tools.md) | `93219ba9783118fb69748d8bb9fc2f3c6d0d4766` |
| [apps/gateway/routes/api/tool.php](../../../apps/gateway/routes/api/tool.php) | `89e3caba8ad20ab6f16b838ca182b57967da55cf` |
| [apps/gateway/app/Http/Controllers/Api/AptRepositoriesController.php](../../../apps/gateway/app/Http/Controllers/Api/AptRepositoriesController.php) | `9762ceb2ae16da72a9494177005ed76e20d6b49b` |
| [apps/gateway/app/Actions/Tools/AddAptRepositoryAction.php](../../../apps/gateway/app/Actions/Tools/AddAptRepositoryAction.php) | `3b73a248dc218758681574de74cdaaeb855628d9` |
| [apps/gateway/app/Domain/Tools/AptRepositoryProjection.php](../../../apps/gateway/app/Domain/Tools/AptRepositoryProjection.php) | `a4d61740f1a3dcd491016fab7d6fa5642b955551` |
| [apps/gateway/app/Domain/Tools/direct-operations.php](../../../apps/gateway/app/Domain/Tools/direct-operations.php) | `16a893fc411622f602da3086e9754a47a2048a85` |
| [swamp/workflows/workflow-operation-tool-converge.yaml](../../../swamp/workflows/workflow-operation-tool-converge.yaml) | `760fc382219436d5241ede43b59b2e6610096584` |
| [swamp/ansible/tasks/node-converge-tools.yml](../../../swamp/ansible/tasks/node-converge-tools.yml) | `fa6a61ab7ae8f112f71d0df4ffdb3dcd2ab27329` |
| [swamp/ansible/tasks/node-converge-repository.yml](../../../swamp/ansible/tasks/node-converge-repository.yml) | `608a95f8c71a094748ed549948c43ff2f01dd35a` |
| [swamp/ansible/tasks/node-converge-tool-repository.yml](../../../swamp/ansible/tasks/node-converge-tool-repository.yml) | `3532064f733b211e510c8161489b1e25c6885872` |

## Admission, execution and retirement

The public ToolOwning gate is evaluated before dispatch and stock keyed admission is preserved. Pin manager-derived APT scope and the specific repository through result, including late receipts, never-ran restoration and timeout handling. Tool and Node Converge call a repository publication phase inside their own coordinator, so they keep their existing ownership. Direct add/remove use the shared workflow with an empty Tool list.

Replace Write the intent and Prepare pinned SSH input with the saved immutable plan; replace the tagged Converge tools machine work with the individually enumerated orders; replace Report Tool converge and its local cleanup with checked Gateway projection and transfer retirement. The stock package/repository result checkpoint precedes the optional Homebrew ACL pass. The scoped candidate qualifies only where that pass is inapplicable before admitting effects.

The verified key remains outside trusted APT paths until exactly one primary fingerprint matches. The existing Swamp stage can reuse an existing matching key, or fetch and dearmor a replacement in private scratch. This first-publish slice assumes existing scoped root-owned parents and an absence-guarded file creation contract, then tests the three writes and the scoped APT index. Existing host file.ensure and file.read are pinned at 589776b56b5e5853f1667364c08dfb16febde56b. Absence compare-and-write, chosen artifact ingestion and scoped APT refresh remain gaps. A failed scoped refresh leaves the repository failed without deleting loaded bytes. Republish and key rotation remain outside scope.

On success the candidate has 11 signed requests and correlated results. The seven reads receive independent read replies. The three file writes and one index refresh have four durable receipts. The stock path has zero signed executor requests. Retirement requires parity for failure, prior-row recovery, unlocked repeat and old-bound workers.

## Planned comparison

apt-repository-add-one-signed-source. Use equivalent already-provisioned disposable Linux hosts with the same signed local fixture archive, approved parents, no Linux Homebrew prefix and no Tool reference. Independently capture neighboring APT files and package state. Start both legs through the normal authorized keyed API and poll. Require exact source, owner and modes, held preference, key fingerprint and visible indexed fixture package without installing it. Compare PHP outcome and zero signed calls against the planned 11 exchanges. Remove fixture-owned source material in cleanup. Native comparison pending.

## Phase 1 source review

The PHP report maps key mismatch to tool.repository_key_mismatch and a failed fetch or index read to tool.repository_unavailable. Other publication errors use tool.repository_failed. Terminal timeout updates only the current repository generation. A proven never-ran operation restores the previous generation or deletes the fresh row. Late reports still pass the stock generation guard.

The PHP reference is `3c2770a9d8422540e6dfd48c8af2491ee4e4cd96`. #4474 updates the Gateway Composer lock (Laravel framework 13.45.0, Laravel AI 1.4.3 and Symfony YAML 8.2.0) without changing these application routes or projections. The migration base `f9f06d2cb1` adds #4490 over the shared bus contracts in ADR 0275. Candidate machine orders, receipts and subject builders use `orbit_nats::machine` and `orbit_nats::subjects`. Keep existing PHP Operation notices and Activity on their stock surfaces. [ADR 0275](../../../docs/decisions/0275-share-nats-types-and-events-in-orbit-nats.md)
