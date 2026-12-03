insert into nodes(id,name,status,platform,architecture,public_ssh_host,wireguard_ip,user,tld,created_at,updated_at) values
 (1,'cc-gateway','active','linux','x86_64','cc-gateway.invalid','10.233.0.1','orbit',null,CURRENT_TIMESTAMP,CURRENT_TIMESTAMP),
 (2,'cc-target','active','linux','x86_64','cc-target.invalid','10.233.0.2','orbit','caddy.test',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP);
insert into node_roles(node_id,role,status,created_at,updated_at) values
 (1,'gateway','active',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP),
 (1,'swamp','active',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP),
 (2,'app-dev','active',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP);
insert into projects(id,code,name,slug,type,repository_url,repository_identity,default_branch,root,created_at,updated_at)
values(1,'RTS','Route Target Set proof','target-proof','laravel-app','https://fixture.invalid/target-proof',
       'fixture.invalid/target-proof','main','public',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP);
insert into instances(id,project_id,node_id,name,checkout_path,branch,starting_commit,status,provisioning_step,
                      source_is_laravel,development_projection_pending,created_at,updated_at)
values (1,1,2,'a','/srv/caddy-a','main','1111111111111111111111111111111111111111','source_resolved','source_resolved',0,0,CURRENT_TIMESTAMP,CURRENT_TIMESTAMP),
       (2,1,2,'b','/srv/caddy-b','main','2222222222222222222222222222222222222222','active','active',0,0,CURRENT_TIMESTAMP,CURRENT_TIMESTAMP);
insert into routes(id,kind,project_id,node_id,provenance,publication,domain,web_root,status,sites_published,failed_step,error_code,created_at,updated_at)
values(1,'app',1,2,'explicit','private','site.caddy.test','public','failed',1,'proof','route.probe_failed',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP);
insert into route_targets(route_id,instance_id,position,created_at,updated_at)
values(1,1,0,CURRENT_TIMESTAMP,CURRENT_TIMESTAMP);
