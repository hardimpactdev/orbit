# Schedule transport

The Hub sends sealed Schedule mutation orders to `<prefix>.agent.<node>.orders`. The agent journals the result and publishes a receipt. The order parser validates known fields and accepts additive fields.

## Shared values

| Field | Type | Rule |
| --- | --- | --- |
| `instance_id` | u64 | The Instance; its container is `instance-<id>` in Incus project `<prefix>-instances`. A missing container answers `schedule.target_unavailable`. |
| `schedule_id` | string | Lower-case UUID, version 1 to 5 (Orbit's Schedule ids). |
| `working_directory` | string | Absolute, inside `/srv/workspace`, no `..`. Orbit's rule: the application folder for a Laravel source, else the workspace. |
| `calendar` | string | systemd `OnCalendar`, 1 to 255 printable ASCII; checked in the container with `systemd-analyze calendar`. |
| `command` | string | Secret. 1 to 4,096 bytes, no NUL, CR or LF. The Hub stores it encrypted. Keep it out of Operation records, events, and logs. |
| `timeout_seconds` | u32 | 1 to 86,400. |
| `desired` | string | `enabled` or `disabled`. |

The agent fixes the run account (`www-data`, home `/var/www`, `/bin/bash` as a login shell) and `PATH` (`roles::instances::path`), as it does for the Instance's Processes. The Hub does not send them.

## Actions

| Kind | Params | Result |
| --- | --- | --- |
| `schedule.create` | `{instance_id, schedule_id, working_directory, calendar, command, timeout_seconds, desired}` | `{service, timer, enabled, active}` |
| `schedule.enable` | `{instance_id, schedule_id}` | `{service, timer, enabled, active}` |
| `schedule.disable` | `{instance_id, schedule_id}` | `{service, timer, enabled, active}` |
| `schedule.run` | `{instance_id, schedule_id}` | `{service}` (started, not waited for) |
| `schedule.destroy` | `{instance_id, schedule_id, cascade?}` (`cascade` defaults to `false`) | `{removed}`: whether any Schedule file was there |
| `schedule.install_instance_definitions` | `{instance_id, schedules: [{schedule_id, working_directory, calendar, command, timeout_seconds, desired}]}` | `{installed: [id], removed: [id]}` |

`schedule.create` is also the update: send the full new values. `enabled` and `active` read back the timer after the change. `schedule.destroy` with `cascade: false` answers `schedule.run_active` while a run is active; send `cascade: true` only when the Instance goes too.

## Logs

`schedule.logs` uses Core NATS request/reply on `<prefix>.agent.<node>.rpc`. The sealed request carries the Instance, Schedule, line limit, and redaction values. The agent reads through the Incus exec socket and redacts the output before replying. The Hub also redacts the response. A reply contains `unit`, `output`, and `truncated`. Entries are newest first, at most 1,000 entries and 1 MiB.

## Hook in `instance.create`

Orbit captures a Project's schedule definitions as Schedules of the new Instance with `desired_timer_state = disabled` (`InstantiateProjectRuntimeDefinitionsAction::captureSchedule`), then installs them (`ScheduleInstanceOperation`, kind `schedule.install_instance_definitions`).

During `instance.create`, after the container starts:

1. Record one Schedule per Project schedule definition that matches the Instance's environment, with `desired: "disabled"`. Refuse a name already taken on the Instance (`schedule.retry_conflict`).
2. Record a `schedule.install_instance_definitions` Operation and send every Schedule the Instance has, including an empty list. The agent removes every other Schedule in the container first. That clears the Schedules a copy brought from its seed, as Orbit's `instance.prepare` purge does.
3. Settle the install Operation with the resulting Schedule states. Save the successful result as a step of `instance.create` so it can resume after a restart.

## Run completion

The service's `ExecStartPre` notes when a run starts and whether its timer started it (systemd sets `TRIGGER_UNIT`), under `/run/<prefix>-schedule-starts`. Its `ExecStopPost` adds how the run ended and writes a run record under `/var/lib/<prefix>/schedule-runs`: `<end> <SERVICE_RESULT> <EXIT_CODE> <EXIT_STATUS> <start> <timer|manual>`, with times in Unix seconds and `-` for what is not known. A node converge gives services installed before that the current hooks. A systemd path unit starts the reporter when records arrive or the agent recreates its socket. The reporter holds each record until the agent acknowledges it over the mounted Unix socket.

The agent identifies the Instance from the caller's cgroup and writes the record to its durable queue. It sends a `ScheduleRun` request, with `started_at` and `trigger` when the record has them, on `<prefix>.agent.<node>.schedule_runs` and removes the queued record after the Hub commits and acknowledges it. Delivery wakes when the queue gets a record or the agent starts. A failed delivery retries with backoff.

When a release stops, the agent collects remaining records through the Incus file API. One query reads the affected timers from the live release. A report without an observation preserves the stored timer state.
