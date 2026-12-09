use crate::AppState;
use laravel::Application;

pub fn testing() -> Application {
    testing_with(|_| {})
}

pub fn testing_with(change: fn(&mut AppState)) -> Application {
    orbit_gateway_test_support::with_routes(
        orbit_gateway_test_support::builder(change).with_services(|services| {
            services.singleton(|_| async { Ok(crate::github::read_cache::ReadCache::default()) });
        }),
        |api| {
            crate::api::instances::routes(api);
            crate::api::processes::routes(api);
            crate::api::schedules::routes(api);
            crate::api::projects::routes(api);
            crate::api::routes::routes(api);
            orbit_gateway_databases::api::databases::routes(api);
            orbit_gateway_websockets::api::websockets::routes(api);
            crate::api::seed_archives::routes(api);
        },
    )
    .create()
}
