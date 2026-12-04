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
    server_create::{accepted, invalid, reject},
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
        let input = match PublicInput::from_http(&headers, &uri, body) {
            Ok(input) => input,
            Err(answer) => {
                return CommandAudit::refuse_unparsed(
                    COMMAND,
                    &id,
                    peer,
                    &laravel::axum::http::Method::POST,
                    &uri,
                    answer,
                )
                .await;
            }
        };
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
    if let Err(answer) = slug(&fields, "slug") {
        return Ok(answer);
    }
    if fields.contains_key("server") {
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
    } else if let Err(answer) = profile(&fields) {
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

fn profile(fields: &Map<String, Value>) -> Result<Map<String, Value>, Answer> {
    let mut supplied = fields.clone();
    supplied.remove("slug");
    if let Some(field) = supplied
        .keys()
        .find(|field| !REGISTER.contains(&field.as_str()))
    {
        return Err(invalid(
            field,
            "This field is not allowed when registering a connection.",
        ));
    }
    if !supplied.contains_key("driver") {
        return Err(invalid("driver", "The driver field is required."));
    }
    public_update::validate(&supplied)?;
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
    public_update::normalized(&defaults, &supplied)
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
    let slug = match slug(&fields, "slug") {
        Ok(value) => value,
        Err(answer) => return Ok(answer),
    };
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
        let profile = match profile(&fields) {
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

async fn server_guard(tx: &mut AnyTransaction<'_>, server: i64) -> laravel::Result<Option<Answer>> {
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

pub(crate) struct PreparedInstanceDatabase {
    pub(crate) intent_id: i64,
    pub(crate) connection_id: i64,
    pub(crate) server_id: i64,
    pub(crate) node_id: i64,
    pub(crate) driver: String,
    pub(crate) database: Option<String>,
    pub(crate) host: Option<String>,
    pub(crate) port: Option<i64>,
    pub(crate) username: Option<String>,
    pub(crate) password: Option<String>,
}

pub(crate) fn owned_slug(project_slug: &str, instance_name: &str, suffix: Option<&str>) -> String {
    let raw = match suffix {
        Some(suffix) => format!("{project_slug}-{instance_name}-{suffix}"),
        None => format!("{project_slug}-{instance_name}"),
    };
    if raw.len() <= 63 {
        return raw;
    }
    let digest = hex::encode(crate::firewall_list::sha1(raw.as_bytes()));
    let mut end = 54;
    while !raw.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}-{}", raw[..end].trim_end_matches('-'), &digest[..8])
}

async fn load_server_by_slug(
    tx: &mut AnyTransaction<'_>,
    slug: &str,
) -> laravel::Result<Option<Server>> {
    tx.query(
        "select s.id,s.node_id as node,s.driver,s.status,s.port,n.wireguard_ip as host,p.id as process,p.name as process_name
         from database_servers s join nodes n on n.id=s.node_id left join processes p on p.id=s.process_id where s.slug=?",
    )
    .bind(slug)
    .select_one_as::<Server>()
    .await
}

async fn load_server_by_id(
    tx: &mut AnyTransaction<'_>,
    id: i64,
) -> laravel::Result<Option<Server>> {
    tx.query(
        "select s.id,s.node_id as node,s.driver,s.status,s.port,n.wireguard_ip as host,p.id as process,p.name as process_name
         from database_servers s join nodes n on n.id=s.node_id left join processes p on p.id=s.process_id where s.id=?",
    )
    .bind(id)
    .select_one_as::<Server>()
    .await
}

async fn seal_instance_intent(
    tx: &mut AnyTransaction<'_>,
    server: &Server,
    connection: &Stored,
    repair: bool,
    instance_id: i64,
    redis: Option<(Option<i64>, &[&str], &[&str])>,
    request: Option<&Managed<'_>>,
) -> laravel::Result<Result<PreparedInstanceDatabase, Answer>> {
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
    let mut record = unsealed(connection)?;
    let password = record["password"]
        .as_str()
        .ok_or_else(|| std::io::Error::other("managed database credential missing"))?
        .to_owned();
    let username = record["username"].as_str().map(str::to_owned);
    let database = record["database"].as_str().map(str::to_owned);
    let test = record["test_database"].as_str();
    let count = record["test_processes"].as_i64();
    let locale = record["locale"].as_str();
    let mut salt = [0; 16];
    getrandom::fill(&mut salt)
        .map_err(|_| std::io::Error::other("database salt generation failed"))?;
    use base64::Engine as _;
    let mut databases: Vec<String> = if redis.is_some() {
        vec![]
    } else {
        database.clone().into_iter().collect()
    };
    databases.extend(pool(test, count));
    let (index, patterns, allow) = redis.unwrap_or((None, &[], &[]));
    let safe = json!({
        "repair": repair,
        "driver": server.driver,
        "username": username,
        "databases": databases,
        "test_prefix": test.filter(|_| server.driver == "mysql"),
        "locale": locale,
        "host": server.host,
        "port": server.port,
        "container": format!("orbit-process-{process}-{name}"),
        "index": index,
        "patterns": patterns,
        "allow": allow,
        "payload": {
            "password": password,
            "salt": base64::engine::general_purpose::STANDARD.encode(salt),
        }
    });
    let now = engine::now();
    let public = json!({
        "connection_id": connection.id,
        "server_id": server.id,
        "driver": server.driver,
    });
    let mut payload = json!({
        "commands": {
            "database-apply": {
                "name": KIND,
                "input": safe,
                "protected": ["payload"],
                "redactions": [password],
            }
        },
        "projection": {
            "created_connection": connection.id,
            "attach_instance": instance_id,
        },
        "admission": {
            "kind": KIND,
            "input": public,
        }
    });
    if let Some(request) = request {
        payload["request"] = serde_json::to_value(request)?;
        payload["record"] = record.take();
    }
    let sealed = laravel::crypt::encrypt_string(&payload.to_string())?;
    let intent_id = tx
        .query(
            "insert into database_execution_intents(target_type,target_id,node_id,payload,created_at,updated_at)
             values ('database_server',?,?,?,?,?) returning id",
        )
        .bind(server.id)
        .bind(server.node)
        .bind(sealed)
        .bind(&now)
        .bind(&now)
        .insert_returning_id()
        .await?
        .ok_or_else(|| std::io::Error::other("no database create intent id"))?;
    Ok(Ok(PreparedInstanceDatabase {
        intent_id,
        connection_id: connection.id,
        server_id: server.id,
        node_id: server.node,
        driver: server.driver.clone(),
        database,
        host: server.host.clone(),
        port: Some(server.port),
        username,
        password: Some(password),
    }))
}

/// Mirror `CreateServerDatabaseAction::prepareForInstance` inside the caller's writer transaction.
pub(crate) async fn prepare_for_instance(
    tx: &mut AnyTransaction<'_>,
    server_slug: &str,
    instance_id: i64,
) -> laravel::Result<Result<PreparedInstanceDatabase, Answer>> {
    let instance = tx
        .query("select p.slug as project,i.name from instances i join projects p on p.id=i.project_id where i.id=?")
        .bind(instance_id)
        .select_one_as::<Instance>()
        .await?
        .ok_or_else(|| crate::engine::fail("engine.instance_plan_mismatch"))?;
    let slug = owned_slug(&instance.project, &instance.name, None);
    let Some(server) = load_server_by_slug(tx, server_slug).await? else {
        return Ok(Err(reject(
            StatusCode::NOT_FOUND,
            "database.server_missing",
            &format!("Database server [{server_slug}] does not exist."),
        )));
    };
    if let Some(existing) = stored(tx, &slug).await? {
        let data: Value = serde_json::from_str(&existing.attributes)?;
        if data["owner_instance_id"].as_i64() != Some(instance_id)
            || data["database_server_id"].as_i64() != Some(server.id)
        {
            return Ok(Err(slug_conflict(&slug)));
        }
        if server.status != "active" {
            return Ok(Err(reject(
                StatusCode::CONFLICT,
                "database.server_inactive",
                &format!(
                    "Database server [{server_slug}] is not active. Run database:server:create again to finish it."
                ),
            )));
        }
        return seal_instance_intent(tx, &server, &existing, true, instance_id, None, None).await;
    }

    if server.status != "active" {
        return Ok(Err(reject(
            StatusCode::CONFLICT,
            "database.server_inactive",
            &format!(
                "Database server [{server_slug}] is not active. Run database:server:create again to finish it."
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
    if server.driver == "redis" {
        return Ok(Err(reject(
            StatusCode::UNPROCESSABLE_ENTITY,
            "database.driver_unsupported",
            &format!(
                "Database server [{server_slug}] is a Valkey server, which holds no Instance databases."
            ),
        )));
    }
    let input = Managed {
        slug: &slug,
        server: server_slug,
        instance_id: Some(instance_id),
        patterns: vec![],
        allow: vec![],
        database: None,
        locale: None,
        test_processes: None,
    };
    let DatabaseNames {
        database,
        test,
        count,
    } = match names(&input, &server, true) {
        Ok(names) => names,
        Err(answer) => return Ok(Err(answer)),
    };
    let (user, password, new) =
        credentials(tx, &input, &server, Some(&instance), database.as_deref()).await?;
    if let Some(answer) = names_guard(
        tx,
        &input,
        &server,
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
    let encrypted = laravel::crypt::encrypt_string(&password)?;
    let connection_id = tx
        .query(
            r#"insert into database_connections
                (slug,driver,node_id,database_server_id,owner_instance_id,host,port,"database",locale,test_processes,test_database,
                 username,password,created_at,updated_at)
               values (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?) returning id"#,
        )
        .bind(&slug)
        .bind(&server.driver)
        .bind(server.node)
        .bind(server.id)
        .bind(instance_id)
        .bind(server.host.as_deref())
        .bind(server.port)
        .bind(database.as_deref())
        .bind(Option::<&str>::None)
        .bind(count)
        .bind(test.as_deref())
        .bind(&user)
        .bind(encrypted)
        .bind(&now)
        .bind(&now)
        .insert_returning_id()
        .await?
        .ok_or_else(|| std::io::Error::other("no managed database connection id"))?;
    let privs = privileges(
        &input,
        &server.driver,
        database.as_deref().unwrap_or_default(),
        test.as_deref(),
    );
    tx.query(
        "insert into database_users (database_connection_id,username,privileges,created_by,created_at,updated_at)
         values (?,?,?,null,?,?)",
    )
    .bind(connection_id)
    .bind(user)
    .bind(privs)
    .bind(&now)
    .bind(&now)
    .statement()
    .await?;
    let connection = stored(tx, &slug)
        .await?
        .ok_or_else(|| std::io::Error::other("reserved database connection disappeared"))?;
    seal_instance_intent(
        tx,
        &server,
        &connection,
        false,
        instance_id,
        None,
        Some(&input),
    )
    .await
}

/// Mirror `CreateServerDatabaseAction::prepareValkeyForInstance` inside the caller's writer transaction.
pub(crate) async fn prepare_valkey_for_instance(
    tx: &mut AnyTransaction<'_>,
    instance_id: i64,
    source_connection_id: i64,
) -> laravel::Result<Result<PreparedInstanceDatabase, Answer>> {
    #[derive(laravel::db::FromRow)]
    struct SourceValkey {
        slug: String,
        database_server_id: Option<i64>,
        database: Option<String>,
        username: Option<String>,
    }
    let source = tx
        .query(r#"select slug,database_server_id,"database",username from database_connections where id=?"#)
        .bind(source_connection_id)
        .select_one_as::<SourceValkey>()
        .await?
        .ok_or_else(|| crate::engine::fail("engine.instance_plan_mismatch"))?;
    let server = match source.database_server_id {
        Some(server_id) => load_server_by_id(tx, server_id).await?,
        None => None,
    };
    let source_privileges = tx
        .query("select privileges from database_users where database_connection_id=? and username=? order by id limit 1")
        .bind(source_connection_id)
        .bind(source.username.as_deref().unwrap_or_default())
        .scalar::<String>()
        .await?;
    let (Some(server), Some(source_privileges)) =
        (server.filter(|s| s.driver == "redis"), source_privileges)
    else {
        return Ok(Err(reject(
            StatusCode::UNPROCESSABLE_ENTITY,
            "instance.database_clone_unsupported",
            &format!(
                "The default Instance's Valkey connection [{}] has no Orbit-made user on a Valkey server.",
                source.slug
            ),
        )));
    };
    let server_slug = tx
        .query("select slug from database_servers where id=?")
        .bind(server.id)
        .scalar::<String>()
        .await?
        .ok_or_else(|| crate::engine::fail("engine.instance_plan_mismatch"))?;
    if server.status != "active" {
        return Ok(Err(reject(
            StatusCode::CONFLICT,
            "database.server_inactive",
            &format!(
                "Database server [{server_slug}] is not active. Run database:server:create again to finish it."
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
    let instance = tx
        .query("select p.slug as project,i.name from instances i join projects p on p.id=i.project_id where i.id=?")
        .bind(instance_id)
        .select_one_as::<Instance>()
        .await?
        .ok_or_else(|| crate::engine::fail("engine.instance_plan_mismatch"))?;
    let slug = owned_slug(&instance.project, &instance.name, Some("valkey"));
    let pattern = format!("orbit_instance_{instance_id}_*");
    let allow_owned = match clone_valkey_allow(&source_privileges) {
        Ok(allow) => allow,
        Err(answer) => return Ok(Err(answer)),
    };
    let patterns_ref = [pattern.as_str()];
    let allow_ref: Vec<&str> = allow_owned.iter().map(String::as_str).collect();
    let db_index = source
        .database
        .as_deref()
        .map(|value| value.parse::<i64>().unwrap_or(0));

    if let Some(existing) = stored(tx, &slug).await? {
        let data: Value = serde_json::from_str(&existing.attributes)?;
        if data["owner_instance_id"].as_i64() != Some(instance_id)
            || data["database_server_id"].as_i64() != Some(server.id)
        {
            return Ok(Err(slug_conflict(&slug)));
        }
        return seal_instance_intent(
            tx,
            &server,
            &existing,
            true,
            instance_id,
            Some((db_index, &patterns_ref, &allow_ref)),
            None,
        )
        .await;
    }

    let input = Managed {
        slug: &slug,
        server: &server_slug,
        instance_id: None,
        patterns: patterns_ref.to_vec(),
        allow: allow_ref.clone(),
        database: db_index,
        locale: None,
        test_processes: None,
    };
    if let Some(answer) =
        names_guard(tx, &input, &server, Some(""), None, None, &slug, true).await?
    {
        return Ok(Err(answer));
    }
    let mut random = [0; 20];
    getrandom::fill(&mut random)
        .map_err(|_| std::io::Error::other("database credential generation failed"))?;
    let password = hex::encode(random);
    let encrypted = laravel::crypt::encrypt_string(&password)?;
    let now = engine::now();
    let connection_id = tx
        .query(
            r#"insert into database_connections
                (slug,driver,node_id,database_server_id,owner_instance_id,host,port,"database",username,password,created_at,updated_at)
               values (?,'redis',?,?,?,?,?,?,?,?,?,?) returning id"#,
        )
        .bind(&slug)
        .bind(server.node)
        .bind(server.id)
        .bind(instance_id)
        .bind(server.host.as_deref())
        .bind(server.port)
        .bind(source.database.as_deref())
        .bind(&slug)
        .bind(encrypted)
        .bind(&now)
        .bind(&now)
        .insert_returning_id()
        .await?
        .ok_or_else(|| std::io::Error::other("no managed valkey connection id"))?;
    let privs = privileges(&input, "redis", "", None);
    tx.query(
        "insert into database_users (database_connection_id,username,privileges,created_by,created_at,updated_at)
         values (?,?,?,null,?,?)",
    )
    .bind(connection_id)
    .bind(&slug)
    .bind(privs)
    .bind(&now)
    .bind(&now)
    .statement()
    .await?;
    let connection = stored(tx, &slug)
        .await?
        .ok_or_else(|| std::io::Error::other("reserved valkey connection disappeared"))?;
    seal_instance_intent(
        tx,
        &server,
        &connection,
        false,
        instance_id,
        Some((db_index, &patterns_ref, &allow_ref)),
        None,
    )
    .await
}

fn clone_valkey_allow(privileges: &str) -> Result<Vec<String>, Answer> {
    const PUBSUB: [&str; 6] = [
        "@pubsub",
        "publish",
        "spublish",
        "subscribe",
        "ssubscribe",
        "psubscribe",
    ];
    let mut raw = Vec::new();
    for token in privileges.split_whitespace() {
        if let Some(rule) = token.strip_prefix('+') {
            raw.push(rule);
        }
    }
    if raw.is_empty()
        || raw
            .iter()
            .any(|rule| PUBSUB.contains(&rule.to_ascii_lowercase().as_str()))
    {
        return Err(reject(
            StatusCode::UNPROCESSABLE_ENTITY,
            "instance.database_clone_unsupported",
            "The default Instance's Valkey user grants no commands or grants pub/sub; a clone's own user gets no channels.",
        ));
    }
    let mut deduped = Vec::new();
    for rule in raw {
        if rule.eq_ignore_ascii_case("flushdb") {
            continue;
        }
        if !deduped.iter().any(|existing: &String| existing == rule) {
            deduped.push(rule.to_owned());
        }
    }
    Ok(deduped)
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
