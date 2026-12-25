//! Authenticate Agent deliveries of the public model catalog and Hub annotations.
use std::sync::Arc;

use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use conn_contract::{ChatImageAttachment, from_json};
use conn_engine::Engine;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    AppState,
    orbit_link::{HubAnnotationClient, HubCallError, HubOwner, HubUpload},
};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Delivery {
    environment_id: String,
    thread_id: String,
    annotation_id: i64,
    revision: i64,
}

enum Failure {
    Thread,
    Annotation,
    Environment,
    Hub,
    Internal,
}

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        let (status, reason) = match self {
            Self::Thread => (StatusCode::NOT_FOUND, "thread_not_found"),
            Self::Annotation => (StatusCode::NOT_FOUND, "annotation_not_found"),
            Self::Environment => (StatusCode::CONFLICT, "environment_mismatch"),
            Self::Hub => (StatusCode::BAD_GATEWAY, "hub_unavailable"),
            Self::Internal => return crate::http::internal_reason("annotation_delivery_failed"),
        };
        (status, Json(json!({"reason": reason}))).into_response()
    }
}

pub(super) async fn authorize_agent(
    state: &AppState,
    headers: &HeaderMap,
    environment_id: &str,
) -> Result<(), Response> {
    let principal = super::principal(state, headers, "orchestration:operate").await?;
    if principal.subject != "orbit-agent-conn-prompt" {
        return Err(StatusCode::FORBIDDEN.into_response());
    }
    if state.descriptor.borrow()["environmentId"] != environment_id {
        return Err(Failure::Environment.into_response());
    }
    Ok(())
}

pub(super) async fn catalog(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Result<
        Json<conn_contract::OrbitModelCatalogDelivery>,
        axum::extract::rejection::JsonRejection,
    >,
) -> Result<Json<conn_contract::OrbitModelCatalogAck>, Response> {
    use crate::model_manifest::ApplyError;
    let Json(request) = body.map_err(|_| StatusCode::BAD_REQUEST.into_response())?;
    authorize_agent(&state, &headers, &request.environment_id).await?;
    let deps = state.deps;
    // Finish the shared refresh even if the relay drops its connection.
    tokio::spawn(async move {
        let writer = deps.clone();
        let ack = tokio::task::spawn_blocking(move || {
            crate::model_manifest::apply(&writer, request.catalog)
        })
        .await
        .map_err(|_| ApplyError::Storage)??;
        if ack.applied {
            crate::methods::provider::refresh_all(&deps).await;
        }
        Ok(Json(ack))
    })
    .await
    .unwrap_or(Err(ApplyError::Storage))
    .map_err(|err| match err {
        ApplyError::Invalid => StatusCode::BAD_REQUEST.into_response(),
        ApplyError::Conflict => StatusCode::CONFLICT.into_response(),
        ApplyError::Storage => crate::http::internal_reason("model_catalog_write_failed"),
    })
}

pub(super) async fn deliver(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<Delivery>,
) -> Result<Json<Value>, Response> {
    authorize_agent(&state, &headers, &request.environment_id).await?;
    let engine = super::engine(&state)?;
    let posted = request
        .post(&state, engine.as_ref())
        .await
        .map_err(IntoResponse::into_response)?;
    Ok(Json(json!({"posted": posted})))
}

