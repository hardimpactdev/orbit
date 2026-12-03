//! PHP and both Unix listeners share the Gateway clock. Keep the same absolute
//! deadline through the private RPC, lock waits, remote reads and writer commit.
use std::time::Duration;

use laravel::{axum::http::HeaderMap, db::AnyTransaction};
use tokio::time::Instant;

use super::Request;
use crate::activity_http::Answer;

const HEADER: &str = "x-orbit-admission-deadline-ms";
const MAX_MS: i64 = 14_750;
tokio::task_local!(static WORKER_CUTOFF: Instant);

fn cutoff_ms(headers: &HeaderMap) -> i64 {
    let limit = crate::engine::now_ms() + MAX_MS;
    headers.get(HEADER).map_or(limit, |value| {
        value
            .to_str()
            .ok()
            .and_then(|v| v.parse::<i64>().ok())
            .unwrap_or(0)
            .min(limit)
    })
}

fn remaining(ms: i64) -> Option<Duration> {
    let delta = ms.saturating_sub(crate::engine::now_ms());
    (delta > 0).then(|| Duration::from_millis(delta as u64))
}

pub(super) async fn dispatch(
    headers: &HeaderMap,
    request: Request,
) -> laravel::axum::response::Response {
    let id = request.request_id.clone();
    let admission = Box::pin(super::dispatch(request));
    if !headers.contains_key(HEADER) {
        return admission.await;
    }
    if let Some(time) = remaining(cutoff_ms(headers)) {
        let end = Instant::now() + time;
        if let Ok(response) = WORKER_CUTOFF
            .scope(end, tokio::time::timeout_at(end, admission))
            .await
        {
            return response;
        }
    }
    let (status, body, _) = super::unavailable();
    crate::activity_http::respond(status, &id, body)
}

pub(crate) async fn post(headers: &HeaderMap, request: &Request) -> Option<reqwest::Response> {
    let ms = cutoff_ms(headers);
    super::post_with_deadline(super::PATH, request, remaining(ms)?, Some((HEADER, ms))).await
}

pub(crate) async fn send(headers: &HeaderMap, request: &Request) -> Option<Answer> {
    let response = post(headers, request).await?;
    Some((response.status(), response.json().await.ok()?, None))
}

pub(crate) async fn commit(tx: AnyTransaction<'_>) -> laravel::Result<()> {
    if WORKER_CUTOFF
        .try_with(|end| Instant::now() >= *end)
        .unwrap_or(false)
    {
        return Err(crate::engine::fail("operation.admission_unavailable"));
    }
    tx.commit().await
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn expired_admission_rolls_back_even_when_the_writer_is_ready() -> laravel::Result<()> {
        let db_file = tempfile::NamedTempFile::new()?;
        let url = format!("sqlite://{}", db_file.path().display());
        let app = laravel::Application::configure()
            .with_config(move |cfg, _| {
                cfg.database.add_connection(
                    "gateway",
                    laravel::config::database::ConnectionConfig::new(url),
                );
            })
            .create();
        app.scope(async || {
            let store = crate::activity_http::gateway_db()?;
            store
                .query("create table writes(id integer)")
                .statement()
                .await?;
            let mut tx = store.begin().await?;
            tx.query("insert into writes values (1)")
                .statement()
                .await?;
            assert!(
                WORKER_CUTOFF
                    .scope(Instant::now(), commit(tx))
                    .await
                    .is_err()
            );
            assert_eq!(
                store
                    .query("select count(*) from writes")
                    .scalar::<i64>()
                    .await?,
                Some(0)
            );
            Ok(())
        })
        .await
    }
}
