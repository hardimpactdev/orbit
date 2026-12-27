//! The Hub operations Conn reads with their Rust definitions (`contract` in `operations.txt`),
//! as a transport sends them: the method, the caller's identity and the filled-in path.
//!
//! The definitions, wire types and decoders live in `contracts/hub-shared-operations`
//! (`orbit-hub-shared-operations`): the values the Hub answers from and exports into
//! `docs/openapi.json`. They are re-exported here, so a client of this crate reads them without a
//! second dependency. Hand-written; nothing here is generated.

pub use orbit_hub_shared_operations::{
    Access, BoundProfile, ConnMe, DecodeError, ErrorBody, ErrorCode, Location, Operation,
    OperationRecord, OperationStatus, Parameter, Reply, conn_environment_session, conn_me,
    device_relay, instance_wake, operation_show, thread_tabs, turn_failure,
};

use crate::{AuthKind, Method, encode_component};

/// The operation's method as this crate names it.
pub const fn method(operation: &Operation) -> Method {
    use orbit_hub_shared_operations::Method as Definition;
    match operation.method {
        Definition::Get => Method::Get,
        Definition::Post => Method::Post,
        Definition::Put => Method::Put,
        Definition::Patch => Method::Patch,
        Definition::Delete => Method::Delete,
    }
}

/// How the transport identifies the caller. Every access the definitions name admits a
/// registered WireGuard peer by its address; the grant checks are the Hub's. None of them
/// takes a bearer.
pub const fn auth(operation: &Operation) -> AuthKind {
    match operation.auth.access {
        Access::Public
        | Access::WireGuardPeer
        | Access::ServingNodeGrant
        | Access::AnyNodeGrant => AuthKind::WireGuardPeer,
    }
}

/// The operation's full path (`/api/v1/...`) with its path parameters, in declaration order, set
/// to `values` and percent-encoded. `None` unless `values` gives exactly one value per path
/// parameter. Query and header parameters are the caller's.
pub fn path(operation: &Operation, values: &[&str]) -> Option<String> {
    let names = operation
        .parameters
        .iter()
        .filter(|parameter| parameter.location() == Location::Path)
        .map(Parameter::name);
    let mut path = operation.path.to_owned();
    let mut values = values.iter();
    for name in names {
        let placeholder = format!("{{{name}}}");
        let value = values.next()?;
        if !path.contains(&placeholder) {
            return None;
        }
        path = path.replace(&placeholder, &encode_component(value));
    }
    (values.next().is_none() && !path.contains('{')).then_some(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fills_each_path_parameter_and_nothing_else() {
        assert_eq!(
            path(&instance_wake::OPERATION, &["42"]).as_deref(),
            Some("/api/v1/instances/42/wake"),
            "the header parameter is not a path value"
        );
        assert_eq!(
            path(&conn_me::OPERATION, &[]).as_deref(),
            Some("/api/v1/conn/me"),
            "no parameters"
        );
        assert_eq!(
            path(&conn_environment_session::OPERATION, &["env 1/x"]).as_deref(),
            Some("/api/v1/conn/environments/env%201%2Fx/session"),
            "encoded"
        );
        assert_eq!(
            path(&instance_wake::OPERATION, &[]),
            None,
            "a missing value"
        );
        assert_eq!(path(&conn_me::OPERATION, &["x"]), None, "an extra value");
        assert_eq!(
            (
                method(&instance_wake::OPERATION),
                method(&conn_me::OPERATION)
            ),
            (Method::Post, Method::Get),
            "methods"
        );
        for operation in orbit_hub_shared_operations::OPERATIONS {
            assert_eq!(
                auth(operation),
                AuthKind::WireGuardPeer,
                "{}",
                operation.name
            );
        }
    }
}
