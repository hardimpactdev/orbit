use std::net::SocketAddr;

use laravel::{
    axum::{
        Extension,
        body::Bytes,
        extract::ConnectInfo,
        http::{HeaderMap, StatusCode, Uri},
        response::Response,
    },
    db::AnyTransaction,
};
use serde::Serialize;
use serde_json::{Map, Value, json};

use super::{
    create::{self, managed_name, system_database, system_database_error, valid_slug},
    notices, public_update,
    server_create::{accepted, invalid, invalid_fields, reject, required_fields},
    user_public::replay_kind,
};
use crate::{
    activity_http::{self, Answer, gateway_db},
    credential_admission::{self, Operation, Replay, Request},
    engine, firewall,
    firewall_ingress::PhpIngress,
    firewall_notices, firewall_swamp,
    public_http::{CommandAudit, PublicInput},
};

const KIND: &str = "database.create";
const COMMAND: &str = "database:create";
const FIELDS: &[&str] = &[
    "slug",
    "driver",
    "node_id",
    "host",
    "port",
    "database",
    "path",
    "username",
    "password",
    "server",
    "instance_id",
    "patterns",
    "allow",
    "locale",
    "test_processes",
];
const REGISTER: &[&str] = &[
    "driver", "node_id", "host", "port", "database", "path", "username", "password",
];

pub(super) async fn dispatch(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    ingress: Option<Extension<PhpIngress>>,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(ingress) = ingress {
        return create::create(ConnectInfo(peer), ingress, headers, body).await;
    }
    let id = activity_http::request_id(&headers);
    let response_id = id.clone();
    laravel::task::spawn(async move {
        let input = PublicInput::from_http(&headers, &uri, body);
        let audit = match CommandAudit::start(COMMAND, &id, peer, &uri, &input.fields).await {
            Ok(audit) => audit,
            Err(error) => return activity_http::gateway_response(COMMAND, &id, Err(error)),
        };
        let (status, data, _) = prepare(peer, &headers, &input.bytes, &id)
            .await
            .unwrap_or_else(|_| unavailable());
        if audit.finish(None, status.as_u16(), &data).await.is_err() {
            tracing::error!("Database creation Activity completion failed");
        }
        activity_http::respond(status, &id, data)
    })
    .await
    .unwrap_or_else(|_| {
        let (status, data, _) = unavailable();
        activity_http::respond(status, &response_id, data)
    })
}

fn unavailable() -> Answer {
    reject(
        StatusCode::SERVICE_UNAVAILABLE,
        "database.gateway_unavailable",
        "The Gateway could not reach the handler for this family.",
    )
}

async fn prepare(
    peer: SocketAddr,
    headers: &HeaderMap,
    body: &[u8],
    id: &str,
) -> laravel::Result<Answer> {
    let caller = match activity_http::active_peer(peer).await? {
        Ok(caller) => caller,
        Err(answer) => return Ok(answer),
    };
    if let Some(answer) = activity_http::gateway_access(&caller).await? {
        return Ok(answer);
    }
    let replay = match credential_admission::untargeted_replay(headers, body, &[]) {
        Ok(replay) => replay,
        Err(answer) => return Ok(answer),
    };
    if let Some(replay) = &replay {
        let mut tx = gateway_db()?.begin().await?;
        if let Some(answer) = replay_kind(KIND, &mut tx, replay, id).await? {
            return Ok(answer);
        }
    }
    let fields = match create::object(body, FIELDS) {
        Ok(fields) => fields,
        Err(message) => return Ok(invalid("body", message)),
    };
    if fields.contains_key("server") {
        if let Err(answer) = slug(&fields, "slug") {
            return Ok(answer);
        }
        let selector = match slug(&fields, "server") {
            Ok(selector) => selector,
            Err(answer) => return Ok(answer),
        };
        let driver = gateway_db()?
            .query("select driver from database_servers where slug=?")
            .bind(selector)
            .scalar::<String>()
            .await?;
        if let Err(answer) = managed(&fields, driver.as_deref()) {
            return Ok(answer);
        }
    } else if let Err(answer) = registration(&fields) {
        return Ok(answer);
    }
    Ok(credential_admission::send(&Request {
        request_id: id.to_owned(),
        caller: caller.id,
        replay,
        operation: Operation::DatabaseCreate { fields },
    })
    .await
    .unwrap_or_else(unavailable))
}

