PRAGMA foreign_keys = ON;
BEGIN;
INSERT INTO nodes (id, name, status, public_ssh_host, wireguard_ip) VALUES
  (1, 'fixture-gateway', 'active', '127.0.0.1', '127.0.0.1'),
  (2, 'fixture-app', 'active', '192.0.2.2', '192.0.2.2'),
  (3, 'fixture-analytics', 'active', '192.0.2.3', '192.0.2.3'),
  (4, 'fixture-vpn', 'active', '192.0.2.4', '192.0.2.4');
INSERT INTO node_roles (id, node_id, role, status) VALUES
  (1, 1, 'gateway', 'active'), (2, 1, 'vpn', 'active'),
  (3, 2, 'app-dev', 'active'), (4, 3, 'analytics', 'active'), (5, 4, 'vpn', 'active');
INSERT INTO projects (id, name, slug, repository_url, repository_identity, code) VALUES
  (1, 'Analytics fixture', 'analytics-fixture', 'https://example.test/fixture.git', 'https://example.test/fixture.git', 'AXF');
INSERT INTO instances (id, project_id, node_id, name, checkout_path, status) VALUES
  (1, 1, 2, 'main', '/fixture/application', 'source_resolved');
INSERT INTO routes (id, project_id, node_id, domain, provenance, publication, status) VALUES
  (1, 1, 2, 'fixture.example.test', 'explicit', 'private', 'pending');
INSERT INTO route_targets (route_id, instance_id, position) VALUES (1, 1, 0);
UPDATE routes SET status = 'active', sites_published = 1 WHERE id = 1;
UPDATE instances SET status = 'active' WHERE id = 1;
INSERT INTO settings (scope_type, scope_id, key, value) VALUES
  ('gateway', 0, 'analytics.site.1', '{ "domain": "previous.example.test", "timezone": "Europe/Amsterdam", "goals": [] }'),
  ('gateway', 0, 'fixture.keep', 'untouched'),
  ('node', 2, 'analytics.site.1', 'untouched');
COMMIT;
