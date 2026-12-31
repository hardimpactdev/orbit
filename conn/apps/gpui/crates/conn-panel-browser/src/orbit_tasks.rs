//! App-level Orbit Tasks client and the shared realtime follower. The follower decides whether it
//! hears the Hub over `orbit-bus` or NATS.
//!
//! Owned directly by `ConnMacApp` so Orbit fleet and profile notices stay alive even
//! when the Tasks panel is not mounted, and shared with bundled web panels subscribing
//! to `GET /conn/events` (`conn.events.orbit_tasks`).

use std::fmt;
use std::sync::Arc;

use conn_desktop::orbit::OrbitRealtimeEvent;
use conn_desktop::orbit::client::{OrbitTasksClient, TasksErrorReason, TasksInvalidation};
use conn_desktop::orbit::fixtures::{FixtureScenario, FixtureTransport};
use conn_desktop::orbit::realtime::{
    TasksFollower, TasksLiveStatus, follow_orbit_tasks_with_refusal,
};
use tokio::sync::{broadcast, watch};

/// Builds the live Orbit Tasks client, or a `FixtureTransport` client when
/// `CONN_GPUI_TASKS_FIXTURE` names a scenario (`default`, `empty`, `not-a-node`,
/// `access-required`, `extension-disabled`, `unreachable`).
fn build_client() -> Result<OrbitTasksClient, String> {
    if let Ok(name) = std::env::var("CONN_GPUI_TASKS_FIXTURE")
        && let Some(scenario) = FixtureScenario::from_name(name.trim())
    {
        return Ok(OrbitTasksClient::new(Arc::new(FixtureTransport::new(
            scenario,
        ))));
    }
    if conn_ui::in_test() {
        return Err("Orbit Tasks live client disabled in tests".to_owned());
    }
    OrbitTasksClient::live().map_err(|err| err.to_string())
}

/// Shared Orbit Tasks client + realtime follower managed at app lifetime.
pub struct OrbitTasksRuntime {
    client: Option<OrbitTasksClient>,
    follower: Option<TasksFollower>,
    /// The Hub's last refusal of this device. Each refusal is a change, also a repeated one.
    refusal: watch::Receiver<Option<TasksErrorReason>>,
}

impl fmt::Debug for OrbitTasksRuntime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OrbitTasksRuntime")
            .field("has_client", &self.client.is_some())
            .field("has_follower", &self.follower.is_some())
            .finish()
    }
}

impl OrbitTasksRuntime {
    /// Starts the shared Orbit Tasks client and its background follower on [`conn_ui::RT`].
    #[must_use]
    pub fn start() -> Self {
        match build_client() {
            Ok(client) => Self::following(client),
            Err(_) => Self {
                client: None,
                follower: None,
                refusal: watch::channel(None).1,
            },
        }
    }

    /// The runtime with the one follower of `client`'s Hub.
    #[must_use]
    pub fn following(client: OrbitTasksClient) -> Self {
        let (refused, refusal) = watch::channel(None);
        let follower =
            follow_orbit_tasks_with_refusal(conn_ui::RT.handle(), client.clone(), move |reason| {
                refused.send_replace(Some(reason));
            });
        Self {
            client: Some(client),
            follower: Some(follower),
            refusal,
        }
    }

    /// [`Self::following`], for a test that holds the Hub's answers back
    /// ([`follow_orbit_tasks_patiently`](conn_desktop::orbit::realtime::follow_orbit_tasks_patiently)).
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn following_patiently(client: OrbitTasksClient) -> Self {
        let (refused, refusal) = watch::channel(None);
        let follower = conn_desktop::orbit::realtime::follow_orbit_tasks_patiently(
            conn_ui::RT.handle(),
            client.clone(),
            move |reason| {
                refused.send_replace(Some(reason));
            },
        );
        Self {
            client: Some(client),
            follower: Some(follower),
            refusal,
        }
    }

