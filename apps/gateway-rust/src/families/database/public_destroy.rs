use std::net::SocketAddr;

use laravel::{
    axum::{
        Extension,
        body::Bytes,
        extract::{ConnectInfo, Path},
        http::{HeaderMap, StatusCode, Uri},
        response::Response,
    },
    db::AnyTransaction,
};
use serde_json::{Map, Value, json};

use super::{
    create::{problem, reserved_role, system_database, system_database_error, valid_slug},
    destroy::{self, Connection, KIND},
    destroy_statements, notices,
    server_create::{accepted, reject},
    user_public::{fingerprint_for, replay_kind},
};
use crate::{
    activity_http::{self, Answer, gateway_db},
    credential_admission::{self, Operation, Replay, Request},
    engine, firewall,
    firewall_ingress::PhpIngress,
    firewall_notices, firewall_swamp,
    public_http::{CommandAudit, PublicInput},
};

const COMMAND: &str = "database:destroy";

pub(super) async fn dispatch(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(slug): Path<String>,
    ingress: Option<Extension<PhpIngress>>,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(ingress) = ingress {
        return destroy::destroy(ConnectInfo(peer), Path(slug), ingress, headers).await;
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
                    &laravel::axum::http::Method::DELETE,
                    &uri,
                    answer,
                )
                .await;
            }
        };
        let audit = match CommandAudit::start_for(
            COMMAND,
            &id,
            peer,
            &laravel::axum::http::Method::DELETE,
            &uri,
            &input.fields,
        )
        .await
        {
            Ok(audit) => audit,
            Err(error) => return activity_http::gateway_response(COMMAND, &id, Err(error)),
        };
        let (status, data, _) = prepare(peer, &headers, &input.bytes, slug, &id)
            .await
            .unwrap_or_else(|_| unavailable());
        if audit.finish(None, status.as_u16(), &data).await.is_err() {
            tracing::error!("Database removal Activity completion failed");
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
    slug: String,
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
        Ok(replay) => replay.map(|mut key| {
            key.fingerprint = fingerprint_for("database_connection", slug.as_str(), body, None);
            key
        }),
        Err(answer) => return Ok(answer),
    };
    Ok(credential_admission::send(&Request {
        request_id: id.to_owned(),
        caller: caller.id,
        replay,
        operation: Operation::DatabaseDestroy { slug },
    })
    .await
    .unwrap_or_else(unavailable))
}

pub(crate) async fn commit(
    id: &str,
    caller: i64,
    replay: Option<Replay>,
    slug: &str,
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
    let Some(target) = destroy::connection(&mut tx, slug).await? else {
        return Ok(destroy::connection_missing());
    };
    if let Some(answer) = dependency_guard(&mut tx, slug, &target).await? {
        return Ok(answer);
    }
    let Some(server) = target.server_id else {
        let row = tx
            .query(
                r#"select json_object('id',id,'slug',slug,'driver',driver,'node_id',node_id,
            'host',host,'port',port,'database',"database",'path',path,'username',username,
            'has_password',json(iif(password is null,'false','true')),'server',null,
            'owner_instance_id',owner_instance_id,'test_database',test_database,
            'lan_host',null,'locale',locale,'test_processes',test_processes)
            from database_connections where id=?"#,
            )
            .bind(target.id)
            .scalar::<String>()
            .await?
            .ok_or_else(|| {
                std::io::Error::other("database connection disappeared during removal")
            })?;
        let data = serde_json::from_str::<Value>(&row)?;
        notices::connection(&mut tx, "database.deleted", target.id).await?;
        tx.query("delete from database_connections where id=?")
            .bind(target.id)
            .statement()
            .await?;
        tx.commit().await?;
        return Ok((
            StatusCode::OK,
            json!({"data":data,"meta":{"request_id":id}}),
            None,
        ));
    };
    let plan = match managed_plan(&mut tx, &target, server).await? {
        Ok(plan) => plan,
        Err(answer) => return Ok(answer),
    };
    let operation = native_operation(&mut tx, id, replay.as_ref(), server, plan).await?;
    let data = firewall::operation_data(&mut tx, operation, false).await?;
    tx.commit().await?;
    Ok(accepted(data, id))
}

struct Plan {
    node: i64,
    public: Value,
}

#[derive(laravel::db::FromRow)]
struct Host {
    node: i64,
    driver: String,
    port: i64,
    address: Option<String>,
    process: Option<i64>,
    name: Option<String>,
    default_open: i64,
}

