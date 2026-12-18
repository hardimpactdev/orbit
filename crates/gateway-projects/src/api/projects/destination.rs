//! `GET /api/v1/project-destinations/resolve?environment_id=ENV&path=PATH` (`project:destination:resolve`): the Project
//! and Instance that own a path in an Orbit Instance's Conn environment, when the caller may read that Instance now.
//!
//! Only Hub's Instance records decide: the one Instance whose Conn environment has the exact ID, and its checkout at
//! `/srv/workspace`. The lookup, the access check and the match run in one read transaction, and access is checked
//! before the path is looked at. Every miss, unsafe path, unknown environment and missing grant answers the same
//! `404 not_found`, and no error repeats the environment or the path. The read creates nothing, sends nothing to a node
//! and starts nothing.

use axum::{
    Extension,
    extract::{Query, rejection::QueryRejection},
    response::Response,
};
use laravel::container::Inject;

use crate::{
    AppState,
    access::{self, Caller, Scope},
    api::{ApiError, ApiResult, defined_answer},
    db::{conn as cdb, instances as idb, projects as pdb},
    orbit_gateway_operations::{
        ProjectDestination,
        project_destination_resolve::{
            self as defined, ENVIRONMENT_ID, MAX_ENVIRONMENT_ID, MAX_PATH, PATH,
        },
    },
    validation::instance::WORKSPACE,
};

/// The one refusal every miss shares. It never names the environment, the path or why nothing matched.
fn not_found() -> ApiError {
    ApiError::not_found("No Instance you can read owns this path.")
}

/// The value of the query parameter `name`, sent exactly once, not empty and at most `max` characters. The refusal
/// never repeats the value.
fn once<'q>(query: &'q [(String, String)], name: &str, max: usize) -> ApiResult<&'q str> {
    let mut given = query.iter().filter(|(key, _)| key == name);
    match (given.next(), given.next()) {
        (Some((_, value)), None) if !value.is_empty() && value.chars().count() <= max => {
            Ok(value.as_str())
        }
        _ => Err(ApiError::validation(
            name,
            format!("{name} must be given once, not empty and at most {max} characters"),
        )),
    }
}

/// `path` with repeated `/` collapsed and a trailing `/` dropped, when it is absolute and safe: no NUL byte and no `.`
/// or `..` segment. Nothing is resolved against a file system.
fn normalize(path: &str) -> Option<String> {
    if !path.starts_with('/') || path.contains('\0') {
        return None;
    }
    let mut normal = String::with_capacity(path.len());
    for segment in path.split('/').filter(|segment| !segment.is_empty()) {
        if matches!(segment, "." | "..") {
            return None;
        }
        normal.push('/');
        normal.push_str(segment);
    }
    Some(if normal.is_empty() {
        "/".into()
    } else {
        normal
    })
}

/// Whether `path` lies in an Instance's checkout: `/srv/workspace` or under it. The effective root and every path
/// under it lie in the checkout too.
pub(super) fn in_checkout(path: &str) -> bool {
    normalize(path).is_some_and(|path| {
        path.strip_prefix(WORKSPACE)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    })
}

pub(super) async fn resolve(
    state: Inject<AppState>,
    Extension(caller): Extension<Caller>,
    query: Result<Query<Vec<(String, String)>>, QueryRejection>,
) -> ApiResult<Response> {
    let Query(query) = query
        .map_err(|_| ApiError::validation(ENVIRONMENT_ID, "the query string could not be read"))?;
    let environment = once(&query, ENVIRONMENT_ID, MAX_ENVIRONMENT_ID)?;
    let path = once(&query, PATH, MAX_PATH)?;
    let destination = crate::api::transaction(async || {
        let Some(held) = cdb::by_environment(environment).await? else {
            return Ok(None);
        };
        let Some(instance) = idb::get(held.instance_id).await? else {
            return Ok(None);
        };
        if instance.status != idb::status::ACTIVE {
            return Ok(None);
        }
        // The Instance's own scope, before the path is looked at: grants to its node and worker node, or Gateway
        // authority.
        if access::admit(&state, &caller, &Scope::Instance(instance.id))
            .await?
            .is_err()
            || !in_checkout(path)
        {
            return Ok(None);
        }
        let Some(project) = pdb::get_project_by_id(instance.project_id).await? else {
            return Ok(None);
        };
        Ok(Some(ProjectDestination {
            project_id: project.id,
            project_slug: project.slug,
            instance_id: instance.id,
            effective_root: instance.root.or(project.root),
        }))
    })
    .await?
    .ok_or_else(not_found)?;
    Ok(defined_answer(
        &defined::OPERATION,
        200,
        defined::to_body(&destination),
    ))
}

#[cfg(test)]
mod tests {
    use super::{in_checkout, normalize, once};

    #[test]
    fn paths_normalize_without_resolving_anything() {
        assert_eq!(
            normalize("//srv///workspace//app/").as_deref(),
            Some("/srv/workspace/app")
        );
        assert_eq!(normalize("/").as_deref(), Some("/"));
        for unsafe_path in [
            "srv/workspace",
            "",
            "/srv/workspace/../etc",
            "/srv/workspace/./app",
            "/srv/workspace/..",
            "/srv/workspace/a\0b",
        ] {
            assert_eq!(normalize(unsafe_path), None, "{unsafe_path:?}");
        }
    }

    #[test]
    fn only_the_checkout_and_paths_under_it_match() {
        for inside in [
            "/srv/workspace",
            "/srv/workspace/",
            "/srv//workspace",
            "/srv/workspace/public",
            "/srv/workspace/public/index.php",
            "/srv/workspace/...hidden",
        ] {
            assert!(in_checkout(inside), "{inside}");
        }
        for outside in [
            "/srv/workspace-other",
            "/srv/workspaces/app",
            "/srv",
            "/",
            "/home/agent/srv/workspace",
            "srv/workspace/app",
            "/srv/workspace/../workspace",
            "/srv/workspace/app/..",
        ] {
            assert!(!in_checkout(outside), "{outside}");
        }
    }

    #[test]
    fn each_parameter_is_required_once_and_bounded() {
        let q = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
            pairs
                .iter()
                .map(|(k, v)| ((*k).into(), (*v).into()))
                .collect()
        };
        assert_eq!(
            once(&q(&[("x", "1"), ("path", "/a")]), "path", 10).unwrap(),
            "/a"
        );
        for bad in [
            q(&[]),
            q(&[("path", "")]),
            q(&[("path", "/a"), ("path", "/a")]),
            q(&[("Path", "/a")]),
            q(&[("path", "/abcdefghijk")]),
        ] {
            assert!(once(&bad, "path", 10).is_err(), "{bad:?}");
        }
    }
}
