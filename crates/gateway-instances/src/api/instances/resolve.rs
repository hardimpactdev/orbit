//! `GET /api/v1/instances/resolve?domain=HOST` (`instance:resolve`): the ID of the one active Instance whose published
//! app Route binds the exact host name, when the caller may read that Instance now.
//!
//! The Route alone decides: never `instances.domain`, a suffix or a name guess. The lookup and the access check run in
//! one read transaction, so they see one state of the records. Every miss, unsafe match and missing grant answers the
//! same `404 not_found`, and no error names the host. The read sends nothing to a node and starts nothing.

use axum::{
    Extension,
    extract::{Query, rejection::QueryRejection},
    response::Response,
};
use laravel::container::Inject;
use orbit_gateway_operations::{InstanceResolution, instance_resolve};

use crate::{
    AppState,
    access::{self, Caller, Scope},
    api::{ApiError, ApiResult, defined_answer},
    db::{
        instances::status,
        routes::{self as rdb, DomainBinding},
    },
    validation::domain::normalize_domain,
};

/// The one refusal every miss shares. It never names the host or why nothing matched.
fn not_found() -> ApiError {
    ApiError::not_found("No Instance you can read serves this domain.")
}

fn invalid() -> ApiError {
    ApiError::validation(
        instance_resolve::DOMAIN,
        "domain must be given once and be a hostname of at least two labels (letters, digits and -), with no wildcards, at most 253",
    )
}

/// The `domain` query parameter, sent exactly once and valid as `route:create` checks it, trimmed and lowercased.
pub(super) fn domain(query: &[(String, String)]) -> ApiResult<String> {
    let mut given = query
        .iter()
        .filter(|(name, _)| name == instance_resolve::DOMAIN);
    match (given.next(), given.next()) {
        (Some((_, value)), None) => normalize_domain(value).ok_or_else(invalid),
        _ => Err(invalid()),
    }
}

/// The Instance a binding serves, when it is the one safe match: an active app Route on its active, placed, web-serving
/// Instance's own node.
pub(super) fn served(bindings: &[DomainBinding]) -> Option<i64> {
    let [binding] = bindings else {
        return None;
    };
    (binding.route_status == "active"
        && binding.app_route
        && binding.same_node
        && binding.instance_status.as_deref() == Some(status::ACTIVE)
        && binding.serves_web
        && binding.placed)
        .then_some(binding.instance_id)
        .flatten()
}

pub(super) async fn resolve(
    state: Inject<AppState>,
    Extension(caller): Extension<Caller>,
    query: Result<Query<Vec<(String, String)>>, QueryRejection>,
) -> ApiResult<Response> {
    let Query(query) = query.map_err(|_| invalid())?;
    let domain = domain(&query)?;
    let instance_id = crate::api::transaction(async || {
        let Some(id) = served(&rdb::bindings(&domain).await?) else {
            return Ok(None);
        };
        // The resolved Instance's own scope: grants to its node and worker node, or Gateway authority.
        Ok(access::admit(&state, &caller, &Scope::Instance(id))
            .await?
            .is_ok()
            .then_some(id))
    })
    .await?
    .ok_or_else(not_found)?;
    Ok(defined_answer(
        &instance_resolve::OPERATION,
        200,
        instance_resolve::to_body(&InstanceResolution { instance_id }),
    ))
}

#[cfg(test)]
mod tests {
    use super::{domain, served};
    use crate::db::{instances::status, routes::DomainBinding};

    #[test]
    fn two_bindings_are_ambiguous() {
        let binding = DomainBinding {
            route_status: "active".into(),
            instance_id: Some(7),
            app_route: true,
            same_node: true,
            instance_status: Some(status::ACTIVE.into()),
            serves_web: true,
            placed: true,
        };
        assert_eq!(served(std::slice::from_ref(&binding)), Some(7));
        assert_eq!(served(&[binding.clone(), binding.clone()]), None);
        assert_eq!(served(&[]), None);
        assert_eq!(
            served(&[DomainBinding {
                placed: false,
                ..binding
            }]),
            None
        );
    }

    #[test]
    fn the_domain_is_required_once_and_must_be_a_host_name() {
        let q = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
            pairs
                .iter()
                .map(|(k, v)| ((*k).into(), (*v).into()))
                .collect()
        };
        assert_eq!(
            domain(&q(&[("domain", " Ludix.TEST ")])).unwrap(),
            "ludix.test"
        );
        assert_eq!(
            domain(&q(&[("other", "x"), ("domain", "a.test")])).unwrap(),
            "a.test"
        );
        for bad in [
            q(&[]),
            q(&[("domain", "a.test"), ("domain", "a.test")]),
            q(&[("domain", "")]),
            q(&[("domain", "localhost")]),
            q(&[("domain", "https://a.test")]),
            q(&[("domain", "a.test:8443")]),
            q(&[("domain", "a.test/path")]),
            q(&[("domain", "*.a.test")]),
            q(&[("domain", "-a.test")]),
            q(&[("Domain", "a.test")]),
        ] {
            assert!(domain(&bad).is_err(), "{bad:?}");
        }
        let long = format!("{}.test", vec!["a".repeat(63); 4].join("."));
        assert!(long.len() > 253);
        assert!(domain(&q(&[("domain", long.as_str())])).is_err());
    }
}
