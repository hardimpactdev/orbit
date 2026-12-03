//! The two-phase record-only Cluster Router Unset writer.
use std::{
    fs::File,
    io,
    path::{Path, PathBuf},
    process::ExitCode,
    sync::Arc,
    time::Duration,
};

use laravel::{
    Application,
    db::sqlx::{self, Connection, Sqlite, SqliteConnection, pool::PoolConnection},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
    sync::Mutex,
    time::timeout,
};

use crate::writable_gateway::{
    Identity, StorePin, canonical_file, matches_open_writer, unqualified, verify_lock,
};
use crate::{bind_private, unix_descriptor};

const KIND: &str = "cluster.router_unset";
const PREPARE_LIMIT: u64 = 4096;
const APPLY_LIMIT: u64 = 4_194_304;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Prepare {
    cluster_id: i64,
    assignment_id: i64,
    request_id: String,
    key: String,
    fingerprint: String,
    store: StorePin,
}

impl Prepare {
    fn valid(&self) -> bool {
        self.cluster_id > 0
            && self.assignment_id > 0
            && uuid::Uuid::parse_str(&self.request_id).is_ok()
            && (1..=128).contains(&self.key.len())
            && self
                .key
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._:-".contains(&byte))
            && self.fingerprint.len() == 64
            && self
                .fingerprint
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit())
    }
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum Frame {
    Apply(Apply),
    Abort { abort: bool },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Apply {
    root: i64,
    version: i64,
    input_json: String,
    write_nodes: Vec<i64>,
}

#[derive(Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
enum Answer {
    Ready,
    Created { id: i64 },
    Replay { id: i64 },
    Declined,
    IdempotencyConflict,
    VersionDeprecated,
    WriterUnavailable,
}

struct Writer {
    main: PathBuf,
    identity: Identity,
    connection: Mutex<Option<PoolConnection<Sqlite>>>,
}

impl Writer {
    async fn open(main: &Path) -> laravel::Result<Self> {
        let identity = Identity::from(&canonical_file(main)?);
        let mut connection = laravel::db::connection_for::<Sqlite>("gateway")?
            .acquire()
            .await?;
        if !matches_open_writer(&mut connection, main, identity).await? {
            return Err(unqualified().into());
        }
        sqlx::query("PRAGMA foreign_keys=ON")
            .execute(&mut *connection)
            .await?;
        sqlx::query("PRAGMA busy_timeout=1000")
            .execute(&mut *connection)
            .await?;
        let wal: String = sqlx::query_scalar("PRAGMA journal_mode")
            .fetch_one(&mut *connection)
            .await?;
        let foreign_keys: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
            .fetch_one(&mut *connection)
            .await?;
        let tables: i64 = sqlx::query_scalar("SELECT count(*) FROM sqlite_schema WHERE type='table' AND name IN
            ('operations','operation_idempotency_aliases','deprecated_operation_versions','clusters','nodes','node_roles','routes','rust_firewall_notices','rust_cluster_router_unset_notices')")
            .fetch_one(&mut *connection).await?;
        let triggers: i64 = sqlx::query_scalar("SELECT count(*) FROM sqlite_schema WHERE type='trigger' AND tbl_name='operations'
            AND name IN ('operations_version_admission','operations_version_immutable','operations_version_reopen')")
            .fetch_one(&mut *connection).await?;
        if !wal.eq_ignore_ascii_case("wal") || foreign_keys != 1 || tables != 9 || triggers != 3 {
            return Err(unqualified().into());
        }
        sqlx::query("SELECT write_nodes FROM operations LIMIT 0")
            .execute(&mut *connection)
            .await?;
        Ok(Self {
            main: main.into(),
            identity,
            connection: Mutex::new(Some(connection)),
        })
    }

    async fn clear(&self, stream: &mut BufReader<UnixStream>, request: &Prepare) -> Answer {
        if request.store.identity() != Some(self.identity) {
            return Answer::WriterUnavailable;
        }
        let Ok(mut retained) = timeout(Duration::from_secs(5), self.connection.lock()).await else {
            return Answer::WriterUnavailable;
        };
        let Some(connection) = retained.as_mut() else {
            return Answer::WriterUnavailable;
        };
        if !matches!(
            matches_open_writer(connection, &self.main, self.identity).await,
            Ok(true)
        ) {
            return Answer::WriterUnavailable;
        }
        match transaction(connection, stream, request).await {
            Ok(answer) => answer,
            Err(error) => {
                tracing::error!(
                    request_id = request.request_id,
                    "Cluster Router writer failed: {error}"
                );
                // SQLx can queue rollback. Drain/close before the FLOCK file description leaves serve_one.
                if let Some(connection) = retained.take() {
                    let _ = connection.close().await;
                }
                Answer::WriterUnavailable
            }
        }
    }
}

async fn transaction(
    connection: &mut SqliteConnection,
    stream: &mut BufReader<UnixStream>,
    request: &Prepare,
) -> sqlx::Result<Answer> {
    let mut tx = connection.begin_with("BEGIN IMMEDIATE").await?;
    if respond(stream.get_mut(), Answer::Ready).await.is_err() {
        tx.rollback().await?;
        return Ok(Answer::WriterUnavailable);
    }
    let response = match timeout(
        Duration::from_secs(12),
        receive_frame::<Frame>(stream, APPLY_LIMIT),
    )
    .await
    {
        Ok(Ok(Frame::Apply(apply))) => record(&mut tx, request, apply).await,
        Ok(Ok(Frame::Abort { abort: true })) => Ok(Answer::Declined),
        _ => Ok(Answer::WriterUnavailable),
    };
    match response {
        Ok(answer @ Answer::Created { .. }) => {
            tx.commit().await?;
            Ok(answer)
        }
        result => {
            tx.rollback().await?;
            match result {
                Err(sqlx::Error::Database(ref error))
                    if error.message() == "operation.version_deprecated" =>
                {
                    Ok(Answer::VersionDeprecated)
                }
                other => other,
            }
        }
    }
}

async fn record(
    db: &mut SqliteConnection,
    request: &Prepare,
    apply: Apply,
) -> sqlx::Result<Answer> {
    let saved: Option<(i64, Option<String>)> = sqlx::query_as(
        "SELECT id, idempotency_fingerprint FROM operations WHERE kind=? AND idempotency_key=?",
    )
    .bind(KIND)
    .bind(&request.key)
    .fetch_optional(&mut *db)
    .await?;
    let saved = match saved {
        Some(_) => saved,
        None => sqlx::query_as("SELECT o.id, a.fingerprint FROM operation_idempotency_aliases a JOIN operations o ON o.id=a.operation_id WHERE a.kind=? AND a.key=?")
            .bind(KIND).bind(&request.key).fetch_optional(&mut *db).await?,
    };
    if let Some((id, fingerprint)) = saved {
        return Ok(
            if fingerprint.as_deref() == Some(request.fingerprint.as_str()) {
                Answer::Replay { id }
            } else {
                Answer::IdempotencyConflict
            },
        );
    }
    let cluster = request.cluster_id;
    let assignment = request.assignment_id;
    let Ok(input) = serde_json::from_str::<Value>(&apply.input_json) else {
        return Ok(Answer::WriterUnavailable);
    };
    if apply.version != 1 || apply.root <= 0 || !bound_input(&input, request, &apply) {
        return Ok(Answer::WriterUnavailable);
    }
    let current: Vec<(i64, i64, String, Option<String>, Option<String>)> = sqlx::query_as("SELECT id,node_id,status,failed_step,error_code FROM node_roles WHERE cluster_id=? AND role='router' ORDER BY id")
        .bind(cluster).fetch_all(&mut *db).await?;
    let eligible: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM clusters c JOIN nodes n ON n.cluster_id=c.id
        WHERE c.id=? AND c.state='inactive' AND c.tld IS NULL AND n.id=? AND n.status='active')
        AND NOT EXISTS (SELECT 1 FROM routes WHERE cluster_id=?)
        AND NOT EXISTS (SELECT 1 FROM operations
            WHERE (target_type='cluster_router' AND target_id=? OR kind LIKE 'route.%')
            AND status IN ('queued','running','waiting','interrupted'))
        AND NOT EXISTS (SELECT 1 FROM operations WHERE kind='node.role_remove' AND target_type='node'
            AND target_id=? AND status IN ('queued','running','waiting','interrupted'))",
    )
    .bind(cluster)
    .bind(apply.root)
    .bind(cluster)
    .bind(cluster)
    .bind(apply.root)
    .fetch_one(&mut *db)
    .await?;
    if !eligible || current != [(assignment, apply.root, String::from("active"), None, None)] {
        return Ok(Answer::WriterUnavailable);
    }
    let participants = input["participant_node_ids"]
        .as_array()
        .expect("validated participants");
    for node in participants {
        let present: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM nodes WHERE id=?)")
            .bind(node.as_i64())
            .fetch_one(&mut *db)
            .await?;
        if !present {
            return Ok(Answer::WriterUnavailable);
        }
    }
    let deprecated: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM deprecated_operation_versions WHERE kind=? AND version=?)",
    )
    .bind(KIND)
    .bind(apply.version)
    .fetch_one(&mut *db)
    .await?;
    if deprecated {
        return Ok(Answer::VersionDeprecated);
    }
    let write_nodes = json!(apply.write_nodes).to_string();
    let id: i64 = sqlx::query_scalar("INSERT INTO operations (kind,target_type,target_id,node_id,input,write_nodes,state,status,sequence,attempts,triggered_by,request_id,idempotency_key,idempotency_fingerprint,operation_version,child_versions,created_at,updated_at)
        VALUES (?, 'cluster_router', ?, ?, ?, ?, '[]', 'queued', 1, 0, 'operator', ?, ?, ?, ?, '[]', datetime('now'), datetime('now')) RETURNING id")
        .bind(KIND).bind(cluster).bind(apply.root).bind(&apply.input_json).bind(write_nodes).bind(&request.request_id).bind(&request.key)
        .bind(&request.fingerprint).bind(apply.version).fetch_one(&mut *db).await?;
    let created = operation_snapshot(db, id, "operation.created").await?;
    let state = json!({"swamp_start":{"key":format!("operation:{id}"),"workflow":"operation-cluster-router-unset"}});
    let result = json!({"ready":true,"selected":true,"cleanup_complete":true});
    sqlx::query("UPDATE operations SET status='succeeded',sequence=2,state=?,result=?,started_at=datetime('now'),finished_at=datetime('now'),updated_at=datetime('now') WHERE id=?")
        .bind(state.to_string()).bind(result.to_string()).bind(id).execute(&mut *db).await?;
    let updated = operation_snapshot(db, id, "operation.updated").await?;
    sqlx::query("UPDATE node_roles SET status='removing',failed_step='cleanup',updated_at=datetime('now') WHERE id=?")
        .bind(assignment).execute(&mut *db).await?;
    let removed = sqlx::query(
        "DELETE FROM node_roles WHERE id=? AND cluster_id=? AND role='router' AND node_id=?",
    )
    .bind(assignment)
    .bind(cluster)
    .bind(apply.root)
    .execute(&mut *db)
    .await?;
    if removed.rows_affected() != 1 {
        return Ok(Answer::WriterUnavailable);
    }
    sqlx::query("INSERT INTO rust_cluster_router_unset_notices (operation_id,cluster_id,created_notice_id,updated_notice_id) VALUES (?,?,?,?)")
        .bind(id).bind(cluster).bind(created).bind(updated).execute(&mut *db).await?;
    Ok(Answer::Created { id })
}

