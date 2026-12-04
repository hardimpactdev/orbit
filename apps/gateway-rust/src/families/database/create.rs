use std::net::SocketAddr;

use laravel::axum::{
    Extension,
    body::Bytes,
    extract::ConnectInfo,
    http::{HeaderMap, StatusCode},
    response::Response,
};
use laravel::{db::AnyTransaction, routing::Routing};
use orbit_executor_core::action::Action;
use orbit_nats::machine::NodeCapabilities;
use serde::Deserializer as _;
use serde::de::{MapAccess, Visitor};
use serde_json::{Map, Value, json};

use crate::{
    activity_http::{Answer, active_peer, gateway_access, gateway_db, request_id, respond},
    engine as bus,
    firewall_ingress::PhpIngress,
};

pub(super) mod worker;

const REQUIRED: &[Action] = &[
    Action::DockerContainerRead,
    Action::PostgresRoleRead,
    Action::PostgresDatabaseRead,
    Action::PostgresRoleCreate,
    Action::PostgresRoleCredentialEnsure,
    Action::PostgresDatabaseCreate,
    Action::PostgresAclRestrict,
    Action::PostgresLoginRead,
];

pub(super) fn register(routing: &mut Routing) {
    routing.api(|route| {
        route.post("/v1/database-connections", super::public_create::dispatch);
    });
}

