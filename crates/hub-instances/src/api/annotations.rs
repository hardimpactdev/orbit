//! `POST /api/v1/annotations/resolve-target` (`annotation:resolve-target`): the Orbit Project, and the Instance when
//! there is one, that a capture belongs to, for Chrome (through Annotator), Conn Browser, a native app capture
//! and a registered Conn panel before they create a Hub annotation.
//!
//! The lookup context decides, in this order, and nothing else:
//!
//! 1. A canonical HTTPS origin's host against the Route records ([`rdb::annotation_target`]): a direct managed
//!    website's own app Route, or one active standard public custom proxy whose HTTPS upstream is such a Route. Any
//!    Route answer, `ambiguous` included, is final.
//! 2. Only when no Route serves the host: the Projects that declare it exactly in `external_domains`.
//! 3. A native app's bundle ID: the Projects that declare it exactly in `app_bundle_ids`.
//! 4. A panel ID: the Orbit panel registered now in the Conn profile the calling node is bound to, and the Project its
//!    `orbitProject` slug (and `orbitProjectId`, when present) names.
//!
//! Never `instances.domain`, a suffix, a wildcard or a name guess, and never the first of several Projects. The
//! lookup and the access checks (the Project's, then an Instance's own scope) run in one read transaction. The read
//! never contacts the website, never wakes a sleeping Instance and starts nothing.
//!
//! Every answer is `200` with one typed `outcome`. Only `resolved` carries identifiers; `unresolved`, `ambiguous`,
//! `stale` and `unauthorized` carry nothing else: no Project or Instance ID, upstream or candidate list. The request's
//! `surface`, `panel_id`, `app_bundle_id` and `expected_target` never grant access: the authenticated caller's grants
//! decide alone.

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
        projects::{self as pdb, ProjectTarget},
        routes::{self as rdb, AnnotationTarget, TargetRoute},
    },
    extensions,
    validation::project_target::canonical_app_bundle_id,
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

/// Which client captured the target. It chooses the lookup context the request must carry; it never grants access.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Surface {
    Chrome,
    ConnMacBrowser,
    NativeApp,
    ConnPanel,
}

/// The one lookup context a request carries.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Lookup {
    /// A canonical HTTPS origin's host name, lowercased.
    Origin(String),
    /// A native app's canonical (lowercased) bundle ID.
    AppBundleId(String),
    /// A Conn panel ID.
    Panel(String),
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
    lookup: Lookup,
    /// Validated so a client cannot send an unknown surface; access never reads it.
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

/// What matched. `direct` and `public_proxy` name an Instance; the others name a Project alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Route {
    Direct,
    PublicProxy,
    ExternalDomain,
    AppBundleId,
    Panel,
}

