use axum::{
    Json,
    body::Bytes,
    extract::{Extension, Path, rejection::JsonRejection},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use laravel::container::Inject;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{ApiError, ApiResult, audit::RequestId, optional_json};
use crate::{
    AppState, access,
    hub_release::{
        self as release, Outcome,
        automation::{self, Change},
        is_hex,
        records::{self, Record, Trigger},
        release_id,
    },
};

pub(super) fn routes(route: &mut super::Api<'_>) {
    route.get(
        "hub:agent-asset:pin",
        "/hub/agent-assets/{commit}",
        release::agent_assets::pin,
    );
    route.http_only("hub:agent-asset:pin");
    route.get("hub:release:list", "/hub/releases", list);
    route.get("hub:release:show", "/hub/releases/{release}", show);
    route.post("hub:release:deploy", "/hub/releases", deploy);
    route.post(
        "hub:release:rollback",
        "/hub/releases/{release}/rollback",
        rollback,
    );
    route.get(
        "hub:auto-release:status",
        "/hub/release-automation",
        automation_status,
    );
    route.post(
        "hub:auto-release:enable",
        "/hub/release-automation/enable",
        enable,
    );
    route.post(
        "hub:auto-release:disable",
        "/hub/release-automation/disable",
        disable,
    );
    route.post(
        "hub:auto-release:resume",
        "/hub/release-automation/resume",
        resume,
    );
}

fn view(rec: Record) -> Value {
    let finished = rec.outcome.finished();
    json!({
        "id": rec.id,
        "release": release_id(&rec.sha),
        "sha": rec.sha,
        "requested": match rec.trigger {
            Trigger::Deploy | Trigger::Auto => rec.sha.as_str(),
            Trigger::Rollback => release_id(&rec.sha),
        },
        "trigger": rec.trigger,
        "force": rec.trigger == Trigger::Rollback,
        "outcome": rec.outcome,
        "finished": finished,
        "migrations_ran": false,
        "retryable": finished && rec.outcome != Outcome::Verified,
        "cleanup_paused": false,
        "snapshot": rec.snapshot,
        "previous": release_id(&rec.previous),
        "phases": {"run": {
            "operation_id": rec.operation_id,
            "status": match rec.outcome {
                Outcome::Queued => "queued",
                Outcome::Running => "running",
                Outcome::Verified => "succeeded",
                Outcome::SwitchedBack | Outcome::Failed => "failed",
            }
        }},
        "error_code": rec.error_code,
        "message": rec.message,
        "duration_ms": (rec.updated_at - rec.created_at).num_milliseconds(),
        "alert": null,
        "created_at": rec.created_at,
        "updated_at": rec.updated_at,
    })
}

fn response(data: impl serde::Serialize, request_id: &RequestId, status: StatusCode) -> Response {
    (
        status,
        Json(json!({"data": data, "meta": {"request_id": request_id.0}})),
    )
        .into_response()
}

async fn automation_status(Extension(request_id): Extension<RequestId>) -> ApiResult<Response> {
    let status = automation::state()
        .await?
        .status(&*crate::hub_release::service().await?);
    Ok(response(status, &request_id, StatusCode::OK))
}

async fn change_automation(request_id: &RequestId, change: Change) -> ApiResult<Response> {
    let status = automation::change(change)
        .await?
        .ok_or_else(|| {
            ApiError::conflict(
                "hub.release_not_paused",
                "Automatic Hub releases are not paused.",
            )
        })?
        .status(&*crate::hub_release::service().await?);
    Ok(response(status, request_id, StatusCode::OK))
}

async fn enable(Extension(request_id): Extension<RequestId>) -> ApiResult<Response> {
    change_automation(&request_id, Change::Enable).await
}

async fn disable(Extension(request_id): Extension<RequestId>) -> ApiResult<Response> {
    change_automation(&request_id, Change::Disable).await
}

async fn resume(Extension(request_id): Extension<RequestId>) -> ApiResult<Response> {
    change_automation(&request_id, Change::Resume).await
}

pub(super) async fn replay(id: Uuid, request_id: &RequestId) -> ApiResult<Response> {
    let rec = records::by_operation(id).await?.ok_or_else(|| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "Stored Hub release is missing.",
        )
    })?;
    Ok(response(view(rec), request_id, StatusCode::ACCEPTED))
}

async fn list(Extension(request_id): Extension<RequestId>) -> ApiResult<Response> {
    let items: Vec<_> = records::list().await?.into_iter().map(view).collect();
    Ok(response(items, &request_id, StatusCode::OK))
}

