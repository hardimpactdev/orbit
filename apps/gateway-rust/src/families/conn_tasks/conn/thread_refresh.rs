//! Best-effort Conn thread index refresh on the key-holding worker before sleep.
use std::time::Duration;

use futures_util::future::join_all;
use laravel::{crypt::Encrypter, time::Timestamp};
use serde::Deserialize;
use serde_json::Value;

use crate::activity_http::gateway_db;

const LIMIT: Duration = Duration::from_secs(3);

/// Call before publishing the hibernate order, outside an Instance write transaction.
/// An unavailable server, invalid reply, or missed deadline never fails sleep.
pub(crate) async fn before_sleep(instance: i64) {
    match tokio::time::timeout(LIMIT, refresh(instance)).await {
        Ok(Ok(())) => {}
        Ok(Err(_)) => tracing::warn!(instance, "Conn pre-sleep thread refresh failed"),
        Err(_) => tracing::warn!(
            instance,
            "Conn pre-sleep thread refresh reached its deadline"
        ),
    }
}

#[derive(laravel::db::FromRow)]
struct Server {
    id: i64,
    url: String,
    admin_session: String,
    expired: bool,
}

#[derive(Deserialize)]
struct Shell {
    threads: Vec<Thread>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Thread {
    id: String,
    title: String,
    status: Option<String>,
    pending_runtime_request: Option<Value>,
    latest_user_authored_message_at: Option<String>,
    latest_user_message_at: Option<String>,
    latest_run_completed_at: Option<String>,
}

struct IndexedThread {
    id: String,
    title: String,
    status: Option<String>,
    needs_input: bool,
    last_message: Option<String>,
    last_run: Option<String>,
}

impl TryFrom<Thread> for IndexedThread {
    type Error = ();

    fn try_from(thread: Thread) -> Result<Self, Self::Error> {
        let pending = thread.pending_runtime_request;
        if pending
            .as_ref()
            .is_some_and(|value| !value.is_object() && !value.is_array())
        {
            return Err(());
        }
        let time = |value: Option<String>| -> Result<Option<String>, ()> {
            value
                .map(|time| {
                    time.parse::<Timestamp>()
                        .map(|time| time.strftime("%Y-%m-%d %H:%M:%S").to_string())
                        .map_err(|_| ())
                })
                .transpose()
        };
        Ok(Self {
            id: thread.id,
            title: thread.title.chars().take(255).collect(),
            status: thread.status,
            needs_input: pending.is_some_and(|value| value["blocking"] != false),
            last_message: time(
                thread
                    .latest_user_authored_message_at
                    .or(thread.latest_user_message_at),
            )?,
            last_run: time(thread.latest_run_completed_at)?,
        })
    }
}

async fn conn_enabled() -> laravel::Result<bool> {
    Ok(gateway_db()?
        .query("select value from settings where scope_type = 'gateway' and scope_id = 0 and key = 'extension.conn.enabled' and is_secret = 0")
        .scalar::<String>().await?.as_deref() == Some("1"))
}

async fn refresh(instance: i64) -> laravel::Result<()> {
    if !std::env::var("ORBIT_CONN_THREAD_INDEX_POLL").is_ok_and(|value| {
        !matches!(
            value.to_ascii_lowercase().as_str(),
            "" | "0" | "false" | "(false)" | "null" | "(null)" | "empty" | "(empty)"
        )
    }) || !conn_enabled().await?
    {
        return Ok(());
    }

    let read_at = crate::engine::now();
    let servers = gateway_db()?
        .query(
            "select e.id, e.url, e.admin_session,
            coalesce(julianday(e.admin_session_expires_at) <= julianday(?), 1) as expired
            from conn_environments e join instance_runtimes r on r.instance_id = e.instance_id
            where e.instance_id = ? and r.power_state = 'running' order by e.id",
        )
        .bind(&read_at)
        .bind(instance)
        .select_as::<Server>()
        .await?;
    if servers.is_empty() {
        return Ok(());
    }
    let encrypter = Encrypter::from_config(&laravel::config::config().app)?;
    join_all(servers.into_iter().map(|server| {
        let encrypter = &encrypter;
        let read_at = &read_at;
        async move {
            let result = read_server(encrypter, &server).await;
            if store(instance, server.id, read_at, result).await.is_err() {
                tracing::warn!(
                    instance,
                    environment = server.id,
                    "Conn pre-sleep thread index write failed"
                );
            }
        }
    }))
    .await;
    Ok(())
}

async fn read_server(
    encrypter: &Encrypter,
    server: &Server,
) -> Result<Vec<IndexedThread>, &'static str> {
    if server.expired {
        return Err("conn.session_expired");
    }
    let admin = encrypter
        .decrypt_string(&server.admin_session)
        .map_err(|_| "conn.index_write_failed")?;
    let conn =
        super::http::Conn::from_registration(&server.url, &admin).ok_or("conn.response_invalid")?;
    let shell: Shell = conn.shell().await?;
    shell
        .threads
        .into_iter()
        .map(IndexedThread::try_from)
        .collect::<Result<_, _>>()
        .map_err(|_| "conn.response_invalid")
}

