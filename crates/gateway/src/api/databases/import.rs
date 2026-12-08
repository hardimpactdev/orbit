//! `database:import`: the caller uploads a PostgreSQL dump (`pg_dump` plain format, `.sql` or gzipped) as the request
//! body; the Gateway streams it into the server node's in-bucket `<prefix>-in-<node>` ([`crate::objects`]), which only
//! that node reads (through the Gateway's object relay), computing its SHA-256 and size as it goes, then starts `database.import` on the server's node and polls `database.import_read` until the
//! load ends. The object is deleted at the end, whatever the outcome.
//!
//! The Operation's result and error codes follow Orbit's `DatabaseImport::outcome`: success answers
//! `{"exit_code": 0, "bytes_read", "tables"}`; a refusal or failure is `database.not_empty`,
//! `database.import_login_failed`, `database.import_file_refused` or `database.import_failed`, its message ending in
//! the `database_state`. The dump is never held whole in memory or written to the Gateway's disk.

use std::{
    collections::HashSet,
    io,
    pin::Pin,
    sync::{LazyLock, Mutex},
    task::{Context, Poll},
    time::{Duration, Instant},
};

use axum::{
    body::{Body, Bytes},
    extract::Path,
    http::StatusCode,
    response::Response,
};
use chrono::{DateTime, Utc};
use futures::{Stream, StreamExt as _};
use laravel::container::Inject;
pub(super) use laravel::http::middleware::LimitBody;
use laravel::http::middleware::Timeout;
use orbit_proto::action;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, ReadBuf};

use super::{claim_server, ensure_no_running_server_op, find, kind, settled};
use crate::{
    AppState,
    api::{ApiError, ApiResult, accepted},
    db::databases::Database,
    operations::{self, JobResult},
};

/// The largest dump one import takes, compressed or not: the agent's `DUMP_MAX`.
pub const DUMP_MAX: u64 = 4 * 1024 * 1024 * 1024;
/// How often the Gateway reads a running load (the agent's contract).
const POLL: Duration = Duration::from_secs(2);
/// The agent ends every load within 3600 s; after that and a margin a load without a result is lost.
const LOAD_BUDGET: Duration = Duration::from_secs(3600 + 120);
/// How long the upload may take. The route reads its body as a stream, so it lifts the framework's 2 MB body limit
/// ([`LimitBody::none`]) and its 30-second timeout; [`DUMP_MAX`] bounds the body instead.
pub(super) fn upload_timeout() -> Timeout {
    Timeout::after(Duration::from_secs(3600))
}

/// One database record: its id and when it was made, so a record made again under the same id is another one.
type Key = (i64, DateTime<Utc>);

/// The databases an import holds. Another import, a destroy, an update or a user change waits until it ends.
static IMPORTING: LazyLock<Mutex<HashSet<Key>>> = LazyLock::new(Mutex::default);

fn key(d: &Database) -> Key {
    (d.id, d.created_at)
}

/// Whether an import holds the database.
pub(super) fn busy(d: &Database) -> bool {
    IMPORTING.lock().expect("importing").contains(&key(d))
}

/// Holds a database for one import; dropping it lets the database go.
struct Hold(Key);

impl Hold {
    fn take(d: &Database) -> Option<Self> {
        IMPORTING
            .lock()
            .expect("importing")
            .insert(key(d))
            .then_some(Self(key(d)))
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        IMPORTING.lock().expect("importing").remove(&self.0);
    }
}

/// The request body as a reader that counts and hashes every byte it hands out and stops past [`DUMP_MAX`].
struct Upload<S> {
    stream: S,
    pending: Bytes,
    size: u64,
    sha256: Sha256,
    too_large: bool,
    failed: bool,
}