async fn show(
    Path(selector): Path<String>,
    Extension(request_id): Extension<RequestId>,
) -> ApiResult<Response> {
    let selector = selector.trim().to_ascii_lowercase();
    let rec = if selector.len() <= 6
        && matches!(selector.as_bytes().first(), Some(b'1'..=b'9'))
        && selector.bytes().all(|b| b.is_ascii_digit())
    {
        // At most six ASCII digits.
        records::by_id(selector.parse().expect("a six-digit positive record ID")).await?
    } else if (7..=40).contains(&selector.len()) && is_hex(&selector, selector.len()) {
        records::by_sha(&selector).await?
    } else {
        return Err(invalid_id(
            "Name a release by its record ID or by a hex SHA of 7 to 40 characters.",
        ));
    };
    let rec = rec.ok_or_else(|| {
        ApiError::new(
            StatusCode::NOT_FOUND,
            "hub.release_not_found",
            "No release record matches the selector.",
        )
    })?;
    Ok(response(view(rec), &request_id, StatusCode::OK))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Deploy {
    #[serde(default)]
    commit: String,
    #[serde(default)]
    reconcile: bool,
}

async fn deploy(
    state: Inject<AppState>,
    Extension(request_id): Extension<RequestId>,
    body: Result<Json<Deploy>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(body) = body?;
    if !is_hex(&body.commit, 40) {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "hub.release_commit_invalid",
            "The commit must be a full 40-character lowercase Git SHA.",
        ));
    }
    if body.reconcile {
        return Err(ApiError::validation(
            "reconcile",
            "Native Hub releases do not use workflow reconciliation.",
        ));
    }
    start(&state, &request_id, Request::Deploy(body.commit)).await
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Rollback {
    #[serde(default)]
    restore_database: bool,
}

async fn rollback(
    state: Inject<AppState>,
    Path(id): Path<String>,
    Extension(request_id): Extension<RequestId>,
    bytes: Bytes,
) -> ApiResult<Response> {
    if !is_hex(&id, 12) {
        return Err(invalid_id(
            "Name a retained release by its 12-character release ID.",
        ));
    }
    // Older clients send an empty JSON array for a command without inputs.
    let body: Rollback = if std::str::from_utf8(&bytes).is_ok_and(|text| text.trim() == "[]") {
        Rollback::default()
    } else {
        optional_json(&bytes)?
    };
    start(&state, &request_id, Request::Rollback(id, body)).await
}

enum Request {
    Deploy(String),
    Rollback(String, Rollback),
}

async fn start(state: &AppState, request_id: &RequestId, request: Request) -> ApiResult<Response> {
    let release = crate::hub_release::service().await?;
    let (op, record) = admit(state, &release, request, || release.settings.current()).await?;
    let mut response = response(view(record), request_id, StatusCode::ACCEPTED);
    response.extensions_mut().insert(Admitted {
        state: state.clone(),
        operation: op,
    });
    Ok(response)
}

