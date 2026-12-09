use crate::AppState;
use laravel::Application;

pub fn testing() -> Application {
    testing_with(|_| {})
}

pub fn testing_with(change: fn(&mut AppState)) -> Application {
    orbit_gateway_test_support::with_routes(orbit_gateway_test_support::builder(change), |api| {
        crate::api::websockets::routes(api);
    })
    .create()
}
