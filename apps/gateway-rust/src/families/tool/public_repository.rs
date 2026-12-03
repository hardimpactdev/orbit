//! Public admission of APT repository removal.
use std::net::SocketAddr;

use laravel::{
    axum::{
        body::Bytes,
        extract::{ConnectInfo, Path},
        http::{HeaderMap, Method, StatusCode, Uri},
        response::Response,
    },
    db::AnyTransaction,
};
use serde_json::{Value, json};

use crate::{
    activity_http::{
        Answer, active_peer, error, gateway_db, gateway_response, request_id, respond,
        target_access,
    },
    engine,
    firewall::{now, operation_data},
    public_http::{
        CommandAudit, PublicInput, idempotency_key, operation_fingerprint, operation_replay,
    },
};

const KIND: &str = "tool.apt_repository_remove";
const COMMAND: &str = "tool:apt-repository-remove";

#[derive(laravel::db::FromRow)]
struct Repository {
    node_id: i64,
    name: String,
    status: String,
    error_code: Option<String>,
    operation_id: Option<i64>,
    definition: String,
}

#[derive(laravel::db::FromRow)]
struct Node {
    id: i64,
    name: String,
    user: String,
    status: String,
    platform: Option<String>,
    wireguard_ip: Option<String>,
    ssh_host_fingerprint: Option<String>,
}

#[derive(laravel::db::FromRow)]
struct Writer {
    kind: String,
    input: String,
    lock_key: Option<String>,
}

pub(super) async fn remove(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(repository): Path<String>,
    uri: Uri,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    let request_id = request_id(&headers);
    let response_id = request_id.clone();
    let task = laravel::task::spawn(async move {
        let input = match PublicInput::from_http(&headers, &uri, bytes) {
            Ok(input) => input,
            Err(answer) => {
                return Ok(CommandAudit::refuse_unparsed(
                    COMMAND,
                    &request_id,
                    peer,
                    &Method::DELETE,
                    &uri,
                    answer,
                )
                .await);
            }
        };
        let audit = CommandAudit::start_for(
            COMMAND,
            &request_id,
            peer,
            &Method::DELETE,
            &uri,
            &input.fields,
        )
        .await?;
        let target = match input.fields["node_id"]
            .as_i64()
            .or_else(|| input.fields["node_id"].as_str()?.parse().ok())
        {
            Some(id) => {
                gateway_db()?
                    .query("select id from nodes where id = ?")
                    .bind(id)
                    .scalar::<i64>()
                    .await?
            }
            None => None,
        };
        let result = admit(peer, &repository, &headers, &input.bytes, &request_id).await;
        let (status, body, _) = result.unwrap_or_else(|error| {
            tracing::error!(%error, "APT repository removal admission failed");
            crate::activity_http::error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "gateway.unhandled",
                "The gateway could not complete the request.",
                json!({}),
            )
        });
        if let Err(error) = audit.finish(target, status.as_u16(), &body).await {
            tracing::error!(%error, "Tool Activity completion failed");
        }
        Ok::<_, laravel::Error>(respond(status, &request_id, body))
    });
    match task.await {
        Ok(Ok(response)) => response,
        Ok(Err(error)) => gateway_response(COMMAND, &response_id, Err(error)),
        Err(error) => {
            tracing::error!(%error, "Tool request task failed");
            gateway_response(
                COMMAND,
                &response_id,
                Err(engine::fail("Tool request task failed")),
            )
        }
    }
}

