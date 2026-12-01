update nodes set wireguard_ip='10.231.0.1', user='orbit' where id=1;
update nodes set tld='target-r2.test', user='orbit' where id=2;
update nodes set architecture='x86_64' where id in (1,2);
insert into node_roles (node_id,role,status,created_at,updated_at)
values (1,'swamp','active',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP),
       (2,'app-dev','active',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP);
insert into projects(id,code,name,slug,type,repository_url,repository_identity,default_branch,root,created_at,updated_at)
values(1,'RTS','Route Target Set R2','target-r2','laravel-app','https://fixture.invalid/target-r2',
       'fixture.invalid/target-r2','main','public',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP);
insert into instances(id,project_id,node_id,name,checkout_path,branch,starting_commit,status,provisioning_step,
                      source_is_laravel,development_projection_pending,created_at,updated_at)
values (1,1,2,'a','/srv/target-r2/a','main','1111111111111111111111111111111111111111','source_resolved','source_resolved',0,0,CURRENT_TIMESTAMP,CURRENT_TIMESTAMP),
       (2,1,2,'b','/srv/target-r2/b','main','2222222222222222222222222222222222222222','active','active',0,0,CURRENT_TIMESTAMP,CURRENT_TIMESTAMP);
insert into routes(id,kind,project_id,node_id,provenance,publication,domain,web_root,status,sites_published,failed_step,error_code,created_at,updated_at)
values(1,'app',1,2,'explicit','private','checkout.target-r2.test','public','failed',1,'proof','route.probe_failed',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP);
insert into route_targets(route_id,instance_id,position,created_at,updated_at)
values(1,1,0,CURRENT_TIMESTAMP,CURRENT_TIMESTAMP);
