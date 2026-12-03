use std::net::SocketAddr;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use laravel::axum::{
    Extension,
    body::Bytes,
    extract::{ConnectInfo, Path},
    http::{HeaderMap, StatusCode, Uri},
    response::Response,
};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use super::{
    server_create::{accepted, invalid, missing, reject, replay},
    user_create::{self, Input, KIND, reserved, valid_identifier, valid_username},
};
use crate::{
    activity_http::{self, Answer, gateway_db},
    credential_admission::{self, Operation, Replay, Request},
    engine,
    firewall::operation_data,
    firewall_ingress::PhpIngress,
    public_http::{CommandAudit, PublicInput, unique_json},
};

const COMMAND: &str = "database:user:create";

pub(super) async fn dispatch(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(slug): Path<String>,
    ingress: Option<Extension<PhpIngress>>,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(ingress) = ingress {
        return user_create::admit(ConnectInfo(peer), Path(slug), ingress, headers, body).await;
    }
    let id = activity_http::request_id(&headers);
    let response = laravel::task::spawn(public(peer, slug, uri, headers, body, id.clone())).await;
    response.unwrap_or_else(|_| {
        activity_http::gateway_response(
            COMMAND,
            &id,
            Err(std::io::Error::other("credential admission task failed").into()),
        )
    })
}

async fn public(
    peer: SocketAddr,
    slug: String,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
    id: String,
) -> Response {
    let input = PublicInput::from_http(&headers, &uri, body);
    let audit = match CommandAudit::start(COMMAND, &id, peer, &uri, &input.fields).await {
        Ok(audit) => audit,
        Err(error) => return activity_http::gateway_response(COMMAND, &id, Err(error)),
    };
    let answer = prepare(peer, slug, &headers, &input.bytes, &id).await;
    let (status, body, _) = answer.unwrap_or_else(|_| {
        reject(
            StatusCode::INTERNAL_SERVER_ERROR,
            "gateway.unhandled",
            "The gateway could not complete the request.",
        )
    });
    if audit.finish(None, status.as_u16(), &body).await.is_err() {
        tracing::error!("Database user Activity completion failed");
    }
    activity_http::respond(status, &id, body)
}

async fn prepare(
    peer: SocketAddr,
    slug: String,
    headers: &HeaderMap,
    body: &[u8],
    id: &str,
) -> laravel::Result<Answer> {
    let caller = match activity_http::active_peer(peer).await? {
        Ok(caller) => caller,
        Err(answer) => return Ok(answer),
    };
    let connection = gateway_db()?
        .query("select id from database_connections where slug=?")
        .bind(&slug)
        .scalar::<i64>()
        .await?;
    let Some(connection) = connection else {
        return Ok(missing());
    };
    if let Some(answer) = activity_http::gateway_access(&caller).await? {
        return Ok(answer);
    }
    let replay = if headers.contains_key("idempotency-key") {
        let keys = headers.get_all("idempotency-key");
        let Some(key) = keys
            .iter()
            .next()
            .and_then(|v| v.to_str().ok())
            .filter(|key| {
                keys.iter().count() == 1
                    && (1..=128).contains(&key.len())
                    && key
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"._:-".contains(&c))
            })
        else {
            return Ok(invalid(
                "Idempotency-Key",
                "The Idempotency-Key header must have 1 to 128 characters from A-Z a-z 0-9 . _ : -.",
            ));
        };
        Some(Replay {
            key: key.to_owned(),
            fingerprint: fingerprint(connection, body),
        })
    } else {
        None
    };
    if let Some(identity) = &replay {
        let mut tx = gateway_db()?.begin().await?;
        if let Some(answer) = replay_kind(KIND, &mut tx, identity, id).await? {
            return Ok(answer);
        }
    }
    let input = match parse(body) {
        Ok(input) => input,
        Err(answer) => return Ok(answer),
    };
    Ok(credential_admission::send(&Request {
        request_id: id.to_owned(),
        caller: caller.id,
        replay,
        operation: Operation::DatabaseUserCreate {
            slug,
            connection,
            input,
        },
    })
    .await
    .unwrap_or_else(|| {
        reject(
            StatusCode::SERVICE_UNAVAILABLE,
            "database_user.gateway_unavailable",
            "The Gateway could not reach the handler for this family.",
        )
    }))
}

