//! `database:import`: the caller uploads a PostgreSQL or MySQL dump (`.sql` or gzipped) as the request body; the
//! Hub streams it into its artifact store, from which only the server's node gets a ticket to read it, or, while that node
//! is not ready for the bulk lane ([`crate::bulk`]), into its in-bucket `<prefix>-in-<node>` ([`crate::objects`]). It
//! computes the SHA-256 and size as it goes, then sends one long `database.import` order. The agent loads the dump on its own order task, keeps the order alive with progress
//! acknowledgements, and answers the load's result as the receipt. The job holds the server fence, the database and the
//! object until the receipt arrives or the import's budget is spent; the object is deleted at the end, whatever the
//! outcome.
//!
//! The Operation's result and error codes follow Orbit's `DatabaseImport::outcome`: success answers
//! `{"exit_code": 0, "bytes_read", "tables"}`; a refusal or failure is `database.not_empty`,
//! `database.import_login_failed`, `database.import_file_refused` or `database.import_failed`, its message ending in
//! the `database_state`. A node that refuses the Hub's ticket for the dump fails it with the ticket's own code, such as
//! `bulk.ticket_invalid`. The dump is never held whole in memory, and the node writes it to no disk.

use crate::operations::JobError;

use std::{
    io,
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};

use axum::{
    body::{Body, Bytes},
    extract::Path,
    http::StatusCode,
    response::Response,
};
use futures::{Stream, StreamExt as _};
use laravel::container::Inject;
pub(super) use laravel::http::middleware::LimitBody;
use laravel::http::middleware::Timeout;
use orbit_proto::action;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, ReadBuf};

use super::{claim_server, ensure_no_running_server_op, find, kind, settled};
use crate::bulk::{Carrier, Kind};
use crate::locks::{Claim, Key, ResourceKind};
use crate::{
    AppState,
    api::{ApiError, ApiResult, accepted},
    db::databases::Database,
    operations::{self, JobResult},
};

/// The largest dump one import takes, compressed or not: the agent's `DUMP_MAX`.
pub const DUMP_MAX: u64 = 4 * 1024 * 1024 * 1024;
/// How long the upload may take. The route reads its body as a stream, so it lifts the framework's 2 MB body limit
/// ([`LimitBody::none`]) and its 30-second timeout; [`DUMP_MAX`] bounds the body instead.
pub(super) fn upload_timeout() -> Timeout {
    Timeout::after(Duration::from_secs(3600))
}

/// The lock of one database record: its id and when it was made, so a record made again under the same id is another
/// one. An import holds it; another import, a destroy, an update or a user change is refused while it does.
fn key(d: &Database) -> Key {
    Key::new(
        ResourceKind::DatabaseImport,
        format!("{}@{}", d.id, d.created_at.to_rfc3339()),
    )
}

/// Whether an import holds the database.
pub(super) fn busy(state: &AppState, d: &Database) -> bool {
    state.locks.held(&key(d))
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
    let mut params = serde_json::to_value(super::sql::login(&d, &server)?)
        .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()))?;
    ensure_no_running_server_op(server.id).await?;
    let hold = state.locks.try_claim([key(&d)]).map_err(|_| {
        ApiError::conflict(
            "operation.target_busy",
            format!("database {slug} is importing"),
        )
    })?;
    let carrier = crate::bulk::hub_carrier(&state, &server.node)
        .await
        .map_err(|error| match error.code() {
            crate::bulk::PIN_MISMATCH => {
                ApiError::conflict(crate::bulk::PIN_MISMATCH, error.message())
            }
            crate::bulk::NO_ENDPOINT => ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                crate::bulk::NO_ENDPOINT,
                error.message(),
            ),
            _ => store_unavailable(error.to_string()),
        })?;
    let mut upload = Upload::new(body.into_data_stream());
    let gzip = match upload.sniff().await {
        Ok(Some(gzip)) => gzip,
        Ok(None) => return Err(too_large()),
        Err(()) => return Err(upload_failed()),
    };
    let import = uuid::Uuid::new_v4().simple().to_string();
    let object = format!("{import}{}", if gzip { ".sql.gz" } else { ".sql" });
    if let Err(err) = store(&state, carrier, &server.node, &object, &mut upload).await {
        // A partial dump went with the failed upload.
        return Err(if upload.too_large {
            too_large()
        } else if upload.failed {
            upload_failed()
        } else {
            store_unavailable(err)
        });
    }
    let (size, sha256) = (upload.size, upload.sha256_hex());
    let mut dump = json!({"name": object, "size": size, "sha256": sha256});
    match carrier {
        Carrier::Nats => {
            let bucket = orbit_hub_core::node_wire::in_bucket(&state, &server.node).await;
            dump["bucket"] = json!(bucket.map_err(|e| store_unavailable(e.to_string()))?);
        }
        Carrier::Bulk => dump[Carrier::PARAM] = json!(carrier),
    }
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
            let place = crate::objects::Place::In(&server.node);
            crate::objects::discard(&state, carrier, place, &object).await;
            return Err(err);
        }
    };
    operations::run_held(&state, op.clone(), claim, move |s| async move {
        job(s, node, hold, carrier, object, params).await
    });
    Ok(accepted(op))
}