async fn managed_plan(
    tx: &mut AnyTransaction<'_>,
    target: &Connection,
    server: i64,
) -> laravel::Result<Result<Plan, Answer>> {
    if tx.query("select id from operations where kind in ('database.create','database.destroy','database.import')
        and lock_key=? and json_extract(state,'$.engine.owner')='rust'
        and (status in ('queued','running','waiting') or json_extract(state,'$.engine.hold_resource')=1)")
        .bind(format!("database_server:{server}")).scalar::<i64>().await?.is_some()
    {
        return Ok(Err(reject(StatusCode::CONFLICT, "operation.target_busy", "Another Operation owns this target.")));
    }
    if tx.query("select id from operations where kind='database.create' and target_type='database_server' and target_id=?
        and status='failed' and error_code='database.name_conflict' and json_extract(state,'$.engine.owner')='rust'
        and json_extract(input,'$.connection_id')=?")
        .bind(server).bind(target.id).scalar::<i64>().await?.is_some()
    {
        return Ok(Err(reject(StatusCode::CONFLICT, "database.ownership_unproven", "The Database connection has no exclusive recorded owner.")));
    }
    let host = tx
        .query(
            "select s.node_id as node,s.driver,s.port,n.wireguard_ip as address,
        p.id as process,p.name,s.default_open from database_servers s join nodes n on n.id=s.node_id
        left join processes p on p.id=s.process_id where s.id=?",
        )
        .bind(server)
        .select_one_as::<Host>()
        .await?
        .ok_or_else(|| std::io::Error::other("database server disappeared during removal"))?;
    let mut ssh = json!({});
    if let Err(answer) = firewall_swamp::plan(tx, false, host.node, &mut ssh).await? {
        return Ok(Err(answer));
    }
    let databases = match database_names(target, &host.driver) {
        Ok(names) => names,
        Err(answer) => return Ok(Err(answer)),
    };
    let mut users = tx.query("select username from database_connections where id=? and username is not null
        union select username from database_users where database_connection_id=?
        except select username from database_connections where database_server_id=? and id<>? and username is not null
        except select u.username from database_users u join database_connections c on c.id=u.database_connection_id
            where c.database_server_id=? and c.id<>?")
        .bind(target.id).bind(target.id).bind(server).bind(target.id).bind(server).bind(target.id)
        .select_as::<(String,)>().await?;
    users.retain(|(user,)| !user.is_empty() && user != "default" && !reserved(&host.driver, user));
    let users: Vec<String> = users.into_iter().map(|(user,)| user).collect();
    let Some(statements) = destroy_statements::render(&host.driver, &databases, &users) else {
        return Ok(Err(reject(
            StatusCode::UNPROCESSABLE_ENTITY,
            "database.server_admin_invalid",
            "A database or user name is not a plain identifier.",
        )));
    };
    let container = host
        .process
        .zip(host.name)
        .filter(|(_, name)| valid_slug(name))
        .map(|(process, name)| format!("orbit-process-{process}-{name}"));
    let owners: Map<String, Value> = databases
        .iter()
        .map(|name| {
            (
                name.clone(),
                json!(target.username.as_deref().unwrap_or_default()),
            )
        })
        .collect();
    Ok(Ok(Plan {
        node: host.node,
        public: json!({"connection_ids":[target.id],"driver":host.driver,
        "container":container,"host":host.address,"port":host.port,"default_open":host.default_open != 0,
        "databases":databases,"users":users,"owners":owners,"statements":statements}),
    }))
}

fn database_names(target: &Connection, driver: &str) -> Result<Vec<String>, Answer> {
    if driver == "redis" {
        return Ok(Vec::new());
    }
    let mut names: Vec<_> = target.database.iter().cloned().collect();
    if let Some(prefix) = &target.test_database {
        let lower = prefix.to_ascii_lowercase();
        if lower.starts_with("template")
            || [
                "mysql",
                "sys",
                "performance_schema",
                "information_schema",
                "postgres",
                "template",
            ]
            .iter()
            .any(|system| system.starts_with(&lower))
        {
            return Err(system_database_error());
        }
        if !names.contains(prefix) {
            names.push(prefix.clone());
        }
        if let Some(count) = target.test_processes {
            if !(1..=32).contains(&count) {
                return Err(reject(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "validation.failed",
                    "Test processes must be an integer from 1 through 32.",
                ));
            }
            names.extend((1..=count).map(|token| format!("{prefix}_test_{token}")));
        }
    }
    if names.iter().any(|name| system_database(name)) {
        return Err(system_database_error());
    }
    Ok(names)
}

pub(super) fn reserved(driver: &str, user: &str) -> bool {
    match driver {
        "pgsql" => reserved_role(user),
        "mysql" => matches!(
            user.to_ascii_lowercase().as_str(),
            "root" | "mysql" | "sys" | "public" | "mariadb"
        ),
        _ => false,
    }
}

async fn native_operation(
    tx: &mut AnyTransaction<'_>,
    id: &str,
    replay: Option<&Replay>,
    server: i64,
    Plan { node, mut public }: Plan,
) -> laravel::Result<i64> {
    let now = engine::now();
    let payload = json!({"commands":[],"projection":{"delete_connections":public["connection_ids"]},
        "admission":{"kind":KIND,"input":public}});
    let sealed = laravel::crypt::encrypt_string(&payload.to_string())?;
    let intent = tx.query("insert into database_execution_intents(target_type,target_id,node_id,payload,created_at,updated_at)
        values ('database_server',?,?,?,?,?) returning id").bind(server).bind(node).bind(sealed)
        .bind(&now).bind(&now).insert_returning_id().await?.ok_or_else(|| std::io::Error::other("no database removal intent id"))?;
    public["intent_id"] = json!(intent);
    let operation = tx
        .query(
            "insert into operations
        (operation_version,kind,target_type,target_id,node_id,input,state,status,sequence,attempts,
         triggered_by,request_id,idempotency_key,idempotency_fingerprint,created_at,updated_at)
        values (1,?,'database_server',?,?,?,'[]','queued',1,0,'operator',?,?,?,?,?) returning id",
        )
        .bind(KIND)
        .bind(server)
        .bind(node)
        .bind(public.to_string())
        .bind(id)
        .bind(replay.map(|value| value.key.as_str()))
        .bind(replay.map(|value| value.fingerprint.as_str()))
        .bind(&now)
        .bind(&now)
        .insert_returning_id()
        .await?
        .ok_or_else(|| std::io::Error::other("no database removal Operation"))?;
    firewall_swamp::start(tx, operation, node, Some("operation-database-destroy")).await?;
    firewall_notices::operation(tx, operation, true, true).await?;
    Ok(operation)
}

pub(super) async fn dependency_guard(
    tx: &mut AnyTransaction<'_>,
    slug: &str,
    target: &Connection,
) -> laravel::Result<Option<Answer>> {
    if target.attached != 0 {
        return Ok(Some(problem(
            StatusCode::CONFLICT,
            "database.connection_attached",
            &format!("Detach Database connection [{slug}] from every Instance before removing it."),
        )));
    }
    if tx.query("select cache.scope_id from settings cache join settings enabled
             on cache.scope_type=enabled.scope_type and cache.scope_id=enabled.scope_id
             where cache.scope_type='gateway' and cache.scope_id=0 and cache.key='ai_router.cache_connection'
             and cache.is_secret=0 and cache.value=? and enabled.key='ai_router.enabled'
             and enabled.is_secret=0 and enabled.value='1'")
            .bind(slug).scalar::<i64>().await?.is_some() {
            return Ok(Some(problem(StatusCode::CONFLICT, "database_connection.required_by_ai_router",
                &format!("Database connection [{slug}] is used by the AI router collector. Tear down ai-router before removing it."))));
        }
    let Some(server) = target.server_id else {
        return Ok(None);
    };
    if target.database.as_deref() == Some("plausible_db")
            && tx.query("select nr.node_id from node_roles nr join settings pg on pg.scope_type='node' and pg.scope_id=nr.node_id
                join settings ch on ch.scope_type='node' and ch.scope_id=nr.node_id
                join database_servers s on s.id=? and pg.value=cast(s.process_id as text)
                where nr.role='analytics' and pg.key='analytics.postgres_process_id' and pg.is_secret=0
                and ch.key='analytics.clickhouse_process_id' and ch.is_secret=0
                and cast(cast(ch.value as integer) as text)=ch.value and cast(ch.value as integer)>0 limit 1")
                .bind(server).scalar::<i64>().await?.is_some() {
            return Ok(Some(problem(StatusCode::CONFLICT, "database.required_by_analytics",
                "Move or remove the analytics role before destroying its database connection.")));
        }
    if tx
        .query(
            "select id from operations where target_type='database_server' and target_id=?
            and kind in ('database.create','database_user.create')
            and status not in ('succeeded','failed','cancelled','interrupted') limit 1",
        )
        .bind(server)
        .scalar::<i64>()
        .await?
        .is_some()
    {
        return Ok(Some(problem(
            StatusCode::CONFLICT,
            "database.server_in_use",
            "Database creation is unfinished on this server.",
        )));
    }
    Ok(None)
}