async fn admit(
    peer: SocketAddr,
    selector: &str,
    headers: &HeaderMap,
    body: &[u8],
    request_id: &str,
) -> laravel::Result<Answer> {
    let caller = match active_peer(peer).await? {
        Ok(caller) => caller,
        Err(answer) => return Ok(answer),
    };
    let Ok(repository_id) = selector.parse::<i64>() else {
        return Ok(not_found());
    };
    let mut tx = gateway_db()?.begin().await?;
    // The target and the receipt key must remain stable through admission.
    tx.query("update apt_repositories set id = id where 0")
        .statement()
        .await?;
    let repository = tx
        .query(
            "select node_id,name,status,error_code,operation_id,definition from apt_repositories where id = ?",
        )
        .bind(repository_id)
        .select_one_as::<Repository>()
        .await?;
    let node_id = match &repository {
        Some(record) => Some(record.node_id),
        None => {
            tx.query(
                "select node_id from operations where kind = ? and idempotency_key = ?
                 and json_extract(input,'$.repository_id') = ? limit 1",
            )
            .bind(KIND)
            .bind(
                headers
                    .get("Idempotency-Key")
                    .and_then(|value| value.to_str().ok()),
            )
            .bind(repository_id)
            .scalar::<i64>()
            .await?
        }
    };
    let Some(node_id) = node_id else {
        return Ok(not_found());
    };
    let Some(node) = tx.query(
        "select id,name,user,status,platform,wireguard_ip,ssh_host_fingerprint from nodes where id = ?",
    ).bind(node_id).select_one_as::<Node>().await? else {
        return Ok(not_found());
    };
    if let Some(answer) = target_access(&caller, node.id, &node.name).await? {
        return Ok(answer);
    }
    let key = match idempotency_key(headers) {
        Ok(key) => key,
        Err(answer) => return Ok(answer),
    };
    // The route parameter is a string in PHP, even when it names a numeric model.
    let fingerprint = key.map(|_| {
        operation_fingerprint(
            None,
            &format!(
                r#"{{"repository":{}}}"#,
                crate::php_json::encode(&json!(selector))
            ),
            body,
        )
    });
    if let Some((key, fingerprint)) = key.zip(fingerprint.as_deref()) {
        match operation_replay(&mut tx, KIND, key, fingerprint).await? {
            Ok(Some(id)) => return accepted(&mut tx, id, request_id).await,
            Ok(None) => {}
            Err(answer) => return Ok(answer),
        }
    }
    let Some(repository) = repository else {
        return Ok(not_found());
    };
    if let Some(answer) = manager_error(&node) {
        return Ok(answer);
    }
    if tx
        .query("select id from tools where apt_repository_id = ? limit 1")
        .bind(repository_id)
        .scalar::<i64>()
        .await?
        .is_some()
    {
        return Ok(error(
            StatusCode::CONFLICT,
            "tool.repository_in_use",
            "Tools reference this apt repository: remove them first.",
            json!({}),
        ));
    }
    if apt_held(&mut tx, node.id).await? {
        return Ok(error(
            StatusCode::CONFLICT,
            "operation.target_busy",
            "Another Tool Operation owns a selected manager on this Node.",
            json!({}),
        ));
    }
    let ssh = match crate::firewall_swamp::ssh_input(&mut tx, node.id).await? {
        Ok(value) => value,
        Err(answer) => return Ok(answer),
    };
    if tx
        .query("select 1 from deprecated_operation_versions where kind = ? and version = 1")
        .bind(KIND)
        .scalar::<i64>()
        .await?
        .is_some()
    {
        return Ok(error(
            StatusCode::CONFLICT,
            "operation.version_deprecated",
            "This Gateway cannot admit the selected Operation version.",
            json!({}),
        ));
    }
    let input = json!({
        "manager": "apt",
        "repository_id": repository_id,
        "name": repository.name,
        "previous": {"status": repository.status, "error_code": repository.error_code, "operation_id": repository.operation_id},
        "intent": {"node_id": node.id, "user": node.user, "tools": [], "repositories": [],
            "tools_seconds": 500, "removed_repositories": [repository.name], "ssh": ssh},
    });
    let at = now();
    let id = tx.query("insert into operations
        (operation_version, child_versions, kind, target_type, target_id, node_id, lock_key, input, state,
         status, sequence, attempts, triggered_by, request_id, idempotency_key, idempotency_fingerprint, created_at, updated_at)
        values (1, '[]', ?, 'node_tools', ?, ?, ?, ?, '[]', 'queued', 1, 0, 'operator', ?, ?, ?, ?, ?) returning id")
        .bind(KIND).bind(node.id).bind(node.id).bind(format!("node_tools:{}:apt", node.id))
        .bind(input.to_string()).bind(request_id).bind(key).bind(fingerprint).bind(&at).bind(&at)
        .insert_returning_id().await?.ok_or_else(|| engine::fail("repository admission vanished"))?;
    tx.query("update apt_repositories set status='removing', error_code=null, operation_id=?, updated_at=? where id=?")
        .bind(id).bind(&at).bind(repository_id).statement().await?;
    crate::firewall_notices::operation(&mut tx, id, true, true).await?;
    let definition = serde_json::from_str::<Value>(&repository.definition)?;
    let plan = match super::repository_remove_plan::qualify(id, node.id, &definition).await {
        Ok(plan) => plan,
        Err(answer) => return Ok(answer),
    };
    if let Some(plan) = &plan {
        super::repository_remove_plan::bind(&mut tx, id, node.id, &at, plan).await?;
    } else {
        crate::firewall_swamp::start(&mut tx, id, node.id, Some("operation-tool-converge")).await?;
    }
    let response = accepted(&mut tx, id, request_id).await?;
    tx.commit().await?;
    if plan.is_some()
        && let Err(error) = engine::publish_start(id).await
    {
        tracing::error!(operation = id, %error, "Tool start was not confirmed");
    }
    Ok(response)
}

fn manager_error(node: &Node) -> Option<Answer> {
    let (status, code) = if node.status != "active" {
        (StatusCode::CONFLICT, "tool.node_inactive")
    } else if !matches!(node.platform.as_deref(), Some("linux" | "macos"))
        || !node.wireguard_ip.as_ref().is_some_and(|ip| !ip.is_empty())
        || !node
            .ssh_host_fingerprint
            .as_ref()
            .is_some_and(|pin| !pin.is_empty())
    {
        (StatusCode::CONFLICT, "tool.node_unmanaged")
    } else if node.platform.as_deref() != Some("linux") {
        (StatusCode::UNPROCESSABLE_ENTITY, "tool.manager_unsupported")
    } else {
        return None;
    };
    Some(error(
        status,
        code,
        "The Tool request cannot be admitted.",
        json!({}),
    ))
}

async fn apt_held(tx: &mut AnyTransaction<'_>, node: i64) -> laravel::Result<bool> {
    let writers = tx.query(
        "select kind,input,lock_key from operations where node_id = ?
         and (status in ('queued','running','waiting') or lock_key is not null)
         and (kind like 'tool.%' or (kind = 'node.converge' and
          (json_extract(input,'$._converge.tool_scope') = 1 or json_array_length(input,'$._converge.intent.tools') > 0)))",
    ).bind(node).select_as::<Writer>().await?;
    Ok(writers.iter().any(|writer| {
        let input = serde_json::from_str::<Value>(&writer.input).unwrap_or_default();
        let intent = match writer.kind.as_str() {
            "node.converge" => Some(&input["_converge"]["intent"]),
            "tool.converge" => Some(&input["intent"]),
            _ => None,
        };
        match intent {
            Some(intent) => intent["tools"].as_array().is_none_or(|tools| {
                tools
                    .iter()
                    .any(|tool| manager_owns_apt(tool["manager"].as_str()))
                    || intent["repositories"]
                        .as_array()
                        .is_some_and(|repositories| !repositories.is_empty())
            }),
            None => manager_owns_apt(input["manager"].as_str().or_else(|| {
                writer
                    .lock_key
                    .as_deref()
                    .and_then(|key| key.rsplit_once(':').map(|(_, suffix)| suffix))
            })),
        }
    }))
}

fn manager_owns_apt(manager: Option<&str>) -> bool {
    !matches!(
        manager,
        Some("vp" | "composer" | "brew" | "brew-cask" | "conn-server" | "release")
    )
}

fn not_found() -> Answer {
    error(
        StatusCode::NOT_FOUND,
        "http.404",
        "Resource not found.",
        json!({}),
    )
}

async fn accepted(
    tx: &mut AnyTransaction<'_>,
    id: i64,
    request_id: &str,
) -> laravel::Result<Answer> {
    let data = operation_data(tx, id, true).await?;
    Ok((
        StatusCode::ACCEPTED,
        json!({"data": data, "meta": {"request_id": request_id}}),
        None,
    ))
}
