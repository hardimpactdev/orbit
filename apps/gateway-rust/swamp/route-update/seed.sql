insert into nodes(id,name,status,platform,public_ssh_host,wireguard_ip,user,tld,created_at,updated_at) values
 (1,'ru-gateway','active','linux','ru-gateway.invalid','10.232.0.1','orbit',null,CURRENT_TIMESTAMP,CURRENT_TIMESTAMP),
 (2,'ru-app','active','linux','ru-app.invalid','10.232.0.2','orbit','ru.test',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP);
update nodes set architecture='x86_64';
insert into node_roles(node_id,role,status,created_at,updated_at) values
 (1,'gateway','active',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP),(1,'swamp','active',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP),(2,'app-dev','active',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP);
insert into projects(id,code,name,slug,type,repository_url,default_branch,root,created_at,updated_at)
 values(1,'RUP','Route update proof','ru-proof','node-package','https://example.invalid/ru-proof.git','main','public',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP);
insert into instances(id,project_id,node_id,name,checkout_path,status,source_layout,root,branch,starting_commit,source_is_laravel,created_at,updated_at)
 values(1,1,2,'ru-proof','/srv/ru-app','active','worktree','public','main','aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',0,CURRENT_TIMESTAMP,CURRENT_TIMESTAMP);
insert into routes(id,kind,project_id,node_id,provenance,publication,domain,status,created_at,updated_at)
 values(1,'app',1,2,'explicit','private','old.ru.test','pending',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP);
insert into route_targets(route_id,instance_id,position,created_at,updated_at) values(1,1,0,CURRENT_TIMESTAMP,CURRENT_TIMESTAMP);
update routes set status='active',sites_published=1 where id=1;
create table if not exists cache (key varchar not null primary key, value text not null, expiration datetime not null);
