-- Synthetic fixtures for the activity:show probe, loaded into two fresh copies of the migrated Gateway schema (one per
-- server). Node addresses are loopback aliases, so a client that binds 127.0.10.x is that Node to both servers.
insert into nodes (id, name, status, public_ssh_host, wireguard_ip, created_at, updated_at) values
  (1, 'spike-gateway', 'active', '127.0.10.1', '127.0.10.1', '2026-12-01 00:00:00', '2026-12-01 00:00:00'),
  (2, 'spike-peer-with-access', 'active', '127.0.10.2', '127.0.10.2', '2026-12-01 00:00:00', '2026-12-01 00:00:00'),
  (3, 'spike-peer-without-access', 'active', '127.0.10.3', '127.0.10.3', '2026-12-01 00:00:00', '2026-12-01 00:00:00'),
  (4, 'spike-peer-provisioning', 'provisioning', '127.0.10.4', '127.0.10.4', '2026-12-01 00:00:00', '2026-12-01 00:00:00'),
  (5, 'spike-serving-host', 'active', '127.0.10.5', '127.0.10.5', '2026-12-01 00:00:00', '2026-12-01 00:00:00');
insert into node_roles (node_id, role, status, created_at, updated_at) values (1, 'gateway', 'active', '2026-12-01 00:00:00', '2026-12-01 00:00:00');
insert into node_access (consumer_node_id, serving_node_id, created_at, updated_at) values (2, 1, '2026-12-01 00:00:00', '2026-12-01 00:00:00');
insert into settings (scope_type, scope_id, key, value, is_secret, created_at, updated_at)
  values ('gateway', 0, 'gateway.serving_node_id', '5', 0, '2026-12-01 00:00:00', '2026-12-01 00:00:00');

-- 1: an ordinary overdue-alert row, as both queue implementations write it.
insert into activity_log (id, log_name, description, command, request_id, status, properties, created_at, updated_at)
values (1, 'operations', 'operation.overdue', 'operation:overdue-alert', '7e0c3f0e-6a52-4d0e-9f4b-1d2a3b4c5d6e', 'succeeded',
  '{"event":"operation.overdue","operation_id":7,"kind":"tasks.check","overdue_since":"2026-12-01T00:00:00.000000Z","text":"Operation 7 (tasks.check) exceeded its run budget.","webhook":{"outcome":"done"}}',
  '2026-12-01 01:02:03', '2026-12-01 01:02:04');

-- 2: synthetic protected and ordinary values, nested. All secrets here are fake.
insert into activity_log (id, log_name, description, command, request_id, status, caller_node_id, target_node_id, caller_ip,
  duration_ms, exit_code, error_code, subject_type, subject_id, properties, created_at, updated_at)
values (2, 'commands', 'node:show', 'node:show', '2b9a4c1e-3f2d-4e5a-8b6c-7d8e9f0a1b2c', 'failed', 2, 1, '127.0.10.2',
  42, 1, 'spike.synthetic', 'App\Models\Node', 1,
  '{"api_token":"tok-123","apiKey":"k","public_key":"ssh-ed25519 AAAAspike","token_count":3,"tokens":7,"session_enabled":true,
    "idempotency_key":"idem-1","Authorization":"Basic Zm9vOmJhcg==",
    "nested":{"password":"p","url":"https://user:pw@example.test/x","list":[{"secret":"s","name":"ok"},"Bearer abcdefgh12345","plain"]},
    "note":"DB_PASSWORD=hunter2 then ghp_abcdefghijklmnop1234 then APP_KEY: base64abc and done",
    "header":"Authorization: Basic Zm9vOmJhcg== tail",
    "json_text":"{\"password\": \"x\", \"ok\": 1}",
    "pem":"x","block":"-----BEGIN PRIVATE KEY-----\nabc\n-----END PRIVATE KEY-----",
    "environment":{"A":"1","9x":"2","B_C":"3"},
    "child_phases":[{"key":"build.step-1"},{"key":"has space"}],
    "content_text":"secret body","bad\u0007name":"v","0":"dropped at top level",
    "map":{"0":"a","1":"b"},"empty":{},"mixed":{"5":"five","x":"y"},
    "ordinary":"https://example.test/path?q=1","count":2}',
  '2026-12-01 02:03:04', '2026-12-01 02:03:05');

-- 3: no properties.
insert into activity_log (id, log_name, description, command, request_id, status, properties, created_at, updated_at)
values (3, 'commands', 'gateway:status', 'gateway:status', '9c8b7a6f-5e4d-4c3b-8a2f-1e0d9c8b7a6f', 'running', null,
  '2026-12-01 03:04:05', '2026-12-01 03:04:05');