/// Stores the upload as `object` for `node` alone, where `carrier` reads it from. A failed one leaves nothing.
async fn store(
    state: &AppState,
    carrier: Carrier,
    node: &str,
    object: &str,
    upload: &mut (impl AsyncRead + Unpin),
) -> Result<(), String> {
    match carrier {
        Carrier::Nats => crate::objects::put_for_node(state, node, object, upload).await,
        Carrier::Bulk => {
            let id = orbit_hub_core::node_wire::stores_under(state, node).await;
            let place = crate::objects::Place::In(&id.map_err(|e| e.to_string())?);
            state
                .artifacts
                .put(place, object, Kind::DatabaseDump, upload, DUMP_MAX)
                .await
                .map(drop)
                .map_err(|e| e.to_string())
        }
    }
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
        "the Hub could not store the dump",
    )
}

async fn job(
    state: AppState,
    node: String,
    hold: Claim,
    carrier: Carrier,
    object: String,
    params: Value,
) -> JobResult {
    let res = load(&state, &node, params).await;
    crate::objects::discard(&state, carrier, crate::objects::Place::In(&node), &object).await;
    drop(hold);
    res
}

/// Sends the one `database.import` order and waits for its receipt, the load's result, within the import's budget
/// ([`operations::DATABASE_IMPORT_ACTION_TIMEOUT`]).
async fn load(state: &AppState, node: &str, params: Value) -> JobResult {
    let result = operations::send_action(state, node, action::DATABASE_IMPORT, params)
        .await
        .map_err(|err| {
            JobError::coded(
                "database.import_failed",
                format_args!("{err} (database_state unknown)"),
            )
        })?;
    outcome(&result)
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
        Some("not_empty") => Err(JobError::coded(
            "database.not_empty",
            format_args!(
                "the database already holds {} tables (database_state {state})",
                number("tables")
            ),
        )),
        Some("login_failed") => Err(JobError::coded(
            "database.import_login_failed",
            format_args!("the owner could not log in (database_state {state})"),
        )),
        Some("file_refused") => Err(JobError::coded(
            "database.import_file_refused",
            format_args!("the dump object is missing or its size differs (database_state {state})"),
        )),
        // The node refused the Hub's ticket. The dump may be fine: the code says what is wrong with the trust.
        Some("ticket_refused") => {
            let error = result["error"].as_str().unwrap_or_default();
            let code = crate::bulk::ticket_refusal(error).unwrap_or("bulk.ticket_invalid");
            let why = error.strip_prefix(code).unwrap_or_default();
            let why = why.strip_prefix(": ").unwrap_or("the ticket was refused");
            Err(JobError::coded(
                code,
                format_args!("{why} (database_state {state})"),
            ))
        }
        _ => Err(JobError::coded(
            "database.import_failed",
            format_args!(
                "{} (database_state {state}, exit_code {}, bytes_read {}, tables {})",
                result["error"].as_str().unwrap_or("the load failed"),
                number("exit_code"),
                number("bytes_read"),
                number("tables"),
            ),
        )),
    }
}

#[cfg(test)]
mod tests {
    use crate::api::tests::HubRequests as _;
    use axum::{body::BodyDataStream, http::Method};
    use laravel::Application;
    use tokio::io::AsyncReadExt as _;

    use super::*;
    use crate::{
        api::tests::{TestState, assert_operations_hold_none_of, finished, state},
        db::databases as ddb,
    };
    use chrono::Utc;
    use orbit_hub_core::testing::wire;
    use orbit_hub_test_support::databases::reachable_database;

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