async fn operation_snapshot(
    db: &mut SqliteConnection,
    id: i64,
    notice_type: &str,
) -> sqlx::Result<i64> {
    sqlx::query_scalar(
        "INSERT INTO rust_firewall_notices (type, fleet, notice)
         SELECT ?, 1, json_object('id',id,'kind',kind,'target_type',target_type,
            'target_id',target_id,'status',status,'sequence',sequence,'current_step',current_step)
         FROM operations WHERE id=? RETURNING id",
    )
    .bind(notice_type)
    .bind(id)
    .fetch_one(db)
    .await
}

fn bound_input(input: &Value, request: &Prepare, apply: &Apply) -> bool {
    let router = &input["cluster_router"];
    input["cluster_id"] == request.cluster_id
        && router["cluster_id"] == request.cluster_id
        && input["assignment_ids"] == json!([request.assignment_id])
        && router["candidate"].is_null()
        && router["old_nodes"].as_array().is_some_and(|nodes| {
            nodes.len() == 1
                && nodes[0]["assignment_id"] == request.assignment_id
                && nodes[0]["node_id"] == apply.root
        })
        && input["node_ids"].as_array().and_then(|nodes| nodes.first()) == Some(&json!(apply.root))
        && input["participant_node_ids"]
            .as_array()
            .is_some_and(|nodes| {
                nodes.contains(&json!(apply.root))
                    && nodes
                        .windows(2)
                        .all(|pair| pair[0].as_i64() < pair[1].as_i64())
                    && nodes
                        .iter()
                        .all(|node| node.as_i64().is_some_and(|id| id > 0))
                    && apply
                        .write_nodes
                        .iter()
                        .all(|id| nodes.contains(&json!(id)))
            })
        && apply.write_nodes.windows(2).all(|pair| pair[0] < pair[1])
        && [
            "check_nodes",
            "retire_nodes",
            "cleanup",
            "leaves",
            "lan_remove",
        ]
        .into_iter()
        .all(|key| input["cluster_router_plan"][key] == json!([]))
}