impl Delivery {
    fn owner(&self) -> HubOwner<'_> {
        HubOwner {
            environment_id: &self.environment_id,
            thread_id: &self.thread_id,
        }
    }

    async fn lookup(&self, hub: &HubAnnotationClient) -> Result<Value, Failure> {
        hub.list_owner(self.owner())
            .await
            .map_err(|_| Failure::Hub)?
            .into_iter()
            .find(|row| {
                row["id"] == self.annotation_id
                    && row["owner"]["environment_id"] == self.environment_id
                    && row["owner"]["thread_id"] == self.thread_id
            })
            .ok_or(Failure::Annotation)
    }

    async fn accepted(&self, engine: &dyn Engine, command_id: &str) -> Result<bool, Failure> {
        engine
            .message_accepted(&self.thread_id, command_id)
            .await
            .map_err(|_| Failure::Internal)?
            .ok_or(Failure::Thread)
    }

    async fn post(&self, state: &AppState, engine: &dyn Engine) -> Result<bool, Failure> {
        let command_id = format!("annotation:{}:{}", self.annotation_id, self.revision);
        // A retry can be acknowledged even if the Hub is now offline. The write below
        // decides concurrent attempts atomically, regardless of this early read.
        if self.accepted(engine, &command_id).await? {
            return Ok(false);
        }
        let hub = state
            .deps
            .features
            .annotation_delivery
            .as_ref()
            .ok_or(Failure::Hub)?;
        let mut row = self.lookup(hub).await?;
        if row["status"] == "done" {
            return Ok(false);
        }
        let screenshot = if row["screenshot_state"] == "stored" {
            let image = hub
                .download_screenshot(self.annotation_id, self.owner())
                .await;
            // A 404 can mean a missing file and a 409 can mean removal. Only the
            // owner's list tells us whether the annotation is still actionable.
            if matches!(
                image,
                Ok(_)
                    | Err(HubCallError::Refused {
                        status: 404 | 409,
                        ..
                    })
            ) {
                row = self.lookup(hub).await?;
                if row["status"] == "done" {
                    return Ok(false);
                }
            }
            Some(image.map_err(|_| Failure::Hub)?)
        } else {
            None
        };
        let text = message(&row)?;
        let mut attachments = Vec::new();
        if let Some(image) = screenshot {
            let files = state.deps.files.clone().ok_or(Failure::Internal)?;
            attachments.push(stage(files, self.annotation_id, image).await?);
        }
        // The user wrote the comment, but only a client send can release held work.
        let command = from_json(json!({
            "type": "message.dispatch", "commandId": command_id, "threadId": self.thread_id,
            "messageId": conn_support::uuid_v4(), "text": text, "attachments": attachments,
            "dispatchMode": {"type": "queue_after_active"}, "createdBy": "user", "creationSource": "server",
        }));
        let result = match command {
            Ok(command) => engine
                .dispatch_message_once(command)
                .await
                .map_err(|_| Failure::Internal),
            Err(_) => Err(Failure::Internal),
        };
        // The engine claimed its own copy on commit. Release this attempt's upload,
        // including on a replay or refusal. The normal sweep covers a cancelled request.
        if let (Some(upload), Some(files)) = (attachments.pop(), state.deps.files.clone()) {
            let _ =
                tokio::task::spawn_blocking(move || files.attachments.delete_pending(&upload.id))
                    .await;
        }
        if result.is_err() {
            // A deletion while we fetched the annotation has the same 404 as an absent thread.
            self.accepted(engine, &command_id).await?;
        }
        result
    }
}

async fn stage(
    files: Arc<conn_files::Files>,
    id: i64,
    image: HubUpload,
) -> Result<ChatImageAttachment, Failure> {
    tokio::task::spawn_blocking(move || {
        let ext = image
            .content_type
            .strip_prefix("image/")
            .ok_or(Failure::Hub)?;
        files
            .attachments
            .stage_image(
                format!("annotation-{id}.{ext}"),
                image.content_type,
                &image.bytes,
            )
            .map_err(|_| Failure::Internal)
    })
    .await
    .map_err(|_| Failure::Internal)?
}

fn message(row: &Value) -> Result<String, Failure> {
    let number = row["number"].as_i64().ok_or(Failure::Hub)?;
    let id = row["id"].as_i64().ok_or(Failure::Hub)?;
    let status = row["status"].as_str().ok_or(Failure::Hub)?;
    let comment = row["comment"].as_str().ok_or(Failure::Hub)?;
    let capture = &row["capture"];
    let location = [
        &capture["details"]["url"],
        &capture["origin"],
        &capture["app_bundle_id"],
        &capture["panel_id"],
        &capture["surface"],
    ]
    .into_iter()
    .filter_map(Value::as_str)
    .find(|s| !s.is_empty())
    .ok_or(Failure::Hub)?;
    let note = if row["screenshot_state"] == "missing" {
        "\nThe screenshot could not be uploaded."
    } else {
        ""
    };
    Ok(format!(
        "Annotation #{number} (id {id}) · {status}\nCaptured at {location}\n{comment}{note}\nClaim it with annotations_claim and finish with annotations_complete."
    ))
}