    fn loading_agent_answer(
        kind: &str,
        _params: &Value,
    ) -> Result<Value, orbit_proto::ActionError> {
        match kind {
            action::DATABASE_IMPORT => Ok(json!({
                "outcome": "ok", "database_state": "done", "exit_code": 0, "bytes_read": 9, "tables": 2,
            })),
            _ => Ok(json!({})),
        }
    }

    fn loading_agent() -> Application {
        crate::app::testing_with(|s| {
            let agent = crate::bus::fake::Agent::new(loading_agent_answer);
            s.bus = std::sync::Arc::new(
                crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent),
            );
        })
    }

    /// The import is one order; its receipt is the load's result.
    #[laravel::test(app = loading_agent)]
    async fn an_import_is_one_order_answered_by_its_receipt(app: Application) {
        let s = state(&app).await;
        let agent = s.bus.agent().unwrap().clone();
        super::super::tests::active_agent_pg_server(&agent).await;
        let out = load(&s, "db", json!({})).await.unwrap();
        assert_eq!(out, json!({"exit_code": 0, "bytes_read": 9, "tables": 2}));
        let kinds: Vec<_> = agent.runs().into_iter().map(|r| r.kind).collect();
        assert_eq!(kinds, [action::DATABASE_IMPORT]);
        let order = &agent.wire_orders()[0].order;
        let budget = order.expires_at - chrono::Utc::now();
        assert!(
            budget.to_std().unwrap() > orbit_proto::database_limits::IMPORT_LOAD,
            "the order outlives the load: {budget}"
        );
    }

    /// Uploads `dump` to database `shop`. Answers the accepted Operation.
    async fn upload(s: &TestState, dump: &[u8]) -> Value {
        let res = s
            .app
            .request(Method::POST, "/api/v1/database-connections/shop/import")
            .body(dump.to_vec())
            .await;
        assert_eq!(res.status(), StatusCode::ACCEPTED, "{}", res.text());
        let body: Value = serde_json::from_str(&res.text()).unwrap();
        body["data"].clone()
    }

    /// The node's bucket holds the whole dump before the one order that names it, and loses it with the receipt.
    #[laravel::test(app = loading_agent)]
    async fn a_plain_or_gzipped_dump_is_stored_for_its_order_and_deleted_after_it(
        app: Application,
    ) {
        let s = state(&app).await;
        reachable_database(&s).await;
        let agent = s.bus.agent().unwrap().clone();
        let bucket = orbit_proto::object::in_bucket(&s.subject_prefix, &wire("db").await);
        for (n, (dump, suffix)) in [
            (&b"CREATE TABLE orders (id bigint);\n"[..], ".sql"),
            (&b"\x1f\x8b\x08synthetic gzip bytes"[..], ".sql.gz"),
        ]
        .into_iter()
        .enumerate()
        {
            agent.hold_kind(action::DATABASE_IMPORT);
            let op = upload(&s, dump).await;
            assert_eq!(op["kind"], kind::IMPORT);
            agent.wait_for_held_receipt().await;

            // The order is out and unanswered: it names the stored object by its size and digest.
            let runs = agent.runs();
            assert_eq!(runs.len(), n + 1);
            let order = &runs[n];
            assert_eq!(
                (order.node.as_str(), order.kind.as_str()),
                ("db", action::DATABASE_IMPORT)
            );
            let import = order.params["import"].as_str().unwrap();
            let name = format!("{import}{suffix}");
            assert_eq!(
                order.params["dump"],
                json!({"bucket": bucket, "name": name, "size": dump.len(), "sha256": hex(dump)})
            );
            assert_eq!(op["input"]["dump"], order.params["dump"]);
            assert_eq!(order.params["password"], "shop-secret");
            assert_eq!(agent.get_object(&bucket, &name).as_deref(), Some(dump));
            let stored = format!("{bucket}: {name} ({} bytes)", dump.len());
            assert_eq!(agent.object_moves()[2 * n..], [stored]);

            s.bus.release_held();
            let done = finished(&s, op["id"].as_str().unwrap()).await;
            assert_eq!(done["status"], "succeeded", "{done}");
            assert_eq!(
                done["result"],
                json!({"exit_code": 0, "bytes_read": 9, "tables": 2})
            );
            assert_eq!(agent.stored_object_count(), 0);
            assert_eq!(
                agent.object_moves()[2 * n + 1..],
                [format!("{bucket} -> deleted: {name}")]
            );
        }
        assert_operations_hold_none_of(&["shop-secret"]).await;
    }

    /// A ready node's dump waits in the Hub's own store, and goes with the receipt. A node that pinned another Hub's key
    /// gets no dump and no order.
    #[laravel::test(app = loading_agent)]
    async fn a_dump_for_a_ready_node_moves_over_the_bulk_lane(app: Application) {
        use crate::objects::Place;

        let s = state(&app).await;
        reachable_database(&s).await;
        let agent = s.bus.agent().unwrap().clone();
        crate::bulk::test_ready(&s, &["db"]).await;
        agent.hold_kind(action::DATABASE_IMPORT);
        let dump = b"CREATE TABLE orders (id bigint);\n";
        let op = upload(&s, dump).await;
        agent.wait_for_held_receipt().await;
        let order = &agent.runs()[0].params["dump"];
        let name = order["name"].as_str().unwrap();
        assert_eq!(
            order,
            &json!({"carrier": "bulk", "name": name, "size": dump.len(), "sha256": hex(dump)})
        );
        let node = wire("db").await;
        let (_, stored) = s.artifacts.open(Place::In(&node), name).unwrap();
        assert_eq!(
            (stored.bytes, stored.sha256),
            (dump.len() as u64, hex(dump))
        );
        s.bus.release_held();
        let done = finished(&s, op["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert!(s.artifacts.open(Place::In(&node), name).is_err());
        assert!(agent.object_moves().is_empty());

        crate::bulk::test_report(&s, "db", true, Some(&"A".repeat(43)));
        let res = s
            .app
            .request(Method::POST, "/api/v1/database-connections/shop/import")
            .body(dump.to_vec())
            .await;
        assert_eq!(res.status(), StatusCode::CONFLICT);
        assert!(res.text().contains(crate::bulk::PIN_MISMATCH));
        assert_eq!(agent.runs().len(), 1);
        assert!(agent.object_moves().is_empty());
    }

    /// A Hub whose lane has no address.
    fn unreachable_hub() -> Application {
        crate::app::testing_with(|s| {
            let agent = crate::bus::fake::Agent::new(loading_agent_answer);
            s.bus = std::sync::Arc::new(
                crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent),
            );
            s.bulk.endpoint = None;
        })
    }

    /// A ready node gets no dump from a Hub without an address for its lane, over NATS neither. The node's own report still
    /// counts: another key is refused as such, and a node without a pin gets its dump over NATS.
    #[laravel::test(app = unreachable_hub)]
    async fn a_hub_without_a_bulk_address_refuses_a_ready_node(app: Application) {
        let s = state(&app).await;
        reachable_database(&s).await;
        let agent = s.bus.agent().unwrap().clone();
        let own = crate::db::hub_key::public_key().await.unwrap();
        let other = "A".repeat(43);
        for (pinned, status, code) in [
            (
                &own,
                StatusCode::SERVICE_UNAVAILABLE,
                crate::bulk::NO_ENDPOINT,
            ),
            (&other, StatusCode::CONFLICT, crate::bulk::PIN_MISMATCH),
        ] {
            crate::bulk::test_report(&s, "db", true, Some(pinned));
            let res = s
                .app
                .request(Method::POST, "/api/v1/database-connections/shop/import")
                .body(b"SELECT 1;".as_slice())
                .await;
            assert_eq!(res.status(), status);
            assert!(res.text().contains(code), "{}", res.text());
            assert!(agent.runs().is_empty() && agent.object_moves().is_empty());
        }
        crate::bulk::test_report(&s, "db", true, None);
        let op = upload(&s, b"SELECT 1;").await;
        let done = finished(&s, op["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert!(agent.runs()[0].params["dump"]["bucket"].is_string());
    }

    /// The node answers a plain dump with a refused ticket, and a gzipped one with a dump that is not there.
    fn distrusting_agent() -> Application {
        crate::app::testing_with(|s| {
            let agent = crate::bus::fake::Agent::new(|_, params| {
                Ok(
                    if params["dump"]["name"].as_str().unwrap().ends_with(".gz") {
                        json!({"outcome": "file_refused", "database_state": "unchanged"})
                    } else {
                        json!({"outcome": "ticket_refused", "database_state": "unchanged",
                        "error": "bulk.ticket_invalid: the Hub did not sign the ticket"})
                    },
                )
            });
            s.bus = std::sync::Arc::new(
                crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent),
            );
        })
    }

    /// A refused ticket is no missing file: the Operation says which it was. Either way the dump goes, and nothing is
    /// tried over NATS.
    #[laravel::test(app = distrusting_agent)]
    async fn a_refused_ticket_is_told_from_a_missing_dump(app: Application) {
        let s = state(&app).await;
        reachable_database(&s).await;
        crate::bulk::test_ready(&s, &["db"]).await;
        let agent = s.bus.agent().unwrap().clone();
        for (n, (dump, code, error)) in [
            (
                &b"SELECT 1;"[..],
                "bulk.ticket_invalid",
                "bulk.ticket_invalid: the Hub did not sign the ticket (database_state unchanged)",
            ),
            (
                &b"\x1f\x8b\x08synthetic gzip bytes"[..],
                "database.import_file_refused",
                "database.import_file_refused: the dump object is missing or its size differs (database_state unchanged)",
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let op = upload(&s, dump).await;
            let done = finished(&s, op["id"].as_str().unwrap()).await;
            assert_eq!(done["status"], "failed", "{done}");
            assert_eq!((&done["error_code"], &done["error"]), (&json!(code), &json!(error)));
            assert_eq!(agent.runs().len(), n + 1);
            let name = agent.runs()[n].params["dump"]["name"].clone();
            let node = wire("db").await;
            let place = crate::objects::Place::In(&node);
            assert!(s.artifacts.open(place, name.as_str().unwrap()).is_err());
        }
        assert!(agent.object_moves().is_empty());
    }

    fn refusing_agent() -> Application {
        crate::app::testing_with(|s| {
            // A gzipped dump reaches the load and is malformed; the node fails before it loads a plain one.
            let agent = crate::bus::fake::Agent::new(|_, params| {
                if params["dump"]["name"].as_str().unwrap().ends_with(".gz") {
                    Ok(json!({
                        "outcome": "failed", "database_state": "unchanged", "exit_code": 1,
                        "bytes_read": 0, "tables": 0, "error": "invalid gzip header",
                    }))
                } else {
                    Err("the node could not start the load".into())
                }
            });
            s.bus = std::sync::Arc::new(
                crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent),
            );
        })
    }

    #[laravel::test(app = refusing_agent)]
    async fn a_failed_import_deletes_its_dump_and_frees_the_database(app: Application) {
        let s = state(&app).await;
        reachable_database(&s).await;
        let agent = s.bus.agent().unwrap().clone();
        for (dump, detail) in [
            (&b"\x1f\x8bnot gzip"[..], "invalid gzip header"),
            (&b"SELECT 1;"[..], "the node could not start the load"),
        ] {
            let op = upload(&s, dump).await;
            let done = finished(&s, op["id"].as_str().unwrap()).await;
            assert_eq!(done["status"], "failed", "{done}");
            assert_eq!(done["error_code"], "database.import_failed", "{done}");
            assert!(done["error"].as_str().unwrap().contains(detail), "{done}");
            assert_eq!(agent.stored_object_count(), 0);
            assert!(!busy(
                &s,
                &ddb::get_database("shop").await.unwrap().unwrap()
            ));
        }
        assert_eq!(agent.runs().len(), 2);

        // An offline node takes no dump.
        crate::presence::test_seen("db", "0.1.0", Utc::now() - chrono::Duration::minutes(5))
            .await
            .unwrap();
        let moves = agent.object_moves();
        let res = s
            .app
            .request(Method::POST, "/api/v1/database-connections/shop/import")
            .body(b"SELECT 1;".as_slice())
            .await;
        assert_eq!(res.status(), StatusCode::CONFLICT);
        assert!(
            res.text().contains("database.node_offline"),
            "{}",
            res.text()
        );
        assert_eq!(agent.object_moves(), moves);
        assert_eq!(agent.runs().len(), 2);
    }

    /// A dump can take as long to arrive as its node's agent takes to become the node's identity. Whichever way it goes, all of it is
    /// there for the order, which then goes to the identity.
    #[laravel::test(app = loading_agent)]
    async fn a_dump_that_arrives_while_its_node_moves_is_there_for_the_order(app: Application) {
        use crate::db::node_wire;

        let s = state(&app).await;
        reachable_database(&s).await;
        let agent = s.bus.agent().unwrap().clone();
        let id = crate::db::node_ids::require("db").await.unwrap();
        for ready in [true, false] {
            if ready {
                crate::bulk::test_ready(&s, &["db"]).await;
            } else {
                crate::bulk::test_report(&s, "db", true, None);
            }
            node_wire::test_legacy("db", None).await;
            agent.hold_kind(action::DATABASE_IMPORT);
            let before = agent.runs().len();
            let (parts, body) = tokio::sync::mpsc::unbounded_channel::<io::Result<Bytes>>();
            // The upload has its first part once it asks for the second.
            let begun = std::sync::Arc::new(tokio::sync::Notify::new());
            let begins = std::sync::Arc::clone(&begun);
            let body = futures::stream::unfold((body, 0), move |(mut body, asked)| {
                if asked == 1 {
                    begins.notify_one();
                }
                async move { Some((body.recv().await?, (body, asked + 1))) }
            });
            parts.send(Ok(Bytes::from_static(b"SELECT 1;\n"))).unwrap();
            let state: Inject<AppState> = std::sync::Arc::new((*s).clone()).into();
            let request = import(
                state,
                Path("shop".into()),
                Body::from_stream(Box::pin(body)),
            );
            let limit = std::time::Duration::from_secs(10);
            let moves = async {
                let begun = tokio::time::timeout(limit, begun.notified());
                begun.await.expect("the upload begins");
                node_wire::begin_cutover(id).await.unwrap();
                parts.send(Ok(Bytes::from_static(b"SELECT 2;\n"))).unwrap();
                drop(parts);
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                assert_eq!(agent.runs().len(), before, "no order goes to the name");
                assert!(node_wire::finish_cutover(id, "db").await.unwrap());
            };
            let (response, ()) = tokio::join!(request, moves);
            let response = response.unwrap();
            assert_eq!(response.status(), StatusCode::ACCEPTED);
            let accepted = axum::body::to_bytes(response.into_body(), 1 << 20).await;
            let accepted: Value = serde_json::from_slice(&accepted.unwrap()).unwrap();
            agent.wait_for_held_receipt().await;
            let dump = agent.runs()[before].params["dump"].clone();
            let name = dump["name"].as_str().unwrap();
            if ready {
                let place = crate::objects::Place::In(&id.to_string());
                let (_, stored) = s.artifacts.open(place, name).unwrap();
                assert_eq!(dump["size"], stored.bytes);
            } else {
                assert_eq!(agent.sent(name).unwrap(), b"SELECT 1;\nSELECT 2;\n");
            }
            s.bus.release_held();
            // The database takes the next import once this one ended.
            let done = finished(&s, accepted["data"]["id"].as_str().unwrap()).await;
            assert_eq!(done["status"], "succeeded", "{done}");
        }
    }

    /// An upload past the limit or cut off fails the store, says why, and leaves no object.
    #[laravel::test(app = loading_agent)]
    async fn an_oversized_or_broken_upload_stores_nothing(app: Application) {
        let s = state(&app).await;
        reachable_database(&s).await;
        let mut oversized = Upload::new(chunks(&[b"SELECT 1;"]));
        oversized.size = DUMP_MAX;
        let cut = [
            Ok(Bytes::from_static(b"SELECT")),
            Err(axum::Error::new(io::Error::other("connection reset"))),
        ];
        let mut broken =
            Upload::new(Body::from_stream(futures::stream::iter(cut)).into_data_stream());
        for (upload, flags) in [
            (&mut oversized, (true, false)),
            (&mut broken, (false, true)),
        ] {
            for carrier in [Carrier::Nats, Carrier::Bulk] {
                store(&s, carrier, "db", "dump.sql", upload)
                    .await
                    .unwrap_err();
                assert_eq!((upload.too_large, upload.failed), flags, "{carrier:?}");
            }
            let node = wire("db").await;
            let place = crate::objects::Place::In(&node);
            assert!(s.artifacts.open(place, "dump.sql").is_err());
        }
        let agent = s.bus.agent().unwrap();
        assert_eq!(agent.stored_object_count(), 0);
        assert!(agent.object_moves().is_empty());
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
            assert!(err.message().starts_with(&format!("{code}: ")), "{err}");
            assert!(
                err.message().contains(&format!("database_state {state}")),
                "{err}"
            );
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
        let id = orbit_hub_test_support::databases::active_database().await;
        let d = || async { ddb::get_database("shop").await.unwrap().unwrap() };
        // An empty body is no dump; the refusal comes before anything is stored.
        let res = send(b"").await;
        assert_eq!(res.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert!(res.text().contains("database.import_too_large"));
        assert!(!busy(&s, &d().await));
        // A second import waits for the first.
        let first = s.locks.try_claim([key(&d().await)]).unwrap();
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
