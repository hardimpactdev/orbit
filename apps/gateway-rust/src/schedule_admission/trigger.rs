//! Durable trigger publication for Rust-owned native Schedules.

mod calendar;
pub(crate) use calendar::CronCalendar;

use laravel::db::AnyTransaction;

pub(crate) fn plan_calendar(expression: &str, enabled_after: i64) -> Option<i64> {
    CronCalendar::parse(expression)?.next_after(enabled_after)
}

/// Arm the current definition under the admission writer. An already effective
/// trigger stays in place, including its cursor and epoch.
pub async fn arm(
    tx: &mut AnyTransaction<'_>,
    schedule: &str,
    expression: &str,
) -> laravel::Result<()> {
    let unavailable = || laravel::abort_with(503, "schedule.target_unavailable");
    let time = crate::engine::now_ms().div_euclid(1000);
    let next = plan_calendar(expression, time).ok_or_else(unavailable)?;
    let lease = tx
        .query("select epoch from schedule_native_lease where id=1 and expires_at>?")
        .bind(time)
        .scalar::<i64>()
        .await?;
    if lease.is_none() {
        return Err(unavailable());
    }
    let armed = tx
        .query("select schedule_id from schedule_native_effective where schedule_id=?")
        .bind(schedule)
        .scalar::<String>()
        .await?;
    if armed.is_some() {
        return Ok(());
    }

    let updated = tx
        .query(
            "update schedule_native_definitions set trigger_epoch=trigger_epoch+1
             where schedule_id=? and trigger_epoch<9223372036854775807
             and exists (select 1 from schedules
               where id=? and runtime_owner='rust_schedule_v1' and status='active' and calendar=?)",
        )
        .bind(schedule)
        .bind(schedule)
        .bind(expression)
        .statement()
        .await?;
    if updated.rows_affected() != 1 {
        return Err(unavailable());
    }
    tx.query(
        "insert into schedule_native_triggers
            (schedule_id,definition_revision,epoch,enabled_after,cursor,next_due)
         select schedule_id,revision,trigger_epoch,?,?,?
         from schedule_native_definitions where schedule_id=?",
    )
    .bind(time)
    .bind(time)
    .bind(next)
    .bind(schedule)
    .statement()
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn arm_checks_the_live_lease_and_keeps_an_effective_cursor() -> laravel::Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let path = format!("sqlite://{}", file.path().display());
        let app = laravel::Application::configure()
            .with_config(move |config, _| {
                config.database.add_connection(
                    "gateway",
                    laravel::config::database::ConnectionConfig::new(path),
                );
            })
            .create();
        app.scope(async || {
            let db = crate::activity_http::gateway_db()?;
            for sql in [
                "create table schedules (id text primary key,runtime_owner text,status text,calendar text)",
                "create table schedule_native_definitions (schedule_id text primary key,revision text,trigger_epoch integer)",
                "create table schedule_native_lease (id integer primary key,epoch integer,expires_at integer)",
                "create table schedule_native_triggers (schedule_id text primary key,definition_revision text,epoch integer,enabled_after integer,cursor integer,next_due integer)",
                "create view schedule_native_effective as select * from schedule_native_triggers",
                "insert into schedules values ('schedule','rust_schedule_v1','active','@daily')",
                "insert into schedule_native_definitions values ('schedule','record',3)",
                "insert into schedule_native_lease values (1,1,1)",
            ] {
                db.query(sql).statement().await?;
            }
            let mut tx = db.begin().await?;
            assert!(arm(&mut tx, "schedule", "@daily").await.is_err());
            tx.query("update schedule_native_lease set expires_at=unixepoch()+3600")
                .statement()
                .await?;
            arm(&mut tx, "schedule", "@daily").await?;
            tx.query("update schedule_native_triggers set cursor=31").statement().await?;
            arm(&mut tx, "schedule", "@daily").await?;
            assert_eq!(tx.query("select cursor from schedule_native_triggers").scalar::<i64>().await?, Some(31));
            assert_eq!(tx.query("select epoch from schedule_native_triggers").scalar::<i64>().await?, Some(4));
            Ok(())
        })
        .await
    }
}
