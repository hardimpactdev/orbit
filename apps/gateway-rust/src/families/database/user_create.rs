use std::{net::SocketAddr, time::Duration};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use hmac::{Hmac, KeyInit as _, Mac as _};
use orbit_executor_core::action::Action;
use orbit_nats::machine::Outcome;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use laravel::{
    axum::{
        Extension,
        body::Bytes,
        extract::{ConnectInfo, Path},
        http::{HeaderMap, StatusCode},
        response::Response,
    },
    routing::Routing,
};
use serde::{Deserialize, Serialize};

use super::server_create::{accepted, invalid, key, missing, outside_scope, parse, reject, replay};
use super::{engine as worker, read};
use crate::{
    activity_http::{self, Answer, gateway_db},
    firewall_ingress::PhpIngress,
};
use crate::{engine as bus, firewall::operation_data};

pub(super) const KIND: &str = "database_user.create";

pub(super) fn register(routing: &mut Routing) {
    routing.api(|route| {
        route.post(
            "/v1/database-connections/{database_connection}/users",
            super::user_public::dispatch,
        );
    });
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    pub(super) username: String,
    pub(super) password: String,
    #[serde(default)]
    pub(super) read_only: bool,
    #[serde(default)]
    pub(super) replication: bool,
}

impl Input {
    pub(super) fn validate(self) -> Result<Self, Answer> {
        if !valid_username(&self.username) {
            return Err(invalid("username", "The username format is invalid."));
        }
        if super::sql_validation::trim(&self.password).is_empty()
            || self.password.chars().count() > 1024
            || self
                .password
                .bytes()
                .any(|c| matches!(c, 0 | b'\r' | b'\n'))
        {
            return Err(invalid("password", "The password format is invalid."));
        }
        Ok(self)
    }
}

#[derive(laravel::db::FromRow)]
struct Target {
    connection_id: i64,
    owner: Option<String>,
    connection_revision: Option<String>,
    connection_driver: String,
    database_name: Option<String>,
    server_id: Option<i64>,
    server_slug: Option<String>,
    driver: Option<String>,
    node_id: Option<i64>,
    process_id: Option<i64>,
    status: Option<String>,
    server_revision: Option<String>,
}