fn slug<'a>(fields: &'a Map<String, Value>, field: &str) -> Result<&'a str, Answer> {
    fields
        .get(field)
        .and_then(Value::as_str)
        .filter(|value| valid_slug(value))
        .ok_or_else(|| invalid(field, "Provide a valid slug."))
}

fn registration(fields: &Map<String, Value>) -> Result<(&str, Map<String, Value>), Answer> {
    let mut errors = required_fields(fields, &["slug", "driver"]);
    let mut supplied = Map::new();
    for (field, value) in fields {
        if errors.contains_key(field) {
            continue;
        }
        if field == "slug" {
            let messages = registration_slug_errors(value);
            if !messages.is_empty() {
                errors.insert(field.clone(), json!(messages));
            }
        } else if REGISTER.contains(&field.as_str()) {
            supplied.insert(field.clone(), value.clone());
        } else {
            let label = field.replace('_', " ");
            errors.insert(
                field.clone(),
                json!([format!("The {label} field must be missing.")]),
            );
        }
    }
    public_update::validate_fields(&supplied, &mut errors)?;
    let Some(slug) = fields
        .get("slug")
        .and_then(Value::as_str)
        .filter(|_| errors.is_empty())
    else {
        return Err(invalid_fields(Value::Object(errors)));
    };
    if matches!(
        supplied.get("driver").and_then(Value::as_str),
        Some("mysql" | "pgsql")
    ) && supplied.get("password").and_then(Value::as_str).is_none()
    {
        return Err(reject(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
            "A mysql or pgsql connection requires a password.",
        ));
    }
    let defaults = REGISTER
        .iter()
        .map(|name| ((*name).to_owned(), Value::Null))
        .collect();
    Ok((slug, public_update::normalized(&defaults, &supplied)?))
}

fn registration_slug_errors(value: &Value) -> Vec<&'static str> {
    let mut messages = Vec::new();
    if !value.is_string() {
        messages.push("The slug field must be a string.");
    }
    if value.as_str().is_some_and(|text| text.chars().count() > 63) {
        messages.push("The slug field must not be greater than 63 characters.");
    }
    if value.as_array().is_some_and(|items| items.len() > 63)
        || value.as_object().is_some_and(|items| items.len() > 63)
    {
        messages.push("The slug field must not have more than 63 items.");
    }
    // Laravel also evaluates its regex rule for a numeric value after the string rule fails.
    let valid_format = match value {
        Value::String(text) => create::slug_format(text),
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

#[derive(laravel::db::FromRow)]
struct Server {
    id: i64,
    node: i64,
    driver: String,
    status: String,
    port: i64,
    host: Option<String>,
    process: Option<i64>,
    process_name: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Managed<'a> {
    slug: &'a str,
    server: &'a str,
    instance_id: Option<i64>,
    patterns: Vec<&'a str>,
    allow: Vec<&'a str>,
    database: Option<i64>,
    locale: Option<&'a str>,
    test_processes: Option<i64>,
}

fn integer(
    fields: &Map<String, Value>,
    field: &str,
    min: i64,
    max: i64,
) -> Result<Option<i64>, Answer> {
    fields
        .get(field)
        .map(|value| {
            value
                .as_i64()
                .filter(|n| (min..=max).contains(n))
                .ok_or_else(|| invalid(field, "Provide an integer in the supported range."))
        })
        .transpose()
}

fn list<'a>(
    fields: &'a Map<String, Value>,
    field: &str,
    limit: usize,
    pattern: &str,
) -> Result<Vec<&'a str>, Answer> {
    let invalid_list = || invalid(field, "Provide a list of valid Valkey ACL rules.");
    let array = fields
        .get(field)
        .and_then(Value::as_array)
        .filter(|values| (1..=limit).contains(&values.len()))
        .ok_or_else(invalid_list)?;
    let regex = pcre2::bytes::Regex::new(pattern).expect("constant Valkey validation expression");
    array
        .iter()
        .map(|value| {
            value
                .as_str()
                .filter(|text| {
                    regex.is_match(text.as_bytes()).unwrap_or(false)
                        && (field != "allow" || !matches!(*text, "@all" | "@scripting"))
                })
                .ok_or_else(invalid_list)
        })
        .collect()
}