pub(super) async fn create(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Extension(ingress): Extension<PhpIngress>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let request = request_id(&headers);
    let result = async {
        let writer = bus::WRITER.lock().await;
        let mut tx = match admission(peer, &ingress, &headers, worker::KIND, &request).await? {
            Ok(tx) => tx,
            Err(answer) => return Ok(answer),
        };
        let input = match object(&body, &["slug", "driver", "node_id", "host", "port", "database", "path",
            "username", "password", "server", "instance_id", "patterns", "allow", "locale", "test_processes"]) {
            Ok(input) => input,
            Err(message) => return Ok(invalid("body", message)),
        };
        let Some(slug) = input.get("slug").and_then(Value::as_str).filter(|value| valid_slug(value)) else {
            return Ok(invalid("slug", "The slug must be a valid Database connection slug."));
        };
        if !input.contains_key("server") {
            return Ok(outside_scope());
        }
        let Some(server) = input.get("server").and_then(Value::as_str).filter(|value| valid_slug(value)) else {
            return Ok(invalid("server", "The server must be a valid Database server slug."));
        };
        if input.keys().any(|key| !matches!(key.as_str(), "slug" | "server")) {
            return Ok(outside_scope());
        }
        let Some(target) = tx.query("select s.id, s.node_id, s.driver, s.status, s.port, s.root_password, s.updated_at as server_revision,
            n.wireguard_ip as host,p.id as process_id,p.name as process_name,p.updated_at as process_revision,
            p.runtime as process_runtime, p.status as process_status,p.desired_state
            from database_servers s join nodes n on n.id=s.node_id
            left join processes p on p.id=s.process_id and p.owner_id=s.node_id and p.owner_type='App\\Models\\Node'
            where s.slug=?")
            .bind(server).select_one_as::<Server>().await? else {
            return Ok(problem(StatusCode::NOT_FOUND, "database.server_missing",
                &format!("Database server [{server}] does not exist.")));
        };
        if target.status != "active" {
            return Ok(problem(StatusCode::CONFLICT, "database.server_inactive",
                &format!("Database server [{server}] is not active. Run database:server:create again to finish it.")));
        }
        if target.driver != "pgsql" || target.process_runtime.as_deref() != Some("docker")
            || target.process_status.as_deref() != Some("active")
            || target.desired_state.as_deref() != Some("running") {
            return Ok(outside_scope());
        }
        if tx.query("select id from operations where status not in ('succeeded','failed','cancelled','interrupted')
                    and ((kind='database.destroy' and target_type='database_server' and target_id=?)
                    or (kind='instance.destroy' and exists
                        (select 1 from json_each(input,'$.direct_destroy.database.servers') as s
                         where s.type='object' and json_extract(s.value,'$.server_id')=?))) limit 1")
            .bind(target.id).bind(target.id).scalar::<i64>().await?.is_some() {
            return Ok(problem(StatusCode::CONFLICT, "database.server_in_use",
                "Database removal is unfinished on this server."));
        }
        let database = managed_name(&slug.replace('-', "_"), 64, true);
        let database = managed_name(&database, 63, false);
        let owner = managed_name(&database, 32, false);
        if system_database(&database) {
            return Ok(system_database_error());
        }
        if tx.query("select id from database_connections where slug=?").bind(slug)
            .scalar::<i64>().await?.is_some() {
            return Ok(problem(StatusCode::CONFLICT, "database.slug_conflict",
                &format!("Database connection [{slug}] already exists.")));
        }
        if tx.query("select id from database_connections where database_server_id=?
                     and (database=? or (test_processes is not null and test_database is not null and exists
                         (with recursive slots(n) as (select 1 union all select n+1 from slots where n<32)
                          select 1 from slots where n<=test_processes and (test_database=? or test_database || '_test_' || n=?)))) limit 1")
            .bind(target.id).bind(&database).bind(&database).bind(&database).scalar::<i64>().await?.is_some() {
            return Ok(name_conflict(server, &database));
        }
        if reserved_role(&owner) {
            return Ok(problem(StatusCode::UNPROCESSABLE_ENTITY, "database.user_reserved",
                &format!("User [{owner}] is the server's admin login or a system role. Orbit never makes or changes it.")));
        }
        if tx.query("select c.id from database_connections c
                where c.database_server_id=? and (c.username=? or exists
                    (select 1 from database_users u where u.database_connection_id=c.id and u.username=?)) limit 1")
            .bind(target.id).bind(&owner).bind(&owner).scalar::<i64>().await?.is_some() {
            return Ok(name_conflict(server, &owner));
        }
        let Some(process) = target.process_id else { return Ok(outside_scope()) };
        let Some(name) = target.process_name.as_deref().filter(|name| valid_slug(name)) else { return Ok(outside_scope()) };
        let Some(recipient) = super::read::recipient(target.node_id) else {
            return Ok(executor_unavailable());
        };
        if !laravel::crypt::decrypt_string(&target.root_password).is_ok_and(|password|
            !password.is_empty() && password.len() <= 1024 && !password.contains('\0'))
        {
            return Ok(executor_unavailable());
        }
        let report = tokio::time::timeout(std::time::Duration::from_secs(2), bus::node_report(target.node_id)).await
            .ok().and_then(Result::ok).and_then(|report| serde_json::from_value::<NodeCapabilities>(report).ok());
        if !reports_actions(report.as_ref(), REQUIRED) || !report.is_some_and(|report|
            ["docker.container.read_membership", "docker.container.read_replay", "postgres.role.create_attempt", "postgres.database.create_attempt"].iter()
                .all(|feature| report.features.iter().any(|entry| entry == feature)))
        {
            return Ok(executor_unavailable());
        }
        let fence = format!("database_server:{}", target.id);
        if tx.query("select id from operations where lock_key=? or (status in ('queued','running','waiting')
            and (lock_key in (?,?) or (target_type='database_server' and target_id=?))) limit 1")
            .bind(&fence).bind(format!("database_user:{}", target.id)).bind(format!("process:{process}"))
            .bind(target.id).scalar::<i64>().await?.is_some() {
            return Ok(problem(StatusCode::CONFLICT, "operation.target_busy", "Another Operation owns this target."));
        }
        let caller = match active_peer(peer).await? {
            Ok(caller) => caller,
            Err(answer) => return Ok(answer),
        };
        let (id, data) = reserve(&mut tx, &target, &Reservation {
            slug, database: &database, owner: &owner, caller: &caller.name, request: &request,
            fence: &fence, recipient: &recipient, container: &format!("orbit-process-{process}-{name}"),
            key: super::server_create::key(&headers, &ingress),
        }).await?;
        tx.commit().await?;
        drop(writer);
        worker::publish(id).await;
        Ok(super::server_create::accepted(data, &request))
    }.await;
    finish("database.create", &request, result)
}

#[derive(laravel::db::FromRow)]
struct Server {
    id: i64,
    node_id: i64,
    driver: String,
    status: String,
    port: i64,
    root_password: String,
    host: Option<String>,
    process_id: Option<i64>,
    process_name: Option<String>,
    server_revision: Option<String>,
    process_revision: Option<String>,
    process_runtime: Option<String>,
    process_status: Option<String>,
    desired_state: Option<String>,
}

struct Reservation<'a> {
    slug: &'a str,
    database: &'a str,
    owner: &'a str,
    caller: &'a str,
    request: &'a str,
    fence: &'a str,
    recipient: &'a str,
    container: &'a str,
    key: Option<(&'a str, &'a str)>,
}

async fn reserve(
    tx: &mut AnyTransaction<'_>,
    target: &Server,
    reservation: &Reservation<'_>,
) -> laravel::Result<(i64, Value)> {
    use super::read::intent_invalid;
    use base64::{Engine as _, engine::general_purpose::STANDARD};

    let Reservation {
        slug,
        database,
        owner,
        caller,
        request,
        fence,
        recipient,
        container,
        key,
    } = reservation;
    let now = bus::now();
    let host = target.host.as_deref().ok_or_else(intent_invalid)?;
    let mut random = [0; 46];
    getrandom::fill(&mut random).map_err(|_| intent_invalid())?;
    let password = STANDARD.encode(&random[..30]);
    let salt = STANDARD.encode(&random[30..]);
    let ciphertext = laravel::crypt::encrypt_string(&password).map_err(|_| intent_invalid())?;
    let connection = tx.query(r#"insert into database_connections
        (slug,driver,node_id,database_server_id,host,port,"database",username,password,created_at,updated_at)
        values (?,'pgsql',?,?,?,?,?,?,?,?,?) returning id"#)
        .bind(*slug).bind(target.node_id).bind(target.id).bind(host).bind(target.port)
        .bind(*database).bind(*owner).bind(ciphertext).bind(&now).bind(&now)
        .insert_returning_id().await?.ok_or_else(intent_invalid)?;
    tx.query(
        "insert into database_users
        (database_connection_id,username,privileges,created_by,created_at,updated_at)
        values (?,?,?,?,?,?)",
    )
    .bind(connection)
    .bind(*owner)
    .bind(format!("DATA WRITE ON \"{database}\""))
    .bind(*caller)
    .bind(&now)
    .bind(&now)
    .statement()
    .await?;
    let admission = json!({"connection_id":connection,"server_id":target.id,"driver":"pgsql"});
    let payload = json!({
        "commands":{"database-apply":{
            "name":worker::KIND,
            "input":{
                "repair":false,"driver":"pgsql","username":owner,"databases":[database],
                "test_prefix":null,"locale":null,"host":host,"port":target.port,
                "container":container,"index":null,"patterns":[],"allow":[],
                "payload":{"password":password,"salt":salt}
            },
            "protected":["payload"],"redactions":[password]
        }},
        "projection":{"created_connection":connection,"attach_instance":null},
        "admission":{"kind":worker::KIND,"input":admission}
    });
    let payload =
        laravel::crypt::encrypt_string(&payload.to_string()).map_err(|_| intent_invalid())?;
    let intent = tx
        .query(
            "insert into database_execution_intents
        (target_type,target_id,node_id,payload,created_at,updated_at)
        values ('database_server',?,?,?,?,?) returning id",
        )
        .bind(target.id)
        .bind(target.node_id)
        .bind(payload)
        .bind(&now)
        .bind(&now)
        .insert_returning_id()
        .await?
        .ok_or_else(intent_invalid)?;
    let input = json!({
        "connection_id":connection,"server_id":target.id,"driver":"pgsql","intent_id":intent,
        "node_id":target.node_id,"process_id":target.process_id,"container":container,
        "connection_revision":now,"server_revision":target.server_revision,
        "process_revision":target.process_revision,"database":database,"owner":owner,
        "user":"postgres","recipient":recipient,"create_attempt":uuid::Uuid::new_v4().simple().to_string()
    });
    let id = tx.query("insert into operations
        (operation_version,kind,target_type,target_id,node_id,input,state,status,sequence,attempts,
         triggered_by,request_id,idempotency_key,idempotency_fingerprint,lock_key,created_at,updated_at)
        values (1,?,'database_server',?,?,?,'[]','queued',1,0,'operator',?,?,?,?,?,?) returning id")
        .bind(worker::KIND).bind(target.id).bind(target.node_id).bind(input.to_string()).bind(*request)
        .bind(key.map(|(key,_)| key)).bind(key.map(|(_,fingerprint)| fingerprint))
        .bind(*fence).bind(&now).bind(&now).insert_returning_id().await?.ok_or_else(intent_invalid)?;
    worker::admit(tx, id).await?;
    let data = crate::firewall::operation_data(tx, id, false).await?;
    Ok((id, data))
}

#[derive(laravel::db::FromRow)]
struct Replay {
    id: i64,
    fingerprint: Option<String>,
}

/// The Unix ingress supplies PHP's trusted caller and fingerprint. Replay is a
/// read of an existing intent and precedes target lookup and request validation.
pub(super) async fn admission(
    peer: SocketAddr,
    ingress: &PhpIngress,
    headers: &HeaderMap,
    kind: &'static str,
    request: &str,
) -> laravel::Result<Result<AnyTransaction<'static>, Answer>> {
    let caller = match active_peer(peer).await? {
        Ok(caller) => caller,
        Err(answer) => return Ok(Err(answer)),
    };
    if let Some(answer) = gateway_access(&caller).await? {
        return Ok(Err(answer));
    }
    let mut tx = gateway_db()?.begin().await?;
    if kind == worker::KIND {
        tx.query("update database_connections set id=id where 0")
            .statement()
            .await?;
    }
    if headers.contains_key("idempotency-key") {
        let key = headers
            .get("idempotency-key")
            .and_then(|value| value.to_str().ok());
        let Some(key) = key.filter(|value| valid_key(value)) else {
            return Ok(Err(invalid(
                "Idempotency-Key",
                "The Idempotency-Key header must have 1 to 128 characters from A-Z a-z 0-9 . _ : -.",
            )));
        };
        if headers.get_all("idempotency-key").iter().count() != 1 || ingress.fingerprint.is_none() {
            return Ok(Err(invalid(
                "Idempotency-Key",
                "The request must have one trusted idempotency identity.",
            )));
        }
        let existing = tx.query("select id,idempotency_fingerprint as fingerprint from operations where kind=? and idempotency_key=?
            union all select a.operation_id,a.fingerprint from operation_idempotency_aliases a
            join operations o on o.id=a.operation_id and o.kind=a.kind where a.kind=? and a.key=? limit 1")
            .bind(kind).bind(key).bind(kind).bind(key).select_one_as::<Replay>().await?;
        if let Some(existing) = existing {
            if existing.fingerprint != ingress.fingerprint {
                return Ok(Err(problem(
                    StatusCode::CONFLICT,
                    "operation.idempotency_conflict",
                    "This operation kind already has the Idempotency-Key with another target or input.",
                )));
            }
            let data = crate::firewall::operation_data(&mut tx, existing.id, true).await?;
            return Ok(Err((
                StatusCode::ACCEPTED,
                json!({"data":data,"meta":{"request_id":request}}),
                None,
            )));
        }
    }
    Ok(Ok(tx))
}

pub(crate) fn object(body: &[u8], allowed: &[&str]) -> Result<Map<String, Value>, &'static str> {
    const MALFORMED: &str = "The request body must be a valid JSON object.";
    const DUPLICATE: &str = "The request body contains duplicate top-level keys.";
    const UNKNOWN: &str = "The request body contains unsupported top-level keys.";

    struct ObjectVisitor;

    impl<'de> Visitor<'de> for ObjectVisitor {
        type Value = (Map<String, Value>, bool);

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a JSON object")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut source: A) -> Result<Self::Value, A::Error> {
            let mut fields = Map::new();
            let mut duplicate = false;
            while let Some((key, value)) = source.next_entry()? {
                duplicate |= fields.insert(key, value).is_some();
            }
            Ok((fields, duplicate))
        }
    }

    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(Map::new());
    }
    let mut decoder = serde_json::Deserializer::from_slice(body);
    let (fields, duplicate) = decoder
        .deserialize_map(ObjectVisitor)
        .map_err(|_| MALFORMED)?;
    decoder.end().map_err(|_| MALFORMED)?;
    if duplicate {
        return Err(DUPLICATE);
    }
    if fields.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err(UNKNOWN);
    }
    Ok(fields)
}

// Match PHP MysqlNames for the database and owner collision checks.
pub(super) fn managed_name(name: &str, max: usize, escape_grant: bool) -> String {
    let extra = if escape_grant {
        name.bytes().filter(|&b| b == b'_').count()
    } else {
        0
    };
    if name.len() + extra <= max {
        return name.to_owned();
    }
    let digest = hex::encode(sha1(name.as_bytes()));
    let mut prefix = max - 9;
    if escape_grant {
        while prefix
            + 10
            + name.as_bytes()[..prefix]
                .iter()
                .filter(|&&b| b == b'_')
                .count()
            > max
        {
            prefix -= 1;
        }
    }
    format!("{}_{}", &name[..prefix], &digest[..8])
}

fn sha1(message: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [
        0x6745_2301,
        0xEFCD_AB89,
        0x98BA_DCFE,
        0x1032_5476,
        0xC3D2_E1F0,
    ];
    let mut data = message.to_vec();
    let bits = (message.len() as u64).wrapping_mul(8);
    data.push(0x80);
    while data.len() % 64 != 56 {
        data.push(0);
    }
    data.extend_from_slice(&bits.to_be_bytes());
    for block in data.chunks(64) {
        let mut w = [0u32; 80];
        for (i, word) in block.chunks(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, word) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | (!b & d), 0x5A82_7999),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let t = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*word);
            (e, d, c, b, a) = (d, c, b.rotate_left(30), a, t);
        }
        for (slot, v) in h.iter_mut().zip([a, b, c, d, e]) {
            *slot = slot.wrapping_add(v);
        }
    }
    let mut out = [0u8; 20];
    for (chunk, v) in out.chunks_mut(4).zip(h) {
        chunk.copy_from_slice(&v.to_be_bytes());
    }
    out
}