impl<S> Upload<S>
where
    S: Stream<Item = Result<Bytes, axum::Error>> + Unpin,
{
    fn new(stream: S) -> Self {
        Self {
            stream,
            pending: Bytes::new(),
            size: 0,
            sha256: Sha256::new(),
            too_large: false,
            failed: false,
        }
    }

    /// Reads ahead until the first two bytes are known: a gzip file starts with `1f 8b`. Answers whether the dump
    /// is gzipped, or None for an empty body.
    async fn sniff(&mut self) -> Result<Option<bool>, ()> {
        let mut head = Vec::new();
        while head.len() < 2 {
            match self.stream.next().await {
                Some(Ok(chunk)) => head.extend_from_slice(&chunk),
                Some(Err(_)) => {
                    self.failed = true;
                    return Err(());
                }
                None => break,
            }
        }
        if head.is_empty() {
            return Ok(None);
        }
        let gzip = head.starts_with(&[0x1f, 0x8b]);
        self.pending = Bytes::from(head);
        Ok(Some(gzip))
    }

    fn sha256_hex(&self) -> String {
        self.sha256
            .clone()
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }
}

impl<S> AsyncRead for Upload<S>
where
    S: Stream<Item = Result<Bytes, axum::Error>> + Unpin,
{
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        while this.pending.is_empty() {
            match Pin::new(&mut this.stream).poll_next(cx) {
                Poll::Ready(Some(Ok(chunk))) => this.pending = chunk,
                Poll::Ready(Some(Err(err))) => {
                    this.failed = true;
                    return Poll::Ready(Err(io::Error::other(err)));
                }
                Poll::Ready(None) => return Poll::Ready(Ok(())),
                Poll::Pending => return Poll::Pending,
            }
        }
        let n = this.pending.len().min(buf.remaining());
        let chunk = this.pending.split_to(n);
        this.size += n as u64;
        if this.size > DUMP_MAX {
            this.too_large = true;
            return Poll::Ready(Err(io::Error::other("the dump is too large")));
        }
        this.sha256.update(&chunk);
        buf.put_slice(&chunk);
        Poll::Ready(Ok(()))
    }
}

fn too_large() -> ApiError {
    ApiError::new(
        StatusCode::PAYLOAD_TOO_LARGE,
        "database.import_too_large",
        format!("a dump holds 1 to {DUMP_MAX} bytes"),
    )
}

/// `POST /database-connections/{database}/import` with the dump as the body.
pub(super) async fn import(
    state: Inject<AppState>,
    Path(slug): Path<String>,
    body: Body,
) -> ApiResult<Response> {
    let d = find(&slug).await?;
    let server = settled(&state, &d).await?;
    if !matches!(d.driver.as_str(), "pgsql" | "mysql")
        || d.status != "active"
        || server.status != "active"
    {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "database.import_unsupported",
            "The connection is not a PostgreSQL or MySQL database on an active Database server.",
        ));
    }
    let mut params = super::sql::login(&d, &server)?;
    ensure_no_running_server_op(server.id).await?;
    let hold = Hold::take(&d).ok_or_else(|| {
        ApiError::conflict(
            "operation.target_busy",
            format!("database {slug} is importing"),
        )
    })?;
    let mut upload = Upload::new(body.into_data_stream());
    let gzip = match upload.sniff().await {
        Ok(Some(gzip)) => gzip,
        Ok(None) => return Err(too_large()),
        Err(()) => return Err(upload_failed()),
    };
    let import = uuid::Uuid::new_v4().simple().to_string();
    let object = format!("{import}{}", if gzip { ".sql.gz" } else { ".sql" });
    // The agent reads the dump through the object relay: an older agent reads JetStream itself, which its NATS user
    // may not.
    let features = state.features(&server.node);
    if !features.has(orbit_proto::feature::OBJECT_NODE_BUCKETS) {
        return Err(ApiError::conflict(
            crate::heartbeats::AGENT_OUTDATED,
            features.outdated(orbit_proto::feature::OBJECT_NODE_BUCKETS),
        ));
    }
    let bucket = orbit_proto::object::in_bucket(&state.subject_prefix, &server.node);
    if let Err(err) = crate::objects::put_for_node(&state, &server.node, &object, &mut upload).await
    {
        // A partial object went with the failed put, or leaves with the bucket's age limit.
        return Err(if upload.too_large {
            too_large()
        } else if upload.failed {
            upload_failed()
        } else {
            store_unavailable(err)
        });
    }
    let (size, sha256) = (upload.size, upload.sha256_hex());
    let dump = json!({"bucket": bucket, "name": object, "size": size, "sha256": sha256});
    params["import"] = json!(import);
    params["dump"] = dump.clone();
    let input = json!({
        "server_id": server.id,
        "slug": d.slug, "server": server.slug, "database": d.database, "import": import, "dump": dump,
    });
    let node = server.node.clone();
    let (op, claim) = match crate::api::transaction(async || {
        let claim = claim_server(&state, server.id)?;
        ensure_no_running_server_op(server.id).await?;
        let op = operations::record(&server.node, kind::IMPORT, input).await?;
        Ok((op, claim))
    })
    .await
    {
        Ok(pair) => pair,
        Err(err) => {
            crate::objects::delete(&state, crate::objects::Place::In(&server.node), &object).await;
            return Err(err);
        }
    };
    operations::run(&state, op.clone(), move |s| async move {
        let res = job(s, node, hold, object, import, params).await;
        drop(claim);
        res
    });
    Ok(accepted(op))
}

