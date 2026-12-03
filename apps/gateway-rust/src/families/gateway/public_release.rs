//! Own the public Gateway release request and freeze a native workflow's intent.
use std::{net::SocketAddr, path::PathBuf};

use laravel::axum::{
    body::Bytes,
    extract::{ConnectInfo, Path},
    http::{HeaderMap, StatusCode, Uri},
    response::Response,
};
use serde_json::{Value, json};

use super::{
    release_artifact::{self, SelectionError},
    release_facts::ReleaseFact,
    release_layout::Layout,
    release_lock,
    release_records::{self, NativeRelease},
    release_request::ReleaseRequest,
};
use crate::{
    activity_http::{
        Answer, active_peer, error, gateway_access, gateway_db, gateway_response, request_id,
    },
    credential_admission::{self, Operation, Request},
    engine,
    public_http::{CommandAudit, PublicInput},
};

pub(super) async fn deploy(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    uri: Uri,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    handle(peer, uri, headers, bytes, None).await
}

pub(super) async fn rollback(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(release): Path<String>,
    uri: Uri,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    if !super::release_layout::is_id(&release) {
        let id = request_id(&headers);
        let (status, body, _) = error(
            StatusCode::NOT_FOUND,
            "http.404",
            "Resource not found.",
            json!({}),
        );
        return crate::activity_http::respond(status, &id, body);
    }
    handle(peer, uri, headers, bytes, Some(release)).await
}

async fn handle(
    peer: SocketAddr,
    uri: Uri,
    headers: HeaderMap,
    bytes: Bytes,
    release: Option<String>,
) -> Response {
    let command = if release.is_some() {
        "gateway:release:rollback"
    } else {
        "gateway:release:deploy"
    };
    let id = request_id(&headers);
    let response_id = id.clone();
    let task = laravel::task::spawn(async move {
        let input = match PublicInput::from_http(&headers, &uri, bytes) {
            Ok(input) => input,
            Err(answer) => {
                return Ok(CommandAudit::refuse_unparsed(
                    command,
                    &id,
                    peer,
                    &laravel::axum::http::Method::POST,
                    &uri,
                    answer,
                )
                .await);
            }
        };
        let audit = CommandAudit::start(command, &id, peer, &uri, &input.fields).await?;
        let result = admit(peer, release.as_deref(), &input.bytes, &id).await;
        let (status, body, _) = match result {
            Ok(answer) => answer,
            Err(error) => {
                crate::public_http::report_failure(
                    &id,
                    command,
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Some("gateway.unhandled"),
                    Some(&error),
                );
                crate::activity_http::error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "gateway.unhandled",
                    "The gateway could not complete the request.",
                    json!({}),
                )
            }
        };
        audit.finish(None, status.as_u16(), &body).await?;
        Ok(crate::activity_http::respond(status, &id, body))
    });
    let outcome = task
        .await
        .unwrap_or_else(|_| Err(engine::fail("Gateway release task did not complete")));
    outcome.unwrap_or_else(|err| gateway_response(command, &response_id, Err(err)))
}

