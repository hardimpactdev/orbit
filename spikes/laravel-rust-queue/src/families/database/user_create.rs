use std::net::SocketAddr;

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
use serde::Deserialize;

use super::server_create::{blocked, invalid, missing, outside_scope, parse, reject, replay};
use crate::{
    activity_http::{self, Answer, gateway_db},
    firewall_ingress::PhpIngress,
};

const KIND: &str = "database_user.create";

pub(super) fn register(routing: &mut Routing) {
    routing.api(|route| {
        route.post("/v1/database-connections/{database_connection}/users", admit);
    });
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    username: String,
    password: String,
    #[serde(default)]
    read_only: bool,
    #[serde(default)]
    replication: bool,
}

impl Input {
    fn validate(self) -> Result<Self, Answer> {
        let mut username = self.username.bytes();
        if self.username.len() > 32
            || !username
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == b'_')
            || !username.all(|c| c.is_ascii_alphanumeric() || c == b'_')
        {
            return Err(invalid("username", "The username format is invalid."));
        }
        if self.password.trim().is_empty()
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
    connection_driver: String,
    database_name: Option<String>,
    server_id: Option<i64>,
    server_slug: Option<String>,
    driver: Option<String>,
    node_id: Option<i64>,
    process_id: Option<i64>,
    status: Option<String>,
}

async fn admit(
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
        let mut tx = gateway_db()?.begin().await?;
        let Some(target) = tx.query(r#"select c.driver as connection_driver, c."database" as database_name,
            s.id as server_id, s.slug as server_slug, s.driver, s.node_id, s.process_id, s.status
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
        tx.commit().await?;
        Ok(blocked(node, &["docker.container.read", "postgres.role.read", "postgres.schema_acl.read",
            "postgres.role.ensure", "postgres.grant.ensure", "postgres.schema_acl.ensure",
            "postgres.relation_acl.ensure", "postgres.default_acl.ensure", "postgres.login.read"],
            "sealed credential assignment and exact PostgreSQL run, role, ACL and login attestations").await)
    }.await)
}

fn reserved(driver: &str, username: &str) -> bool {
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
