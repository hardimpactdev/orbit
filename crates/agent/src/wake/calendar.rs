//! Wake sleeping live releases at the next fire time reported by their systemd timers.

use std::{sync::Arc, time::Duration};

use chrono::{DateTime, Utc};
use futures::{StreamExt as _, stream};
use orbit_proto::ActionError;
use serde::Deserialize;

use super::server::{Backend, Flavor, RETRY_AFTER, Target, Waker};
use orbit_caddy::Caddy;

/// Query the running guest before freezing it. Systemd evaluates each Schedule's full calendar and time zone.
pub(crate) fn read(
    prefix: &str,
    mut exec: impl FnMut(&[&str]) -> Result<String, String>,
) -> Result<Option<DateTime<Utc>>, ActionError> {
    let timers = exec(&[
        "systemctl",
        "list-timers",
        "--no-legend",
        "--output=json",
        "--",
        &format!("{prefix}-schedule-*.timer"),
    ])?;
    let running = exec(&[
        "systemctl",
        "list-units",
        "--no-legend",
        "--state=activating,active,deactivating,reloading",
        "--",
        &format!("{prefix}-schedule-*.service"),
    ])?;
    if !running.trim().is_empty() {
        return Err(ActionError::coded(
            "instance.schedule_running",
            "An Instance Schedule is running.",
        ));
    }
    next_fire(&timers)
        .map_err(|error| ActionError::coded("instance.schedule_calendar_unavailable", error))
}

fn next_fire(timers: &str) -> Result<Option<DateTime<Utc>>, String> {
    #[derive(Deserialize)]
    struct Timer {
        next: Option<i64>,
    }

    let timers: Vec<Timer> = serde_json::from_str(timers).map_err(|error| error.to_string())?;
    Ok(timers
        .into_iter()
        .filter_map(|timer| timer.next)
        .filter_map(DateTime::from_timestamp_micros)
        .min())
}

/// Rebuild the timers when the persisted set changes. Dropping a wait leaves any wake already started running.
pub(super) async fn run<B: Backend>(caddy: &Caddy, waker: Arc<Waker<B>>) -> anyhow::Result<()> {
    loop {
        let timers = caddy
            .hold()
            .await
            .map_err(anyhow::Error::msg)?
            .state()
            .wake_at
            .clone();
        let due = stream::iter(timers).for_each_concurrent(None, |(id, at)| {
            let waker = &waker;
            async move {
                wake_due(waker, id, (at - Utc::now()).to_std().unwrap_or_default()).await;
            }
        });
        tokio::select! {
            () = caddy.calendar_changed() => {}
            () = due => caddy.calendar_changed().await,
        }
    }
}

async fn wake_due<B: Backend>(waker: &Waker<B>, instance_id: u64, delay: Duration) {
    let target = Target {
        instance_id,
        flavor: Flavor::Prod,
    };
    let mut deadline = tokio::time::Instant::now() + delay;
    loop {
        tokio::time::sleep_until(deadline).await;
        if waker.wake(target, None).await.is_ok() {
            return;
        }
        deadline = tokio::time::Instant::now() + Duration::from_secs(RETRY_AFTER);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use futures::{FutureExt as _, future::BoxFuture};

    use super::*;

    #[derive(Default)]
    struct Live(Mutex<Vec<(u64, Option<crate::wake::server::Visit>)>>);

    impl Backend for Live {
        fn resolve(&self, _: &str) -> BoxFuture<'_, Option<Target>> {
            std::future::ready(None).boxed()
        }

        fn wake(
            &self,
            target: Target,
            visit: Option<crate::wake::server::Visit>,
        ) -> BoxFuture<'static, Result<String, String>> {
            self.0.lock().unwrap().push((target.instance_id, visit));
            std::future::ready(Ok("10.0.4.2:8080".into())).boxed()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_earliest_due_schedule_wakes_its_live_release_without_a_visit() {
        let now = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let timers = r#"[{"next":1800000040000000},{"next":null},{"next":1800000020000000}]"#;
        let at = read("orbit", |args| match args[1] {
            "list-timers" => Ok(timers.into()),
            "list-units" => Ok(String::new()),
            command => panic!("unexpected command {command}"),
        })
        .unwrap()
        .unwrap();
        let live = Arc::new(Live::default());
        let waker = Waker::new(Arc::clone(&live));
        let wake = wake_due(&waker, 42, (at - now).to_std().unwrap());
        tokio::pin!(wake);
        assert!(futures::poll!(&mut wake).is_pending());
        tokio::time::advance(Duration::from_secs(19)).await;
        assert!(futures::poll!(&mut wake).is_pending());
        assert!(live.0.lock().unwrap().is_empty());
        tokio::time::advance(Duration::from_secs(1)).await;
        wake.await;
        // A calendar wake carries no visit, so it never counts as a visit wake.
        assert_eq!(*live.0.lock().unwrap(), [(42, None)]);
    }

    #[test]
    fn a_running_schedule_blocks_sleep() {
        assert!(
            read("orbit", |args| Ok(if args[1] == "list-units" {
                "orbit-schedule-example.service loaded active running".into()
            } else {
                "[]".into()
            }))
            .unwrap_err()
            .code()
                == "instance.schedule_running"
        );
    }
}