async fn admit(
    peer: SocketAddr,
    release: Option<&str>,
    body: &[u8],
    request_id: &str,
) -> laravel::Result<Answer> {
    let caller = match active_peer(peer).await? {
        Ok(caller) => caller,
        Err(answer) => return Ok(answer),
    };
    if let Some(answer) = gateway_access(&caller).await? {
        return Ok(answer);
    }
    let request = match ReleaseRequest::parse(release, body) {
        Ok(request) => request,
        Err(answer) => return Ok(answer),
    };
    if release.is_none()
        && let Some(answer) = release_records::reboot(&mut gateway_db()?.begin().await?).await?
    {
        return Ok(answer);
    }
    let checkout: PathBuf = std::env::var_os("ORBIT_GATEWAY_RELEASE_CHECKOUT")
        .ok_or_else(|| engine::fail("Gateway checkout is unavailable"))?
        .into();
    let layout = Layout::new(&checkout, crate::unix_descriptor::owner())
        .map_err(|_| engine::fail("Gateway checkout is invalid"))?;
    let inventory = layout
        .observe()
        .map_err(|_| engine::fail("Gateway release inventory is unavailable"))?;
    let commit = match request.revision(&inventory) {
        Ok(commit) => commit,
        Err(answer) => return Ok(answer),
    };
    if release.is_some()
        && let Some(answer) = release_records::reboot(&mut gateway_db()?.begin().await?).await?
    {
        return Ok(answer);
    }
    let previous = match request.previous(&inventory, commit) {
        Ok(previous) => previous,
        Err(answer) => return Ok(answer),
    };
    let gateway = gateway_db()?
        .query(
            "select n.id from nodes n join node_roles r on r.node_id = n.id
        where n.status = 'active' and r.role = 'gateway' and r.status = 'active' limit 1",
        )
        .select_one_as::<(i64,)>()
        .await?
        .ok_or_else(|| engine::fail("Serving Gateway Node disappeared"))?
        .0;
    let rollback = release.is_some();
    let retained = rollback && inventory.containers;
    let reconcile = matches!(
        request,
        ReleaseRequest::Deploy {
            reconcile: true,
            ..
        }
    );
    let publication = if retained {
        json!({"retained": true})
    } else if reconcile {
        let root = checkout
            .parent()
            .and_then(std::path::Path::parent)
            .ok_or_else(|| engine::fail("Gateway checkout is invalid"))?;
        if tokio::fs::read_to_string(root.join("REVISION"))
            .await
            .unwrap_or_default()
            .trim()
            != commit
        {
            return Ok(error(
                StatusCode::CONFLICT,
                "gateway.release_reconcile_not_live",
                "This Gateway process is running another commit.",
                json!({}),
            ));
        }
        json!({"reconcile": true, "grants": super::release_grants::capture(root).await?})
    } else {
        match artifacts(commit, gateway, caller.id, request_id).await {
            Ok(publication) => publication,
            Err(answer) => return Ok(answer),
        }
    };
    let home = std::env::var_os("ORBIT_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/var/lib/orbit"));
    let _fence = match release_lock::acquire(&home) {
        Ok(fence) => fence,
        Err(answer) => return Ok(answer),
    };
    if layout.observe().ok().as_ref() != Some(&inventory) {
        return Ok(error(
            StatusCode::CONFLICT,
            "gateway.release_in_progress",
            "The current release changed during admission.",
            json!({}),
        ));
    }
    let mut tx = gateway_db()?.begin().await?;
    tx.query("update gateway_releases set id = id where 0")
        .statement()
        .await?;
    if let Err(answer) = release_records::idle(&mut tx).await? {
        return Ok(answer);
    }
    let receipt_node =
        if retained && std::env::var("ORBIT_RUST_RETAINED_RELEASE_SHA").as_deref() == Ok(commit) {
            Some(gateway)
        } else {
            None
        };
    let (swamp, input) = if let Some(node) = receipt_node {
        let facts = match super::release_retained::qualify(&checkout, commit, previous, node).await
        {
            Ok(facts) => facts,
            Err(answer) => return Ok(answer),
        };
        (
            node,
            json!({
                "sha": commit, "id": &commit[..12], "target": "gateway", "retained": true, "force": true,
                "previous": previous, "retained_refusal": facts,
            }),
        )
    } else {
        let ssh = match crate::firewall_swamp::ssh_input(&mut tx, gateway).await? {
            Ok(ssh) => ssh,
            Err(answer) => return Ok(answer),
        };
        let swamp = ssh["control_node_id"]
            .as_i64()
            .ok_or_else(|| engine::fail("Swamp Node disappeared"))?;
        let swamp_ssh = match crate::firewall_swamp::ssh_input(&mut tx, swamp).await? {
            Ok(ssh) => ssh,
            Err(answer) => return Ok(answer),
        };
        let horizon =
            super::release_grants::horizon(&mut tx, gateway, inventory.containers).await?;
        let integer = |key| {
            std::env::var(key)
                .ok()
                .and_then(|value| value.parse::<i64>().ok())
        };
        let mut input = json!({
            "sha": commit, "id": &commit[..12], "previous": previous, "force": rollback,
            "horizon_unit": horizon, "horizon_drain_seconds": integer("ORBIT_GATEWAY_HORIZON_DRAIN").unwrap_or(30),
            "keep": integer("ORBIT_GATEWAY_RELEASE_KEEP").unwrap_or(2).max(2), "ssh": ssh, "swamp_ssh": swamp_ssh,
        });
        if inventory.containers {
            input["target"] = json!("gateway");
        }
        input
            .as_object_mut()
            .unwrap()
            .extend(publication.as_object().unwrap().clone());
        (swamp, input)
    };
    let (operation, data) = release_records::admit(
        &mut tx,
        NativeRelease {
            commit,
            trigger: if rollback {
                "rollback"
            } else if reconcile {
                "reconcile"
            } else {
                "deploy"
            },
            force: rollback,
            swamp,
            gateway,
            input: &input,
            receipt_node,
            workflow: if reconcile {
                "operation-gateway-reconcile"
            } else if inventory.containers {
                "production-release"
            } else {
                "operation-gateway-release"
            },
        },
    )
    .await?;
    tx.commit().await?;
    if receipt_node.is_some()
        && let Err(error) = engine::publish_start(operation).await
    {
        crate::public_http::report_failure(
            request_id,
            "gateway:release:rollback",
            StatusCode::SERVICE_UNAVAILABLE,
            Some("engine.start_unconfirmed"),
            Some(&error),
        );
    }
    Ok((
        StatusCode::ACCEPTED,
        json!({"data": data, "meta": {"request_id": request_id}}),
        None,
    ))
}