fn managed<'a>(
    fields: &'a Map<String, Value>,
    driver: Option<&str>,
) -> Result<Managed<'a>, Answer> {
    let slug = slug(fields, "slug")?;
    let server = fields
        .get("server")
        .and_then(Value::as_str)
        .filter(|value| valid_slug(value))
        .ok_or_else(|| invalid("server", "Provide a valid server slug."))?;
    let mut permitted = vec!["slug", "server", "instance_id"];
    match driver {
        Some("redis") => permitted.extend(["patterns", "allow", "database"]),
        Some("pgsql") => permitted.extend(["test_processes", "locale"]),
        Some("mysql") => permitted.push("test_processes"),
        _ => permitted.extend(["database", "locale", "patterns", "allow"]),
    }
    if let Some(field) = fields
        .keys()
        .find(|field| !permitted.contains(&field.as_str()))
    {
        return Err(invalid(
            field,
            "This field is not allowed for the selected Database server.",
        ));
    }
    let instance_id = integer(fields, "instance_id", 1, i64::MAX)?;
    let test_processes = integer(fields, "test_processes", 1, 32)?;
    if test_processes.is_some() && instance_id.is_none() {
        return Err(invalid(
            "instance_id",
            "An Instance is required for test processes.",
        ));
    }
    let locale = if driver == Some("pgsql") {
        fields
            .get("locale")
            .map(|value| {
                value
                    .as_str()
                    .filter(|text| matches!(*text, "C" | "C.UTF-8"))
                    .ok_or_else(|| invalid("locale", "The selected locale is invalid."))
            })
            .transpose()?
    } else {
        None
    };
    let (patterns, allow, database) = if driver == Some("redis") {
        if slug == "default" {
            return Err(invalid("slug", "The selected slug is invalid."));
        }
        (
            list(
                fields,
                "patterns",
                32,
                r"\A(?![~%&*?\[\\])[\x21-\x7e]{1,255}\z",
            )?,
            list(
                fields,
                "allow",
                64,
                r"\A(?=[\x21-\x7e]{1,128}\z)(?:@[a-z]+|[a-z][a-z0-9_.-]*(?:\|[a-z][a-z0-9_.-]*)?)\z",
            )?,
            integer(fields, "database", 0, 999)?,
        )
    } else {
        (vec![], vec![], None)
    };
    Ok(Managed {
        slug,
        server,
        instance_id,
        patterns,
        allow,
        database,
        locale,
        test_processes,
    })
}

pub(crate) async fn commit(
    id: &str,
    caller: i64,
    replay: Option<Replay>,
    fields: Map<String, Value>,
) -> laravel::Result<Answer> {
    let _writer = engine::WRITER.lock().await;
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
            "Active WireGuard peer identity required.",
        ));
    };
    if let Some(answer) = activity_http::gateway_access(&actor).await? {
        return Ok(answer);
    }
    if let Some(replay) = &replay
        && let Some(answer) = replay_kind(KIND, &mut tx, replay, id).await?
    {
        return Ok(answer);
    }
    let answer = if let Some(selector) = fields.get("server") {
        let server = tx.query("select s.id,s.node_id as node,s.driver,s.status,s.port,n.wireguard_ip as host,p.id as process,p.name as process_name
            from database_servers s join nodes n on n.id=s.node_id left join processes p on p.id=s.process_id where s.slug=?")
            .bind(selector.as_str()).select_one_as::<Server>().await?;
        let input = match managed(
            &fields,
            server.as_ref().map(|server| server.driver.as_str()),
        ) {
            Ok(input) => input,
            Err(answer) => return Ok(answer),
        };
        let Some(server) = server else {
            return Ok(reject(
                StatusCode::NOT_FOUND,
                "database.server_missing",
                &format!("Database server [{}] does not exist.", input.server),
            ));
        };
        match admit_managed(&mut tx, id, replay.as_ref(), &actor.name, &input, &server).await? {
            Ok(data) => accepted(data, id),
            Err(answer) => return Ok(answer),
        }
    } else {
        let (slug, profile) = match registration(&fields) {
            Ok(profile) => profile,
            Err(answer) => return Ok(answer),
        };
        match register(&mut tx, slug, profile).await? {
            Ok(data) => (
                StatusCode::CREATED,
                json!({"data":data,"meta":{"request_id":id}}),
                None,
            ),
            Err(answer) => return Ok(answer),
        }
    };
    tx.commit().await?;
    Ok(answer)
}

