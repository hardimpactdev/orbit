-- The firewall engine spike's private fixtures, loaded by `fx up`. Node 2 is the namespaced target whose executor
-- answers on the private bus; the others exist for the admission refusals.
insert into nodes (id, name, status, platform, public_ssh_host, public_ssh_port, wireguard_ip, created_at, updated_at) values
  (1, 'spike-gateway', 'active', 'linux', 'spike-gateway.invalid', 22, '127.0.0.1', '2026-12-01 00:00:00', '2026-12-01 00:00:00'),
  (2, 'spike-fw-target', 'active', 'linux', 'spike-fw-target.invalid', 2222, '10.231.0.2', '2026-12-01 00:00:00', '2026-12-01 00:00:00'),
  (3, 'spike-mac', 'active', 'darwin', 'spike-mac.invalid', 22, '10.231.9.3', '2026-12-01 00:00:00', '2026-12-01 00:00:00'),
  (4, 'spike-outsider', 'active', 'linux', 'spike-outsider.invalid', 22, '127.0.0.2', '2026-12-01 00:00:00', '2026-12-01 00:00:00'),
  (5, 'spike-busy', 'active', 'linux', 'spike-busy.invalid', 22, '10.231.9.5', '2026-12-01 00:00:00', '2026-12-01 00:00:00'),
  (6, 'spike-mac-ruled', 'active', 'darwin', 'spike-mac-ruled.invalid', 22, '10.231.9.6', '2026-12-01 00:00:00', '2026-12-01 00:00:00');
insert into node_roles (node_id, role, status, created_at, updated_at) values (1, 'gateway', 'active', '2026-12-01 00:00:00', '2026-12-01 00:00:00');
-- A deny the allow on 9000/tcp from any conflicts with.
insert into firewall_rules (node_id, action, source, protocol, port, status, label, created_at, updated_at)
  values (2, 'deny', 'any', 'tcp', '9000', 'active', 'fixture deny', '2026-12-01 00:00:00', '2026-12-01 00:00:00');
-- A recorded rule on the darwin Node 6, for remove's unsupported-node (Node 3 stays rule-less for list's empty case).
insert into firewall_rules (node_id, action, source, protocol, port, status, label, created_at, updated_at)
  values (6, 'allow', 'any', 'tcp', '8080', 'active', 'fixture mac rule', '2026-12-01 00:00:00', '2026-12-01 00:00:00');
-- An open Operation that holds Node 5's firewall lock.
insert into operations (operation_version, kind, target_type, target_id, node_id, lock_key, input, state, status, sequence, attempts,
  triggered_by, created_at, updated_at)
  values (1, 'firewall.allow', 'node_firewall', 5, 5, 'node_firewall:5', '{"node_id":5}', '[]', 'running', 1, 0, 'operator',
  '2026-12-01 00:00:00', '2026-12-01 00:00:00');
create table if not exists cache (key varchar not null primary key, value text not null, expiration datetime not null);
