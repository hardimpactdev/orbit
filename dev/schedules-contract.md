# Schedule actions: the contract the Gateway needs

The agent side of slice 5's schedule family is built (`crates/agent/src/executor/schedules/`). The Gateway's `schedule:*` and `project:schedule:*` endpoints come after the move onto laravel-rust (`dev/laravel-rust-move.md`). This file is what that work needs.

Every action goes to `<prefix>.agent.<node>.action` as `ActionRequest {id, kind, params}`. Params refuse unknown fields. A failure answers `ok: false` with `error` = `"<code>: <summary>"`, plus ` (<check>)` for `schedule.invalid` and ` (step <step>)` for `schedule.failed`. The codes are in `docs/concepts/schedules.mdx`.

## Shared values

| Field | Type | Rule |
| --- | --- | --- |
| `instance_id` | u64 | The Instance; its container is `instance-<id>` in Incus project `<prefix>-instances`. A missing container answers `schedule.target_unavailable`. |
| `schedule_id` | string | Lower-case UUID, version 1 to 5 (Orbit's Schedule ids). |
| `working_directory` | string | Absolute, inside `/srv/workspace`, no `..`. Orbit's rule: the application folder for a Laravel source, else the workspace. |
| `calendar` | string | systemd `OnCalendar`, 1 to 255 printable ASCII; checked in the container with `systemd-analyze calendar`. |
| `command` | string | Secret. 1 to 4,096 bytes, no NUL, CR or LF. Never log it; keep it out of Operation input as Orbit does (`command_hash` plus a secret reference). |
| `timeout_seconds` | u32 | 1 to 86,400. |
| `desired` | string | `enabled` or `disabled`. |

The agent fixes the run account (`www-data`, home `/var/www`, `/bin/bash` as a login shell) and `PATH` (`roles::instances::path`), as it does for the Instance's Processes. The Gateway does not send them.

## Actions

| Kind | Params | Result |
| --- | --- | --- |
| `schedule.create` | `{instance_id, schedule_id, working_directory, calendar, command, timeout_seconds, desired}` | `{service, timer, enabled, active}` |
| `schedule.enable` | `{instance_id, schedule_id}` | `{service, timer, enabled, active}` |
| `schedule.disable` | `{instance_id, schedule_id}` | `{service, timer, enabled, active}` |
| `schedule.run` | `{instance_id, schedule_id}` | `{service}` (started, not waited for) |
| `schedule.destroy` | `{instance_id, schedule_id, cascade?}` (`cascade` defaults to `false`) | `{removed}`: whether any Schedule file was there |
| `schedule.logs` | `{instance_id, schedule_id, lines}` (`lines` 1 to 1,000) | `{unit, output, truncated}`: newest first, at most 1 MiB, same cut rule as `process.logs`; `truncated` when the line or byte limit left out older entries |
| `schedule.install_instance_definitions` | `{instance_id, schedules: [{schedule_id, working_directory, calendar, command, timeout_seconds, desired}]}` | `{installed: [id], removed: [id]}` |

`schedule.create` is also the update: send the full new values. `enabled` and `active` read back the timer after the change. `schedule.destroy` with `cascade: false` answers `schedule.run_active` while a run is active; send `cascade: true` only when the Instance goes too. Redact secrets in `schedule.logs` output on the Gateway, as for `process:logs`.

## Hook in `instance.create`

Orbit captures a Project's schedule definitions as Schedules of the new Instance with `desired_timer_state = disabled` (`InstantiateProjectRuntimeDefinitionsAction::captureSchedule`), then installs them (`ScheduleInstanceOperation`, kind `schedule.install_instance_definitions`).

In Omega's `instance.create` Operation, after `instance.start` succeeds:

1. Record one Schedule per Project schedule definition that matches the Instance's environment, with `desired: "disabled"`. Refuse a name already taken on the Instance (`schedule.retry_conflict`).
2. Send `schedule.install_instance_definitions` with every Schedule the Instance has (an empty list too). The agent removes every other Schedule in the container first. That clears the Schedules a copy brought from its seed, as Orbit's `instance.prepare` purge does.
3. On success mark them active; on failure fail the step with the agent's code.

## Left to the Gateway

- Name rules (`^[a-z0-9]+(-[a-z0-9]+)*$`, at most 63) and the per-Instance unique name, from `ScheduleSpecificationValidator`.
- Cron expressions. Orbit's newer path fires cron calendars from Swamp (`ScheduleTrigger::forCalendar`, `gw:families/core_ops/schedule_cron_calendar.rs`). Omega only uses systemd timers, so the Gateway either refuses cron or converts it to `OnCalendar` before sending.
- Run completion records are built and event-driven: the service's `ExecStopPost` writes `/var/lib/<prefix>/schedule-runs/<id>`
  in the container. The container's `<prefix>-schedule-reports.path` (`DirectoryNotEmpty=` on that folder, `PathChanged=` on the
  socket folder) starts a oneshot reporter that moves the records to `/var/lib/<prefix>/schedule-runs-held`, posts them with the
  timer state to the agent's `/var/lib/<prefix>-schedule-reports/reports.sock` (mounted read-only into every container by the
  project's default profile), and deletes each one the agent answers it holds. The agent names the container by the peer's
  cgroup, writes each run to its durable queue (`<lib>/agent/schedule-runs`) and sends it as a `ScheduleRun` request on
  `<prefix>.agent.<node>.schedule_runs`; the Gateway answers `{ok}` after it records `last_run_at`, `last_run_status`,
  `last_run_exit_code` and `timer_state`. Sends happen on a new report and at agent start; only a failed send is retried
  (5 s doubling to 5 min) while the queue holds runs. Nothing execs into a container on a timer. Every `schedule.create` and
  node converge (running containers with Schedules) puts the reporter in place; containers need `curl` (in the image).
