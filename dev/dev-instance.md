# Omega dev Instance (outer container)

Status on 2026-12-07: **blocked**. The Project exists. The Instance does not exist yet.

## Project

- Old Orbit Project **97**, slug `orbit-omega`, name "Orbit Omega", code `AAN`.
- Repository https://github.com/hardimpactdev/orbit-omega.git, default branch `main`, type `monorepo`, root `public` (the API requires a web root for a monorepo; `.` is refused).
- Copied from Project 78: `default_auto_deploy=false`, task implementer claude / claude-opus-5-5 / medium, reviewer codex / gpt-6.2-astra / high, `task_pr_mode=review_before_pr`, `container_server=conn`.
- `nested_fleet` is still **false**.

## Blocker

`project-update {project: 97, nested_fleet: true}` returns
409 `project.nested_fleet_not_allowed`: "The Project is not on the operator nested-fleet trial allow list."

The Gateway reads that list from its env key `ORBIT_INSTANCES_NESTED_FLEET_PROJECTS`
(JSON list of Project ids; see `apps/gateway/app/Actions/Projects/UpdateProjectAction.php`
and `docs/reference/gateway-environment.md` in hardimpactdev/orbit). No Orbit API or MCP
tool changes Gateway env, so this needs a hand edit on the Gateway host.

Next steps once 97 is on the list:

1. `project-update {project: 97, nested_fleet: true}` (alone, and before any Instance exists:
   the setting cannot change once the Project has an Instance).
2. `instance-create {project_id: 97, node_id: 9, name: "default"}`, then follow the Operation.
3. Verify shell, checkout, cargo/rustc and nested Incus (below).

## Beast capacity (checked 2026-12-07 09:41 UTC)

- Memory: 43.5 GB of 131.7 GB used; swap 38 GB of 103 GB used.
- Disk: `/` 1.16 TB of 1.97 TB used; `/fast` 0.71 TB of 7.47 TB used.
- Subordinate ids: root has 1,000,000,000 (`/etc/subuid` and `/etc/subgid`: `root:1000000:1000000000`).
  Nested containers now take 2,000,000 ids each (not 101M as in November).
  31 nested maps exist (30 stopped, 2454 running); all maps end at id 107,963,776,
  so about 890M ids stay free. Room is not a concern.

## Nesting settings to expect (from Instance 2454)

Incus project `orbit-instances-nested`, container `instance-2454`:

```
security.nesting: "true"
security.idmap.isolated: "true"
security.idmap.size: "2000000"
security.syscalls.intercept.mknod: "true"
security.syscalls.intercept.setxattr: "true"
limits.cpu: "4"
limits.memory: 12GiB
limits.memory.swap: 12GiB
limits.processes: "4096"
```

Plus a disk device for the inner pool: volume `inner-2454` mounted at `/srv/inner-pool`.
The checkout is at `/srv/workspace`. By analogy the Omega container will be
`instance-<id>` in project `orbit-instances-nested`, shell:
`ssh beast incus exec instance-<id> --project orbit-instances-nested -- bash`.
