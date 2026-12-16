use crate::AppState;
use laravel::Application;

pub fn testing() -> Application {
    testing_with(|_| {})
}

pub fn testing_with(change: fn(&mut AppState)) -> Application {
    orbit_gateway_test_support::with_routes(
        orbit_gateway_test_support::builder(change).with_services(|services| {
            services.singleton(|_| async { Ok(crate::github::read_cache::ReadCache::default()) });
            services
                .singleton(|_| async { Ok(crate::github::scaleset::MacosScaleSetHub::default()) });
        }),
        |api| {
            crate::api::projects::routes(api);
            crate::api::projects::setup_steps::routes(api);
            crate::api::projects::teardown_steps::routes(api);
            crate::api::github::routes(api);
            crate::api::github::public_routes(api);
            crate::api::github_token::routes(api);
        },
    )
    .create()
}