pub(super) async fn admit(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(slug): Path<String>,
    Extension(ingress): Extension<PhpIngress>,
    headers: HeaderMap,
    raw: Bytes,
) -> Response {
    let request = activity_http::request_id(&headers);
    activity_http::gateway_response(KIND, &request, async {
        let caller = match activity_http::active_peer(peer).await? {
            Ok(caller) => caller,
            Err(answer) => return Ok(answer),
        };
        let writer = bus::WRITER.lock().await;
        let mut tx = gateway_db()?.begin().await?;
        tx.query("update database_connections set id=id where 0").statement().await?;
        let Some(target) = tx.query(r#"select c.id as connection_id, c.username as owner, c.updated_at as connection_revision,
            c.driver as connection_driver, c."database" as database_name,
            s.id as server_id, s.slug as server_slug, s.driver, s.node_id, s.process_id, s.status, s.updated_at as server_revision
            from database_connections c left join database_servers s on s.id=c.database_server_id where c.slug=?"#)
            .bind(&slug).select_one_as::<Target>().await? else { return Ok(missing()) };
        if let Some(denied) = activity_http::gateway_access(&caller).await? {
            return Ok(denied);
        }
        if let Some(answer) = replay(&mut tx, KIND, &headers, &ingress, &request).await? {
            return Ok(answer);
        }
        let input = match parse::<Input>(&raw).and_then(Input::validate) {
            Ok(input) => input,
            Err(answer) => return Ok(answer),
        };
        let driver = target.driver.as_deref().unwrap_or_default();
        let server_slug = target.server_slug.as_deref().unwrap_or_default();
        if input.replication && (target.connection_driver != "pgsql" || (target.server_id.is_some() && driver != "pgsql")) {
            return Ok(reject(StatusCode::UNPROCESSABLE_ENTITY, "database.driver_unsupported",
                "Replication users require a PostgreSQL Database server."));
        }
        if driver == "redis" {
            return Ok(reject(StatusCode::UNPROCESSABLE_ENTITY, "database.driver_unsupported", &format!(
                "Database connection [{slug}] is on Valkey server [{server_slug}], where each user is a connection. Run database:create --server instead.")));
        }
        let (Some(server), Some(node), Some(database)) = (target.server_id, target.node_id, target.database_name) else {
            return Ok(reject(StatusCode::UNPROCESSABLE_ENTITY, "database.server_required",
                &format!("Database connection [{slug}] is not on a Database server.")));
        };
        if driver == "pgsql" && !input.password.bytes().all(|c| (b' '..=b'~').contains(&c)) {
            return Ok(reject(StatusCode::UNPROCESSABLE_ENTITY, "validation.failed",
                "A PostgreSQL password must contain printable ASCII characters."));
        }
        if tx.query("select id from operations o where status in ('queued','running','waiting') and (
            (kind='database.destroy' and target_type='database_server' and target_id=?) or
            (kind='instance.destroy' and exists (select 1 from json_each(o.input, '$.direct_destroy.database.servers') s
                where json_extract(s.value, '$.server_id')=?))) limit 1")
            .bind(server).bind(server).scalar::<i64>().await?.is_some() {
            return Ok(reject(StatusCode::CONFLICT, "database.server_in_use",
                "Database removal is unfinished on this server."));
        }
        let username = &input.username;
        if reserved(driver, username) {
            return Ok(reject(StatusCode::UNPROCESSABLE_ENTITY, "database.user_reserved", &format!(
                "User [{username}] is the server's admin login or a system role. Orbit never makes or changes it.")));
        }
        if tx.query("select id from database_connections where database_server_id=? and username=? limit 1")
            .bind(server).bind(username).scalar::<i64>().await?.is_some() {
            return Ok(reject(StatusCode::CONFLICT, "database.name_conflict", &format!(
                "User [{username}] belongs to a connection on Database server [{server_slug}].")));
        }
        if let Some(owner) = tx.query("select c.slug from database_users u join database_connections c
             on c.id=u.database_connection_id where c.database_server_id=? and u.username=? order by c.slug=? limit 1")
            .bind(server).bind(username).bind(&slug).scalar::<String>().await? {
            return Ok(if owner == slug { outside_scope() } else {
                reject(StatusCode::CONFLICT, "database.name_conflict", &format!(
                    "User [{username}] belongs to another connection on Database server [{server_slug}]."))
            });
        }
        if target.process_id.is_none() {
            return Ok(reject(StatusCode::BAD_GATEWAY, "database.server_command_failed", "The server has no Process."));
        }
        if driver != "pgsql" || target.connection_driver != "pgsql" || target.status.as_deref() != Some("active")
            || !input.read_only || input.replication {
            return Ok(outside_scope());
        }
        if database.is_empty() || database.len() > 63 || !database.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_') {
            return Ok(reject(StatusCode::UNPROCESSABLE_ENTITY, "validation.failed", "The database name is invalid."));
        }
        let (Some(process), Some(owner)) = (target.process_id, target.owner) else {
            return Ok(outside_scope());
        };
        let Some(process_row) = tx.query("select name, updated_at from processes
            where id=? and runtime='docker' and status='active' and desired_state='running'
              and owner_id=? and owner_type=?")
            .bind(process).bind(node).bind(r"App\Models\Node").select_one_as::<Process>().await?
        else {
            return Ok(outside_scope());
        };
        if !valid_identifier(&owner, 63) || !process_row.name.split('-').all(|segment|
            !segment.is_empty() && segment.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())) {
            return Ok(outside_scope());
        }
        let fence = format!("database_user:{server}");
        if tx.query("select id from operations where lock_key=? or (status in ('queued','running','waiting')
            and (lock_key in (?,?) or (target_type='database_server' and target_id=?))) limit 1")
            .bind(&fence).bind(format!("database_server:{server}")).bind(format!("process:{process}"))
            .bind(server).scalar::<i64>().await?.is_some() {
            return Ok(reject(StatusCode::CONFLICT, "operation.target_busy", "Another Operation owns this target."));
        }
        let Some(recipient) = super::credentials::recipient_in(&mut tx, node).await? else {
            return Ok(outside_scope());
        };
        if !ready(node).await {
            return Ok(outside_scope());
        }
        let encrypted_admin = tx.query("select root_password from database_servers where id=?")
            .bind(server).scalar::<String>().await?;
        if !encrypted_admin.as_deref().is_some_and(|ciphertext|
            laravel::crypt::decrypt_string(ciphertext).is_ok_and(|password|
                !password.is_empty() && password.len() <= 1024 && !password.contains('\0'))) {
            return Ok(outside_scope());
        }
        let mut salt = [0;16];
        getrandom::fill(&mut salt).map_err(|_| read::intent_invalid())?;
        let encrypted = laravel::crypt::encrypt_string(&json!({
            "password":input.password, "verifier":scram(input.password.as_bytes(), &salt),
        }).to_string()).map_err(|_| read::intent_invalid())?;
        let intent = json!({"server_id":server,"node_id":node,"connection_id":target.connection_id,
            "process_id":process,"container":format!("orbit-process-{process}-{}",process_row.name),
            "connection_revision":target.connection_revision,"server_revision":target.server_revision,
            "process_revision":process_row.updated_at,"database":database,"owner":owner,
            "user":"postgres","role":username,"recipient":recipient,"created_by":caller.name});
        let now = bus::now();
        let keyed = key(&headers, &ingress);
        let id = tx.query("insert into database_execution_intents
            (target_type,target_id,node_id,payload,created_at,updated_at)
            values ('database_server',?,?,?,?,?) returning id")
            .bind(server).bind(node).bind(encrypted).bind(&now).bind(&now)
            .insert_returning_id().await?.ok_or_else(read::intent_invalid)?;
        let mut intent = intent;
        intent["intent_id"] = json!(id);
        let id = tx.query("insert into operations
            (operation_version,kind,target_type,target_id,node_id,input,state,status,sequence,attempts,
             triggered_by,request_id,idempotency_key,idempotency_fingerprint,lock_key,created_at,updated_at)
            values (1,?,'database_server',?,?,?,'[]','queued',1,0,'operator',?,?,?,?,?,?) returning id")
            .bind(KIND).bind(server).bind(node).bind(intent.to_string()).bind(&request)
            .bind(keyed.map(|(key,_)| key)).bind(keyed.map(|(_,digest)| digest))
            .bind(fence).bind(&now).bind(&now).insert_returning_id().await?.ok_or_else(read::intent_invalid)?;
        worker::record_start(&mut tx, id, &ENGINE).await?;
        crate::firewall_notices::operation(&mut tx, id, true, true).await?;
        let data = operation_data(&mut tx, id, false).await?;
        tx.commit().await?;
        drop(writer);
        if bus::publish_start(id).await.is_err() {
            tracing::error!(operation = id, "Database user start publish was not confirmed");
        }
        Ok(accepted(data, &request))
    }.await)
}

pub(super) fn reserved(driver: &str, username: &str) -> bool {
    let name = username.to_ascii_lowercase();
    match driver {
        "mysql" => matches!(
            name.as_str(),
            "root" | "mysql" | "sys" | "public" | "mariadb"
        ),
        "pgsql" => {
            name.starts_with("pg_")
                || matches!(
                    name.as_str(),
                    "postgres"
                        | "public"
                        | "none"
                        | "current_user"
                        | "session_user"
                        | "current_role"
                        | "system_user"
                )
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scram_matches_the_postgresql_verifier_format() {
        let salt = std::array::from_fn(|index| index as u8);
        assert_eq!(
            scram(b"test password", &salt),
            concat!(
                "SCRAM-SHA-256$4096:AAECAwQFBgcICQoLDA0ODw==$",
                "wzuoNbPnLP8i3CoPOQZvBUT5V/unjJ4Iqkf5iWoCU/4=:",
                "CToSZwWnU3f8O3xSf5riglgjjSqdnsOcUMRHVUf6d4M="
            )
        );
    }

    #[test]
    fn plan_assigns_a_unique_order_to_each_inventoried_relation() {
        let proof = json!({"relations":[
            {"oid":16384,"name":"items","kind":"table"},
            {"oid":16385,"name":"items_seq","kind":"sequence"}
        ]});
        let steps = after_inventory(&proof).unwrap();
        let names: Vec<_> = steps.iter().map(|step| step.name).collect();
        assert_eq!(&names[4..6], &["grant-relation-00", "grant-relation-01"]);
        assert_eq!(
            &names[6..],
            &[
                "grant-default-tables",
                "grant-default-sequences",
                "recheck-schema",
                "attest-login"
            ]
        );
        let out_of_order = json!({"relations":[
            {"oid":16385,"name":"items_seq","kind":"sequence"},
            {"oid":16384,"name":"items","kind":"table"}
        ]});
        assert!(after_inventory(&out_of_order).is_err());
    }

    #[test]
    fn user_input_uses_strict_flags_and_rejects_reserved_roles() {
        assert!(
            parse::<Input>(br#"{"username":"reader","password":"example","read_only":true}"#)
                .unwrap()
                .validate()
                .is_ok()
        );
        assert!(
            parse::<Input>(br#"{"username":"reader","password":"example","replication":1}"#)
                .is_err()
        );
        assert!(
            parse::<Input>(br#"{"username":"reader","password":"bad\npassword"}"#)
                .unwrap()
                .validate()
                .is_err()
        );
        assert!(
            parse::<Input>(br#"{"username":"1reader","password":"example"}"#)
                .unwrap()
                .validate()
                .is_err()
        );
        assert!(reserved("pgsql", "Pg_Read_All_Data"));
        assert!(reserved("mysql", "Root"));
        assert!(!reserved("pgsql", "reader"));
    }
}

#[derive(laravel::db::FromRow)]
struct Process {
    name: String,
    updated_at: Option<String>,
}

pub(super) fn valid_username(name: &str) -> bool {
    name.as_bytes()
        .first()
        .is_some_and(|c| c.is_ascii_alphabetic() || *c == b'_')
        && valid_identifier(name, 32)
}

pub(super) fn valid_identifier(name: &str, max: usize) -> bool {
    !name.is_empty()
        && name.len() <= max
        && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

const ACTIONS: &[Action] = &[
    Action::DockerContainerRead,
    Action::PostgresRoleRead,
    Action::PostgresSchemaAclRead,
    Action::PostgresRoleCreate,
    Action::PostgresRoleCredentialEnsure,
    Action::PostgresAclEnsure,
    Action::PostgresLoginRead,
];

async fn ready(node: i64) -> bool {
    tokio::time::timeout(Duration::from_secs(2), bus::node_report(node))
        .await
        .ok()
        .and_then(Result::ok)
        .and_then(|report| {
            serde_json::from_value::<orbit_nats::machine::NodeCapabilities>(report).ok()
        })
        .is_some_and(|report| {
            ACTIONS.iter().all(|action| {
                report.actions.iter().any(|entry| entry == action.name())
                    && report
                        .node_targets
                        .iter()
                        .any(|entry| entry == action.name())
            }) && [
                "docker.container.read_membership",
                "docker.container.read_replay",
            ]
            .iter()
            .all(|feature| report.features.iter().any(|entry| entry == feature))
        })
}

pub(super) fn scram(password: &[u8], salt: &[u8; 16]) -> String {
    fn mac(key: &[u8], data: &[u8]) -> [u8; 32] {
        let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts any key size");
        mac.update(data);
        mac.finalize().into_bytes().into()
    }
    let mut first = [0; 20];
    first[..16].copy_from_slice(salt);
    first[19] = 1;
    let mut block = mac(password, &first);
    let mut salted = block;
    for _ in 1..4096 {
        block = mac(password, &block);
        for (byte, next) in salted.iter_mut().zip(block) {
            *byte ^= next;
        }
    }
    let stored = Sha256::digest(mac(&salted, b"Client Key"));
    let server = mac(&salted, b"Server Key");
    format!(
        "SCRAM-SHA-256$4096:{}${}:{}",
        STANDARD.encode(salt),
        STANDARD.encode(stored),
        STANDARD.encode(server)
    )
}

fn id(value: &Value) -> laravel::Result<i64> {
    value.as_i64().ok_or_else(read::intent_invalid)
}

pub(super) async fn held_admin(intent: &Value) -> laravel::Result<String> {
    gateway_db()?
        .query(
            r#"select s.root_password from database_servers s
         join database_connections c on c.database_server_id=s.id
         join processes p on p.id=s.process_id
         where s.id=? and s.node_id=? and s.status='active' and s.driver='pgsql'
         and s.updated_at is ? and p.id=? and p.updated_at is ? and p.status='active'
         and p.desired_state='running' and c.id=? and c.updated_at is ?
         and c."database"=? and c.username=? and c.driver='pgsql'"#,
        )
        .bind(id(&intent["server_id"])?)
        .bind(id(&intent["node_id"])?)
        .bind(intent["server_revision"].as_str())
        .bind(id(&intent["process_id"])?)
        .bind(intent["process_revision"].as_str())
        .bind(id(&intent["connection_id"])?)
        .bind(intent["connection_revision"].as_str())
        .bind(intent["database"].as_str())
        .bind(intent["owner"].as_str())
        .scalar::<String>()
        .await?
        .ok_or_else(read::intent_invalid)
}

async fn private(intent: &Value) -> laravel::Result<Value> {
    let ciphertext = gateway_db()?
        .query(
            "select payload from database_execution_intents
        where id=? and target_type='database_server' and target_id=? and node_id=?",
        )
        .bind(id(&intent["intent_id"])?)
        .bind(id(&intent["server_id"])?)
        .bind(id(&intent["node_id"])?)
        .scalar::<String>()
        .await?
        .ok_or_else(read::intent_invalid)?;
    let plain = laravel::crypt::decrypt_string(&ciphertext).map_err(|_| read::intent_invalid())?;
    serde_json::from_str(&plain).map_err(|_| read::intent_invalid())
}

pub(super) async fn order_secret(
    action: Action,
    intent: &Value,
) -> laravel::Result<Option<(String, Value)>> {
    let ciphertext = held_admin(intent).await?;
    if action == Action::DockerContainerRead {
        return Ok(None);
    }
    let recipient = intent["recipient"]
        .as_str()
        .ok_or_else(read::intent_invalid)?;
    let mut secret = if action == Action::PostgresLoginRead {
        json!({"password":private(intent).await?["password"]})
    } else {
        json!({"password":laravel::crypt::decrypt_string(&ciphertext).map_err(|_| read::intent_invalid())?})
    };
    if action == Action::PostgresRoleCredentialEnsure {
        secret["verifier"] = private(intent).await?["verifier"].clone();
    }
    Ok(Some((recipient.to_owned(), secret)))
}

pub(super) const ROLE_ABSENCE: &str = "check-role-absence";
pub(super) const INVENTORY: &str = "read-schema-acls";

pub(super) static ENGINE: worker::Definition = worker::Definition {
    kind: KIND,
    fence: |intent| {
        intent["server_id"]
            .as_i64()
            .map(|id| format!("database_user:{id}"))
    },
    steps: &[
        read::INSPECT,
        step(
            ROLE_ABSENCE,
            Action::PostgresRoleRead,
            |intent, previous| {
                Ok(json!({"run":read::run(intent, previous, 5432)?, "role":intent["role"]}))
            },
            |_, previous, outcome| {
                let output = read::output(outcome)?;
                let role_oid = output.get("role_oid")?;
                if !role_oid.is_null() {
                    role_oid
                        .as_u64()
                        .filter(|oid| *oid > 0 && u32::try_from(*oid).is_ok())?;
                    return Some(json!({"name_taken": true}));
                }
                let mut proof = previous?.clone();
                proof["cluster"] = json!({
                    "system_id":output["system_id"].as_str()?.parse::<u64>().ok()?.to_string(),
                    "epoch":output["epoch"].as_i64().filter(|epoch| *epoch > 0)?,
                });
                Some(proof)
            },
        ),
        step(
            INVENTORY,
            Action::PostgresSchemaAclRead,
            schema_input,
            |_, previous, outcome| {
                let mut proof = previous?.clone();
                let output = read::output(outcome)?;
                if proof["cluster"] != output["cluster"] || !identity_valid(&output["identity"]) {
                    return None;
                }
                relations(&output)?;
                proof["identity"] = output["identity"].clone();
                proof["relations"] = output["relations"].clone();
                proof["cursor"] = json!(0);
                Some(proof)
            },
        ),
    ],
    project: |tx, intent, proof| {
        Box::pin(async move {
            if proof["authenticated"] != true {
                return Err(read::intent_invalid());
            }
            held_admin(intent).await?;
            let private = private(intent).await?;
            let password = laravel::crypt::encrypt_string(
                private["password"]
                    .as_str()
                    .ok_or_else(read::intent_invalid)?,
            )
            .map_err(|_| read::intent_invalid())?;
            let database = intent["database"]
                .as_str()
                .ok_or_else(read::intent_invalid)?;
            let now = bus::now();
            tx.query("insert into database_users
            (database_connection_id,username,password,privileges,replication,created_by,created_at,updated_at)
            values (?,?,?,?,0,?,?,?)")
            .bind(id(&intent["connection_id"])?).bind(intent["role"].as_str()).bind(password)
            .bind(format!("CONNECT, USAGE, SELECT ON \"{database}\"")).bind(intent["created_by"].as_str()).bind(&now).bind(&now)
            .statement().await?;
            Ok(json!({"backend":"active"}))
        })
    },
    project_failure: Some(|_, _, _, failed, _| {
        Box::pin(async move {
            Ok(if failed == "attest-login" {
                "Check the user"
            } else {
                "Apply login and grants"
            })
        })
    }),
};

type InputBuilder = fn(&Value, Option<&Value>) -> laravel::Result<Value>;
type Evidence = fn(&Value, Option<&Value>, Outcome) -> Option<Value>;

const fn step(
    name: &'static str,
    action: Action,
    order_input: InputBuilder,
    evidence: Evidence,
) -> worker::StepDefinition {
    worker::StepDefinition {
        name,
        action,
        order_input,
        evidence,
        budget_ms: 60_000,
        resend_ms: 35_000,
        failure_code: match action {
            Action::PostgresLoginRead => |_| "database.user_login_failed",
            _ => |code| match code {
                Some("postgres.name_conflict") => "database.name_conflict",
                _ => "database.server_admin_failed",
            },
        },
    }
}

fn identity_valid(value: &Value) -> bool {
    ["database_oid", "owner_oid", "schema_oid"]
        .iter()
        .all(|key| {
            value[key]
                .as_u64()
                .is_some_and(|oid| oid > 0 && u32::try_from(oid).is_ok())
        })
}

fn relations(proof: &Value) -> Option<&[Value]> {
    let relations = proof["relations"].as_array()?;
    if relations.len() > RELATION_STEPS.len() {
        return None;
    }
    let mut last = 0;
    for relation in relations {
        let oid = relation["oid"]
            .as_u64()
            .filter(|oid| *oid > last && u32::try_from(*oid).is_ok())?;
        if !valid_identifier(relation["name"].as_str()?, 63)
            || !matches!(relation["kind"].as_str(), Some("table" | "sequence"))
        {
            return None;
        }
        last = oid;
    }
    Some(relations)
}

fn schema_input(intent: &Value, previous: Option<&Value>) -> laravel::Result<Value> {
    let proof = previous.ok_or_else(read::intent_invalid)?;
    Ok(
        json!({"run":read::run(intent, previous, 5432)?, "cluster":proof["cluster"],
        "database":intent["database"],"owner":intent["owner"],"schema":"public"}),
    )
}

fn role_input(intent: &Value, previous: Option<&Value>) -> laravel::Result<Value> {
    let proof = previous.ok_or_else(read::intent_invalid)?;
    Ok(
        json!({"run":read::run(intent, previous, 5432)?,"cluster":proof["cluster"],"role":intent["role"]}),
    )
}

fn grant_input(
    intent: &Value,
    previous: Option<&Value>,
    resource: Value,
) -> laravel::Result<Value> {
    let proof = previous.ok_or_else(read::intent_invalid)?;
    let mut input = schema_input(intent, previous)?;
    input["identity"] = proof["identity"].clone();
    input["role"] = intent["role"].clone();
    input["role_oid"] = proof["role_oid"].clone();
    input["resource"] = resource;
    Ok(input)
}

fn grant_evidence(_: &Value, previous: Option<&Value>, outcome: Outcome) -> Option<Value> {
    let proof = previous?;
    let output = read::output(outcome)?;
    (output["identity"] == proof["identity"]
        && output["role_oid"] == proof["role_oid"]
        && output["present"] == true)
        .then(|| proof.clone())
}

fn relation_input(intent: &Value, previous: Option<&Value>) -> laravel::Result<Value> {
    let proof = previous.ok_or_else(read::intent_invalid)?;
    let cursor = proof["cursor"].as_u64().ok_or_else(read::intent_invalid)? as usize;
    let relation = relations(proof)
        .and_then(|list| list.get(cursor))
        .ok_or_else(read::intent_invalid)?;
    grant_input(
        intent,
        previous,
        json!({"kind":"relation","relation":relation}),
    )
}

fn relation_evidence(intent: &Value, previous: Option<&Value>, outcome: Outcome) -> Option<Value> {
    let mut proof = grant_evidence(intent, previous, outcome)?;
    proof["cursor"] = json!(proof["cursor"].as_u64()? + 1);
    Some(proof)
}

const RELATION_STEPS: &[&str] = &[
    "grant-relation-00",
    "grant-relation-01",
    "grant-relation-02",
    "grant-relation-03",
    "grant-relation-04",
    "grant-relation-05",
    "grant-relation-06",
    "grant-relation-07",
    "grant-relation-08",
    "grant-relation-09",
    "grant-relation-10",
    "grant-relation-11",
    "grant-relation-12",
    "grant-relation-13",
    "grant-relation-14",
    "grant-relation-15",
    "grant-relation-16",
    "grant-relation-17",
    "grant-relation-18",
    "grant-relation-19",
    "grant-relation-20",
    "grant-relation-21",
    "grant-relation-22",
    "grant-relation-23",
    "grant-relation-24",
    "grant-relation-25",
    "grant-relation-26",
    "grant-relation-27",
    "grant-relation-28",
    "grant-relation-29",
    "grant-relation-30",
    "grant-relation-31",
    "grant-relation-32",
    "grant-relation-33",
    "grant-relation-34",
    "grant-relation-35",
    "grant-relation-36",
    "grant-relation-37",
    "grant-relation-38",
    "grant-relation-39",
    "grant-relation-40",
    "grant-relation-41",
    "grant-relation-42",
    "grant-relation-43",
    "grant-relation-44",
    "grant-relation-45",
    "grant-relation-46",
    "grant-relation-47",
    "grant-relation-48",
    "grant-relation-49",
    "grant-relation-50",
    "grant-relation-51",
    "grant-relation-52",
    "grant-relation-53",
    "grant-relation-54",
    "grant-relation-55",
    "grant-relation-56",
    "grant-relation-57",
    "grant-relation-58",
    "grant-relation-59",
    "grant-relation-60",
    "grant-relation-61",
    "grant-relation-62",
    "grant-relation-63",
];

pub(super) fn after_inventory(proof: &Value) -> laravel::Result<Vec<worker::StepDefinition>> {
    let relations = relations(proof).ok_or_else(read::intent_invalid)?;
    let mut steps = vec![
        step(
            "create-role",
            Action::PostgresRoleCreate,
            role_input,
            |_, previous, outcome| {
                let mut proof = previous?.clone();
                let output = read::output(outcome)?;
                let oid = output["role_oid"]
                    .as_u64()
                    .filter(|oid| *oid >= 16384 && u32::try_from(*oid).is_ok())?;
                if output["cluster"] != proof["cluster"] {
                    return None;
                }
                proof["role_oid"] = json!(oid);
                Some(proof)
            },
        ),
        step(
            "set-credential",
            Action::PostgresRoleCredentialEnsure,
            |intent, previous| {
                let mut input = role_input(intent, previous)?;
                input["role_oid"] = previous.ok_or_else(read::intent_invalid)?["role_oid"].clone();
                Ok(input)
            },
            |_, previous, outcome| {
                let proof = previous?;
                let output = read::output(outcome)?;
                (output["cluster"] == proof["cluster"]
                    && output["role_oid"] == proof["role_oid"]
                    && output["assigned"] == true)
                    .then(|| proof.clone())
            },
        ),
        step(
            "grant-connect",
            Action::PostgresAclEnsure,
            |intent, previous| grant_input(intent, previous, json!({"kind":"database"})),
            grant_evidence,
        ),
        step(
            "grant-schema-usage",
            Action::PostgresAclEnsure,
            |intent, previous| grant_input(intent, previous, json!({"kind":"schema"})),
            grant_evidence,
        ),
    ];
    steps.extend(RELATION_STEPS.iter().take(relations.len()).map(|name| {
        step(
            name,
            Action::PostgresAclEnsure,
            relation_input,
            relation_evidence,
        )
    }));
    steps.extend([
        step(
            "grant-default-tables",
            Action::PostgresAclEnsure,
            |intent, previous| {
                grant_input(intent, previous, json!({"kind":"default","object":"table"}))
            },
            grant_evidence,
        ),
        step(
            "grant-default-sequences",
            Action::PostgresAclEnsure,
            |intent, previous| {
                grant_input(
                    intent,
                    previous,
                    json!({"kind":"default","object":"sequence"}),
                )
            },
            grant_evidence,
        ),
        step(
            "recheck-schema",
            Action::PostgresSchemaAclRead,
            schema_input,
            |_, previous, outcome| {
                let proof = previous?;
                let output = read::output(outcome)?;
                ["cluster", "identity", "relations"]
                    .iter()
                    .all(|key| output[key] == proof[key])
                    .then(|| proof.clone())
            },
        ),
        step(
            "attest-login",
            Action::PostgresLoginRead,
            |intent, previous| {
                let proof = previous.ok_or_else(read::intent_invalid)?;
                let ids = &proof["identity"];
                Ok(
                    json!({"run":read::run(intent, previous, 5432)?, "database":intent["database"],
                "schema":"public", "role":intent["role"], "role_oid":proof["role_oid"],
                "database_oid":ids["database_oid"], "owner_oid":ids["owner_oid"],
                "schema_oid":ids["schema_oid"], "epoch":proof["cluster"]["epoch"]}),
                )
            },
            |_, previous, outcome| {
                let proof = previous?;
                let output = read::output(outcome)?;
                (output["authenticated"] == true
                    && output["role_oid"] == proof["role_oid"]
                    && output["database_oid"] == proof["identity"]["database_oid"]
                    && output["epoch"] == proof["cluster"]["epoch"])
                    .then_some(output)
            },
        ),
    ]);
    Ok(steps)
}

pub(crate) use super::user_public::commit;
