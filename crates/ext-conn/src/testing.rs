//! A test application: the extension's routes under `/api/v1` on an in-memory database with the Gateway tables it
//! reads. A request acts as the node named in its `x-test-node` header, as the Gateway's admission sets the caller.

use laravel::Application;
use laravel::config::{Env, database::ConnectionConfig};
use laravel::http::middleware::{ConvertEmptyStringsToNull, TrimStrings};
use laravel::http::{Next, Request, middleware};
use orbit_extension::{Caller, Extension};

pub(crate) fn app() -> Application {
    let mut migrations = laravel::db::migrations!("testing/migrations");
    migrations.add(crate::Conn.migrations());
    Application::configure()
        .replace_env(Env::from_iter([("APP_ENV", "testing".to_owned())]))
        .with_config(|config, _| {
            config
                .database
                .add_connection("test", ConnectionConfig::new("sqlite::memory:"));
            config.database.default = "test".into();
        })
        .with_migrations(migrations)
        .refresh_database()
        .with_middleware(|middleware, _| {
            // As in the Gateway: bodies arrive as sent.
            middleware
                .remove::<TrimStrings>()
                .remove::<ConvertEmptyStringsToNull>();
        })
        .with_routing(|routing, _| {
            routing.routes(|route| {
                route
                    .prefix("/api/v1")
                    .middleware(as_caller)
                    .group(|route| crate::Conn.routes(route));
            });
        })
        .create()
}

#[middleware]
async fn as_caller(mut request: Request, next: Next) -> laravel::http::Response {
    if let Some(node) = request.header("x-test-node").map(str::to_owned) {
        request.extensions_mut().insert(Caller(node));
    }
    next.run(request).await
}

/// Records a node.
pub(crate) async fn node(name: &str) {
    laravel::db::default_connection()
        .unwrap()
        .query("INSERT INTO nodes (name) VALUES (?1)")
        .bind(name.to_owned())
        .statement()
        .await
        .unwrap();
}

/// Records a Project.
pub(crate) async fn project(slug: &str) {
    laravel::db::default_connection()
        .unwrap()
        .query("INSERT INTO projects (slug) VALUES (?1)")
        .bind(slug.to_owned())
        .statement()
        .await
        .unwrap();
}