fn upload_failed() -> ApiError {
    ApiError::new(
        StatusCode::BAD_REQUEST,
        "database.import_upload_failed",
        "the dump upload ended before the body was complete",
    )
}

fn store_unavailable(err: String) -> ApiError {
    tracing::error!(%err, "store database dump");
    ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "database.import_store_unavailable",
        "the Gateway could not store the dump",
    )
}

async fn job(
    state: AppState,
    node: String,
    hold: Hold,
    object: String,
    import: String,
    params: Value,
) -> JobResult {
    let res = load(&state, &node, &import, params).await;
    crate::objects::delete(&state, crate::objects::Place::In(&node), &object).await;
    drop(hold);
    res
}

/// Starts the load and reads it every [`POLL`] until it ends. A read that fails is sent again until [`LOAD_BUDGET`] is
/// spent (Orbit's read-load resend): the agent keeps loading meanwhile, so the job keeps the server fence, the hold and
/// the dump until the agent reports the end or the budget runs out.
async fn load(state: &AppState, node: &str, import: &str, params: Value) -> JobResult {
    let started = Instant::now();
    let mut answer =
        Some(operations::send_action(state, node, action::DATABASE_IMPORT, params).await?);
    let mut read_error = None;
    loop {
        if let Some(answer) = answer.take() {
            match answer["state"].as_str() {
                Some("finished") => return outcome(&answer["result"]),
                Some("loading" | "running") => {}
                Some("lost") => {
                    return Err(
                        "database.import_failed: no agent holds the load (database_state unknown)"
                            .into(),
                    );
                }
                _ => {
                    return Err(
                        "database.import_failed: the agent's answer is unreadable (database_state unknown)"
                            .into(),
                    );
                }
            }
        }
        if started.elapsed() > LOAD_BUDGET {
            return Err(match read_error {
                Some(err) => format!("database.import_failed: {err} (database_state unknown)"),
                None => {
                    "database.import_failed: the load did not end in time (database_state unknown)"
                        .into()
                }
            });
        }
        tokio::time::sleep(POLL).await;
        match operations::send_action(
            state,
            node,
            action::DATABASE_IMPORT_READ,
            json!({"import": import}),
        )
        .await
        {
            Ok(read) => {
                answer = Some(read);
                read_error = None;
            }
            Err(err) => {
                tracing::warn!(%err, %import, "read database import; sending again");
                read_error = Some(err);
            }
        }
    }
}

/// Orbit's `DatabaseImport::outcome` for the agent's result.
fn outcome(result: &Value) -> JobResult {
    let state = result["database_state"].as_str().unwrap_or("unknown");
    let number = |key: &str| {
        result[key]
            .as_i64()
            .map_or("unknown".into(), |n| n.to_string())
    };
    match result["outcome"].as_str() {
        Some("ok") => Ok(json!({
            "exit_code": 0, "bytes_read": result["bytes_read"], "tables": result["tables"],
        })),
        Some("not_empty") => Err(format!(
            "database.not_empty: the database already holds {} tables (database_state {state})",
            number("tables")
        )),
        Some("login_failed") => Err(format!(
            "database.import_login_failed: the owner could not log in (database_state {state})"
        )),
        Some("file_refused") => Err(format!(
            "database.import_file_refused: the dump object is missing or its size differs (database_state {state})"
        )),
        _ => Err(format!(
            "database.import_failed: {} (database_state {state}, exit_code {}, bytes_read {}, tables {})",
            result["error"].as_str().unwrap_or("the load failed"),
            number("exit_code"),
            number("bytes_read"),
            number("tables"),
        )),
    }
}