async fn admit(
    state: &AppState,
    service: &release::Service,
    request: Request,
    current: impl Fn() -> anyhow::Result<release::Version>,
) -> ApiResult<(crate::db::Operation, Record)> {
    let guard = async || {
        if records::active().await? {
            return Err(ApiError::conflict(
                "hub.release_in_progress",
                "Another Hub release is queued or running.",
            ));
        }
        let current = current().map_err(|err| {
            tracing::debug!(%err, "Hub release layout unavailable");
            not_adopted()
        })?;
        let serving = access::hub_node(state).await?.ok_or_else(not_adopted)?;
        if matches!(&request, Request::Deploy(commit) if *commit == current.commit) {
            return Err(already_current());
        }
        // The release would restart the Hub under the converge. The last guard runs in the admission's transaction, as
        // the converge's own check for an open release does, so one of the two always sees the other.
        if release::automation::open_converge().await?.is_some() {
            return Err(ApiError::conflict(
                "operation.target_busy",
                "A node converge is in progress. Release again once it ended.",
            ));
        }
        Ok((current, serving))
    };
    // Never hold the write transaction over GitHub I/O. Repeat the guards at admission.
    if let Request::Deploy(commit) = &request {
        guard().await?;
        if service.settings.needs_download(commit) {
            let lookup = service.source.hub_published(&state.github_api, commit);
            let Ok(Ok(published)) =
                tokio::time::timeout(crate::github::release::CHECK_TIMEOUT, lookup).await
            else {
                return Err(ApiError::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "hub.release_source_unavailable",
                    "Could not check Hub publication. Retry when GitHub is available.",
                ));
            };
            if !published {
                return Err(ApiError::conflict(
                    "hub.release_not_ready",
                    "The Hub binary or checksum is missing. Retry once both are published for this commit.",
                ).with_details(json!({"retryable": true})));
            }
        }
    }

    if let Request::Rollback(id, body) = &request {
        guard().await?;
        let (settings, id) = (service.settings.clone(), id.clone());
        let reads = tokio::task::spawn_blocking(move || {
            let commit = settings.version(&id)?.commit;
            let read = |restore| settings.reads_database(&commit, restore);
            anyhow::Ok((read(false)?, read(true)?))
        })
        .await;
        // A release that cannot be read is refused below, as any that is not kept.
        if let Ok(Ok((live, backup))) = reads {
            let refusal = match (live, backup) {
                (_, false) => {
                    "The previous release is from before the Hub's records were renamed and cannot read its database."
                }
                (false, true) if !body.restore_database => {
                    "The previous release cannot read the Hub's current database. Use restore_database to put back the backup it left."
                }
                _ => "",
            };
            if !refusal.is_empty() {
                return Err(ApiError::conflict("hub.release_not_prepared", refusal));
            }
        }
    }

    super::transaction(async || {
        let (current, serving) = guard().await?;
        let (target, trigger, restore_from) = match &request {
            Request::Deploy(commit) => (commit.clone(), Trigger::Deploy, None),
            Request::Rollback(id, body) => {
                if id == release_id(&current.commit) {
                    return Err(already_current());
                }
                let last = records::verified(&current.commit)
                    .await?
                    .ok_or_else(not_prepared)?;
                if id != release_id(&last.previous) {
                    return Err(not_prepared());
                }
                let target = service.settings.version(id).map_err(|_| not_prepared())?;
                if target.commit != last.previous {
                    return Err(not_prepared());
                }
                let snapshot = if body.restore_database {
                    Some(
                        last.snapshot
                            .filter(|p| p.is_dir())
                            .ok_or_else(not_prepared)?,
                    )
                } else {
                    None
                };
                (target.commit, Trigger::Rollback, snapshot)
            }
        };
        Ok(records::admit(
            &serving,
            records::Admission {
                commit: &target,
                trigger,
                previous: &current.commit,
                restore_from,
            },
        )
        .await?)
    })
    .await
}

/// Starts after the outer middleware has saved the accepted record's activity and replay key.
#[derive(Clone)]
pub(super) struct Admitted {
    state: AppState,
    operation: crate::db::Operation,
}

impl Admitted {
    pub fn start(self) {
        release::start(&self.state, self.operation);
    }
}

fn invalid_id(message: &'static str) -> ApiError {
    ApiError::new(
        StatusCode::UNPROCESSABLE_ENTITY,
        "hub.release_id_invalid",
        message,
    )
}

fn not_adopted() -> ApiError {
    ApiError::conflict(
        "hub.release_not_adopted",
        "The Hub is not running from a managed release.",
    )
}

fn not_prepared() -> ApiError {
    ApiError::conflict(
        "hub.release_not_prepared",
        "The requested release is not the previous kept release, or its requested backup is unavailable.",
    )
}

