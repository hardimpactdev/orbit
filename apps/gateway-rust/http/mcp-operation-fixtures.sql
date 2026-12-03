-- One overdue-alert Activity whose properties name Operation 10 (node 6's, http/operation-fixtures.sql), so a client can
-- follow an alert to its Operation through MCP. Loaded after fixtures.sql and operation-fixtures.sql.
insert into activity_log (id, log_name, description, command, request_id, status, properties, created_at, updated_at)
values (20, 'operations', 'operation.overdue', 'operation:overdue-alert', 'f6000000-0000-4000-8000-000000000020', 'succeeded',
  '{"event":"operation.overdue","operation_id":10,"kind":"tasks.check","target_type":"task_group","target_id":110,"node_id":6,"overdue_since":"2026-12-01T06:15:00.000000Z","run_budget_seconds":900,"occurred_at":"2026-12-01T06:16:00.000000Z","request_id":"f6000000-0000-4000-8000-000000000020","text":"Operation 10 (tasks.check) exceeded its run budget.","webhook":{"outcome":"done"}}',
  '2026-12-01 06:16:00', '2026-12-01 06:16:01');
