insert into nodes(id,name,status,platform,architecture,public_ssh_host,wireguard_ip,user,tld,created_at,updated_at) values
 (1,'cc-gateway','active','linux','x86_64','cc-gateway.invalid','10.233.0.1','orbit',null,CURRENT_TIMESTAMP,CURRENT_TIMESTAMP),
 (2,'cc-target','active','linux','x86_64','cc-target.invalid','10.233.0.2','orbit','caddy.test',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP),
 (209,'cc-swamp','active','linux','x86_64','cc-swamp.invalid','10.233.0.3','orbit',null,CURRENT_TIMESTAMP,CURRENT_TIMESTAMP);
insert into node_roles(node_id,role,status,created_at,updated_at) values
 (1,'gateway','active',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP),
 (209,'swamp','active',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP),
 (2,'app-dev','active',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP);
insert into routes(id,kind,node_id,provenance,publication,domain,status,sites_published,created_at,updated_at)
 values(1,'custom_proxy',2,'explicit','private','site.caddy.test','pending',0,CURRENT_TIMESTAMP,CURRENT_TIMESTAMP);
insert into route_custom_proxies(route_id,node_id,upstream,created_at,updated_at)
 values(1,2,'http://127.0.0.1:18081',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP);
update routes set status='active',sites_published=1 where id=1;
