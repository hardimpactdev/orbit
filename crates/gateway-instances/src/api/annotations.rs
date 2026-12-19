//! `POST /api/v1/annotations/resolve-target` (`annotation:resolve-target`): the Orbit Project and Instance a captured
//! canonical HTTPS origin names, for Chrome (through Annotator) and Commander Browser before they create a Hub
//! annotation.
//!
//! The Route records alone decide ([`rdb::annotation_target`]): a direct managed website's own app Route, or one active
//! standard public custom proxy whose HTTPS upstream is such a Route. Never `instances.domain`, a suffix or a name guess.
//! The lookup and both access checks (the Project's, then the Instance's own scope) run in one read transaction. The
//! read never contacts the website, never wakes a sleeping Instance and starts nothing.
//!
//! Every answer is `200` with one typed `outcome`. Only `resolved` carries identifiers; `unresolved`, `ambiguous`,
//! `stale` and `unauthorized` carry nothing else: no Project or Instance ID, upstream or candidate list. The request's
//! `surface` and `expected_target` never grant access: the authenticated caller's grants decide alone.

use axum::{Extension, Json, extract::rejection::JsonRejection};
use laravel::container::Inject;
use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::{
    AppState,
    access::{self, Caller, Scope},
    api::{ApiError, ApiResult, data},
    db::{
        instances as idb,
        routes::{self as rdb, AnnotationTarget, TargetRoute},
    },
};

/// The operation name.
pub const NAME: &str = "annotation:resolve-target";

/// The longest origin accepted: `https://`, a 253-byte host name and nothing else. Longer input is refused unread.
const ORIGIN_MAX: usize = "https://".len() + 253;

pub fn routes(route: &mut super::Api<'_>) {
    route.post(NAME, "/annotations/resolve-target", resolve_target);
    // A browser surface resolves its capture over HTTP; no MCP tool offers this read.
    route.http_only(NAME);
}

/// Which client captured the origin. It describes the request; it never grants access.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Surface {
    Chrome,
    CommanderBrowser,
}

/// The target a prior capture binding identified.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ExpectedTarget {
    project_id: i64,
    instance_id: Option<i64>,
}

/// A validated request.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Request {
    /// The origin's host name, lowercased.
    host: String,
    #[allow(
        dead_code,
        reason = "validated so a client cannot send an unknown surface; access never reads it"
    )]
    surface: Surface,
    expected: Option<ExpectedTarget>,
}

