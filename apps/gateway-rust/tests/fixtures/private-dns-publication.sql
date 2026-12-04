create table nodes (id integer primary key, cluster_id integer, status text, tld text, wireguard_ip text, lan_ip text, wireguard_public_key text);
create table node_roles (id integer primary key, node_id integer, cluster_id integer, role text, status text, failed_step text, error_code text);
create table clusters (id integer primary key, tld text, state text);
create table routes (id integer primary key, cluster_id integer, transition_cluster_id integer, transition_node_id integer, domain text, kind text, status text, sites_published integer, failed_step text, replacement_step text);
create table route_targets (route_id integer);
create table settings (scope_type text, scope_id integer, key text, value text, is_secret integer);
insert into nodes values
    (1,null,'active',null,'10.44.0.1',null,'gateway-key'),
    (2,1,'active','dev.test','10.44.0.2','192.0.2.2','router-key'),
    (3,1,'active','dev.test','10.44.0.3','192.0.2.3','app-key'),
    (4,null,'active','prod.test','10.44.0.4',null,'prod-key'),
    (5,1,'active',null,'10.44.0.5','192.0.2.5','replacement-key'),
    (6,null,'active',null,'10.44.0.6',null,'analytics-key');
insert into node_roles values
    (1,1,null,'gateway','active',null,null),
    (2,2,1,'router','active',null,null),
    (3,3,1,'app-dev','active',null,null),
    (4,4,null,'app-prod','active',null,null),
    (5,5,1,'router','provisioning','dns-publication',null),
    (6,6,null,'analytics','active',null,null),
    (7,2,null,'metrics','provisioning',null,null);
insert into clusters values (1,'dev.test','active');
insert into routes values
    (1,1,null,null,'shop.dev.test','app','active',1,null,null),
    (2,1,null,null,'public.example','custom_proxy','active',1,null,null),
    (3,1,null,null,'stats.example','analytics_tracking','pending',0,null,null);
