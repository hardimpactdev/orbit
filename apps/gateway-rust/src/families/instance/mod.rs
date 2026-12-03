pub(crate) mod admission;
pub(crate) mod clone;
mod completion;
pub(crate) mod create;
mod default_readiness;
pub(crate) mod environment;
pub(crate) mod environment_import;
pub(crate) mod migrate;
mod public;
mod registration_checkout;
mod registration_handoff;
mod registration_process;
mod registration_public;
mod registration_request;
mod registration_response;
pub(crate) mod registration_route;
pub(crate) mod restore;
pub(crate) mod seed_copy;
mod setup_admission;
pub(crate) mod sleep_admission;
pub(crate) mod transfer;

mod connection_environment;
mod deploy;
mod mail_update;
mod node_service_detach;
mod rollback;
mod server_switch;
mod start;

use super::{EngineHandler, receipt_plan};
use receipt_plan::Next;

pub(crate) const LOCAL_PLANS: &[&str] = &[
    "instance.connection_environment.r1",
    "instance.deploy.r1",
    "instance.mail_update.r1",
    "instance.node_service_detach.r1",
    "instance.rollback.r1",
    "instance.server_switch.r1",
];

macro_rules! handler {
    ($kind:literal, $operation:ident) => {
        EngineHandler {
            supports: |kind| kind == $kind,
            advance: |id, deadline| {
                Box::pin(receipt_plan::advance_plan(
                    id,
                    deadline,
                    Some($operation::next),
                ))
            },
            on_receipt: |node, line| {
                Box::pin(receipt_plan::on_receipt_plan(
                    node,
                    line,
                    Some($operation::next),
                ))
            },
        }
    };
}

pub(super) const ENGINE_HANDLERS: &[EngineHandler] = &[
    handler!("instance.connection_environment", connection_environment),
    handler!("instance.deploy", deploy),
    handler!("instance.mail_update", mail_update),
    handler!("instance.node_service_detach", node_service_detach),
    handler!("instance.rollback", rollback),
    handler!("instance.server_switch", server_switch),
    handler!("instance.start", start),
    seed_copy::HANDLER,
    clone::HANDLER,
    create::HANDLER,
    migrate::HANDLER,
    restore::HANDLER,
    transfer::HANDLER,
];

pub(crate) fn register(routing: &mut laravel::routing::Routing) {
    routing.api(|route| {
        route.post("/v1/instances/{instance}/environment/import", public::serve);
        route.post("/v1/instances/{instance}/setup", public::serve);
    });
}

pub(crate) fn public_ingress(
    method: &laravel::axum::http::Method,
    uri: &laravel::axum::http::Uri,
) -> bool {
    *method == laravel::axum::http::Method::POST
        && uri
            .path()
            .strip_prefix("/api/v1/instances/")
            .and_then(|path| path.split_once('/'))
            .is_some_and(|(_, action)| matches!(action, "environment/import" | "setup"))
}

#[cfg(test)]
mod tests {
    use laravel::axum::http::{Method, Uri};

    use super::public_ingress;

    #[test]
    fn public_ingress_accepts_only_the_instance_endpoints_with_admission() {
        for path in [
            "/api/v1/instances/1/environment/import",
            "/api/v1/instances/1/setup",
        ] {
            let uri: Uri = path.parse().unwrap();
            assert!(public_ingress(&Method::POST, &uri));
            assert!(!public_ingress(&Method::GET, &uri));
        }

        for path in [
            "/api/v1/instances/register",
            "/api/v1/instances/1/sleep",
            "/api/v1/instances/1/wake",
            "/api/v1/instances/1/start",
            "/api/v1/instances/1/fleet",
            "/api/v1/private/instance-power/wake/admit",
        ] {
            assert!(!public_ingress(&Method::POST, &path.parse().unwrap()));
        }
    }
}
