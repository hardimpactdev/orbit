create table nodes (id integer primary key, cluster_id integer, status text, tld text, wireguard_ip text, lan_ip text, wireguard_public_key text);
create table node_roles (id integer primary key, node_id integer, cluster_id integer, role text, status text, failed_step text, error_code text);
create table clusters (id integer primary key, tld text, state text);
create table routes (id integer primary key, cluster_id integer, transition_cluster_id integer, transition_node_id integer, domain text, kind text, status text, sites_published integer, failed_step text, replacement_step text);
create table route_targets (route_id integer);
insert into nodes values
    (1,1,'active','dev.test','10.44.0.9','192.0.2.9',null),
    (2,null,'active',null,'10.44.0.209',null,null),
    (3,1,'active',null,'10.44.0.10','192.0.2.10',null),
    (4,null,'active',null,'10.44.0.11',null,null);
insert into node_roles values
    (1,1,1,'app-dev','active',null,null),
    (2,2,null,'swamp','active',null,null),
    (3,3,1,'router','active',null,null),
    (4,4,null,'vpn','active',null,null);
insert into clusters values (1,'dev.test','active');
insert into routes values (1,1,null,null,'fixture.route-fixture.dev.test','app','pending',0,null,null);
insert into route_targets values (1);