fn already_current() -> ApiError {
    ApiError::conflict(
        "hub.release_already_current",
        "The release is already current.",
    )
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::api::tests::{HubRequests, SERVING_NODE, record_serving};

    const PATH: &str = "/api/v1/hub/releases";
    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";
    const PREVIOUS: &str = "abcdef0123456789abcdef0123456789abcdef01";

    #[laravel::test(app = crate::app::testing)]
    async fn unpublished_deploy_can_be_retried_without_a_record_or_pause(
        app: laravel::Application,
    ) {
        use axum::{
            Router,
            routing::{get, post},
        };
        use orbit_hub_test_support::github::{TEST_KEY, store_app};
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let upload = Arc::new(AtomicUsize::new(0));
        let phase = Arc::clone(&upload);
        let routes = Router::new()
            .route("/repos/hardimpactdev/orbit/installation", get(async || Json(json!({"id": 5}))))
            .route("/app/installations/5/access_tokens", post(async || Json(json!({
                "token": "fixture",
                "permissions": {"contents": "read"},
                "expires_at": (chrono::Utc::now() + chrono::TimeDelta::minutes(55)).to_rfc3339()
            }))))
            .route("/repos/hardimpactdev/orbit/releases/tags/builds-main", get(async || Json(json!({"id": 1}))))
            .route("/repos/hardimpactdev/orbit/releases/assets/1", get(async || "abc"))
            .route("/repos/hardimpactdev/orbit/releases/assets/2", get(async || {
                format!("{}  orbit-hub-{SHA}-linux-x86_64\n", "0".repeat(64))
            }))
            .route("/repos/hardimpactdev/orbit/releases/1/assets", get(move || {
                let phase = phase.load(Ordering::Relaxed);
                async move {
                    let name = format!("orbit-hub-{SHA}-linux-x86_64");
                    let binary = json!({"id": 1, "name": name, "size": 3, "state": "uploaded"});
                    let checksum = json!({"id": 2, "name": format!("{name}.sha256"), "size": 140, "state": "uploaded"});
                    match phase {
                        0 => Err(StatusCode::BAD_GATEWAY),
                        1 => Ok(Json(vec![binary])),
                        2 => Ok(Json(vec![checksum])),
                        _ => Ok(Json(vec![binary, checksum])),
                    }
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut state = (*crate::api::tests::state(&app).await).clone();
        state.github_api = format!("http://{}", listener.local_addr().unwrap()).into();
        tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
        store_app(TEST_KEY).await;
        let release = release::service().await.unwrap();
        let deploy = || {
            admit(&state, &release, Request::Deploy(SHA.into()), || {
                Ok(release::Version {
                    commit: PREVIOUS.into(),
                    sha256: "a".repeat(64),
                })
            })
        };
        let unavailable = deploy().await.err().unwrap();
        assert_eq!(unavailable.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(unavailable.code, "hub.release_source_unavailable");
        for phase in [1, 2] {
            upload.store(phase, Ordering::Relaxed);
            let missing = deploy().await.err().unwrap();
            assert_eq!(missing.status(), StatusCode::CONFLICT);
            assert_eq!(missing.code, "hub.release_not_ready");
            assert_eq!(missing.body()["error"]["details"]["retryable"], true);
        }
        assert!(records::list().await.unwrap().is_empty());
        assert!(
            crate::db::sql("SELECT 1 FROM operations")
                .unwrap()
                .select_one()
                .await
                .unwrap()
                .is_none()
        );
        app.get("/api/v1/hub/release-automation")
            .await
            .assert_json_path("data.paused", false);

        upload.store(3, Ordering::Relaxed);
        let (mut op, record) = deploy().await.unwrap();
        assert_eq!(record.operation_id, op.id);
        assert_eq!(record.sha, SHA);
        assert_eq!(record.outcome, Outcome::Queued);
        let directory = tempfile::tempdir().unwrap();
        let error = release
            .source
            .download(
                &state.github_api,
                crate::github::release::Binary::Hub,
                SHA,
                directory.path(),
            )
            .await
            .unwrap_err();
        assert_eq!(
            error,
            crate::github::GitHubError::Invalid("release asset checksum")
        );
        let failure =
            release::ResultRecord::failed("hub.release_prepare_failed", error.to_string());
        release::finish_hub_release(&mut op, Ok(json!(failure)))
            .await
            .unwrap();
        upload.store(1, Ordering::Relaxed);
        assert_eq!(deploy().await.err().unwrap().code, "hub.release_not_ready");
        assert_eq!(records::list().await.unwrap().len(), 1);
        app.get("/api/v1/hub/release-automation")
            .await
            .assert_json_path("data.pause.reason", "release_failed")
            .assert_json_path("data.pause.record", record.id);
    }

    /// The compressed Hub wins over the bare one, GitHub's first failure to serve it is retried, and the release gets
    /// the unpacked binary with that binary's own digest.
    #[laravel::test(app = crate::app::testing)]
    async fn a_compressed_hub_downloads_after_a_broken_first_attempt(app: laravel::Application) {
        use axum::{
            Router,
            routing::{get, post},
        };
        use orbit_hub_test_support::github::{TEST_KEY, store_app};
        use sha2::Digest as _;
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let mut packed = tar::Builder::new(flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::fast(),
        ));
        let mut header = tar::Header::new_gnu();
        header.set_size(9);
        header.set_mode(0o755);
        packed
            .append_data(&mut header, "orbit-hub", &b"hub bytes"[..])
            .unwrap();
        let packed = packed.into_inner().unwrap().finish().unwrap();
        let checksum = format!(
            "{:x}  orbit-hub-{SHA}-linux-x86_64.tar.gz\n",
            sha2::Sha256::digest(&packed)
        );
        let bare = format!("orbit-hub-{SHA}-linux-x86_64");
        let assets = json!([
            {"id": 1, "name": bare, "size": 3, "state": "uploaded"},
            {"id": 2, "name": format!("{bare}.sha256"), "size": 140, "state": "uploaded"},
            {"id": 3, "name": format!("{bare}.tar.gz"), "size": packed.len(), "state": "uploaded"},
            {"id": 4, "name": format!("{bare}.tar.gz.sha256"), "size": checksum.len(), "state": "uploaded"},
        ]);
        let downloads = Arc::new(AtomicUsize::new(0));
        let served = Arc::clone(&downloads);
        let repository = "/repos/hardimpactdev/orbit";
        let routes = Router::new()
            .route(&format!("{repository}/installation"), get(async || Json(json!({"id": 5}))))
            .route("/app/installations/5/access_tokens", post(async || Json(json!({
                "token": "fixture",
                "permissions": {"contents": "read"},
                "expires_at": (chrono::Utc::now() + chrono::TimeDelta::minutes(55)).to_rfc3339()
            }))))
            .route(&format!("{repository}/releases/tags/builds-main"), get(async || Json(json!({"id": 1}))))
            .route(&format!("{repository}/releases/1/assets"), get(async move || Json(assets)))
            .route(&format!("{repository}/releases/assets/3"), get(async move || {
                if served.fetch_add(1, Ordering::Relaxed) == 0 {
                    Err(StatusCode::BAD_GATEWAY)
                } else {
                    Ok(packed)
                }
            }))
            .route(&format!("{repository}/releases/assets/4"), get(async move || checksum));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
        store_app(TEST_KEY).await;
        let release = app.resolve::<release::Service>().await;
        let directory = tempfile::tempdir().unwrap();
        let hub = release
            .source
            .download(
                &api,
                crate::github::release::Binary::Hub,
                SHA,
                directory.path(),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(std::fs::read(hub.file.path()).unwrap(), b"hub bytes");
        assert_eq!(
            hub.sha256,
            format!("{:x}", sha2::Sha256::digest(b"hub bytes"))
        );
        assert_eq!(downloads.load(Ordering::Relaxed), 2);
    }

    /// The Hub serving `SHA`, deployed over `PREVIOUS` with the backup `snapshot`.
    async fn deployed(snapshot: std::path::PathBuf) {
        let (mut op, _) = crate::db::transaction(async |_| {
            records::admit(
                SERVING_NODE,
                records::Admission {
                    commit: SHA,
                    trigger: Trigger::Deploy,
                    previous: PREVIOUS,
                    restore_from: None,
                },
            )
            .await
        })
        .await
        .unwrap();
        let verified = release::ResultRecord {
            outcome: Outcome::Verified,
            error_code: None,
            message: None,
            snapshot: Some(snapshot),
        };
        release::finish_hub_release(&mut op, Ok(json!(verified)))
            .await
            .unwrap();
    }

    /// `refused` answers what a release admission is refused with, while a converge is queued and while it runs. Once it
    /// ended, the caller's own admissions show that nothing is left in the way.
    async fn under_open_converges(refused: impl AsyncFn() -> ApiError) {
        orbit_hub_core::testing::ensure_node("n1").await;
        for status in ["queued", "running"] {
            let converge = crate::operations::record("n1", "node.converge", json!({}))
                .await
                .unwrap();
            let set = async |status: &str| {
                crate::db::sql("UPDATE operations SET status = ?2 WHERE id = ?1")
                    .unwrap()
                    .bind(converge.id.to_string())
                    .bind(status)
                    .update()
                    .await
                    .unwrap();
            };
            set(status).await;
            let error = refused().await;
            assert_eq!(error.status(), StatusCode::CONFLICT, "{status}");
            assert_eq!(error.code, "operation.target_busy", "{status}");
            set("succeeded").await;
        }
    }

    fn serving_version() -> anyhow::Result<release::Version> {
        Ok(release::Version {
            commit: SHA.into(),
            sha256: "a".repeat(64),
        })
    }

    #[laravel::test(app = crate::app::testing)]
    async fn rollback_admits_the_previous_release_with_or_without_its_backup(
        app: laravel::Application,
    ) {
        use orbit_ext_tasks::project_observations;
        use orbit_hub_core::db::hub_names::MIGRATION;

        record_serving().await;
        let state = crate::api::tests::state(&app).await;
        // The releases retained in one folder: `PREVIOUS` with `binary`.
        let retained = async |dir: &std::path::Path, binary: &str| {
            let mut service = (*release::service().await.unwrap()).clone();
            service.settings = service.settings.with_releases_in(dir);
            service.settings.retain_release(PREVIOUS, binary.as_bytes());
            service
        };
        let rollback = async |service: &release::Service, id: &str, restore_database: bool| {
            let request = Request::Rollback(id.into(), Rollback { restore_database });
            admit(&state, service, request, serving_version).await
        };
        let refused = async |service: &release::Service, id: &str, restore_database: bool| {
            let error = rollback(service, id, restore_database).await.err().unwrap();
            assert_eq!(error.status(), StatusCode::CONFLICT);
            error
        };
        let id = release_id(PREVIOUS);

        let dir = tempfile::tempdir().unwrap();
        let present = format!("hub {MIGRATION} {}", project_observations::MIGRATION);
        let current = retained(dir.path(), &present).await;
        // No verified release says what this Hub replaced.
        let error = refused(&current, id, false).await;
        assert_eq!(error.code, "hub.release_not_prepared");

        let snapshot = dir.path().join("snapshot");
        deployed(snapshot.clone()).await;
        let error = refused(&current, release_id(SHA), false).await;
        assert_eq!(error.code, "hub.release_already_current");
        for (id, restore_database) in [("0".repeat(12).as_str(), false), (id, true)] {
            // Another release than the previous one, then a backup that is gone.
            let error = refused(&current, id, restore_database).await;
            assert_eq!(error.code, "hub.release_not_prepared");
        }
        std::fs::create_dir(&snapshot).unwrap();
        // A release from before the rename reads neither the current database nor a backup.
        let former_dir = tempfile::tempdir().unwrap();
        let former = retained(former_dir.path(), "hub before the rename").await;
        for restore_database in [false, true] {
            let error = refused(&former, id, restore_database).await;
            assert_eq!(error.code, "hub.release_not_prepared");
            assert!(
                error.message.contains("records were renamed"),
                "{}",
                error.message
            );
        }
        // One from before the observations were rebuilt cannot read those either, so it needs the backup it left.
        let flat_dir = tempfile::tempdir().unwrap();
        let flat = retained(flat_dir.path(), &format!("hub {MIGRATION}")).await;
        let error = refused(&flat, id, false).await;
        assert_eq!(error.code, "hub.release_not_prepared");
        assert!(
            error.message.contains("restore_database"),
            "{}",
            error.message
        );
        assert!(flat.settings.reads_database(PREVIOUS, true).unwrap());
        assert_eq!(records::list().await.unwrap().len(), 1);

        for restore_database in [false, true] {
            under_open_converges(async || {
                let error = refused(&current, id, restore_database).await;
                assert_eq!(records::list().await.unwrap().len(), 1);
                error
            })
            .await;
        }
        for (service, restore_from) in [
            (&current, None),
            (&current, Some(snapshot.clone())),
            (&flat, Some(snapshot)),
        ] {
            let (mut op, record) = rollback(service, id, restore_from.is_some()).await.unwrap();
            assert_eq!(op.kind, release::KIND);
            assert_eq!(op.node, SERVING_NODE);
            assert_eq!(
                op.input,
                json!({"commit": PREVIOUS, "trigger": "rollback", "restore_database": restore_from.is_some()})
            );
            assert_eq!(record.operation_id, op.id);
            assert_eq!(
                (record.sha.as_str(), record.previous.as_str()),
                (PREVIOUS, SHA)
            );
            assert_eq!(record.trigger, Trigger::Rollback);
            assert_eq!(record.outcome, Outcome::Queued);
            assert_eq!(record.restore_from, restore_from);
            app.get("/api/v1/hub/release-automation")
                .await
                .assert_json_path("data.pause.reason", "rollback")
                .assert_json_path("data.pause.record", record.id);

            // An open release refuses the next one.
            let error = refused(&current, id, false).await;
            assert_eq!(error.code, "hub.release_in_progress");
            let failure =
                release::ResultRecord::failed("hub.release_prepare_failed", "test".into());
            release::finish_hub_release(&mut op, Ok(json!(failure)))
                .await
                .unwrap();
        }
    }

    /// A deploy can name an earlier release too. One that cannot read the database ends before anything is switched.
    #[laravel::test(app = crate::app::testing)]
    async fn preparation_refuses_a_release_that_cannot_read_the_database(
        app: laravel::Application,
    ) {
        use orbit_ext_tasks::project_observations;
        use orbit_hub_core::db::hub_names::MIGRATION;

        record_serving().await;
        let state = crate::api::tests::state(&app).await;
        let mut refusals = Vec::new();
        for binary in [
            format!("hub {MIGRATION}"),
            format!("hub {MIGRATION} {}", project_observations::MIGRATION),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let mut service = (*release::service().await.unwrap()).clone();
            service.settings = service.settings.with_releases_in(dir.path());
            service.settings.retain_release(PREVIOUS, binary.as_bytes());
            let request = Request::Deploy(PREVIOUS.into());
            let (mut op, record) = admit(&state, &service, request, serving_version)
                .await
                .unwrap();
            refusals.push(release::unprepared(&service, &state.github_api, &record).await);
            let failure =
                release::ResultRecord::failed("hub.release_prepare_failed", "test".into());
            release::finish_hub_release(&mut op, Ok(json!(failure)))
                .await
                .unwrap();
        }
        let cannot_read = |refusal: &Option<String>| {
            let refusal = refusal.as_ref();
            refusal.is_some_and(|refusal| refusal.contains("cannot read"))
        };
        assert!(cannot_read(&refusals[0]), "{refusals:?}");
        // The other one gets as far as the backup, which the test has no keys for.
        assert!(!cannot_read(&refusals[1]), "{refusals:?}");
    }

    /// A retained release needs no download, so its deploy is admitted without asking GitHub.
    #[laravel::test(app = crate::app::testing)]
    async fn deploy_admits_a_retained_release_and_refuses_the_serving_one(
        app: laravel::Application,
    ) {
        record_serving().await;
        let state = crate::api::tests::state(&app).await;
        let dir = tempfile::tempdir().unwrap();
        let mut service = (*release::service().await.unwrap()).clone();
        service.settings = service.settings.with_releases_in(dir.path());
        service.settings.retain_release(PREVIOUS, b"hub");
        let deploy = |commit: &str| {
            admit(
                &state,
                &service,
                Request::Deploy(commit.into()),
                serving_version,
            )
        };
        let error = deploy(SHA).await.err().unwrap();
        assert_eq!(error.code, "hub.release_already_current");
        assert!(records::list().await.unwrap().is_empty());

        under_open_converges(async || {
            let error = deploy(PREVIOUS).await.err().unwrap();
            assert!(records::list().await.unwrap().is_empty());
            error
        })
        .await;
        let (op, record) = deploy(PREVIOUS).await.unwrap();
        assert_eq!(
            op.input,
            json!({"commit": PREVIOUS, "trigger": "deploy", "restore_database": false})
        );
        assert_eq!(record.operation_id, op.id);
        assert_eq!(
            (record.sha.as_str(), record.previous.as_str()),
            (PREVIOUS, SHA)
        );
        assert_eq!(record.trigger, Trigger::Deploy);
        assert_eq!(record.outcome, Outcome::Queued);
    }

    #[laravel::test(app = crate::app::testing)]
    async fn release_requests_are_refused_before_a_record(app: laravel::Application) {
        record_serving().await;
        let rollback = |id: &str| format!("{PATH}/{id}/rollback");
        let id = release_id(PREVIOUS);
        for (path, body, status, code) in [
            (
                PATH.to_owned(),
                json!({"commit": SHA, "reconcile": true}),
                StatusCode::UNPROCESSABLE_ENTITY,
                "validation.failed",
            ),
            (
                rollback("previous"),
                json!({}),
                StatusCode::UNPROCESSABLE_ENTITY,
                "hub.release_id_invalid",
            ),
            (
                rollback(id),
                json!({"restore": true}),
                StatusCode::UNPROCESSABLE_ENTITY,
                "validation.failed",
            ),
            // The test binary runs outside any managed release.
            (
                PATH.to_owned(),
                json!({"commit": SHA, "reconcile": false}),
                StatusCode::CONFLICT,
                "hub.release_not_adopted",
            ),
            (
                rollback(id),
                json!({"restore_database": true}),
                StatusCode::CONFLICT,
                "hub.release_not_adopted",
            ),
        ] {
            let response = app.post(&path).json(&body).await;
            response
                .assert_status(status)
                .assert_json_path("error.code", code);
            if body["reconcile"] == true {
                let body: Value = serde_json::from_str(&response.text()).unwrap();
                assert!(body["error"]["details"]["reconcile"].is_array(), "{body}");
            }
        }
        assert!(records::list().await.unwrap().is_empty());
        assert_eq!(crate::api::tests::operation_count().await, 0);
    }

    #[laravel::test(app = crate::app::testing)]
    async fn rollback_pause_survives_enable_and_disable_until_resume(app: laravel::Application) {
        const AUTOMATION: &str = "/api/v1/hub/release-automation";
        record_serving().await;
        app.get(AUTOMATION)
            .await
            .assert_ok()
            .assert_json_path("data.enabled", false)
            .assert_json_path("data.paused", false)
            .assert_json_path("data.current_release", json!(null));
        app.post(format!("{AUTOMATION}/enable"))
            .await
            .assert_ok()
            .assert_json_path("data.enabled", true);
        let (_, record) = crate::db::transaction(async |_| {
            records::admit(
                SERVING_NODE,
                records::Admission {
                    commit: PREVIOUS,
                    trigger: Trigger::Rollback,
                    previous: SHA,
                    restore_from: None,
                },
            )
            .await
        })
        .await
        .unwrap();
        app.get(AUTOMATION)
            .await
            .assert_ok()
            .assert_json_path("data.pause.reason", "rollback")
            .assert_json_path("data.pause.record", record.id);
        app.post(format!("{AUTOMATION}/disable"))
            .await
            .assert_ok()
            .assert_json_path("data.enabled", false)
            .assert_json_path("data.paused", true);
        app.post(format!("{AUTOMATION}/enable"))
            .await
            .assert_ok()
            .assert_json_path("data.enabled", true)
            .assert_json_path("data.paused", true);
        app.post(format!("{AUTOMATION}/resume"))
            .await
            .assert_ok()
            .assert_json_path("data.enabled", true)
            .assert_json_path("data.paused", false);
        app.post(format!("{AUTOMATION}/resume"))
            .await
            .assert_status(StatusCode::CONFLICT)
            .assert_json_path("error.code", "hub.release_not_paused");
        let activity = crate::db::activities::list(
            &crate::db::activities::Filter {
                command: Some("hub:auto-release:resume"),
                ..Default::default()
            },
            3,
        )
        .await
        .unwrap();
        assert_eq!(activity.len(), 2);
    }

    #[laravel::test(app = crate::app::testing)]
    async fn release_routes_use_the_record_contract_and_refuse_a_second_release(
        app: laravel::Application,
    ) {
        record_serving().await;
        app.post(PATH)
            .json(json!({"commit": "short"}))
            .await
            .assert_status(StatusCode::UNPROCESSABLE_ENTITY)
            .assert_json_path("error.code", "hub.release_commit_invalid");
        app.get(format!("{PATH}/invalid"))
            .await
            .assert_status(StatusCode::UNPROCESSABLE_ENTITY)
            .assert_json_path("error.code", "hub.release_id_invalid");
        app.get(format!("{PATH}/1"))
            .await
            .assert_not_found()
            .assert_json_path("error.code", "hub.release_not_found");

        let (op, record) = records::admit(
            SERVING_NODE,
            records::Admission {
                commit: SHA,
                trigger: Trigger::Deploy,
                previous: PREVIOUS,
                restore_from: None,
            },
        )
        .await
        .unwrap();
        app.post(PATH)
            .json(json!({"commit": SHA}))
            .await
            .assert_status(StatusCode::CONFLICT)
            .assert_json_path("error.code", "hub.release_in_progress");
        app.post(format!("{PATH}/{}/rollback", release_id(PREVIOUS)))
            .json(json!({}))
            .await
            .assert_status(StatusCode::CONFLICT)
            .assert_json_path("error.code", "hub.release_in_progress");

        for selector in [record.id.to_string(), "0123456".into()] {
            let response = app.get(format!("{PATH}/{selector}")).await;
            response
                .assert_ok()
                .assert_json_path("data.outcome", "queued")
                .assert_json_path("data.sha", SHA)
                .assert_json_path("data.phases.run.operation_id", op.id.to_string());
            let body: serde_json::Value = serde_json::from_str(&response.text()).unwrap();
            let request_id = body["meta"]["request_id"].as_str().unwrap();
            assert!(Uuid::parse_str(request_id).is_ok());
            response.assert_header("x-orbit-request-id", request_id);
        }
        app.get(PATH)
            .await
            .assert_ok()
            .assert_json_path("data.0.sha", SHA);
    }
}
