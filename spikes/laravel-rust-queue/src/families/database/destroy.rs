use std::net::SocketAddr;

use laravel::axum::{
    Extension,
    extract::{ConnectInfo, Path},
    http::{HeaderMap, StatusCode},
    response::Response,
};
use laravel::{db::AnyTransaction, routing::Routing};
use orbit_executor_core::action::Action;
use serde_json::json;

use super::create::{
    admission, executor_unavailable, finish, outside_scope, problem, reserved_role,
    system_database, system_database_error,
};
use crate::{
    activity_http::{Answer, error, request_id},
    firewall_ingress::PhpIngress,
};

pub(super) fn register(routing: &mut Routing) {
    routing.api(|route| {
        route.delete("/v1/database-connections/{database_connection}", destroy);
    });
}

async fn destroy(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(slug): Path<String>,
    Extension(ingress): Extension<PhpIngress>,
    headers: HeaderMap,
) -> Response {
    let request = request_id(&headers);
    let result = async {
        let mut tx = match admission(peer, &ingress, &headers, "database.destroy", &request).await? {
            Ok(tx) => tx,
            Err(answer) => return Ok(answer),
        };
        let Some(target) = connection(&mut tx, &slug).await? else {
            return Ok(connection_missing());
        };
        if target.attached != 0 {
            return Ok(problem(StatusCode::CONFLICT, "database.connection_attached",
                &format!("Detach Database connection [{slug}] from every Instance before removing it.")));
        }
        if tx.query("select cache.scope_id from settings cache join settings enabled
             on cache.scope_type=enabled.scope_type and cache.scope_id=enabled.scope_id
             where cache.scope_type='gateway' and cache.scope_id=0 and cache.key='ai_router.cache_connection'
             and cache.is_secret=0 and cache.value=? and enabled.key='ai_router.enabled'
             and enabled.is_secret=0 and enabled.value='1'")
            .bind(&slug).scalar::<i64>().await?.is_some() {
            return Ok(problem(StatusCode::CONFLICT, "database_connection.required_by_ai_router",
                &format!("Database connection [{slug}] is used by the AI router collector. Tear down ai-router before removing it.")));
        }
        let Some(server) = target.server_id else {
            return Ok(outside_scope());
        };
        if target.database.as_deref() == Some("plausible_db")
            && tx.query("select nr.node_id from node_roles nr join settings pg on pg.scope_type='node' and pg.scope_id=nr.node_id
                join settings ch on ch.scope_type='node' and ch.scope_id=nr.node_id
                join database_servers s on s.id=? and pg.value=cast(s.process_id as text)
                where nr.role='analytics' and pg.key='analytics.postgres_process_id' and pg.is_secret=0
                and ch.key='analytics.clickhouse_process_id' and ch.is_secret=0
                and cast(cast(ch.value as integer) as text)=ch.value and cast(ch.value as integer)>0 limit 1")
                .bind(server).scalar::<i64>().await?.is_some() {
            return Ok(problem(StatusCode::CONFLICT, "database.required_by_analytics",
                "Move or remove the analytics role before destroying its database connection."));
        }
        if tx.query("select id from operations where target_type='database_server' and target_id=?
            and kind in ('database.create','database_user.create')
            and status not in ('succeeded','failed','cancelled','interrupted') limit 1")
            .bind(server).scalar::<i64>().await?.is_some() {
            return Ok(problem(StatusCode::CONFLICT, "database.server_in_use",
                "Database creation is unfinished on this server."));
        }
        if target.database.as_deref().is_some_and(system_database) {
            return Ok(system_database_error());
        }
        if !target.standalone_postgres() {
            return Ok(outside_scope());
        }
        let (Some(node), Some(owner)) = (target.node_id, target.username.filter(|name| valid_identifier(name) && !reserved_role(name))) else {
            return Ok(ownership_unproven());
        };
        let exclusively_recorded = tx.query("select c.id from database_connections c where c.id=?
            and exists (select 1 from database_users u where u.database_connection_id=c.id and u.username=?)
            and not exists (select 1 from database_users u where u.database_connection_id=c.id and u.username<>?)
            and not exists (select 1 from database_connections other where other.id<>c.id and other.database_server_id=c.database_server_id
                and (other.database=c.database or other.username=? or exists
                    (select 1 from database_users u where u.database_connection_id=other.id and u.username=?)))")
            .bind(target.id).bind(&owner).bind(&owner).bind(&owner).bind(&owner)
            .scalar::<i64>().await?.is_some();
        if !exclusively_recorded {
            return Ok(ownership_unproven());
        }
        // Recorded ownership is insufficient for a drop. The guarded executor must
        // prove live OID ownership and keep the fence through readback.
        drop(tx);
        Ok(executor_unavailable(node, &[Action::DockerContainerRead, Action::PostgresDatabaseEnsure,
            Action::PostgresRoleEnsure], "PostgreSQL destroy").await)
    }.await;
    finish("database.destroy", &request, result)
}

pub(super) fn connection_missing() -> Answer {
    error(
        StatusCode::NOT_FOUND,
        "http.404",
        "Resource not found.",
        json!([]),
    )
}

fn ownership_unproven() -> Answer {
    problem(
        StatusCode::CONFLICT,
        "database.ownership_unproven",
        "The Database connection has no exclusive recorded owner.",
    )
}

pub(super) fn valid_identifier(name: &str) -> bool {
    (1..=64).contains(&name.len()) && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

#[derive(laravel::db::FromRow)]
pub(super) struct Connection {
    pub id: i64,
    pub server_id: Option<i64>,
    pub node_id: Option<i64>,
    pub database: Option<String>,
    pub username: Option<String>,
    pub server_status: Option<String>,
    pub process_runtime: Option<String>,
    pub process_image: Option<String>,
    pub process_name: Option<String>,
    pub has_password: i64,
    owner_instance_id: Option<i64>,
    test_database: Option<String>,
    test_processes: Option<i64>,
    driver: String,
    server_driver: Option<String>,
    attached: i64,
}

impl Connection {
    pub fn sql_driver(&self) -> bool {
        matches!(self.driver.as_str(), "mysql" | "pgsql")
    }

    pub fn standalone_postgres(&self) -> bool {
        self.driver == "pgsql"
            && self.server_driver.as_deref() == Some("pgsql")
            && self.server_status.as_deref() == Some("active")
            && self.process_runtime.as_deref() == Some("docker")
            && self.owner_instance_id.is_none()
            && self.test_database.is_none()
            && self.test_processes.is_none()
            && self.attached == 0
            && self.database.as_deref().is_some_and(valid_identifier)
    }
}

pub(super) async fn connection(
    tx: &mut AnyTransaction<'_>,
    slug: &str,
) -> laravel::Result<Option<Connection>> {
    tx.query("select c.id,c.driver,c.database,c.username,c.owner_instance_id,c.test_database,c.test_processes,
        s.id as server_id,s.node_id,s.driver as server_driver,s.status as server_status,
        p.runtime as process_runtime,p.name as process_name,
        case when json_valid(p.runtime_config) then json_extract(p.runtime_config,'$.image') end as process_image,
        case when c.password is not null and length(c.password)>0 then 1 else 0 end as has_password,
        exists (select 1 from database_connection_targets t where t.database_connection_id=c.id) as attached
        from database_connections c left join database_servers s on s.id=c.database_server_id
        left join processes p on p.id=s.process_id where c.slug=?")
        .bind(slug).select_one_as().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_names_outside_catalog_identifier_scope() {
        assert!(valid_identifier("owner_42"));
        for bad in ["", "owner-42", "quoted\"owner", "owner.name"] {
            assert!(!valid_identifier(bad));
        }
    }
}