async fn artifacts(
    commit: &str,
    gateway: i64,
    caller: i64,
    request_id: &str,
) -> Result<Value, Answer> {
    let facts = |fact| async move {
        let request = Request {
            request_id: request_id.to_owned(),
            caller,
            replay: None,
            operation: Operation::GatewayReleaseFacts { fact },
        };
        let (status, body, _) = credential_admission::send(&request).await?;
        (status == StatusCode::OK).then_some(body)
    };
    let unavailable = || {
        error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "gateway.release_web_build_unavailable",
            "Cannot read the web build from GitHub Actions. Install the Gateway GitHub App on the repository with Actions read permission.",
            json!({}),
        )
    };
    let delivery = facts(ReleaseFact::Delivery {
        commit: commit.to_owned(),
        gateway,
    })
    .await
    .ok_or_else(unavailable)?;
    let Some(manifest) = delivery["data"]["manifest"].as_str() else {
        let status = delivery["status"]
            .as_u64()
            .and_then(|value| u16::try_from(value).ok())
            .and_then(|value| StatusCode::from_u16(value).ok());
        if let (Some(status), Some(code), Some(message)) = (
            status,
            delivery["code"].as_str(),
            delivery["message"].as_str(),
        ) {
            return Err((
                status,
                json!({"error":{"code":code,"message":message,"details":{}}}),
                None,
            ));
        }
        return Err(unavailable());
    };
    let listed = facts(ReleaseFact::Listing {
        commit: commit.to_owned(),
    })
    .await
    .ok_or_else(unavailable)?;
    let repository = listed["data"]["repository"]
        .as_str()
        .ok_or_else(unavailable)?;
    let web = release_artifact::select(commit, &listed["data"]["listing"], |id| async move {
        let id = i64::try_from(id).map_err(|_| SelectionError::Unavailable)?;
        facts(ReleaseFact::Run { id })
            .await
            .and_then(|mut response| response.as_object_mut()?.remove("data"))
            .ok_or(SelectionError::Unavailable)
    }).await.map_err(|failure| {
        let name = format!("web-dist-{commit}");
        let (code, message) = match failure {
            SelectionError::Unavailable => return unavailable(),
            SelectionError::Missing { expired: true } => ("gateway.release_web_build_missing", format!("The CI artifact [{name}] has expired. Release a newer commit.")),
            SelectionError::Missing { expired: false } => ("gateway.release_web_build_missing", format!("CI published no artifact [{name}] from a run of .github/workflows/ci.yml on main for this commit. Release a commit whose CI run uploaded its web build.")),
            SelectionError::InvalidDigest => ("gateway.release_web_build_invalid", format!("The web build artifact [{name}] has no SHA-256 digest, so its download cannot be checked.")),
            SelectionError::InvalidSize(size) => ("gateway.release_web_build_invalid", format!("The web build artifact [{name}] has {size} bytes; at most 134217728 are accepted.")),
        };
        error(StatusCode::UNPROCESSABLE_ENTITY, code, &message, json!({}))
    })?;
    Ok(json!({"manifest": manifest, "repository": repository, "web": web}))
}