pub(super) fn valid_slug(value: &str) -> bool {
    value.len() <= 63 && slug_format(value)
}

fn slug_format(value: &str) -> bool {
    value.split('-').all(|part| {
        !part.is_empty()
            && part
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
    })
}

// Laravel's max rule counts characters in strings and elements in JSON collections.
pub(super) fn string_rule_length(value: &Value) -> usize {
    match value {
        Value::String(text) => text.chars().count(),
        Value::Array(values) => values.len(),
        Value::Object(values) => values.len(),
        _ => 0,
    }
}

pub(super) fn slug_errors(value: &Value) -> Vec<&'static str> {
    if super::server_create::required_value_missing(value) {
        return vec!["The slug field is required."];
    }
    let mut messages = Vec::new();
    if !value.is_string() {
        messages.push("The slug field must be a string.");
    }
    if string_rule_length(value) > 63 {
        messages.push("The slug field must not be greater than 63 characters.");
    }
    // Laravel also evaluates its regex rule for a numeric value after the string rule fails.
    let valid_format = match value {
        Value::String(text) => slug_format(text),
        Value::Number(number) => match number.as_i64() {
            Some(integer) => integer >= 0,
            // PHP stringifies a float with 14 significant digits. A sign, decimal point
            // or exponent makes the resulting text fail the slug regex.
            None => number
                .as_f64()
                .and_then(|n| format!("{n:.13e}").parse::<f64>().ok())
                .is_some_and(|n| !n.is_sign_negative() && n < 1e14 && n.fract() == 0.0),
        },
        _ => false,
    };
    if !valid_format {
        messages.push("The slug field format is invalid.");
    }
    messages
}

