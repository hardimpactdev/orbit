---
title: "ADR 0276: Drive every task from todo to merged by itself"
sidebarTitle: "0276 Automatic task driver"
description: "In progress. Every task has an automatic or manual mode, Nodes cap tasks in motion across both modes, and the Gateway atomically claims the oldest waiting automatic task in FIFO order for a Node with room."
---

# ADR 0276: Drive every task from todo to merged by itself

Every task declares whether Orbit drives it automatically (`automatic`) or leaves its progression to manual commands (`manual`). Each Node caps how many tasks can be in motion at once across both modes, and the Gateway exposes an atomic FIFO claim endpoint so a task driver can pick up waiting `automatic` tasks without racing manual starts or double-charging capacity.

## Status

In progress.

Foundation slice (`ORB-6767`) in progress: task mode (`automatic` and `manual`), per-Node capacity limits (`beast: 12`), atomic FIFO claim (`POST /api/v1/tasks/drive/claim`), resume visibility for healthy copies, and read-only mode display on the Tasks board. Follow-ups: approval commits and merge queue integration (`ORB-6769`) and the background task driver loop (`ORB-6771`).

Principle: [Agents operate, humans steer](/mission#principles) and [Deterministic first](/mission#principles). Orbit owns admission, capacity accounting, and FIFO ordering in deterministic Gateway code so the background driver only steers work that has room to run.

## Context

- Every task runs in external/manual mode with no way to distinguish tasks that Orbit drives end to end from tasks an operator steps through by hand.
- Nodes have no unified cap on tasks in motion across both modes. Only nested-fleet task copies had a separate cap (`ORBIT_TASKS_COPIES_MAX`), leaving plain task copies uncapped and manual starts unable to coordinate with automated claims.
- When a `todo` task already owns a healthy task copy and one of its subtasks resumes, the parent task can remain in `todo` and disappear from the active board view.
- Driving a task from `todo` to merged spans multiple slices: mode and capacity admission (`ORB-6767`), approval commits and merge queue handoff (`ORB-6769`), and the background driver loop (`ORB-6771`). Existing manual workflows must keep running unchanged until the driver loop turns on.

## Decision

Orbit introduces a per-task driving mode, a per-Node limit on tasks in motion with one admission lock, an atomic FIFO claim endpoint, and a multi-PR driver architecture.

### Task mode

Every parent task has a `mode` of `automatic` or `manual`:

- New tasks default to `automatic`.
- Existing tasks migrated from before this change stay `manual`.
- Proof tasks always stay `manual`.
- Operators and agents can switch a task's mode at any time through the API, CLI (`orbit task:create --mode`, `orbit task:update --mode`), or MCP.
- The Tasks board in the web app displays the task mode read-only and offers no toggle.
- Task `mode` does not lock agent settings. Each role's agent settings (`implementer` and `reviewer` provider, model, and effort) stay switchable under the existing per-role thread lock: changeable until that role has its first thread in the task copy, after which updates to that role return `409 tasks.agent_settings_locked`.

### Per-Node capacity limits and admission lock

Each Node caps the total number of tasks in motion across both `automatic` and `manual` modes. The initial limit for `beast` is `12`.

- One lock per Node serializes FIFO claims, manual `orbit task:start` requests, and warm proof admissions so concurrent callers cannot exceed the Node's limit.
- A full Node does not fail waiting `automatic` tasks. They stay in `todo` with a wait reason until a slot opens.
- A manual `orbit task:start` against a full Node returns a retryable "Node full" response instead of queuing or starting an Operation.
- Copy provisioning accepts an already claimed `running` task without double-charging the Node's capacity.

### Atomic FIFO claim

The Gateway exposes `POST /api/v1/tasks/drive/claim` in `apps/gateway/routes/api/task-drive.php` with idempotency key `Idempotency-Key: drive:TASK`.

- Under the Node's admission lock, the endpoint checks remaining capacity and atomically claims the oldest waiting `automatic` task targeting that Node.
- Claiming transitions the task into `running` and hands it into copy provisioning so no second claim or manual start can race it.
- `automatic` marks a task eligible for FIFO claim; no background driver runs yet, so until `ORB-6771` lands, existing start workflows (`orbit task:start`) still apply.

### Resume visibility

When a `todo` task already has a healthy task copy and a subtask resumes, the Gateway keeps the parent task in an active in-progress state so it remains visible on the active Tasks board.

### Architecture across follow-up PRs

The end-to-end driver splits into three coordinated slices:

1. **Foundation (`ORB-6767`, this slice):** `automatic` and `manual` task mode, per-Node capacity cap (`beast: 12`), shared admission lock, `POST /api/v1/tasks/drive/claim`, resume visibility, and read-only board display.
2. **Approval and merge queue (`ORB-6769`):** Approval commits and merge queue handoff via the Gateway `task:pr-merge` operation (API/MCP, documented in `docs/cli/task/pr-merge.mdx` from `ORB-6769`).
3. **Background driver (`ORB-6771`):** Automated driving loop that claims waiting `automatic` tasks and advances them through turns, checks, review, and merge.

## Rejected alternatives

- **Enabling the background driver in the same PR as mode and capacity:** Shipping the admission contract first lets operators inspect modes, verify Node limits, and keep existing manual workflows unchanged until `ORB-6771` lands.
- **Separate capacity counters for automatic and manual tasks:** Separate pools would let manual starts starve or overcommit a Node running automatic tasks. One shared cap per Node reflects real host memory and CPU limits.
- **Editable mode toggle on the web board:** The web app is a live view of fleet state; keeping mode changes in the API, CLI, and MCP preserves one mutation path for humans and agents.
- **Porting driver or admission logic into the Rust executor or Swamp:** Task admission and state transitions belong in the Gateway. Neither Rust primitives nor Swamp workflows change for this decision.

## Consequences

- Every new task is ready for automatic driving by default while existing tasks and proof tasks stay manual.
- Nodes cannot be overloaded by concurrent automatic claims, manual starts, or warm proofs.
- Existing manual workflows continue without behavior change until the background driver (`ORB-6771`) is enabled.
- Follow-up PRs (`ORB-6769` and `ORB-6771`) build on the claim route and capacity contract without changing the mode or admission model.

## Affects

- Components: apps/gateway, apps/cli, apps/web, apps/docs, packages/php-sdk
- ADRs: builds on [ADR 0250](/decisions/0250-run-instances-and-task-groups-in-incus-containers), [ADR 0257](/decisions/0257-open-a-task-copy-pull-request-by-mode-and-never-merge-it), and [ADR 0272](/decisions/0272-merge-through-a-github-merge-queue).
- Detail: [Tasks](/reference/tasks), [Web app](/reference/web-app#live-tasks), [Gateway environment](/reference/gateway-environment), [task:create](/cli/task/create), [task:update](/cli/task/update), [task:start](/cli/task/start).
- Verify: `composer docs-build && composer docs-lint && bin/check-flows`, Gateway Pest tests for task mode, Node capacity limits, FIFO claim, and resume visibility, and web app unit/browser tests for the read-only mode display.
