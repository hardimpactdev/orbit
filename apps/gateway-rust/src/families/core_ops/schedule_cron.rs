//! Own the durable Schedule cron lease and compute UTC slot proposals for the Gateway admission transaction.

use std::{sync::OnceLock, time::Duration};

use laravel::{
    axum::{Json, http::StatusCode},
    db::FromRow,
    routing::Routing,
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::schedule_cron_calendar::CronCalendar;
use crate::{activity_http::gateway_db, engine};

const LEASE_SECONDS: i64 = 10;
const DUE_BATCH: usize = 4;

static WORKER: OnceLock<String> = OnceLock::new();

pub(crate) fn register(routing: &mut Routing) {
    routing.routes(|route| {
        route.post("/engine/schedule/plan", plan);
        route.get("/engine/schedule/due", due);
    });
}

pub(crate) fn start() {
    if std::env::var("ORBIT_RUST_SCHEDULE_DUE").as_deref() != Ok("1") {
        return;
    }
    let worker = WORKER.get_or_init(|| uuid::Uuid::new_v4().to_string());
    laravel::task::spawn(async move {
        loop {
            if let Err(error) = maintain_lease(worker).await {
                tracing::warn!(%error, "Schedule cron lease could not be renewed");
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    });
}

fn now() -> i64 {
    engine::now_ms().div_euclid(1000)
}

async fn maintain_lease(worker: &str) -> laravel::Result<()> {
    let time = now();
    gateway_db()?
        .query("insert into schedule_native_lease (id,epoch,worker,started_at,expires_at) values (1,1,?,?,?)
            on conflict(id) do update set
            epoch=case when schedule_native_lease.expires_at <= ? then schedule_native_lease.epoch+1 else schedule_native_lease.epoch end,
            started_at=case when schedule_native_lease.expires_at <= ? then excluded.started_at else schedule_native_lease.started_at end,
            worker=excluded.worker, expires_at=excluded.expires_at
            where schedule_native_lease.worker=excluded.worker or schedule_native_lease.expires_at <= ?")
        .bind(worker.to_owned()).bind(time).bind(time + LEASE_SECONDS)
        .bind(time).bind(time).bind(time)
        .statement().await?;
    Ok(())
}

#[derive(FromRow)]
struct Lease {
    epoch: i64,
    started_at: i64,
}

async fn lease(time: i64) -> Result<Lease, StatusCode> {
    let worker = WORKER.get().ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    gateway_db().map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .query("select epoch,started_at from schedule_native_lease where id=1 and worker=? and expires_at>?")
        .bind(worker.clone()).bind(time)
        .select_one_as().await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Calendar {
    expression: String,
}

async fn plan(Json(input): Json<Calendar>) -> Result<Json<Value>, StatusCode> {
    let time = now();
    let lease = lease(time).await?;
    let calendar =
        CronCalendar::parse(&input.expression).ok_or(StatusCode::UNPROCESSABLE_ENTITY)?;
    let next_due = calendar
        .next_after(time)
        .ok_or(StatusCode::UNPROCESSABLE_ENTITY)?;
    Ok(Json(
        json!({"lease_epoch": lease.epoch, "enabled_after": time, "next_due": next_due}),
    ))
}

#[derive(FromRow)]
struct Trigger {
    schedule_id: String,
    definition_revision: String,
    epoch: i64,
    cursor: i64,
    next_due: i64,
    calendar: String,
}

async fn due() -> Result<Json<Value>, StatusCode> {
    let time = now();
    let lease = lease(time).await?;
    let triggers = gateway_db()
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .query(
            "select schedule_id,definition_revision,epoch,cursor,next_due,calendar
            from schedule_native_effective where next_due<=? order by next_due,schedule_id limit ?",
        )
        .bind(time)
        .bind(DUE_BATCH as i64)
        .select_as::<Trigger>()
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let slots = triggers.into_iter().filter_map(|trigger| {
        let calendar = CronCalendar::parse(&trigger.calendar)?;
        let slot = calendar.previous_at_or_before(time)?;
        if slot <= trigger.cursor || slot < trigger.next_due {
            return None;
        }
        let next_due = calendar.next_after(slot)?;
        Some(json!({
            "schedule_id": trigger.schedule_id, "definition_revision": trigger.definition_revision,
            "epoch": trigger.epoch, "seen_next_due": trigger.next_due, "due_at": slot,
            "next_due": next_due, "lease_epoch": lease.epoch, "missed": slot <= lease.started_at,
        }))
    }).collect::<Vec<_>>();
    Ok(Json(json!({"slots": slots})))
}
