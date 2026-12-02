use std::net::SocketAddr;

use laravel::axum::{
    Extension,
    body::Bytes,
    extract::{ConnectInfo, Path},
    http::{HeaderMap, StatusCode},
    response::Response,
};
use laravel::routing::Routing;
use orbit_executor_core::action::Action;

use super::{
    create::{admission, executor_unavailable, finish, invalid, object, outside_scope, problem},
    destroy::{connection, connection_missing, valid_identifier},
};
use crate::{
    activity_http::{Answer, request_id},
    firewall_ingress::PhpIngress,
};

pub(super) fn register(routing: &mut Routing) {
    routing.api(|route| {
        route.post(
            "/v1/database-connections/{database_connection}/import",
            import,
        );
    });
}

async fn import(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(slug): Path<String>,
    Extension(ingress): Extension<PhpIngress>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let request = request_id(&headers);
    let result = async {
        let mut tx = match admission(peer, &ingress, &headers, "database.import", &request).await? {
            Ok(tx) => tx,
            Err(answer) => return Ok(answer),
        };
        let Some(target) = connection(&mut tx, &slug).await? else {
            return Ok(connection_missing());
        };
        let input = match object(&body, &["file"]) {
            Ok(input) => input,
            Err(message) => return Ok(invalid("body", message)),
        };
        let Some(file) = input.get("file").and_then(serde_json::Value::as_str)
            .filter(|file| !file.trim().is_empty() && file.chars().count() <= 1024) else {
            return Ok(invalid("file", "The file must be a non-empty string of at most 1024 characters."));
        };
        if !target.sql_driver() || target.server_status.as_deref() != Some("active")
            || !target.username.as_deref().is_some_and(valid_identifier)
            || !target.database.as_deref().is_some_and(valid_identifier)
            || !target.process_image.as_deref().is_some_and(valid_image)
            || !target.process_name.as_deref().is_some_and(valid_process_name) {
            return Ok(unsupported());
        }
        let ciphertext = tx.query("select password from database_connections where id=? and password is not null")
            .bind(target.id).scalar::<String>().await?;
        let Some(ciphertext) = ciphertext.filter(|value| !value.is_empty()) else {
            return Ok(unsupported());
        };
        // Propagate no decryption details or plaintext into an error, intent or log.
        match laravel::crypt::decrypt_string(&ciphertext) {
            Ok(password) if password.is_empty() => return Ok(unsupported()),
            Ok(_) => {}
            Err(_) => return Ok(problem(StatusCode::INTERNAL_SERVER_ERROR,
                "database.credentials_unavailable", "The Gateway could not decrypt the database credentials.")),
        }
        if !valid_path(file) {
            return Ok(problem(StatusCode::UNPROCESSABLE_ENTITY, "database.import_path_invalid",
                "The file must be an absolute path ending in .sql or .sql.gz, with only letters, digits, \".\", \"_\", \"-\" and \"/\", and no \".\" or \"..\" part."));
        }
        if !target.standalone_postgres() || !file.ends_with(".sql") {
            return Ok(outside_scope());
        }
        let Some(node) = target.node_id else {
            return Ok(unsupported());
        };
        drop(tx);
        // The landed Orbit snapshot restore is a different file and effect contract.
        Ok(executor_unavailable(node, &[Action::DockerContainerRead], "PostgreSQL import").await)
    }.await;
    finish("database.import", &request, result)
}

fn unsupported() -> Answer {
    problem(
        StatusCode::UNPROCESSABLE_ENTITY,
        "database.import_unsupported",
        "The connection is not a MySQL or PostgreSQL database on an active Database server.",
    )
}

fn valid_path(path: &str) -> bool {
    path.len() <= 1024
        && path.strip_prefix('/').is_some_and(|relative| {
            relative.split('/').all(|part| {
                !matches!(part, "" | "." | "..")
                    && part
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c))
            })
        })
        && (path.rsplit('/').next().is_some_and(|file| {
            file.strip_suffix(".sql")
                .or_else(|| file.strip_suffix(".sql.gz"))
                .is_some_and(|stem| !stem.is_empty())
        }))
}

fn valid_image(image: &str) -> bool {
    image
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphanumeric)
        && image
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._/:@-".contains(&c))
}

fn valid_process_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && !name.ends_with('-')
        && name
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_stock_dump_path_without_normalizing_it() {
        for good in [
            "/home/orbit/dump-04.sql",
            "/dir/backup.sql.gz",
            "/a/.backup.sql",
        ] {
            assert!(valid_path(good));
        }
        for bad in [
            "dump.sql",
            "/dump.sql\n",
            "/dir/../dump.sql",
            "/dir/./dump.sql",
            "/dir//dump.sql",
            "/.sql",
            "/bad path.sql",
            "/dump.SQL",
            "/a.sql.gz.tmp",
        ] {
            assert!(!valid_path(bad), "{bad}");
        }
    }

    #[test]
    fn validates_the_stock_container_name_and_image_inputs() {
        assert!(valid_image("registry.example.net/db/pg:17"));
        assert!(!valid_image("-postgres"));
        assert!(valid_process_name("database-pg"));
        assert!(!valid_process_name("database-pg-"));
    }
}