    /// Creates a runtime backed by an explicit client, without a follower, for unit tests.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn for_test_client(client: OrbitTasksClient) -> Self {
        Self {
            client: Some(client),
            follower: None,
            refusal: watch::channel(None).1,
        }
    }

    /// Why the Hub refused this device, and each later refusal. One from before this call is
    /// still unseen. The follower asks nothing from then on, until
    /// [`Self::retry_after_access_refresh`].
    #[must_use]
    pub fn refusal(&self) -> watch::Receiver<Option<TasksErrorReason>> {
        self.refusal.clone()
    }

    /// Changes each time the Hub admits this device ([`TasksFollower::admitted`]). `None` without a follower.
    #[must_use]
    pub fn admitted(&self) -> Option<watch::Receiver<u64>> {
        self.follower.as_ref().map(TasksFollower::admitted)
    }

    /// Lets the follower ask the Hub again once this device's access was refreshed.
    pub fn retry_after_access_refresh(&self) {
        if let Some(follower) = &self.follower {
            follower.retry_after_access_refresh();
        }
    }

    /// Asks every task view to read again.
    pub fn refresh_tasks(&self) {
        if let Some(client) = &self.client {
            client.invalidate(TasksInvalidation::List);
        }
    }

    /// Subscribes to app-wide Orbit Hub notices (`FleetChanged`, `ProfileChanged`).
    #[must_use]
    pub fn subscribe_orbit_events(&self) -> Option<broadcast::Receiver<OrbitRealtimeEvent>> {
        self.follower.as_ref().map(TasksFollower::subscribe_events)
    }

    /// Updates the profile binding used by the shared Orbit realtime follower.
    pub fn set_orbit_profile_id(&self, profile_id: Option<i64>) {
        if let Some(follower) = &self.follower {
            follower.set_profile_id(profile_id);
        }
    }

    /// Subscribes to task list/detail invalidation events emitted by the shared follower.
    #[must_use]
    pub fn subscribe_task_invalidations(&self) -> Option<broadcast::Receiver<TasksInvalidation>> {
        self.client.as_ref().map(OrbitTasksClient::subscribe)
    }

    /// Returns a watch receiver tracking the shared follower's [`TasksLiveStatus`].
    #[must_use]
    pub fn live_status(&self) -> Option<watch::Receiver<TasksLiveStatus>> {
        self.follower.as_ref().map(TasksFollower::status)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::time::Duration;

    use conn_desktop::orbit::hub::BoxFuture;
    use conn_desktop::orbit::{HubError, HubRequest, HubResponse, HubTransport};
    use serde_json::json;

    use super::*;

    /// A Hub that refuses this device with `code`, and counts who asks.
    struct Refusing {
        code: Mutex<&'static str>,
        asked: watch::Sender<usize>,
    }

    impl HubTransport for Refusing {
        fn send(&self, request: HubRequest) -> BoxFuture<'_, Result<HubResponse, HubError>> {
            assert_eq!(request.path, "/realtime", "the follower asks this first");
            self.asked.send_modify(|asked| *asked += 1);
            let body = json!({"error": {"code": *self.code.lock().expect("code")}}).to_string();
            Box::pin(async move { Ok(HubResponse { status: 403, body }) })
        }
    }

    const SOON: Duration = Duration::from_secs(8);
    /// More than two followers would need to both ask.
    const MOMENT: Duration = Duration::from_millis(300);

    /// The views learn of each refusal, also of one from before they listened, and one follower
    /// asks once for each time the access was refreshed.
    #[test]
    fn a_refusal_is_kept_for_the_views_and_a_refresh_asks_once_more() {
        let hub = Arc::new(Refusing {
            code: Mutex::new("node_access.required"),
            asked: watch::channel(0).0,
        });
        let runtime = OrbitTasksRuntime::following(OrbitTasksClient::new(hub.clone()));
        let mut tasks = runtime.subscribe_task_invalidations().expect("a client");
        conn_ui::RT.block_on(async {
            let mut early = runtime.refusal();
            tokio::time::timeout(SOON, early.changed())
                .await
                .expect("a refusal")
                .expect("the follower runs");
            let mut late = runtime.refusal();
            for refusal in [&mut early, &mut late] {
                assert_eq!(
                    *refusal.borrow_and_update(),
                    Some(TasksErrorReason::AccessRequired)
                );
            }
            tokio::time::sleep(MOMENT).await;
            assert_eq!(*hub.asked.borrow(), 1);
            assert_eq!(
                runtime.live_status().map(|status| *status.borrow()),
                Some(TasksLiveStatus::Polling)
            );

            *hub.code.lock().expect("code") = "peer.identity_unknown";
            for asked in [2, 3] {
                runtime.retry_after_access_refresh();
                tokio::time::timeout(SOON, late.changed())
                    .await
                    .expect("a repeated refusal is told too")
                    .expect("the follower runs");
                assert_eq!(*late.borrow_and_update(), Some(TasksErrorReason::NotANode));
                tokio::time::sleep(MOMENT).await;
                assert_eq!(*hub.asked.borrow(), asked, "one follower, one request");
            }
        });
        assert!(tasks.try_recv().is_err(), "no task view was made to ask");
    }

    /// The Hub answered again after an outage: the Tasks panel reads its list once.
    #[test]
    fn a_refresh_of_the_tasks_reaches_every_view() {
        let hub = Arc::new(Refusing {
            code: Mutex::new("node_access.required"),
            asked: watch::channel(0).0,
        });
        let runtime = OrbitTasksRuntime::for_test_client(OrbitTasksClient::new(hub.clone()));
        let mut views = [(); 2].map(|()| runtime.subscribe_task_invalidations().expect("a client"));
        runtime.refresh_tasks();
        for view in &mut views {
            assert_eq!(view.try_recv(), Ok(TasksInvalidation::List));
            assert!(view.try_recv().is_err());
        }
        // Without a follower there is none to go on, and nothing asks the Hub.
        runtime.retry_after_access_refresh();
        assert_eq!(*hub.asked.borrow(), 0);
        assert!(runtime.refusal().borrow().is_none());
    }
}