impl From<TargetRoute> for Route {
    fn from(route: TargetRoute) -> Self {
        match route {
            TargetRoute::Direct => Self::Direct,
            TargetRoute::PublicProxy => Self::PublicProxy,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
struct Target {
    project_id: i64,
    /// `None` (`null`) for a Project-only target: an external domain, a bundle ID or a panel.
    instance_id: Option<i64>,
    route: Route,
}

const FIELDS: &[&str] = &[
    "origin",
    "app_bundle_id",
    "panel_id",
    "surface",
    "expected_target",
];
const BODY_RULE: &str =
    "only origin, app_bundle_id, panel_id, surface and expected_target may be sent";
const ORIGIN_RULE: &str = "origin must be a canonical HTTPS origin: https:// and a host name of at least two labels, with no port, credentials, path, query or fragment";
const ORIGIN_FORBIDDEN: &str = "origin is sent only by the chrome and conn_browser surfaces";
const BUNDLE_RULE: &str = "app_bundle_id must be a reverse-DNS bundle ID of at least two dot-separated segments of letters, digits and hyphens, at most 255 bytes";
const BUNDLE_FORBIDDEN: &str = "app_bundle_id is sent only by the native_app surface";
const PANEL_RULE: &str = "panel_id must be 1 to 64 lowercase letters, digits and hyphens";
const PANEL_FORBIDDEN: &str = "panel_id is sent only by the conn_panel surface";
const SURFACE_RULE: &str = "surface must be chrome, conn_browser, native_app or conn_panel";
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

/// One lookup context field: the surfaces that send it, its rule and its parser.
struct Context {
    field: &'static str,
    surfaces: &'static [Surface],
    rule: &'static str,
    forbidden: &'static str,
    parse: fn(&str) -> Option<Lookup>,
}

const CONTEXTS: [Context; 3] = [
    Context {
        field: "origin",
        surfaces: &[Surface::Chrome, Surface::ConnMacBrowser],
        rule: ORIGIN_RULE,
        forbidden: ORIGIN_FORBIDDEN,
        parse: |value| origin_host(value).map(Lookup::Origin),
    },
    Context {
        field: "app_bundle_id",
        surfaces: &[Surface::NativeApp],
        rule: BUNDLE_RULE,
        forbidden: BUNDLE_FORBIDDEN,
        parse: |value| canonical_app_bundle_id(value).ok().map(Lookup::AppBundleId),
    },
    Context {
        field: "panel_id",
        surfaces: &[Surface::ConnPanel],
        rule: PANEL_RULE,
        forbidden: PANEL_FORBIDDEN,
        parse: |value| orbit_extension::is_panel_id(value).then(|| Lookup::Panel(value.to_owned())),
    },
];

/// Validates the body strictly. Every refusal names its field with a fixed rule and never repeats what was sent.
fn request(body: &Map<String, Value>) -> Result<Request, Vec<(&'static str, &'static str)>> {
    let mut errors = Vec::new();
    if body.keys().any(|key| !FIELDS.contains(&key.as_str())) {
        errors.push(("body", BODY_RULE));
    }
    let surface = match body.get("surface").and_then(Value::as_str) {
        Some("chrome") => Some(Surface::Chrome),
        Some("conn_browser") => Some(Surface::ConnMacBrowser),
        Some("native_app") => Some(Surface::NativeApp),
        Some("conn_panel") => Some(Surface::ConnPanel),
        _ => None,
    };
    if surface.is_none() {
        errors.push(("surface", SURFACE_RULE));
    }
    // Each surface carries exactly its own lookup context; the others must be missing.
    let mut lookup = None;
    for context in CONTEXTS {
        let value = body.get(context.field);
        match surface {
            Some(surface) if context.surfaces.contains(&surface) => {
                match value.and_then(Value::as_str).and_then(context.parse) {
                    Some(parsed) => lookup = Some(parsed),
                    None => errors.push((context.field, context.rule)),
                }
            }
            Some(_) if value.is_some() => errors.push((context.field, context.forbidden)),
            _ => {}
        }
    }
    let expected = match body.get("expected_target") {
        None | Some(Value::Null) => Ok(None),
        Some(value) => expected_target(value).map(Some).ok_or(()),
    };
    if expected.is_err() {
        errors.push(("expected_target", EXPECTED_RULE));
    }
    match (lookup, surface, expected) {
        (Some(lookup), Some(surface), Ok(expected)) if errors.is_empty() => Ok(Request {
            lookup,
            surface,
            expected,
        }),
        _ => Err(errors),
    }
}

/// What the lookup context names, before any access check.
enum Candidate {
    None,
    Several,
    Instance { id: i64, via: TargetRoute },
    Project { id: i64, via: Route },
}

/// The one Project that declares `value`, or why there is not exactly one.
async fn declared(target: ProjectTarget, value: &str, via: Route) -> ApiResult<Candidate> {
    Ok(
        match pdb::projects_with_target(target, value).await?.as_slice() {
            [] => Candidate::None,
            [id] => Candidate::Project { id: *id, via },
            _ => Candidate::Several,
        },
    )
}

/// The Project the Orbit panel `panel_id` registered for `node` names now. A panel whose slug names no Project, or
/// whose `orbitProjectId` names another Project than its slug, never resolves: the first is `unresolved`, the second
/// `ambiguous` (two Projects could answer).
async fn panel_project(node: &str, panel_id: &str) -> ApiResult<Candidate> {
    let Some(panel) = extensions::registered_panel(node, panel_id).await? else {
        return Ok(Candidate::None);
    };
    let Some(project) = pdb::get_project(&panel.project_slug).await? else {
        return Ok(Candidate::None);
    };
    if panel.project_id.is_some_and(|id| id != project.id) {
        return Ok(Candidate::Several);
    }
    Ok(Candidate::Project {
        id: project.id,
        via: Route::Panel,
    })
}

/// What the lookup names. Managed Routes and public proxies come first and are final; external domains answer only for
/// a host no Route serves.
async fn candidate(caller: &Caller, lookup: &Lookup) -> ApiResult<Candidate> {
    match lookup {
        Lookup::Origin(host) => match rdb::annotation_target(host).await? {
            AnnotationTarget::Ambiguous => Ok(Candidate::Several),
            AnnotationTarget::Instance { id, via } => Ok(Candidate::Instance { id, via }),
            AnnotationTarget::Unresolved => {
                declared(ProjectTarget::ExternalDomain, host, Route::ExternalDomain).await
            }
        },
        Lookup::AppBundleId(bundle) => {
            declared(ProjectTarget::AppBundleId, bundle, Route::AppBundleId).await
        }
        Lookup::Panel(panel) => panel_project(&caller.node, panel).await,
    }
}

/// The outcome for `request` as `caller` may see it, read in the caller's transaction.
async fn outcome(state: &AppState, caller: &Caller, request: &Request) -> ApiResult<Outcome> {
    // Ambiguity is settled before any access check or target, so several candidates never expose one.
    let target = match candidate(caller, &request.lookup).await? {
        Candidate::None => return Ok(Outcome::Unresolved),
        Candidate::Several => return Ok(Outcome::Ambiguous),
        Candidate::Instance { id, via } => {
            let Some(instance) = idb::get(id).await? else {
                return Ok(Outcome::Unresolved);
            };
            Target {
                project_id: instance.project_id,
                instance_id: Some(id),
                route: via.into(),
            }
        }
        Candidate::Project { id, via } => Target {
            project_id: id,
            instance_id: None,
            route: via,
        },
    };
    // The Project's access and, for an Instance, its own scope (its node and worker node), both now.
    let mut allowed = access::allows_project(state, &caller.node, target.project_id).await?;
    if allowed && let Some(instance_id) = target.instance_id {
        allowed = access::admit(state, caller, &Scope::Instance(instance_id))
            .await?
            .is_ok();
    }
    if !allowed {
        return Ok(Outcome::Unauthorized);
    }
    // Only an authorized, resolved target can be stale against the binding the client remembers. A remembered
    // Instance differs from a Project-only target.
    if let Some(expected) = request.expected
        && (expected.project_id != target.project_id
            || expected
                .instance_id
                .is_some_and(|id| Some(id) != target.instance_id))
    {
        return Ok(Outcome::Stale);
    }
    Ok(Outcome::Resolved { target })
}

/// A capture's target lookup, validated exactly as a `resolve-target` body is. Hub annotation intake
/// (`annotation:create`) carries one and resolves it again here, so a client never chooses its own destination.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetLookup(Request);

impl TargetLookup {
    /// Validates `body` with the `resolve-target` rules. Each refusal names its field with a fixed rule.
    ///
    /// # Errors
    ///
    /// The fields that break a rule, with the rule each breaks.
    pub fn parse(body: &Map<String, Value>) -> Result<Self, Vec<(&'static str, &'static str)>> {
        request(body).map(Self)
    }

    /// The surface that captured the target, as the API names it.
    #[must_use]
    pub const fn surface(&self) -> &'static str {
        match self.0.surface {
            Surface::Chrome => "chrome",
            Surface::ConnMacBrowser => "conn_browser",
            Surface::NativeApp => "native_app",
            Surface::ConnPanel => "conn_panel",
        }
    }

    /// The lookup context field and its canonical value, as a capture keeps it.
    #[must_use]
    pub fn context(&self) -> (&'static str, String) {
        match &self.0.lookup {
            Lookup::Origin(host) => ("origin", format!("https://{host}")),
            Lookup::AppBundleId(bundle) => ("app_bundle_id", bundle.clone()),
            Lookup::Panel(panel) => ("panel_id", panel.clone()),
        }
    }
}

/// What a [`TargetLookup`] resolves to for a caller. Only `Resolved` names a destination.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resolution {
    Resolved {
        project_id: i64,
        instance_id: Option<i64>,
    },
    Unresolved,
    Ambiguous,
    Stale,
    Unauthorized,
}

impl Resolution {
    /// The `resolve-target` outcome name.
    #[must_use]
    pub const fn outcome(self) -> &'static str {
        match self {
            Self::Resolved { .. } => "resolved",
            Self::Unresolved => "unresolved",
            Self::Ambiguous => "ambiguous",
            Self::Stale => "stale",
            Self::Unauthorized => "unauthorized",
        }
    }
}

