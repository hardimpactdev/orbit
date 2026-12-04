#!/usr/bin/env python3
"""Compare the final PHP HTTP response with and without database routing to Rust."""
import argparse
import json
from pathlib import Path

from credential_gateway import credential_gateway, php


def seed(db):
    db.executescript("""
        insert into nodes (id,name,public_ssh_host,wireguard_ip,status,platform) values
          (1,'gateway','10.232.0.1','10.232.0.1','active','linux'),
          (2,'mac','10.232.0.2','10.232.0.2','active','macos');
        insert into node_roles (node_id,role,status) values (1,'gateway','active');
        insert into database_servers (id,slug,node_id,tag,port,root_password,status,driver)
          values (3,'sql',1,'8.4',3306,'','active','mysql'),
                 (6,'cache',1,'8.1',6379,'','active','redis'), (7,'pg',1,'18',5432,'','active','pgsql');
        insert into database_connections (id,slug,driver,database_server_id,"database",host,port,username)
          values (4,'shop','mysql',3,'shop','db.internal',3306,'owner'), (5,'local','sqlite',null,null,null,null,null);
        insert into projects (id,name,slug,repository_url,repository_identity,code) values (1,'shop','shop','fixture','fixture','SHP');
        insert into instances (id,project_id,node_id,name,checkout_path) values (1,1,1,'shop','/tmp/shop');
        insert into database_connection_targets (database_connection_id,instance_id,prefix) values (4,1,'MAIN');
        insert into operations (id,kind,target_type,target_id,node_id,status,input)
          values (1,'database.destroy','database_server',3,1,'waiting','{}');
    """)


def request(env, method, path, payload, rust):
    # Use the HTTP kernel on both sides so the PHP response middleware and Rust proxy both run.
    output = php(r'''
require "vendor/autoload.php";
$app = require "bootstrap/app.php";
$kernel = $app->make(Illuminate\Contracts\Http\Kernel::class);
[$method, $path, $body] = json_decode(stream_get_contents(STDIN));
$request = Illuminate\Http\Request::create($path, $method, server: [
    'REMOTE_ADDR' => '10.232.0.1', 'HTTP_ACCEPT' => 'application/json', 'CONTENT_TYPE' => 'application/json',
], content: json_encode($body, JSON_THROW_ON_ERROR));
$response = $kernel->handle($request);
echo json_encode([$request->attributes->get('orbit.public_passthrough', false),
    $response->getStatusCode(), $response->getContent()], JSON_THROW_ON_ERROR);
$kernel->terminate($request, $response);
''', env | {"ORBIT_RUST_FAMILIES": "database,database_server,database_user,database_import" if rust else ""}, json.dumps([method, path, payload]))
    forwarded, status, content = json.loads(output)
    assert forwarded == rust, (method, path, "unexpected backend")
    return status, content


