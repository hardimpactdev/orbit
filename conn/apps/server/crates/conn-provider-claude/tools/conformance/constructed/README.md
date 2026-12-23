# Constructed transcripts

These transcripts combine recorded and synthetic frames to exercise CLI states
missing from the recordings.

- `e16_background_task.ndjson`: `e01_turn` with a background Bash task left running when the
  turn ends: `background_tasks_changed` and `task_started` (`local_bash`,
  `is_backgrounded: true`) before the result. The CLI stays open with background work.