pub(super) async fn replay_kind(
    kind: &str,
    tx: &mut laravel::db::AnyTransaction<'_>,
    identity: &Replay,
    request_id: &str,
) -> laravel::Result<Option<Answer>> {
    let mut headers = HeaderMap::new();
    if let Ok(value) = identity.key.parse() {
        headers.insert("idempotency-key", value);
    }
    let ingress = PhpIngress {
        fingerprint: Some(identity.fingerprint.clone()),
    };
    replay(tx, kind, &headers, &ingress, request_id).await
}

fn parse(body: &[u8]) -> Result<Input, Answer> {
    let object = super::create::object(body, &["username", "password", "read_only", "replication"])
        .map_err(|message| invalid("body", message))?;
    let mut errors = serde_json::Map::new();
    for field in ["username", "password"] {
        let message = match object.get(field) {
            None | Some(Value::Null) => Some(format!("The {field} field is required.")),
            Some(Value::String(value)) if value.trim().is_empty() => {
                Some(format!("The {field} field is required."))
            }
            Some(Value::String(value))
                if value.chars().count() > if field == "username" { 32 } else { 1024 } =>
            {
                let max = if field == "username" { 32 } else { 1024 };
                Some(format!(
                    "The {field} field must not be greater than {max} characters."
                ))
            }
            Some(Value::String(value)) if field == "username" && !valid_username(value) => {
                Some("The username field format is invalid.".to_owned())
            }
            Some(Value::String(value))
                if field == "password" && value.contains(['\0', '\r', '\n']) =>
            {
                Some("The password field format is invalid.".to_owned())
            }
            Some(Value::String(_)) => None,
            Some(_) => Some(format!("The {field} field must be a string.")),
        };
        if let Some(message) = message {
            errors.insert(field.to_owned(), json!([message]));
        }
    }
    for (field, label) in [("read_only", "read only"), ("replication", "replication")] {
        if object.get(field).is_some_and(|value| !value.is_boolean()) {
            errors.insert(
                field.to_owned(),
                json!([format!("The {label} field must be true or false.")]),
            );
        }
    }
    if !errors.is_empty() {
        return Err(activity_http::error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
            "The request data is invalid.",
            Value::Object(errors),
        ));
    }
    serde_json::from_value(Value::Object(object)).map_err(|_| {
        invalid(
            "body",
            "The request body contains missing or invalid fields.",
        )
    })
}

fn fingerprint(connection: i64, body: &[u8]) -> String {
    request_fingerprint(connection, body, Some("password"))
}

pub(super) fn request_fingerprint(connection: i64, body: &[u8], secret: Option<&str>) -> String {
    fingerprint_for("database_connection", connection, body, secret)
}

pub(super) fn fingerprint_for(
    target: &str,
    selector: impl Into<Value>,
    body: &[u8],
    secret: Option<&str>,
) -> String {
    let input = match unique_json(body) {
        Some(mut value) => {
            if let (Some(fields), Some(secret)) = (value.as_object_mut(), secret) {
                fields.remove(secret);
            }
            crate::php_json::encode(&canonical(value))
        }
        None => format!("invalid-json:{}", hex::encode(Sha256::digest(body))),
    };
    let target = crate::php_json::encode(&json!({target: selector.into()}));
    let outer = format!(
        "{{\"target\":{target},\"input\":{}}}",
        crate::php_json::encode(&json!(input))
    );
    hex::encode(Sha256::digest(outer))
}

fn canonical(value: Value) -> Value {
    match value {
        Value::Object(fields) => {
            let sorted: std::collections::BTreeMap<_, _> = fields.into_iter().collect();
            Value::Object(
                sorted
                    .into_iter()
                    .map(|(key, value)| (key, canonical(value)))
                    .collect(),
            )
        }
        Value::Array(values) => Value::Array(values.into_iter().map(canonical).collect()),
        value => value,
    }
}

#[derive(laravel::db::FromRow)]
struct Target {
    connection: i64,
    connection_driver: String,
    owner: Option<String>,
    database: Option<String>,
    server: Option<i64>,
    server_slug: Option<String>,
    driver: Option<String>,
    node: Option<i64>,
    process: Option<i64>,
    process_name: Option<String>,
}