def verify(binary, nats):
    con = "/api/v1/database-connections"
    srv = "/api/v1/database-servers"
    user = {"username": "reader", "password": "fixture", "read_only": True}
    cases = [
        ("POST", con, {"slug": "shop", "driver": "redis", "host": "db.internal"}, 409, "database.slug_conflict"),
        ("PATCH", con + "/shop", {"password": "fixture"}, 409, "database.server_connection_managed"),
        ("DELETE", con + "/shop", {}, 409, "database.connection_attached"),
        ("POST", con + "/shop/query", {"sql": "UPDATE items SET quantity = 1"}, 422, "database.write_required"),
        ("POST", con + "/local/import", {"file": "/tmp/fixture.sql"}, 422, "database.import_unsupported"),
        ("POST", srv, {"slug": "new", "node_id": 2}, 422, "process.platform_unsupported"),
        ("PATCH", srv + "/sql", {"require_password": True}, 422, "database.driver_unsupported"),
        ("DELETE", srv + "/sql", {}, 409, "database.server_in_use"),
        ("POST", con + "/shop/users", user, 409, "database.server_in_use"),
        ("POST", con, {}, 422, "validation.failed"),
        ("POST", con, {"port": 0, "driver": "bad", "slug": "INVALID"}, 422, "validation.failed"),
        ("POST", srv, {}, 422, "validation.failed"),
        ("POST", srv, {"slug": "BAD"}, 422, "validation.failed"),
        ("POST", srv, {"port": 0, "tag": "!", "driver": "bad", "slug": "BAD"}, 422, "validation.failed"),
        ("POST", srv, {"port": "bad", "driver": None, "node_id": "999", "slug": "BAD"}, 422, "validation.failed"),
        ("PATCH", srv + "/missing", {"require_password": False}, 422, "validation.failed"),
        ("POST", con, {"slug": "BAD", "driver": "redis", "node_id": 999, "port": -0.5}, 422, "validation.failed"),
        ("POST", srv, {"slug": "new", "node_id": 2, "port": ""}, 422, "process.platform_unsupported"),
        ("PATCH", con + "/shop", {"port": 0, "driver": "bad"}, 422, "validation.failed"),
        ("PATCH", con + "/shop", {"node_id": "999", "host": "@" * 260, "port": "-2"}, 422, "validation.failed"),
        ("POST", con, {"driver": "redis", "host": "", "port": " ", "slug": "shop"}, 409, "database.slug_conflict"),
        ("PATCH", con + "/shop", {"port": "", "password": "fixture"}, 409, "database.server_connection_managed"),
        ("POST", srv, {"driver": " ", "port": " ", "tag": "", "slug": "new", "node_id": 2}, 422, "process.platform_unsupported"),
        ("POST", srv, {"tag": None, "driver": None, "port": None, "slug": "new", "node_id": 2}, 422, "validation.failed"),
        ("POST", con, {"server": "sql", "slug": "BAD", "driver": "", "test_processes": -0.5,
                       "instance_id": "999"}, 422, "validation.failed"),
        ("POST", con, {"allow": ["@all", False], "patterns": ["*bad", ""], "database": -0.5,
                       "server": "cache", "slug": "default"}, 422, "validation.failed"),
        ("POST", con, {"server": "pg", "locale": False, "patterns": "", "allow": None,
                       "test_processes": 2}, 422, "validation.failed"),
        ("POST", con + "/shop/users", {"replication": None, "read_only": " ", "username": "!" * 40,
                                       "password": False}, 422, "validation.failed"),
        ("POST", con + "/shop/users", user | {"read_only": "", "replication": " "}, 409, "database.server_in_use"),
        ("POST", con + "/shop/query", {"write": " ", "sql": False}, 422, "validation.failed"),
        ("POST", con + "/local/import", {"file": [0] * 1025}, 422, "validation.failed"),
        ("PATCH", con + "/shop", {"port": "65535.000000000001"}, 422, "validation.failed"),
        ("POST", con, {"slug": "bad", "server": "cache", "patterns": {"x_Y": False},
                       "allow": ["@list"]}, 422, "validation.failed"),
        ("POST", srv, {"node_id": 2, "slug": "new", "driver": " pgsql ", "tag": "latest"}, 422, "validation.failed"),
    ]
    with credential_gateway(binary, nats) as (db, env, listener, _):
        seed(db)
        env = env | {"ORBIT_RUST_SOCKET": str(listener)}

        def compare(method, path, payload, expected_status, code):
            status, body = request(env, method, path, payload, False)
            error = json.loads(body)["error"]
            assert (status, error["code"]) == (expected_status, code), (method, path, status, error["code"])
            assert isinstance(error["details"], dict)
            actual = request(env, method, path, payload, True)
            assert actual == (status, body), (method, path, "final status or body differs")
            print(method, path, status, code, json.dumps(error["details"]))

        for case in cases:
            compare(*case)
        db.execute("""update operations set lock_key='database_server:3', state='{"engine":{"owner":"rust"}}' where id=1""")
        db.commit()
        compare("POST", con + "/shop/users", user, 409, "operation.target_busy")
        # An existing user create holds its own lock. PHP checks the SSH target and worker
        # identity before it tries to record another Operation under that lock.
        db.execute("""update operations set kind='database_user.create', lock_key='database_user:3', state='{}' where id=1""")
        db.commit()
        compare("POST", con + "/shop/users", user, 503, "swamp.ssh_target_unavailable")
        db.execute("update nodes set user='orbit', ssh_host_key_type='ssh-ed25519', ssh_host_key='fixture' where id=1")
        db.commit()
        compare("POST", con + "/shop/users", user, 503, "swamp.ssh_identity_unavailable")
        assert db.execute("select count(*) from operations").fetchone() == (1,)
        assert db.execute("select count(*) from database_execution_intents").fetchone() == (0,)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--nats", default="/usr/sbin/nats-server")
    args = parser.parse_args()
    verify(args.binary.resolve(strict=True), args.nats)