/// The typed answer. Only `Resolved` holds identifiers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
enum Outcome {
    Resolved { target: Target },
    Unresolved,
    Ambiguous,
    Stale,
    Unauthorized,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
struct Target {
    project_id: i64,
    instance_id: i64,
    route: TargetRoute,
}

const FIELDS: &[&str] = &["origin", "surface", "expected_target"];
const ORIGIN_RULE: &str = "origin must be a canonical HTTPS origin: https:// and a host name of at least two labels, with no port, credentials, path, query or fragment";
const SURFACE_RULE: &str = "surface must be chrome or commander_browser";
const EXPECTED_RULE: &str = "expected_target must be an object with a positive integer project_id and an optional positive integer instance_id";

/// The host of a canonical HTTPS origin: `https://HOST`, nothing before or after. A browser's origin serialization
/// omits port 443, so any port is refused; so are credentials, a path (even `/`), a query, a fragment, an IP address,
/// whitespace and uppercase.
fn origin_host(origin: &str) -> Option<String> {
    if origin.len() > ORIGIN_MAX {
        return None;
    }
    rdb::exact_host_name(origin.strip_prefix("https://")?).map(str::to_owned)
}

fn positive_id(value: &Value) -> Option<i64> {
    value.as_i64().filter(|id| *id > 0)
}

fn expected_target(value: &Value) -> Option<ExpectedTarget> {
    let fields = value.as_object()?;
    if fields
        .keys()
        .any(|key| key != "project_id" && key != "instance_id")
    {
        return None;
    }
    let project_id = positive_id(fields.get("project_id")?)?;
    let instance_id = match fields.get("instance_id") {
        None | Some(Value::Null) => None,
        Some(id) => Some(positive_id(id)?),
    };
    Some(ExpectedTarget {
        project_id,
        instance_id,
    })
}

/// Validates the body strictly. Every refusal names its field with a fixed rule and never repeats what was sent.
fn request(body: &Map<String, Value>) -> Result<Request, Vec<(&'static str, &'static str)>> {
    let mut errors = Vec::new();
    if body.keys().any(|key| !FIELDS.contains(&key.as_str())) {
        errors.push((
            "body",
            "only origin, surface and expected_target may be sent",
        ));
    }
    let host = body
        .get("origin")
        .and_then(Value::as_str)
        .and_then(origin_host);
    if host.is_none() {
        errors.push(("origin", ORIGIN_RULE));
    }
    let surface = match body.get("surface").and_then(Value::as_str) {
        Some("chrome") => Some(Surface::Chrome),
        Some("commander_browser") => Some(Surface::CommanderBrowser),
        _ => None,
    };
    if surface.is_none() {
        errors.push(("surface", SURFACE_RULE));
    }
    let expected = match body.get("expected_target") {
        None | Some(Value::Null) => Ok(None),
        Some(value) => expected_target(value).map(Some).ok_or(()),
    };
    if expected.is_err() {
        errors.push(("expected_target", EXPECTED_RULE));
    }
    match (host, surface, expected) {
        (Some(host), Some(surface), Ok(expected)) if errors.is_empty() => Ok(Request {
            host,
            surface,
            expected,
        }),
        _ => Err(errors),
    }
}

/// The outcome for `request` as `caller` may see it, read in the caller's transaction.
async fn outcome(state: &AppState, caller: &Caller, request: &Request) -> ApiResult<Outcome> {
    let (instance_id, route) = match rdb::annotation_target(&request.host).await? {
        AnnotationTarget::Unresolved => return Ok(Outcome::Unresolved),
        AnnotationTarget::Ambiguous => return Ok(Outcome::Ambiguous),
        AnnotationTarget::Instance { id, via } => (id, via),
    };
    let Some(instance) = idb::get(instance_id).await? else {
        return Ok(Outcome::Unresolved);
    };
    let project_id = instance.project_id;
    // The Project's access and the Instance's own scope (its node and worker node), both now.
    let allowed = access::allows_project(state, &caller.node, project_id).await?
        && access::admit(state, caller, &Scope::Instance(instance_id))
            .await?
            .is_ok();
    if !allowed {
        return Ok(Outcome::Unauthorized);
    }
    // Only an authorized, resolved target can be stale against the binding the client remembers.
    if let Some(expected) = request.expected
        && (expected.project_id != project_id
            || expected.instance_id.is_some_and(|id| id != instance_id))
    {
        return Ok(Outcome::Stale);
    }
    Ok(Outcome::Resolved {
        target: Target {
            project_id,
            instance_id,
            route,
        },
    })
}

async fn resolve_target(
    state: Inject<AppState>,
    Extension(caller): Extension<Caller>,
    body: Result<Json<Value>, JsonRejection>,
) -> ApiResult<Json<Value>> {
    // A JSON rejection's text can quote the body, so the refusal is a fixed rule.
    let body = match body {
        Ok(Json(Value::Object(body))) => body,
        _ => {
            return Err(ApiError::validation(
                "body",
                "the body must be a JSON object",
            ));
        }
    };
    let request = request(&body).map_err(ApiError::validation_errors)?;
    let outcome =
        crate::api::transaction(async || outcome(&state, &caller, &request).await).await?;
    Ok(data(json!(outcome)))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{ExpectedTarget, Outcome, Surface, Target, origin_host, request};
    use crate::db::routes::TargetRoute;

    #[test]
    fn only_a_canonical_https_origin_names_a_host() {
        assert_eq!(origin_host("https://app.test").as_deref(), Some("app.test"));
        assert_eq!(
            origin_host("https://xn--bcher-kva.test").as_deref(),
            Some("xn--bcher-kva.test")
        );
        for bad in [
            "",
            "app.test",
            "http://app.test",
            "HTTPS://app.test",
            "https://App.test",
            "https://app.test/",
            "https://app.test/path",
            "https://app.test?q=1",
            "https://app.test#frag",
            "https://app.test:443",
            "https://app.test:8443",
            "https://user:pass@app.test",
            "https://user@app.test",
            "https://localhost",
            "https://10.0.0.9",
            "https://[::1]",
            "https://*.app.test",
            "https://-app.test",
            " https://app.test",
            "https://app.test ",
            "https://app..test",
            "wss://app.test",
        ] {
            assert_eq!(origin_host(bad), None, "{bad:?}");
        }
        let long = format!("https://{}.test", vec!["a".repeat(63); 4].join("."));
        assert_eq!(origin_host(&long), None);
    }

    #[test]
    fn the_body_is_strictly_typed() {
        let parse = |body: serde_json::Value| request(body.as_object().unwrap());
        let ok = parse(
            json!({"origin": "https://app.test", "surface": "commander_browser",
            "expected_target": {"project_id": 3, "instance_id": 9}}),
        )
        .unwrap();
        assert_eq!(ok.host, "app.test");
        assert_eq!(ok.surface, Surface::CommanderBrowser);
        assert_eq!(
            ok.expected,
            Some(ExpectedTarget {
                project_id: 3,
                instance_id: Some(9)
            })
        );
        let plain = parse(json!({"origin": "https://app.test", "surface": "chrome"})).unwrap();
        assert_eq!((plain.surface, plain.expected), (Surface::Chrome, None));
        for (bad, field) in [
            (json!({"surface": "chrome"}), "origin"),
            (json!({"origin": 1, "surface": "chrome"}), "origin"),
            (json!({"origin": "https://app.test"}), "surface"),
            (
                json!({"origin": "https://app.test", "surface": "Chrome"}),
                "surface",
            ),
            (
                json!({"origin": "https://app.test", "surface": "safari"}),
                "surface",
            ),
            (
                json!({"origin": "https://app.test", "surface": "chrome", "expected_target": 3}),
                "expected_target",
            ),
            (
                json!({"origin": "https://app.test", "surface": "chrome", "expected_target": {}}),
                "expected_target",
            ),
            (
                json!({"origin": "https://app.test", "surface": "chrome", "expected_target": {"project_id": "3"}}),
                "expected_target",
            ),
            (
                json!({"origin": "https://app.test", "surface": "chrome", "expected_target": {"project_id": 0}}),
                "expected_target",
            ),
            (
                json!({"origin": "https://app.test", "surface": "chrome", "expected_target": {"project_id": 3, "instance_id": -1}}),
                "expected_target",
            ),
            (
                json!({"origin": "https://app.test", "surface": "chrome", "expected_target": {"project_id": 3, "node": "x"}}),
                "expected_target",
            ),
            (
                json!({"origin": "https://app.test", "surface": "chrome", "selected_text": "x"}),
                "body",
            ),
            (
                json!({"origin": "https://app.test", "surface": "chrome", "screenshot": "x"}),
                "body",
            ),
        ] {
            let errors = parse(bad.clone()).unwrap_err();
            assert!(errors.iter().any(|(f, _)| *f == field), "{bad}: {errors:?}");
        }
    }

    #[test]
    fn only_resolved_carries_identifiers() {
        let resolved = Outcome::Resolved {
            target: Target {
                project_id: 3,
                instance_id: 9,
                route: TargetRoute::PublicProxy,
            },
        };
        assert_eq!(
            json!(resolved),
            json!({"outcome": "resolved", "target": {"project_id": 3, "instance_id": 9, "route": "public_proxy"}})
        );
        for (outcome, name) in [
            (Outcome::Unresolved, "unresolved"),
            (Outcome::Ambiguous, "ambiguous"),
            (Outcome::Stale, "stale"),
            (Outcome::Unauthorized, "unauthorized"),
        ] {
            assert_eq!(json!(outcome), json!({"outcome": name}));
        }
    }
}