#[cfg(test)]
mod tests {
    use axum::{body::BodyDataStream, http::Method};
    use laravel::{Application, testing::MakesHttpRequests as _};
    use tokio::io::AsyncReadExt as _;

    use super::*;
    use crate::{api::tests::state, db::databases as ddb};

    fn hex(bytes: &[u8]) -> String {
        Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    fn chunks(parts: &[&[u8]]) -> BodyDataStream {
        let parts: Vec<Result<Bytes, axum::Error>> = parts
            .iter()
            .map(|p| Ok(Bytes::copy_from_slice(p)))
            .collect();
        Body::from_stream(futures::stream::iter(parts)).into_data_stream()
    }

    #[tokio::test]
    async fn the_upload_counts_hashes_and_sniffs_gzip_while_it_streams() {
        let mut upload = Upload::new(chunks(&[b"\x1f", b"\x8bgz-body", b"rest"]));
        assert_eq!(upload.sniff().await, Ok(Some(true)));
        let mut out = Vec::new();
        upload.read_to_end(&mut out).await.unwrap();
        assert_eq!(out, b"\x1f\x8bgz-bodyrest");
        assert_eq!(upload.size, out.len() as u64);
        assert_eq!(upload.sha256_hex(), hex(&out));

        let mut plain = Upload::new(chunks(&[b"SET x = 1;\n"]));
        assert_eq!(plain.sniff().await, Ok(Some(false)));
        let mut empty = Upload::new(chunks(&[]));
        assert_eq!(empty.sniff().await, Ok(None));
    }

    /// The agent starts the load, its first read is lost on the way, and the next one reports the end.
    static READS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    fn flaky_reads(kind: &str, _params: &Value) -> Result<Value, String> {
        match kind {
            action::DATABASE_IMPORT => Ok(json!({"state": "loading"})),
            action::DATABASE_IMPORT_READ
                if READS.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 =>
            {
                Err("node db did not answer in time".into())
            }
            action::DATABASE_IMPORT_READ => Ok(json!({
                "state": "finished",
                "result": {"outcome": "ok", "database_state": "done", "bytes_read": 9, "tables": 2},
            })),
            _ => Ok(json!({})),
        }
    }

    fn flaky_reads_app() -> Application {
        crate::app::testing_with(|s| {
            let agent = crate::bus::fake::Agent::new(flaky_reads);
            s.bus = std::sync::Arc::new(
                crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent),
            );
        })
    }

    /// The node reads the dump through the object relay, which an agent from before it does not: the import is refused
    /// before the dump is stored.
    #[laravel::test(app = flaky_reads_app)]
    async fn an_import_to_an_old_agent_is_refused(app: Application) {
        let s = state(&app).await;
        super::super::sql::tests::active_database().await;
        s.bus.agent().unwrap().as_old_agent();
        let res = s
            .app
            .request(Method::POST, "/api/v1/database-connections/shop/import")
            .token("t")
            .body(&b"SELECT 1;"[..])
            .await;
        assert_eq!(res.status(), StatusCode::CONFLICT, "{}", res.text());
        assert!(res.text().contains("node.agent_outdated"), "{}", res.text());
        assert!(!busy(&ddb::get_database("shop").await.unwrap().unwrap()));
    }

    /// One failed read neither ends the import nor lets go of the load the agent still runs.
    #[laravel::test(app = flaky_reads_app)]
    async fn a_failed_read_is_sent_again_while_the_load_runs(app: Application) {
        let s = state(&app).await;
        let agent = s.bus.agent().unwrap().clone();
        super::super::tests::active_agent_pg_server(&agent).await;
        let out = load(&s, "db", "0123456789abcdef0123456789abcdef", json!({}))
            .await
            .unwrap();
        assert_eq!(out, json!({"exit_code": 0, "bytes_read": 9, "tables": 2}));
        let reads = agent
            .runs()
            .into_iter()
            .filter(|r| r.kind == action::DATABASE_IMPORT_READ)
            .count();
        assert_eq!(reads, 2);
    }