async fn store(
    instance: i64,
    server: i64,
    at: &str,
    threads: Result<Vec<IndexedThread>, &'static str>,
) -> laravel::Result<()> {
    let mut tx = gateway_db()?.begin().await?;
    crate::engine::claim(&mut tx, 0).await?;
    let current = tx
        .query(
            "select id from conn_environments where id = ? and instance_id = ?
            and (threads_applied_at is null or threads_applied_at <= ?)",
        )
        .bind(server)
        .bind(instance)
        .bind(at)
        .scalar::<i64>()
        .await?;
    let error = match threads {
        Ok(threads) if current.is_some() => {
            for thread in threads {
                tx.query("insert into conn_threads (conn_environment_id, thread_id, instance_id, title, state, needs_input,
                    last_user_message_at, last_run_completed_at, seen_at, created_at, updated_at)
                    values (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) on conflict (conn_environment_id, thread_id) do update set
                    instance_id = excluded.instance_id, title = excluded.title, state = excluded.state,
                    needs_input = excluded.needs_input, last_user_message_at = excluded.last_user_message_at,
                    last_run_completed_at = excluded.last_run_completed_at, seen_at = excluded.seen_at, updated_at = excluded.updated_at")
                    .bind(server).bind(thread.id).bind(instance).bind(thread.title).bind(thread.status).bind(thread.needs_input)
                    .bind(thread.last_message).bind(thread.last_run).bind(at).bind(at).bind(at).statement().await?;
            }
            tx.query("delete from conn_threads where conn_environment_id = ? and seen_at < ?")
                .bind(server)
                .bind(at)
                .statement()
                .await?;
            tx.query(
                "update conn_environments set threads_applied_at = ?, updated_at = ? where id = ?",
            )
            .bind(at)
            .bind(at)
            .bind(server)
            .statement()
            .await?;
            None
        }
        Ok(_) => return Ok(()),
        Err(code) => Some(code),
    };
    tx.query(
        "update conn_environments set threads_read_at = ?, threads_read_error = ?, updated_at = ?
        where id = ? and instance_id = ? and (threads_read_at is null or threads_read_at <= ?)",
    )
    .bind(at)
    .bind(error)
    .bind(at)
    .bind(server)
    .bind(instance)
    .bind(at)
    .statement()
    .await?;
    tx.commit().await
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[tokio::test]
    async fn refresh_preserves_newer_threads_and_keeps_rows_after_failure() -> laravel::Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let url = format!("sqlite://{}", file.path().display());
        let application = laravel::Application::configure()
            .replace_env(laravel::config::Env::default())
            .with_config(move |config, _| {
                config.database.add_connection(
                    "gateway",
                    laravel::config::database::ConnectionConfig::new(url),
                );
            })
            .create();
        application.scope(async || {
            let db = gateway_db()?;
            for statement in [
                "create table operations (id integer primary key, updated_at text)",
                "create table conn_environments (id integer primary key, instance_id integer, threads_applied_at text,
                    threads_read_at text, threads_read_error text, updated_at text)",
                "create table conn_threads (conn_environment_id integer, thread_id text, instance_id integer,
                    title text, state text, needs_input integer, last_user_message_at text, last_run_completed_at text,
                    seen_at text, created_at text, updated_at text, unique (conn_environment_id, thread_id))",
                "insert into conn_environments (id, instance_id) values (1, 2)",
                "insert into conn_threads (conn_environment_id, thread_id, seen_at) values
                    (1, 'stale', '2027-01-01 01:00:00'), (1, 'write-through', '2027-01-01 01:00:05')",
            ] {
                db.query(statement).statement().await?;
            }
            let shell: Shell = serde_json::from_value(json!({"threads": [{
                "id": "observed", "title": "observed thread", "pendingRuntimeRequest": {"blocking": false},
                "latestUserAuthoredMessageAt": "2027-01-01T01:00:01Z"
            }]}))?;
            let rows = shell.threads.into_iter().map(IndexedThread::try_from).collect::<Result<Vec<_>, _>>().unwrap();
            assert!(!rows[0].needs_input);
            store(2, 1, "2027-01-01 01:00:03", Ok(rows)).await?;
            store(2, 1, "2027-01-01 01:00:01", Ok(vec![])).await?;
            store(2, 1, "2027-01-01 01:00:06", Err("conn.server_unreachable")).await?;
            let rows = db.query("select group_concat(thread_id, ',') as ids from (select thread_id from conn_threads order by thread_id)")
                .scalar::<String>().await?;
            assert_eq!(rows.as_deref(), Some("observed,write-through"));
            assert_eq!(db.query("select threads_read_error from conn_environments").scalar::<String>().await?.as_deref(),
                Some("conn.server_unreachable"));
            assert_eq!(db.query("select threads_applied_at from conn_environments").scalar::<String>().await?.as_deref(),
                Some("2027-01-01 01:00:03"));
            Ok(())
        }).await
    }
}