fn valid_key(value: &str) -> bool {
    (1..=128).contains(&value.len())
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._:-".contains(&c))
}

pub(super) fn system_database(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    matches!(
        name.as_str(),
        "mysql" | "sys" | "performance_schema" | "information_schema" | "postgres"
    ) || name.starts_with("template")
}

pub(super) fn reserved_role(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    matches!(
        name.as_str(),
        "postgres"
            | "public"
            | "none"
            | "current_user"
            | "session_user"
            | "current_role"
            | "system_user"
    ) || name.starts_with("pg_")
}

pub(super) fn system_database_error() -> Answer {
    problem(
        StatusCode::UNPROCESSABLE_ENTITY,
        "database.system_database",
        "System databases and prefixes cannot be removed.",
    )
}

fn name_conflict(server: &str, name: &str) -> Answer {
    problem(
        StatusCode::CONFLICT,
        "database.name_conflict",
        &format!("Database server [{server}] already has a database or user named [{name}]."),
    )
}

pub(super) fn outside_scope() -> Answer {
    problem(
        StatusCode::UNPROCESSABLE_ENTITY,
        "database.candidate_scope",
        "This database request is outside the Rust candidate scope.",
    )
}

pub(super) use super::server_create::{invalid, reject as problem};

pub(super) fn finish(kind: &str, request: &str, result: laravel::Result<Answer>) -> Response {
    let (status, body, _) = result.unwrap_or_else(|_| {
        tracing::warn!(
            kind,
            "Database candidate admission could not read Gateway state"
        );
        problem(
            StatusCode::INTERNAL_SERVER_ERROR,
            "gateway.unhandled",
            "The gateway could not complete the request.",
        )
    });
    respond(status, request, body)
}