    #[test]
    fn outcomes_follow_orbits_codes() {
        assert_eq!(
            outcome(
                &json!({"outcome": "ok", "database_state": "done", "exit_code": 0, "bytes_read": 9, "tables": 2})
            ),
            Ok(json!({"exit_code": 0, "bytes_read": 9, "tables": 2}))
        );
        for (result, code, state) in [
            (
                json!({"outcome": "not_empty", "database_state": "unchanged", "tables": 3}),
                "database.not_empty",
                "unchanged",
            ),
            (
                json!({"outcome": "login_failed", "database_state": "unchanged"}),
                "database.import_login_failed",
                "unchanged",
            ),
            (
                json!({"outcome": "file_refused", "database_state": "unchanged"}),
                "database.import_file_refused",
                "unchanged",
            ),
            (
                json!({"outcome": "failed", "database_state": "partial", "exit_code": 1, "error": "ERROR 42P01 at line 7"}),
                "database.import_failed",
                "partial",
            ),
        ] {
            let err = outcome(&result).unwrap_err();
            assert!(err.starts_with(&format!("{code}: ")), "{err}");
            assert!(err.contains(&format!("database_state {state}")), "{err}");
        }
    }

    #[laravel::test(app = crate::app::testing)]
    async fn an_import_needs_an_active_database_and_a_dump(app: Application) {
        let s = state(&app).await;
        let send = |body: &'static [u8]| {
            s.app
                .request(Method::POST, "/api/v1/database-connections/shop/import")
                .token("t")
                .body(body)
        };
        assert_eq!(send(b"SELECT 1;").await.status(), StatusCode::NOT_FOUND);
        let id = super::super::sql::tests::active_database().await;
        let d = || async { ddb::get_database("shop").await.unwrap().unwrap() };
        // An empty body is no dump; the refusal comes before anything is stored.
        let res = send(b"").await;
        assert_eq!(res.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert!(res.text().contains("database.import_too_large"));
        assert!(!busy(&d().await));
        // A second import waits for the first.
        let first = Hold::take(&d().await).unwrap();
        let res = send(b"SELECT 1;").await;
        assert_eq!(res.status(), StatusCode::CONFLICT);
        assert!(res.text().contains("operation.target_busy"));
        drop(first);
        ddb::set_database_status(id, "failed", Utc::now())
            .await
            .unwrap();
        let res = send(b"SELECT 1;").await;
        assert_eq!(res.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert!(res.text().contains("database.import_unsupported"));
        // A dump past the framework's 2 MB body limit reaches the handler.
        let res = s
            .app
            .request(Method::POST, "/api/v1/database-connections/shop/import")
            .token("t")
            .body(vec![b';'; 3 * 1024 * 1024])
            .await;
        assert_eq!(
            res.status(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "{}",
            res.text()
        );
        assert!(res.text().contains("database.import_unsupported"));

        // A Valkey connection refuses SQL imports with database.import_unsupported.
        let vk_server = ddb::upsert_server("vk", "redis", "db", "8.1", 6379, Utc::now())
            .await
            .unwrap()
            .unwrap();
        ddb::set_server_active(vk_server, "10.0.0.5", None, Utc::now())
            .await
            .unwrap();
        let vk_id = ddb::insert_database(
            &ddb::NewDatabase {
                slug: "cache",
                driver: "redis",
                server_id: vk_server,
                database: "0",
                locale: None,
                username: "cache",
                password: "vk-secret",
                acl_rules: Some(
                    "on ~app:* resetchannels -@all +@read -@admin -@dangerous -function -script",
                ),
            },
            Utc::now(),
        )
        .await
        .unwrap()
        .unwrap();
        ddb::set_database_status(vk_id, "active", Utc::now())
            .await
            .unwrap();
        let res = s
            .app
            .request(Method::POST, "/api/v1/database-connections/cache/import")
            .token("t")
            .body(b"SELECT 1;".as_slice())
            .await;
        assert_eq!(res.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert!(res.text().contains("database.import_unsupported"));
    }
}
