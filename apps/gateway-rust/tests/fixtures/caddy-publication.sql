CREATE TABLE nodes (id INTEGER PRIMARY KEY, name TEXT, platform TEXT, architecture TEXT, user TEXT,
    status TEXT, wireguard_ip TEXT, lan_ip TEXT, instance_bridge TEXT);
INSERT INTO nodes VALUES (10,'gateway','linux','amd64','orbit','active','10.44.0.10','192.0.2.10',NULL);
INSERT INTO nodes VALUES (11,'router','linux','amd64','orbit','active','10.44.0.11','192.0.2.11',NULL);
INSERT INTO nodes VALUES (12,'workload','linux','amd64','orbit','active','10.44.0.12','192.0.2.12','10.150.12.0/24');
CREATE TABLE node_roles (id INTEGER PRIMARY KEY, node_id INTEGER, role TEXT, status TEXT, failed_step TEXT);
INSERT INTO node_roles VALUES (1,10,'gateway','active',NULL), (2,10,'websocket','provisioning',NULL),
    (3,10,'analytics','failed','converge:reload'), (4,11,'router','active',NULL), (5,11,'metrics','active',NULL),
    (6,12,'app-dev','active',NULL), (7,10,'ingress','active',NULL);
CREATE TABLE settings (id INTEGER PRIMARY KEY, scope_type TEXT, scope_id INTEGER, key TEXT, value TEXT, is_secret INTEGER);
INSERT INTO settings VALUES (1,'node',10,'caddy.certificate.analytics','published',0),
    (2,'node',10,'caddy.certificate.metrics','published',0),
    (3,'node',11,'caddy.certificate.websocket','published',0),
    (4,'node',10,'caddy.certificate.websocket',NULL,0);
CREATE TABLE route_publication_holds (node_id INTEGER, operation_id INTEGER);
CREATE TABLE route_withdrawal_holds (node_id INTEGER, operation_id INTEGER);
