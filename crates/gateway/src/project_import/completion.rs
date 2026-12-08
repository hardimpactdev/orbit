//! Watch committed Operation updates and read the final result over HTTP.

use std::time::Duration;

use anyhow::{Context, Result, ensure};
use futures::StreamExt;
use reqwest::Method;
use serde::Deserialize;

use super::{
    apply::{Operation, OperationStatus},
    http::{self, Data, Http},
};

#[derive(Deserialize)]
struct Realtime {
    url: Option<String>,
    subject: String,
}

#[derive(Deserialize)]
struct Grant {
    token: String,
}

#[derive(Deserialize)]
struct Event {
    data: Operation,
}

pub(super) async fn follow(gateway: &Http, operation: Operation) -> Result<Operation> {
    let id = operation.id;
    let done = if operation.status.terminal() {
        operation
    } else {
        tokio::time::timeout(Duration::from_secs(3600), wait(gateway, operation))
            .await
            .with_context(|| format!("timed out waiting for Instance Operation {id}"))??
    };
    ensure!(
        done.status == OperationStatus::Succeeded,
        "Instance Operation {id} failed"
    );
    Ok(done)
}

async fn wait(gateway: &Http, operation: Operation) -> Result<Operation> {
    let id = operation.id.to_string();
    let path = &["operations", &id];
    let Data { data: realtime }: Data<Realtime> = gateway.get(&["realtime"]).await?;
    let url = realtime
        .url
        .context("destination Gateway has no realtime URL for Operation updates")?;
    let subject = realtime
        .subject
        .strip_suffix('>')
        .context("invalid realtime subject")?;
    let options = if let Some(token) = gateway.token() {
        async_nats::ConnectOptions::with_token(token.to_owned())
    } else {
        let path = &["realtime", "auth"];
        let response = http::send(gateway.request(Method::POST, path), path).await?;
        let Data { data: grant }: Data<Grant> =
            http::decode(response, reqwest::StatusCode::OK, path).await?;
        async_nats::ConnectOptions::with_token(grant.token)
    };
    let nats = options
        .connect(url)
        .await
        .map_err(|_| anyhow::anyhow!("connect to destination realtime transport"))?;
    let mut updates = nats
        .subscribe(format!("{subject}operation.updated"))
        .await?;
    nats.flush().await?;

    // Check once after subscribing so a completion during subscription setup is still visible.
    let Data { data: current }: Data<Operation> = gateway.get(path).await?;
    if current.status.terminal() {
        return Ok(current);
    }
    while let Some(message) = updates.next().await {
        if let Ok(event) = serde_json::from_slice::<Event>(&message.payload)
            && event.data.id == operation.id
            && event.data.status.terminal()
        {
            let Data { data: done }: Data<Operation> = gateway.get(path).await?;
            ensure!(
                done.status.terminal(),
                "terminal event for Operation {id} disagrees with Gateway"
            );
            return Ok(done);
        }
    }
    anyhow::bail!("realtime subscription ended while waiting for Operation {id}")
}
