//! Read a removal's PostgreSQL replication slots before any teardown effect.

use std::{path::PathBuf, time::Duration};

use laravel::axum::http::StatusCode;
use serde_json::{Value, json};

use crate::{
    activity_http::{Answer, error, gateway_db},
    families::node_tool::control_ssh::{Endpoint, HostKey, SshIdentity},
};

#[derive(laravel::db::FromRow)]
struct Server {
    slug: String,
    password: String,
    container: String,
    host: String,
    user: String,
    ssh_host_key_type: String,
    ssh_host_key: String,
    ssh_host_fingerprint: String,
}

/// Run only on the credential worker. Call before Schedule or Route effects and
/// before opening the write transaction that will admit the removal.
pub(crate) async fn preflight(plans: &[Value]) -> laravel::Result<Option<Answer>> {
    let mut slots = Vec::new();
    for plan in plans {
        let intent = &plan["intent"];
        if intent["driver"] != "pgsql" {
            continue;
        }
        let names = intent["databases"]
            .as_array()
            .ok_or_else(|| laravel::abort_with(422, "database.server_admin_invalid"))?;
        if names.is_empty() {
            continue;
        }
        let Some(statement) = statement(names) else {
            return Ok(Some(error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "database.server_admin_invalid",
                "A database or user name is not a plain identifier.",
                json!([]),
            )));
        };
        let id = plan["server_id"]
            .as_i64()
            .ok_or_else(|| laravel::abort_with(409, "database.removal_conflict"))?;
        let server = gateway_db()?
            .query(
                "select s.slug,s.root_password as password,'orbit-process-'||p.id||'-'||p.name as container,
                        n.wireguard_ip as host,n.user,n.ssh_host_key_type,n.ssh_host_key,n.ssh_host_fingerprint
                 from database_servers s join nodes n on n.id=s.node_id join processes p on p.id=s.process_id
                 where s.id=? and s.node_id=? and s.driver='pgsql' and s.root_password is not null
                   and n.wireguard_ip is not null and n.ssh_host_key_type is not null
                   and n.ssh_host_key is not null and n.ssh_host_fingerprint is not null",
            )
            .bind(id).bind(plan["node_id"].as_i64()).select_one_as::<Server>().await?;
        let Some(server) = server else {
            return Ok(Some(unreadable(id, None)));
        };
        let Some(output) = read(&server, intent, &statement).await else {
            return Ok(Some(unreadable(id, Some(&server.slug))));
        };
        let Some(found) = parse(&output, names, id, &server.slug) else {
            return Ok(Some(unreadable(id, Some(&server.slug))));
        };
        slots.extend(found);
    }
    Ok(slots.first().map(|first| {
        let database = first["database"].as_str().unwrap_or_default();
        let server = first["server"].as_str().unwrap_or_default();
        let slot = first["slot"].as_str().unwrap_or_default();
        error(
            StatusCode::CONFLICT,
            "instance.database_replication_slot",
            &format!("Database [{database}] on Database server [{server}] has replication slot [{slot}]. Drop the slot by hand first; Orbit never drops a replication slot."),
            json!({"slots":slots}),
        )
    }))
}

async fn read(server: &Server, intent: &Value, statement: &str) -> Option<Vec<u8>> {
    if !server.container.starts_with("orbit-process-")
        || !server
            .container
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
        || intent["container"] != server.container
        || intent["host"] != server.host
    {
        return None;
    }
    let home = PathBuf::from(std::env::var_os("ORBIT_HOME")?);
    let path = home.join("ssh/id_ed25519");
    let identity = SshIdentity::configured(&path).ok()?;
    server.host.parse::<std::net::IpAddr>().ok()?;
    let endpoint = Endpoint::new(&server.host, 22, &server.user).ok()?;
    let key = HostKey::approved(
        &format!("{} {}", server.ssh_host_key_type, server.ssh_host_key),
        &server.ssh_host_fingerprint,
    )
    .ok()?;
    let password = laravel::crypt::decrypt_string(&server.password).ok()?;
    if password.is_empty() || password.contains(['\n', '\r', '\0']) {
        return None;
    }
    let command = format!(
        "timeout 4 sudo -n docker exec -i {} sh -c 'IFS= read -r PGPASSWORD && export PGPASSWORD && exec psql --no-psqlrc --host=127.0.0.1 --username=postgres --dbname=postgres --no-align --tuples-only --quiet --set=ON_ERROR_STOP=1'",
        server.container
    );
    let stdin = format!("{password}\n{statement}");
    let budget = Duration::from_secs(5);
    identity
        .read(
            &endpoint,
            &key,
            &command,
            stdin.as_bytes(),
            65_536,
            tokio::time::Instant::now() + budget,
            budget,
        )
        .await
        .ok()
}

fn statement(names: &[Value]) -> Option<String> {
    let quoted = names
        .iter()
        .map(|name| {
            let name = name.as_str()?;
            (name.len() <= 64
                && !name.is_empty()
                && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_'))
            .then(|| format!("'{name}'"))
        })
        .collect::<Option<Vec<_>>>()?
        .join(",");
    Some(format!(
        "SELECT 'orbit.slots';\nSELECT slot_name::text || '|' || database::text || '|' || slot_type::text || '|' || active::text FROM pg_replication_slots WHERE database IN ({quoted}) ORDER BY database, slot_name;\n"
    ))
}

fn parse(output: &[u8], names: &[Value], id: i64, slug: &str) -> Option<Vec<Value>> {
    let mut lines = std::str::from_utf8(output).ok()?.trim().lines();
    if lines.next()? != "orbit.slots" {
        return None;
    }
    lines
        .map(|line| {
            let fields: Vec<_> = line.split('|').collect();
            let [
                slot,
                database,
                kind @ ("logical" | "physical"),
                active @ ("true" | "false"),
            ] = fields.as_slice()
            else {
                return None;
            };
            if slot.is_empty() || !names.iter().any(|name| name == *database) {
                return None;
            }
            Some(
                json!({"server_id":id,"server":slug,"database":database,"slot":slot,
            "type":kind,"active":*active == "true"}),
            )
        })
        .collect()
}

fn unreadable(id: i64, slug: Option<&str>) -> Answer {
    let id_label = format!("#{id}");
    let server = slug.unwrap_or(&id_label);
    error(
        StatusCode::SERVICE_UNAVAILABLE,
        "instance.database_slots_unreadable",
        &format!(
            "Orbit could not read the replication slots on Database server [{server}], so it does not close or drop its databases. Try again when the server answers."
        ),
        json!({"server_id":id}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_complete_scoped_read_can_authorize_teardown() {
        let names = [json!("copy_main"), json!("copy_test")];
        assert!(
            statement(&names)
                .unwrap()
                .contains("IN ('copy_main','copy_test')")
        );
        assert!(statement(&[json!("copy'")]).is_none());
        assert_eq!(parse(b"orbit.slots\n", &names, 4, "store"), Some(vec![]));
        assert_eq!(
            parse(
                b"orbit.slots\nstream|copy_test|logical|true\n",
                &names,
                4,
                "store"
            ),
            Some(vec![
                json!({"server_id":4,"server":"store","database":"copy_test","slot":"stream","type":"logical","active":true})
            ])
        );
        for invalid in [
            b"".as_slice(),
            b"orbit.slots\nstream|foreign|logical|true\n",
            b"orbit.slots\nstream|copy_test|logical",
            b"error",
        ] {
            assert!(parse(invalid, &names, 4, "store").is_none());
        }
    }
}