async fn register(
    tx: &mut AnyTransaction<'_>,
    slug: &str,
    fields: Map<String, Value>,
) -> laravel::Result<Result<Value, Answer>> {
    if let Some(node) = fields["node_id"].as_i64()
        && tx
            .query("select id from nodes where id=?")
            .bind(node)
            .scalar::<i64>()
            .await?
            .is_none()
    {
        return Ok(Err(invalid("node_id", "The selected node id is invalid.")));
    }
    if tx
        .query("select id from database_connections where slug=?")
        .bind(slug)
        .scalar::<i64>()
        .await?
        .is_some()
    {
        return Ok(Err(slug_conflict(slug)));
    }
    let password = fields["password"]
        .as_str()
        .map(laravel::crypt::encrypt_string)
        .transpose()?;
    let now = engine::now();
    let connection = tx.query(r#"insert into database_connections (slug,driver,node_id,host,port,"database",path,username,password,created_at,updated_at)
        values (?,?,?,?,?,?,?,?,?,?,?) returning id"#)
        .bind(slug).bind(fields["driver"].as_str()).bind(fields["node_id"].as_i64()).bind(fields["host"].as_str())
        .bind(fields["port"].as_i64()).bind(fields["database"].as_str()).bind(fields["path"].as_str())
        .bind(fields["username"].as_str()).bind(password.as_deref()).bind(&now).bind(&now).insert_returning_id().await?
        .ok_or_else(|| std::io::Error::other("no registered connection id"))?;
    notices::connection(tx, "database.created", connection).await?;
    let mut data = fields;
    data.remove("password");
    data.extend(json!({"id":connection,"slug":slug,"has_password":password.is_some(),"server":null,
         "owner_instance_id":null,"test_database":null,"lan_host":null,"locale":null,"test_processes":null})
        .as_object().cloned().unwrap_or_default());
    Ok(Ok(Value::Object(data)))
}

fn slug_conflict(slug: &str) -> Answer {
    reject(
        StatusCode::CONFLICT,
        "database.slug_conflict",
        &format!("Database connection [{slug}] already exists."),
    )
}

#[derive(laravel::db::FromRow)]
struct Instance {
    project: String,
    name: String,
}

#[derive(laravel::db::FromRow)]
struct Stored {
    id: i64,
    attributes: String,
}

async fn admit_managed(
    tx: &mut AnyTransaction<'_>,
    id: &str,
    replay: Option<&Replay>,
    actor: &str,
    input: &Managed<'_>,
    server: &Server,
) -> laravel::Result<Result<Value, Answer>> {
    let instance = if let Some(instance) = input.instance_id {
        let found = tx.query("select p.slug as project,i.name from instances i join projects p on p.id=i.project_id where i.id=?")
            .bind(instance).select_one_as::<Instance>().await?;
        if found.is_none() {
            return Ok(Err(invalid(
                "instance_id",
                "The selected instance id is invalid.",
            )));
        }
        found
    } else {
        None
    };
    if server.status != "active" {
        return Ok(Err(reject(
            StatusCode::CONFLICT,
            "database.server_inactive",
            &format!(
                "Database server [{}] is not active. Run database:server:create again to finish it.",
                input.server
            ),
        )));
    }
    if let Some(answer) = server_guard(tx, server.id).await? {
        return Ok(Err(answer));
    }
    let mut ssh = json!({});
    if let Err(answer) = firewall_swamp::plan(tx, false, server.node, &mut ssh).await? {
        return Ok(Err(answer));
    }
    let existing = stored(tx, input.slug).await?;
    if let Some(connection) = &existing
        && let Some(public) = retry(tx, input, connection).await?
    {
        return native_operation(tx, id, replay, server, public)
            .await
            .map(Ok);
    }
    if instance.is_some() && server.driver == "redis" {
        return Ok(Err(reject(
            StatusCode::UNPROCESSABLE_ENTITY,
            "database.driver_unsupported",
            &format!(
                "Database server [{}] is a Valkey server, which holds no Instance databases.",
                input.server
            ),
        )));
    }
    let DatabaseNames {
        database,
        test,
        count,
    } = match names(input, server, instance.is_some()) {
        Ok(names) => names,
        Err(answer) => return Ok(Err(answer)),
    };
    let (connection, repair) = if let Some(connection) = existing {
        let data: Value = serde_json::from_str(&connection.attributes)?;
        if server.driver != "pgsql"
            || instance.is_none()
            || data["database_server_id"] != server.id
            || data["owner_instance_id"] != json!(input.instance_id)
            || data["database"] != json!(database)
            || data["test_database"] != json!(test)
            || data["test_processes"] != json!(count)
            || data["locale"] != json!(input.locale)
        {
            return Ok(Err(slug_conflict(input.slug)));
        }
        (connection, true)
    } else {
        let (user, password, new) =
            credentials(tx, input, server, instance.as_ref(), database.as_deref()).await?;
        if let Some(answer) = names_guard(
            tx,
            input,
            server,
            database.as_deref(),
            test.as_deref(),
            count,
            &user,
            new,
        )
        .await?
        {
            return Ok(Err(answer));
        }
        let now = engine::now();
        let password = laravel::crypt::encrypt_string(&password)?;
        let connection = tx.query(r#"insert into database_connections
            (slug,driver,node_id,database_server_id,owner_instance_id,host,port,"database",locale,test_processes,test_database,
             username,password,created_at,updated_at)
             values (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?) returning id"#)
            .bind(input.slug).bind(&server.driver).bind(server.node).bind(server.id).bind(input.instance_id)
            .bind(server.host.as_deref()).bind(server.port).bind(database.as_deref()).bind(input.locale).bind(count)
            .bind(test.as_deref()).bind(&user).bind(password).bind(&now).bind(&now).insert_returning_id().await?
            .ok_or_else(|| std::io::Error::other("no managed database connection id"))?;
        let privileges = privileges(
            input,
            &server.driver,
            database.as_deref().unwrap_or_default(),
            test.as_deref(),
        );
        tx.query("insert into database_users (database_connection_id,username,privileges,created_by,created_at,updated_at)
            values (?,?,?,?,?,?)").bind(connection).bind(user).bind(privileges).bind(actor).bind(&now).bind(&now).statement().await?;
        (
            stored(tx, input.slug)
                .await?
                .ok_or_else(|| std::io::Error::other("reserved database connection disappeared"))?,
            false,
        )
    };
    let Some((process, name)) = server
        .process
        .zip(server.process_name.as_deref())
        .filter(|(_, name)| valid_slug(name))
    else {
        return Ok(Err(reject(
            StatusCode::BAD_GATEWAY,
            "database.server_command_failed",
            "The server has no Process.",
        )));
    };
    let mut record = unsealed(&connection)?;
    let password = record["password"]
        .as_str()
        .ok_or_else(|| std::io::Error::other("managed database credential missing"))?;
    let mut salt = [0; 16];
    getrandom::fill(&mut salt)
        .map_err(|_| std::io::Error::other("database salt generation failed"))?;
    use base64::Engine as _;
    let mut databases: Vec<_> = if server.driver == "redis" {
        vec![]
    } else {
        database.into_iter().collect()
    };
    databases.extend(pool(test.as_deref(), count));
    let safe = json!({"repair":repair,"driver":server.driver,"username":record["username"],
        "databases":databases,"test_prefix":test.filter(|_|server.driver=="mysql"),"locale":input.locale,
        "host":server.host,"port":server.port,"container":format!("orbit-process-{process}-{name}"),
        "index":input.database,"patterns":input.patterns,"allow":input.allow,
        "payload":{"password":password,"salt":base64::engine::general_purpose::STANDARD.encode(salt)}});
    let now = engine::now();
    let mut public =
        json!({"connection_id":connection.id,"server_id":server.id,"driver":server.driver});
    let payload = json!({"commands":{"database-apply":{"name":KIND,"input":safe,"protected":["payload"],"redactions":[password]}},
        "projection":{"created_connection":connection.id,"attach_instance":input.instance_id},
        "admission":{"kind":KIND,"input":public},"request":input,"record":record.take()});
    let sealed = laravel::crypt::encrypt_string(&payload.to_string())?;
    let intent = tx.query("insert into database_execution_intents(target_type,target_id,node_id,payload,created_at,updated_at)
        values ('database_server',?,?,?,?,?) returning id").bind(server.id).bind(server.node).bind(sealed)
        .bind(&now).bind(&now).insert_returning_id().await?.ok_or_else(||std::io::Error::other("no database create intent id"))?;
    public["intent_id"] = json!(intent);
    native_operation(tx, id, replay, server, public)
        .await
        .map(Ok)
}

pub(super) async fn server_guard(
    tx: &mut AnyTransaction<'_>,
    server: i64,
) -> laravel::Result<Option<Answer>> {
    if tx.query("select id from operations where kind in ('database.create','database.destroy','database.import')
        and lock_key=? and json_extract(state,'$.engine.owner')='rust'
        and (status in ('queued','running','waiting') or json_extract(state,'$.engine.hold_resource')=1)")
        .bind(format!("database_server:{server}")).scalar::<i64>().await?.is_some()
    {
        return Ok(Some(reject(StatusCode::CONFLICT,"operation.target_busy","Another Operation owns this target.")));
    }
    if tx.query("select id from operations where kind in ('database.destroy','instance.destroy')
        and status in ('queued','running','waiting') and ((target_type='database_server' and target_id=?)
        or (kind='instance.destroy' and exists(select 1 from json_each(input,'$.direct_destroy.database.servers') as s
          where s.type='object' and json_extract(s.value,'$.server_id')=?)))")
        .bind(server).bind(server).scalar::<i64>().await?.is_some()
    {
        return Ok(Some(reject(StatusCode::CONFLICT,"database.server_in_use","Database removal is unfinished on this server.")));
    }
    Ok(None)
}

fn normalize(value: &str) -> String {
    value
        .bytes()
        .map(|b| match b.to_ascii_lowercase() {
            b @ (b'a'..=b'z' | b'0'..=b'9' | b'_') => char::from(b),
            _ => '_',
        })
        .collect()
}

struct DatabaseNames {
    database: Option<String>,
    test: Option<String>,
    count: Option<i64>,
}

fn names(input: &Managed<'_>, server: &Server, attached: bool) -> Result<DatabaseNames, Answer> {
    if server.driver == "redis" {
        return Ok(DatabaseNames {
            database: input.database.map(|index| index.to_string()),
            test: None,
            count: None,
        });
    }
    let name = managed_name(&normalize(input.slug), 64, true);
    let mut database = if server.driver == "pgsql" {
        managed_name(&name, 63, false)
    } else {
        name
    };
    let count = attached.then_some(input.test_processes.unwrap_or(8));
    if attached && server.driver == "pgsql" {
        database = managed_name(&database, 63 - "_test_test_32".len(), false);
    }
    let test = attached
        .then(|| managed_name(&format!("{database}_test"), 64 - "_test_32".len() - 1, true));
    if system_database(&database)
        || test.as_ref().is_some_and(|test| {
            let prefix = test.to_ascii_lowercase();
            prefix.starts_with("template")
                || [
                    "mysql",
                    "sys",
                    "performance_schema",
                    "information_schema",
                    "postgres",
                    "template",
                ]
                .iter()
                .any(|system| system.starts_with(&prefix))
        })
    {
        return Err(system_database_error());
    }
    Ok(DatabaseNames {
        database: Some(database),
        test,
        count,
    })
}

fn pool(test: Option<&str>, count: Option<i64>) -> Vec<String> {
    let Some(test) = test else { return vec![] };
    let mut names = vec![test.to_owned()];
    if let Some(count) = count.filter(|count| (1..=32).contains(count)) {
        names.extend((1..=count).map(|token| format!("{test}_test_{token}")));
    }
    names
}

async fn credentials(
    tx: &mut AnyTransaction<'_>,
    input: &Managed<'_>,
    server: &Server,
    instance: Option<&Instance>,
    database: Option<&str>,
) -> laravel::Result<(String, String, bool)> {
    let user = if let Some(instance) = instance {
        if let Some((Some(user), Some(password))) = tx
            .query(
                "select username,password from database_connections
            where database_server_id=? and owner_instance_id=? order by id limit 1",
            )
            .bind(server.id)
            .bind(input.instance_id)
            .select_one_as::<(Option<String>, Option<String>)>()
            .await?
        {
            return Ok((user, laravel::crypt::decrypt_string(&password)?, false));
        }
        managed_name(
            &normalize(&format!("{}_{}", instance.project, instance.name)),
            32,
            false,
        )
    } else if server.driver == "redis" {
        input.slug.to_owned()
    } else {
        managed_name(&normalize(database.unwrap_or_default()), 32, false)
    };
    let mut random = [0; 20];
    getrandom::fill(&mut random)
        .map_err(|_| std::io::Error::other("database credential generation failed"))?;
    Ok((user, hex::encode(random), true))
}

#[expect(
    clippy::too_many_arguments,
    reason = "Compare the complete planned database and owner identity against existing reservations"
)]
async fn names_guard(
    tx: &mut AnyTransaction<'_>,
    input: &Managed<'_>,
    server: &Server,
    database: Option<&str>,
    test: Option<&str>,
    count: Option<i64>,
    user: &str,
    new: bool,
) -> laravel::Result<Option<Answer>> {
    let rows = tx.query(r#"select "database",test_database,test_processes from database_connections where database_server_id=?"#)
        .bind(server.id).select_as::<(Option<String>,Option<String>,Option<i64>)>().await?;
    let mut planned = vec![database.unwrap_or_default().to_owned()];
    planned.extend(pool(test, count));
    for (recorded, prefix, processes) in rows {
        let conflict = if server.driver == "pgsql" {
            let mut names = pool(prefix.as_deref(), processes);
            names.extend(recorded);
            names.iter().any(|name| planned.contains(name))
        } else {
            recorded.as_deref() == Some(database.unwrap_or_default())
                || prefix
                    .as_deref()
                    .is_some_and(|prefix| database.unwrap_or_default().starts_with(prefix))
                || (test
                    .zip(recorded.as_deref())
                    .is_some_and(|(prefix, name)| name.starts_with(prefix)))
        };
        if conflict {
            return Ok(Some(name_conflict(
                input.server,
                database.unwrap_or_default(),
            )));
        }
    }
    if new && super::public_destroy::reserved(&server.driver, user) {
        return Ok(Some(reject(
            StatusCode::UNPROCESSABLE_ENTITY,
            "database.user_reserved",
            &format!(
                "User [{user}] is the server's admin login or a system role. Orbit never makes or changes it."
            ),
        )));
    }
    if new && tx.query("select c.id from database_connections c where c.database_server_id=? and
        (c.username=? or exists(select 1 from database_users u where u.database_connection_id=c.id and u.username=?))")
        .bind(server.id).bind(user).bind(user).scalar::<i64>().await?.is_some()
    {
        return Ok(Some(name_conflict(input.server,user)));
    }
    Ok(None)
}

fn name_conflict(server: &str, name: &str) -> Answer {
    reject(
        StatusCode::CONFLICT,
        "database.name_conflict",
        &format!("Database server [{server}] already has a database or user named [{name}]."),
    )
}

fn privileges(input: &Managed<'_>, driver: &str, database: &str, test: Option<&str>) -> String {
    match driver {
        "redis" => std::iter::once("on".to_owned())
            .chain(input.patterns.iter().map(|p| format!("~{p}")))
            .chain(["resetchannels".to_owned(), "-@all".to_owned()])
            .chain(input.allow.iter().map(|p| format!("+{p}")))
            .chain(["-@admin", "-@dangerous", "-function", "-script"].map(str::to_owned))
            .collect::<Vec<_>>()
            .join(" "),
        "pgsql" => format!("DATA WRITE ON \"{database}\""),
        _ => format!(
            "ALL PRIVILEGES ON `{database}`.*{}",
            test.map_or_else(String::new, |test| format!(
                ", `{}%`.*",
                test.replace('_', "\\_")
            ))
        ),
    }
}

async fn stored(tx: &mut AnyTransaction<'_>, slug: &str) -> laravel::Result<Option<Stored>> {
    tx.query(r#"select id,json_object('slug',slug,'database_server_id',database_server_id,'owner_instance_id',owner_instance_id,
        'node_id',node_id,'host',host,'port',port,'database',"database",'path',path,'username',username,'password',password,
        'locale',locale,'test_database',test_database,'test_processes',test_processes,'driver',driver) as attributes
        from database_connections where slug=?"#).bind(slug).select_one_as().await
}

fn unsealed(connection: &Stored) -> laravel::Result<Value> {
    let mut data: Value = serde_json::from_str(&connection.attributes)?;
    if let Some(password) = data["password"].as_str() {
        data["password"] = json!(laravel::crypt::decrypt_string(password)?);
    }
    Ok(data)
}

async fn retry(
    tx: &mut AnyTransaction<'_>,
    input: &Managed<'_>,
    connection: &Stored,
) -> laravel::Result<Option<Value>> {
    let Some((status, finished, public)) = tx
        .query(
            "select status,finished_at,input from operations where kind='database.create'
        and json_extract(input,'$.connection_id')=? order by id desc limit 1",
        )
        .bind(connection.id)
        .select_one_as::<(String, Option<String>, String)>()
        .await?
    else {
        return Ok(None);
    };
    if !matches!(status.as_str(), "cancelled" | "failed") || finished.is_none() {
        return Ok(None);
    }
    let public: Value = serde_json::from_str(&public)?;
    let Some(intent) = public["intent_id"].as_i64() else {
        return Ok(None);
    };
    let Some(sealed) = tx.query("select di.payload from database_execution_intents di where di.id=? and datetime(?) >= datetime('now','-24 hours')")
        .bind(intent).bind(finished).scalar::<String>().await? else { return Ok(None); };
    let payload: Value = serde_json::from_str(&laravel::crypt::decrypt_string(&sealed)?)?;
    Ok((payload["request"] == serde_json::to_value(input)?
        && payload["record"] == unsealed(connection)?)
    .then_some(public))
}

async fn native_operation(
    tx: &mut AnyTransaction<'_>,
    id: &str,
    replay: Option<&Replay>,
    server: &Server,
    public: Value,
) -> laravel::Result<Value> {
    let now = engine::now();
    let operation = tx
        .query(
            "insert into operations
        (operation_version,kind,target_type,target_id,node_id,input,state,status,sequence,attempts,
         triggered_by,request_id,idempotency_key,idempotency_fingerprint,created_at,updated_at)
        values (1,?,'database_server',?,?,?,'[]','queued',1,0,'operator',?,?,?,?,?) returning id",
        )
        .bind(KIND)
        .bind(server.id)
        .bind(server.node)
        .bind(public.to_string())
        .bind(id)
        .bind(replay.map(|value| value.key.as_str()))
        .bind(replay.map(|value| value.fingerprint.as_str()))
        .bind(&now)
        .bind(&now)
        .insert_returning_id()
        .await?
        .ok_or_else(|| std::io::Error::other("no database create Operation"))?;
    firewall_swamp::start(
        tx,
        operation,
        server.node,
        Some("operation-database-create"),
    )
    .await?;
    firewall_notices::operation(tx, operation, true, true).await?;
    firewall::operation_data(tx, operation, false).await
}
