use std::sync::Arc;

use chrono::{DateTime, Utc};
use laravel::Application;

use crate::AppState;
use crate::github::actions::observe::{ActionsObserver, Limits, ORBIT};

/// The clock of the test app's Actions observer: fixed, so stored read times are exact.
pub const OBSERVER_NOW: DateTime<Utc> = DateTime::from_timestamp(1_797_000_000, 0).unwrap();

pub fn testing() -> Application {
    testing_with(|_| {})
}

/// The test app with the Hub's Actions observer, as the Hub registers it, on [`OBSERVER_NOW`].
pub fn testing_with(change: fn(&mut AppState)) -> Application {
    build(change, true)
}

/// The test app without an Actions observer, as when resolving it fails.
pub fn testing_without_observer(change: fn(&mut AppState)) -> Application {
    build(change, false)
}

fn build(change: fn(&mut AppState), observer: bool) -> Application {
    orbit_hub_test_support::with_routes(
        orbit_hub_test_support::builder(change).with_services(move |services| {
            services.singleton(|_| async { Ok(orbit_github_api::GitHubApi::laravel()) });
            services.singleton(|_| async { Ok(crate::github::read_cache::ReadCache::default()) });
            services.singleton(|_| async {
                Ok(crate::github::pull_requests::observe::PrObserver::new(
                    Arc::new(|| OBSERVER_NOW),
                ))
            });
            services
                .singleton(|_| async { Ok(crate::github::scaleset::MacosScaleSetHub::default()) });
            if observer {
                services.singleton(|_| async {
                    Ok(ActionsObserver::new(
                        vec![ORBIT],
                        Limits::default(),
                        Arc::new(|| OBSERVER_NOW),
                    ))
                });
            }
        }),
        |api| {
            crate::api::projects::routes(api);
            crate::api::projects::setup_steps::routes(api);
            crate::api::projects::teardown_steps::routes(api);
            crate::api::github::routes(api);
            crate::api::github::public_routes(api);
            crate::api::github_oauth::callback_routes(api);
            crate::api::github_oauth::routes(api);
            crate::api::github_token::routes(api);
            crate::api::pull_requests::routes(api);
            crate::api::ci_inventory::routes(api);
            crate::api::ci_jobs::routes(api);
        },
    )
    .create()
}