pub(crate) async fn commit(
    id: &str,
    caller: i64,
    identity: Option<Replay>,
    connection: i64,
    slug: String,
    input: Input,
) -> laravel::Result<Answer> {
    let input = match input.validate() {
        Ok(input) => input,
        Err(answer) => return Ok(answer),
    };
    let writer = engine::WRITER.lock().await;
    let mut tx = gateway_db()?.begin().await?;
    tx.query("update database_connections set id=id where 0")
        .statement()
        .await?;
    let Some(actor) = tx
        .query("select id,name from nodes where id=? and status='active'")
        .bind(caller)
        .select_one_as::<activity_http::NodeRow>()
        .await?
    else {
        return Ok(reject(
            StatusCode::FORBIDDEN,
            "peer.identity_unknown",
            "The caller is not an active WireGuard peer.",
        ));
    };
    let Some(target) = tx.query(r#"select c.id as connection,c.driver as connection_driver,c.username as owner,c."database" as "database",
        s.id as server,s.slug as server_slug,s.driver,s.node_id as node,p.id as process,p.name as process_name
        from database_connections c left join database_servers s on s.id=c.database_server_id
        left join processes p on p.id=s.process_id where c.slug=? and c.id=?"#)
        .bind(&slug).bind(connection).select_one_as::<Target>().await?
    else { return Ok(missing()); };
    if let Some(answer) = activity_http::gateway_access(&actor).await? {
        return Ok(answer);
    }
    if let Some(identity) = &identity
        && let Some(answer) = replay_kind(KIND, &mut tx, identity, id).await?
    {
        return Ok(answer);
    }
    let driver = target.driver.as_deref().unwrap_or_default();
    let server_slug = target.server_slug.as_deref().unwrap_or_default();
    if input.replication
        && (target.connection_driver != "pgsql" || (target.server.is_some() && driver != "pgsql"))
    {
        return Ok(reject(
            StatusCode::UNPROCESSABLE_ENTITY,
            "database.driver_unsupported",
            "Replication users require a PostgreSQL Database server.",
        ));
    }
    if driver == "redis" {
        return Ok(reject(
            StatusCode::UNPROCESSABLE_ENTITY,
            "database.driver_unsupported",
            &format!(
                "Database connection [{slug}] is on Valkey server [{server_slug}], where each user is a connection. Run database:create --server instead."
            ),
        ));
    }
    let (Some(server), Some(node), Some(database)) = (target.server, target.node, target.database)
    else {
        return Ok(reject(
            StatusCode::UNPROCESSABLE_ENTITY,
            "database.server_required",
            &format!("Database connection [{slug}] is not on a Database server."),
        ));
    };
    if driver == "pgsql" && !input.password.bytes().all(|c| (b' '..=b'~').contains(&c)) {
        return Ok(reject(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
            "A PostgreSQL password must contain printable ASCII characters.",
        ));
    }
    let lock = format!("database_user:{server}");
    if tx.query("select id from operations o where (lock_key=? or (lock_key=? and json_extract(state,'$.engine.owner')='rust'
        and (status in ('queued','running','waiting') or json_extract(state,'$.engine.hold_resource')=1)))
        or (status in ('queued','running','waiting') and ((kind='database.destroy' and target_type='database_server' and target_id=?)
        or (kind='instance.destroy' and exists (select 1 from json_each(o.input,'$.direct_destroy.database.servers') s
            where json_extract(s.value,'$.server_id')=?)))) limit 1")
        .bind(&lock).bind(format!("database_server:{server}")).bind(server).bind(server).scalar::<i64>().await?.is_some() {
        return Ok(reject(StatusCode::CONFLICT, "operation.target_busy", "Another Operation owns this target."));
    }
    let username = &input.username;
    if reserved(driver, username) {
        return Ok(reject(
            StatusCode::UNPROCESSABLE_ENTITY,
            "database.user_reserved",
            &format!(
                "User [{username}] is the server's admin login or a system role. Orbit never makes or changes it."
            ),
        ));
    }
    if tx
        .query(
            "select id from database_connections where database_server_id=? and username=? limit 1",
        )
        .bind(server)
        .bind(username)
        .scalar::<i64>()
        .await?
        .is_some()
    {
        return Ok(reject(
            StatusCode::CONFLICT,
            "database.name_conflict",
            &format!(
                "User [{username}] belongs to a connection on Database server [{server_slug}]."
            ),
        ));
    }
    if tx.query("select u.id from database_users u join database_connections c on c.id=u.database_connection_id
        where c.database_server_id=? and c.id<>? and u.username=? limit 1")
        .bind(server).bind(target.connection).bind(username).scalar::<i64>().await?.is_some() {
        return Ok(reject(StatusCode::CONFLICT, "database.name_conflict", &format!(
            "User [{username}] belongs to another connection on Database server [{server_slug}].")));
    }
    if let Err(answer) = crate::firewall_swamp::ssh_input(&mut tx, node).await? {
        return Ok(answer);
    }
    let known = tx
        .query(
            "select id from database_users where database_connection_id=? and username=? limit 1",
        )
        .bind(target.connection)
        .bind(username)
        .scalar::<i64>()
        .await?
        .is_some();
    let (Some(process), Some(name)) = (target.process, target.process_name) else {
        return Ok(reject(
            StatusCode::BAD_GATEWAY,
            "database.server_command_failed",
            "The server has no Process.",
        ));
    };
    let limit = if driver == "pgsql" { 63 } else { 64 };
    if !valid_identifier(&database, limit) || !super::create::valid_slug(&name) {
        return Ok(reject(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
            "The database name is invalid.",
        ));
    }
    let read_only = input.read_only || input.replication;
    let privilege = match (driver, read_only) {
        ("pgsql", true) => format!("CONNECT, USAGE, SELECT ON \"{database}\""),
        ("pgsql", false) => format!("DATA WRITE ON \"{database}\""),
        (_, true) => format!("SELECT ON `{database}`.*"),
        (_, false) => format!("ALL PRIVILEGES ON `{database}`.*"),
    };
    let mut public = json!({"connection_id": target.connection, "driver": driver, "container": format!("orbit-process-{process}-{name}"),
        "database": database, "owner_username": target.owner, "username": username, "read_only": read_only,
        "replication": input.replication, "known_user": known});
    let mut salt = [0; 16];
    getrandom::fill(&mut salt).map_err(|_| std::io::Error::other("credential salt unavailable"))?;
    let mut command = public.clone();
    command["payload"] = json!({"salt": STANDARD.encode(salt), "password": input.password});
    let payload = json!({
        "commands": {"database-apply": {"name": KIND, "input": command, "protected": ["payload"], "redactions": [input.password]}},
        "projection": {"upsert_user": {"database_connection_id": target.connection, "username": username, "password": input.password,
            "privileges": privilege, "replication": input.replication, "created_by": actor.name}},
        "admission": {"kind": KIND, "input": public},
    });
    let sealed = laravel::crypt::encrypt_string(&payload.to_string())
        .map_err(|_| std::io::Error::other("credential sealing unavailable"))?;
    let now = engine::now();
    let intent = tx.query("insert into database_execution_intents (target_type,target_id,node_id,payload,created_at,updated_at)
        values ('database_server',?,?,?,?,?) returning id")
        .bind(server).bind(node).bind(sealed).bind(&now).bind(&now).insert_returning_id().await?
        .ok_or_else(|| std::io::Error::other("no credential intent id"))?;
    public["intent_id"] = json!(intent);
    let operation = tx.query("insert into operations
        (operation_version,kind,target_type,target_id,node_id,input,state,status,sequence,attempts,
         triggered_by,request_id,idempotency_key,idempotency_fingerprint,lock_key,created_at,updated_at)
        values (1,?,'database_server',?,?,?,'[]','queued',1,0,'operator',?,?,?,?,?,?) returning id")
        .bind(KIND).bind(server).bind(node).bind(public.to_string()).bind(id)
        .bind(identity.as_ref().map(|v| v.key.as_str())).bind(identity.as_ref().map(|v| v.fingerprint.as_str()))
        .bind(lock).bind(&now).bind(&now).insert_returning_id().await?
        .ok_or_else(|| std::io::Error::other("no operation id"))?;
    crate::firewall_swamp::start(
        &mut tx,
        operation,
        node,
        Some("operation-database-user-create"),
    )
    .await?;
    crate::firewall_notices::operation(&mut tx, operation, true, true).await?;
    let data = operation_data(&mut tx, operation, false).await?;
    tx.commit().await?;
    drop(writer);
    Ok(accepted(data, id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_are_excluded_from_the_public_key() {
        let one = br#"{"username":"guest","password":"one","read_only":true}"#;
        let two = br#"{"read_only":true,"password":"two","username":"guest"}"#;
        assert_eq!(fingerprint(3, one), fingerprint(3, two));
        assert_ne!(fingerprint(3, one), fingerprint(4, one));
        assert!(parse(br#"{"username":"1guest","password":"one"}"#).is_err());
    }

    const PUBLIC_KEY: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIHh4eHh4eHh4eHh4eHh4eHh4eHh4eHh4eHh4eHh4eHh4";
    const USER: &[u8] = br#"{"username":"shop_user","password":"custody-fixture-only"}"#;

    async fn fixture(public_key: &'static str) -> (tempfile::NamedTempFile, laravel::Application) {
        let file = tempfile::NamedTempFile::new().unwrap();
        let uri = format!("sqlite://{}", file.path().display());
        let app = laravel::Application::configure()
            .replace_env(laravel::config::Env::from_iter([(
                "APP_KEY",
                "base64:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
            )]))
            .with_config(move |config, _| {
                config.set(crate::firewall_swamp::WorkerSshPublicKey(public_key.into()));
                config.database.add_connection(
                    "gateway",
                    laravel::config::database::ConnectionConfig::new(uri),
                );
            })
            .try_create()
            .unwrap();
        app.scope(async || {
            let db = gateway_db().unwrap();
            for statement in [
                "create table nodes (id integer primary key, name text, status text, wireguard_ip text, user text, ssh_host_key_type text, ssh_host_key text)",
                "create table node_access (consumer_node_id integer, serving_node_id integer)",
                "create table settings (scope_type text, scope_id integer, key text, value text, is_secret integer)",
                "create table activity_log (id integer primary key, log_name text, description text, event text, properties text,
                    request_id text, command text, caller_node_id integer, caller_ip text, status text, created_at text, updated_at text,
                    duration_ms integer, error_code text, subject_type text, subject_id integer, target_node_id integer)",
                "create table node_roles (node_id integer, role text, status text)",
                "create table database_connections (id integer primary key, slug text, driver text, username text, database text, database_server_id integer)",
                "create table database_servers (id integer primary key, slug text, driver text, node_id integer, process_id integer)",
                "create table processes (id integer primary key, name text)",
                "create table database_users (id integer primary key, database_connection_id integer, username text)",
                "create table database_execution_intents (id integer primary key, target_type text, target_id integer, node_id integer,
                    payload text, created_at text, updated_at text)",
                "create table operations (id integer primary key, operation_version integer, kind text, target_type text, target_id integer,
                    node_id integer, input text, state text, status text, sequence integer, attempts integer, triggered_by text,
                    request_id text, idempotency_key text, idempotency_fingerprint text, lock_key text, created_at text, updated_at text,
                    result text, current_step text, failed_step text, error_code text, cancel_requested_at text, started_at text, finished_at text)",
                "create table operation_idempotency_aliases (operation_id integer, fingerprint text, kind text, key text)",
                "create table rust_firewall_starts (operation_id integer)",
                "create table rust_firewall_notices (type text, fleet integer, notice text)",
                "insert into nodes (id,name,status,wireguard_ip) values (1,'gateway','active','10.45.0.1'),
                    (2,'inactive','inactive','10.45.0.2'), (3,'denied','active','10.45.0.3')",
                "update nodes set user='orbit', ssh_host_key_type='ssh-ed25519', ssh_host_key='host-key' where id=1",
                "insert into node_roles values (1,'gateway','active'), (1,'swamp','active')",
                "insert into processes values (2,'database-mysql')",
                "insert into database_servers values (3,'mysql','mysql',1,2)",
                "insert into database_connections values (4,'shop','mysql','shop_owner','shop',3)",
                "insert into database_users values (5,4,'shop_user')",
            ] {
                db.query(statement).statement().await.unwrap();
            }
        }).await;
        (file, app)
    }

    async fn assert_ssh_refusal(code: &str, message: &str) {
        let db = gateway_db().unwrap();
        let reply = commit(
            "ssh-refusal",
            1,
            None,
            4,
            "shop".into(),
            parse(USER).unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(reply.0, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            reply.1,
            json!({"error":{"code":code,"message":message,"details":{}}})
        );
        assert_eq!(
            db.query("select count(*) from operations")
                .scalar::<i64>()
                .await
                .unwrap(),
            Some(0)
        );
        assert_eq!(
            db.query("select count(*) from database_execution_intents")
                .scalar::<i64>()
                .await
                .unwrap(),
            Some(0)
        );
    }

    #[tokio::test]
    async fn refuses_missing_worker_ssh_identity() {
        let (_file, app) = fixture("").await;
        app.scope(async || {
            assert_ssh_refusal(
                "swamp.ssh_identity_unavailable",
                "Configure the swamp worker SSH public key before starting native SSH work.",
            )
            .await;
        })
        .await;
    }

    #[tokio::test]
    async fn refuses_a_truncated_worker_ssh_identity() {
        // The encoded length still matches Ed25519, but padding replaces the final key byte.
        let (_file, app) = fixture(
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIHh4eHh4eHh4eHh4eHh4eHh4eHh4eHh4eHh4eHh4eHg=",
        )
        .await;
        app.scope(async || {
            assert_ssh_refusal(
                "swamp.ssh_identity_unavailable",
                "Configure the swamp worker SSH public key before starting native SSH work.",
            )
            .await;
        })
        .await;
    }

    #[tokio::test]
    async fn refuses_missing_node_host_key() {
        let (_file, app) = fixture(PUBLIC_KEY).await;
        app.scope(async || {
            gateway_db()
                .unwrap()
                .query("update nodes set ssh_host_key=null where id=1")
                .statement()
                .await
                .unwrap();
            assert_ssh_refusal(
                "swamp.ssh_target_unavailable",
                "Official SSH requires the stored target address, user and host key.",
            )
            .await;
        })
        .await;
    }

    #[tokio::test]
    async fn worker_commits_full_user_intent_and_replays_without_exposing_credentials() {
        let (_file, app) = fixture(PUBLIC_KEY).await;
        app.scope(async || {
            let db = gateway_db().unwrap();
            let raw = USER;
            for peer in ["10.45.0.9:0", "10.45.0.2:0", "10.45.0.3:0"] {
                let mut headers = HeaderMap::new();
                headers.insert("content-type", "application/json".parse().unwrap());
                let response = public(peer.parse().unwrap(), "shop".into(),
                    "/api/v1/database-connections/shop/users".parse().unwrap(), headers, Bytes::from_static(raw),
                    uuid::Uuid::new_v4().to_string()).await;
                assert_eq!(response.status(), StatusCode::FORBIDDEN);
            }
            assert_eq!(db.query("select count(*) from activity_log where status='failed' and properties not like '%custody-fixture-only%'")
                .scalar::<i64>().await.unwrap(), Some(3));
            assert_eq!(db.query("select count(*) from operations").scalar::<i64>().await.unwrap(), Some(0));

            let make_request = || Some(Replay { key: "replay".into(), fingerprint: fingerprint(4, raw) });
            let id = uuid::Uuid::new_v4().to_string();
            let first = commit(&id, 1, make_request(), 4, "shop".into(), parse(raw).unwrap()).await.unwrap();
            let second = commit(&id, 1, make_request(), 4, "shop".into(), parse(raw).unwrap()).await.unwrap();
            assert_eq!(first.0, StatusCode::ACCEPTED);
            assert_eq!(second.1["data"]["id"], first.1["data"]["id"]);
            assert!(!first.1.to_string().contains("custody-fixture-only"));
            let payload = db.query("select payload from database_execution_intents").scalar::<String>().await.unwrap().unwrap();
            assert!(!payload.contains("custody-fixture-only"));
            let plaintext = laravel::crypt::decrypt_string(&payload).unwrap();
            let payload: Value = serde_json::from_str(&plaintext).unwrap();
            let user = &payload["projection"]["upsert_user"];
            assert_eq!(user["password"], "custody-fixture-only");
            assert_eq!(user["privileges"], "ALL PRIVILEGES ON `shop`.*");
            assert_eq!(payload["commands"]["database-apply"]["input"]["known_user"], true);
            assert_eq!(db.query("select count(*) from rust_firewall_starts").scalar::<i64>().await.unwrap(), Some(1));
        }).await;
    }
}