fn executor_unavailable() -> Answer {
    problem(
        StatusCode::CONFLICT,
        "database.executor_unavailable",
        "The Node does not have a supported PostgreSQL creation contract.",
    )
}

fn reports_actions(report: Option<&NodeCapabilities>, required: &[Action]) -> bool {
    report.is_some_and(|report| {
        required.iter().all(|action| {
            let name = action.name();
            report.actions.iter().any(|action| action == name)
                && report.node_targets.iter().any(|target| target == name)
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_ambiguous_request_objects() {
        assert!(object(br#"{"slug":"fixture"}"#, &["slug"]).is_ok());
        assert!(object(br#"{"slug":"first","slu\u0067":"second"}"#, &["slug"]).is_err());
        assert!(object(br#"{"extra":true}"#, &["slug"]).is_err());
        assert!(object(br#"[] "#, &["slug"]).is_err());
        assert!(object(br#"{}{}"#, &["slug"]).is_err());
    }

    #[test]
    fn validates_slugs_and_keys() {
        assert!(valid_slug("db-42"));
        for bad in ["", "A", "two--parts", "dash-", "-dash", "a_b"] {
            assert!(!valid_slug(bad));
        }
        assert!(valid_key("db:retry-1.0_test"));
        assert!(!valid_key("split key"));
        assert!(!valid_key(&"a".repeat(129)));
    }

    #[test]
    fn managed_names_match_php_for_hashed_owners_and_escaped_grants() {
        assert_eq!(
            managed_name(&"a".repeat(40), 32, false),
            "aaaaaaaaaaaaaaaaaaaaaaa_a5655941"
        );
        let escaped = format!("{}a", "a_".repeat(31));
        assert_eq!(
            managed_name(&escaped, 64, true),
            format!("{}_0687b1f4", "a_".repeat(18))
        );
        assert_eq!(managed_name("short_name", 32, false), "short_name");
    }

    #[test]
    fn rejects_system_names() {
        assert!(system_database("POSTGRES"));
        assert!(system_database("template_other"));
        assert!(reserved_role("PG_other"));
        assert!(!reserved_role("project_pg_user"));
    }

    #[test]
    fn requires_node_target_capability() {
        let required = [Action::DockerContainerRead, Action::PostgresRoleEnsure];
        let actions = required
            .iter()
            .map(|action| action.name().to_owned())
            .collect();
        let mut report = NodeCapabilities {
            actions,
            node_targets: vec![Action::DockerContainerRead.name().to_owned()],
            features: vec![],
            version: "fixture".into(),
            clock_synchronized: None,
        };
        assert!(!reports_actions(None, &required));
        assert!(!reports_actions(Some(&report), &required));
        report.node_targets.clone_from(&report.actions);
        assert!(reports_actions(Some(&report), &required));
    }
}
