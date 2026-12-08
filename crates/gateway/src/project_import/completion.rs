//! Watch committed Operation updates and read the final result over HTTP.

use std::{future, sync::Arc, time::Duration};

use anyhow::{Context, Result, ensure};
use async_nats::{Auth, AuthError, ConnectOptions, Event as NatsEvent, connection::State};
use chrono::{DateTime, Utc};
use futures::StreamExt;
use reqwest::Method;
use serde::Deserialize;
use tokio::{
    sync::{mpsc, watch},
    time::{self, Instant},
};

use super::{
    apply::{Operation, OperationStatus},
    http::{self, Data, Http},
};

// Leave time for a fresh handshake, as the HUD does.
const REFRESH_LEAD: Duration = Duration::from_secs(60);

#[derive(Deserialize)]
struct Realtime {
    url: Option<String>,
    subject: String,
}

#[derive(Deserialize)]
struct Grant {
    token: String,
    expires_at: i64,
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
        time::timeout(Duration::from_secs(3600), wait(gateway, operation))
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

    let auth_gateway = Arc::new(gateway.clone());
    let (grant_deadline, deadline) = watch::channel(None);
    let (ready, mut connections) = mpsc::unbounded_channel();
    let auth_ready = ready.clone();
    let nats = ConnectOptions::with_auth_callback(move |_| {
        let gateway = auth_gateway.clone();
        let grant_deadline = grant_deadline.clone();
        let ready = auth_ready.clone();
        async move {
            // NATS calls this for every handshake, including automatic reconnects.
            let (auth, renew_at) = tokio::select! {
                biased;
                () = ready.closed() => return Err(AuthError::new("Operation follow ended")),
                grant = mint(&gateway) => grant.map_err(|error| AuthError::new(format!("{error:#}")))?,
            };
            grant_deadline.send_replace(Some(renew_at));
            Ok(auth)
        }
    })
        .event_callback(move |event| {
            if event == NatsEvent::Connected && let Some(renew_at) = *deadline.borrow() {
                let _ = ready.send(renew_at);
            }
            future::ready(())
        })
        .connect(url)
        .await
        .map_err(|_| anyhow::anyhow!("connect to destination realtime transport"))?;
    let mut updates = nats
        .subscribe(format!("{subject}operation.updated"))
        .await?;

    let refresh = time::sleep(Duration::ZERO);
    tokio::pin!(refresh);
    let mut refresh_pending = false;
    loop {
        let terminal_event = tokio::select! {
            // After the subscription is sent, reconcile any events missed during the gap.
            Some(renew_at) = connections.recv() => {
                refresh.as_mut().reset(renew_at);
                refresh_pending = true;
                nats.flush().await?;
                false
            }
            () = &mut refresh, if refresh_pending => {
                refresh_pending = false;
                if nats.connection_state() == State::Connected {
                    nats.force_reconnect().await?;
                }
                continue;
            }
            message = updates.next() => {
                let message = message.with_context(|| {
                    format!("realtime subscription ended while waiting for Operation {id}")
                })?;
                if !serde_json::from_slice::<Event>(&message.payload).is_ok_and(|event| {
                    event.data.id == operation.id && event.data.status.terminal()
                }) {
                    continue;
                }
                true
            }
        };
        let Data { data: current }: Data<Operation> = gateway.get(path).await?;
        if terminal_event {
            ensure!(
                current.status.terminal(),
                "terminal event for Operation {id} disagrees with Gateway"
            );
        }
        if current.status.terminal() {
            return Ok(current);
        }
    }
}

async fn mint(gateway: &Http) -> Result<(Auth, Instant)> {
    let path = &["realtime", "auth"];
    let response = http::send(gateway.request(Method::POST, path), path).await?;
    let Data { data: grant }: Data<Grant> =
        http::decode(response, reqwest::StatusCode::OK, path).await?;
    let remaining = (DateTime::from_timestamp(grant.expires_at, 0)
        .context("invalid realtime grant expiration")?
        - Utc::now())
    .to_std()
    .context("realtime grant already expired")?;
    ensure!(!remaining.is_zero(), "realtime grant already expired");
    let renew_at = Instant::now() + (remaining - REFRESH_LEAD.min(remaining / 2));
    let mut auth = Auth::new();
    auth.token = Some(grant.token);
    Ok((auth, renew_at))
}