/// Resolves `lookup` for `caller` with the same rules and access checks as `resolve-target`. Run it inside the
/// caller's transaction, so the answer and the writes it allows see one state of the records.
///
/// # Errors
///
/// A database failure.
pub async fn resolve(
    state: &AppState,
    caller: &Caller,
    lookup: &TargetLookup,
) -> ApiResult<Resolution> {
    Ok(match outcome(state, caller, &lookup.0).await? {
        Outcome::Resolved { target } => Resolution::Resolved {
            project_id: target.project_id,
            instance_id: target.instance_id,
        },
        Outcome::Unresolved => Resolution::Unresolved,
        Outcome::Ambiguous => Resolution::Ambiguous,
        Outcome::Stale => Resolution::Stale,
        Outcome::Unauthorized => Resolution::Unauthorized,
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

    use super::{ExpectedTarget, Lookup, Outcome, Route, Surface, Target, origin_host, request};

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
            json!({"origin": "https://app.test", "surface": "conn_browser",
            "expected_target": {"project_id": 3, "instance_id": 9}}),
        )
        .unwrap();
        assert_eq!(ok.lookup, Lookup::Origin("app.test".into()));
        assert_eq!(ok.surface, Surface::ConnMacBrowser);
        assert_eq!(
            ok.expected,
            Some(ExpectedTarget {
                project_id: 3,
                instance_id: Some(9)
            })
        );
        let plain = parse(json!({"origin": "https://app.test", "surface": "chrome"})).unwrap();
        assert_eq!((plain.surface, plain.expected), (Surface::Chrome, None));
        // A bundle ID is case-insensitive and matches in its lowercase canonical form.
        let native =
            parse(json!({"surface": "native_app", "app_bundle_id": "com.Acme.App"})).unwrap();
        assert_eq!(
            (native.surface, native.lookup),
            (
                Surface::NativeApp,
                Lookup::AppBundleId("com.acme.app".into())
            )
        );
        let panel = parse(json!({"surface": "conn_panel", "panel_id": "shop-2",
            "expected_target": {"project_id": 3}}))
        .unwrap();
        assert_eq!(
            (panel.surface, panel.lookup),
            (Surface::ConnPanel, Lookup::Panel("shop-2".into()))
        );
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
                json!({"origin": "https://app.test", "surface": "commander_browser"}),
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
            (
                json!({"origin": "https://app.test", "surface": "chrome", "url": "https://app.test/a"}),
                "body",
            ),
            // Each surface sends its own context alone.
            (
                json!({"origin": "https://app.test", "surface": "chrome", "panel_id": "tasks"}),
                "panel_id",
            ),
            (
                json!({"origin": "https://app.test", "surface": "conn_browser", "app_bundle_id": "com.acme.app"}),
                "app_bundle_id",
            ),
            (json!({"surface": "native_app"}), "app_bundle_id"),
            (
                json!({"surface": "native_app", "app_bundle_id": "com.acme.app", "origin": "https://app.test"}),
                "origin",
            ),
            (
                json!({"surface": "native_app", "app_bundle_id": "com.acme.*"}),
                "app_bundle_id",
            ),
            (
                json!({"surface": "native_app", "app_bundle_id": "acme"}),
                "app_bundle_id",
            ),
            (
                json!({"surface": "native_app", "app_bundle_id": "https://com.acme.app"}),
                "app_bundle_id",
            ),
            (
                json!({"surface": "native_app", "app_bundle_id": "com.acme.app/x"}),
                "app_bundle_id",
            ),
            (
                json!({"surface": "native_app", "app_bundle_id": 7}),
                "app_bundle_id",
            ),
            (json!({"surface": "conn_panel"}), "panel_id"),
            (
                json!({"surface": "conn_panel", "panel_id": "Tasks"}),
                "panel_id",
            ),
            (json!({"surface": "conn_panel", "panel_id": ""}), "panel_id"),
            (
                json!({"surface": "conn_panel", "panel_id": "a".repeat(65)}),
                "panel_id",
            ),
            (
                json!({"surface": "conn_panel", "panel_id": "tasks", "app_bundle_id": "com.acme.app"}),
                "app_bundle_id",
            ),
            (
                json!({"surface": "conn_panel", "panel_id": "tasks", "project_id": 3}),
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
                instance_id: Some(9),
                route: Route::PublicProxy,
            },
        };
        assert_eq!(
            json!(resolved),
            json!({"outcome": "resolved", "target": {"project_id": 3, "instance_id": 9, "route": "public_proxy"}})
        );
        // A Project-only target names its Project and an explicit null Instance.
        for (route, name) in [
            (Route::ExternalDomain, "external_domain"),
            (Route::AppBundleId, "app_bundle_id"),
            (Route::Panel, "panel"),
        ] {
            let project_only = Outcome::Resolved {
                target: Target {
                    project_id: 3,
                    instance_id: None,
                    route,
                },
            };
            assert_eq!(
                json!(project_only),
                json!({"outcome": "resolved", "target": {"project_id": 3, "instance_id": null, "route": name}})
            );
        }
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