async fn receive_frame<T: serde::de::DeserializeOwned>(
    stream: &mut BufReader<UnixStream>,
    limit: u64,
) -> io::Result<T> {
    let mut frame = Vec::new();
    stream.take(limit + 1).read_until(b'\n', &mut frame).await?;
    if frame.last() != Some(&b'\n') || frame.len() as u64 > limit {
        return Err(unqualified());
    }
    serde_json::from_slice(&frame).map_err(io::Error::other)
}

async fn respond(stream: &mut UnixStream, answer: Answer) -> io::Result<()> {
    let mut frame = serde_json::to_vec(&answer)?;
    frame.push(b'\n');
    timeout(Duration::from_secs(1), stream.write_all(&frame)).await?
}

async fn serve_one(
    mut stream: UnixStream,
    writer: Arc<Writer>,
    lock_root: Arc<PathBuf>,
) -> io::Result<()> {
    let lock = File::from(
        timeout(
            Duration::from_secs(5),
            unix_descriptor::receive(&mut stream),
        )
        .await??,
    );
    let mut stream = BufReader::new(stream);
    let request: Prepare = timeout(
        Duration::from_secs(5),
        receive_frame(&mut stream, PREPARE_LIMIT),
    )
    .await??;
    if !request.valid() {
        return Err(unqualified());
    }
    verify_lock(
        &lock,
        &lock_root,
        &format!("cluster-{}.lock", request.cluster_id),
    )?;
    let answer = writer.clear(&mut stream, &request).await;
    drop(lock);
    respond(stream.get_mut(), answer).await
}

pub(crate) fn serve(
    app: io::Result<Application>,
    socket: &Path,
    main: &Path,
    lock_root: PathBuf,
) -> ExitCode {
    let started = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .and_then(|runtime| {
            runtime.block_on(async {
                let app = app?;
                app.boot().await.map_err(io::Error::other)?;
                let writer = Arc::new(
                    app.scope(async || Writer::open(main).await)
                        .await
                        .map_err(io::Error::other)?,
                );
                let (listener, _guard) = bind_private(socket)?;
                let lock_root = Arc::new(lock_root);
                loop {
                    let (stream, _) = listener.accept().await?;
                    tokio::spawn(serve_one(stream, writer.clone(), lock_root.clone()));
                }
            })
        });
    match started {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("private Cluster Router writer: {error}");
            ExitCode::FAILURE
        }
    }
}
