# Project Phase 2

The Project module exposes `project::ENGINE_HANDLER` for `project.detect`, `project.observe`, `project.pr_merge` and `project.routine`. Register it by declaring `mod project;` outside the test gate and adding `project::ENGINE_HANDLER` to `conn_tasks::ENGINE_HANDLERS`. The handler uses the existing engine event socket. These operations have zero machine steps.

The worker expects a version 1 Operation with a Project target and a durable Rust binding. The binding uses `state.swamp_run_id = "engine-<id>"`, `state.engine.owner = "rust"` and `state.engine.local_plan` equal to the admitted kind, with the original budget and deadline and `start_pending = true`. The worker acquires the SQLite writer before reading that binding or projection rows. It settles the Operation and releases any lock in the same transaction as projection. Terminal replay leaves subsequent inspection writes intact. Cancellation or expiry that wins before projection leaves the inspection untouched.

| Operation | Rust implementation | Remaining integration |
| --- | --- | --- |
| `project.detect` | Projects fresh, unchanged manifest evidence and retains the registry fields already in SQLite. Applies the settings-drift verdict after the inspection write. | PHP needs to persist the attempt-bound collector output as `state.engine.project_detect`, including the admitted Project snapshot and actual prefix from the original attempt. It also needs authenticated continuation for changed evidence and prefix failure handling. |
| `project.routine` | Uses the captured Project, groups and UTC admission instant to settle the already fulfilled weekly slot with zero group requests. | PHP binds the keyed fulfilled manual case during admission and wakes Rust after commit. See [Project worker integration](worker-integration.md#routine-rollout). |
| `project.observe` | PHP remains the active owner. | Bind watched PR evidence and the authoritative findings revision to the captured groups. Establish child eligibility before handing execution to Rust. |
| `project.pr_merge` | PHP remains the active owner. | Persist the expected-head squash claim under the Project lock. Provide a scoped installation-token grant and revoke, with authoritative PR readback after an ambiguous PUT. |

## Persistent comparisons

The four stock workflows exercise PHP with synthetic external boundaries. The [capture comparison](../../swamp/project/selector-pair.yaml) runs the pinned stock Swamp behavior and the locked Rust tests on equivalent synthetic input. Its SQLite test exercises Detect and Routine settlement, early deadline delivery, cancellation, lock release and terminal replay. Ordinary request admission, provider effects and ownership handoff still require the comparisons in the approved briefs.

To run the capture comparison on the nested Gateway, stage `selector-pair.yaml` in a private Swamp repository under `workflows/`. Stage `stock-captures.ts`, `routine/fulfilled-slot.json` and the locked Rust test binary (as `project-tests`) in a private bundle directory. Run `swamp workflow run project-selector-pair --input bundle=PATH --skip-reports` as `orbit` with `HOME=/home/orbit` and `SWAMP_API_KEY_FILE=/home/orbit/.config/swamp/api-key`. The workflow removes its per-run archives, captures and tree scratch. Remove the staging bundle after retaining sanitized evidence.
