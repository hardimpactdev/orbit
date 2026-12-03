//! Public registration qualification before the Instance writer opens.

use std::{net::SocketAddr, path::Path};

use laravel::{
    axum::http::{HeaderMap, StatusCode},
    db::AnyTransaction,
};
use serde_json::{Value, json};

use super::{registration_checkout, registration_request::RegistrationRequest};
use crate::{
    activity_http::{Answer, active_peer, allows_serving, error, gateway_db},
    credential_admission, public_http,
    route_publication::{contributions::Contributions, dns},
};

const KIND: &str = "instance.register";

#[derive(laravel::db::FromRow, PartialEq)]
#[allow(
    dead_code,
    reason = "The registration writer reloads these qualified placement facts"
)]
pub(super) struct Placement {
    pub(super) instance: i64,
    pub(super) registration: String,
    pub(super) project: i64,
    pub(super) node: i64,
    pub(super) checkout: String,
    pub(super) application: String,
    pub(super) user: String,
    pub(super) project_type: String,
    pub(super) repository: Option<String>,
    pub(super) repository_identity: Option<String>,
    pub(super) domain_suffix: Option<String>,
}

#[derive(laravel::db::FromRow)]
struct Node {
    user: String,
    apps: Option<String>,
    tld: Option<String>,
}

#[derive(laravel::db::FromRow)]
struct VpnNode {
    id: i64,
}

#[derive(laravel::db::FromRow)]
struct Project {
    slug: String,
    default_branch: Option<String>,
    root: Option<String>,
    project_type: String,
    repository_url: Option<String>,
    repository_identity: Option<String>,
    nested_fleet: bool,
}

#[derive(laravel::db::FromRow)]
struct Reservation {
    id: i64,
    project_id: i64,
    name: String,
    root: Option<String>,
    registration_request_id: Option<String>,
    status: String,
}

#[allow(
    dead_code,
    reason = "The public handler consumes the preflight or returns the stored receipt"
)]
pub(super) enum Preflight {
    Replay { node: i64, data: Value },
    Checkout(Box<Prepared>),
}

#[allow(dead_code, reason = "Captured before opening the registration writer")]
pub(super) struct VpnPublication {
    pub(super) node: i64,
    pub(super) separate_caddy: Option<Contributions>,
    pub(super) dns: Vec<dns::Hostname>,
}

impl VpnPublication {
    /// Render both fleet projections with a single observation of extension hostnames.
    /// The Route plan compares the artifacts before admitting its read-only VPN capture.
    #[allow(
        dead_code,
        reason = "The native registration writer supplies both fleet catalogs"
    )]
    pub(super) async fn capture_dns(
        &self,
        tx: &mut laravel::db::AnyTransaction<'_>,
        before: &[dns::Site<'_>],
        after: &[dns::Site<'_>],
    ) -> laravel::Result<[Box<serde_json::value::RawValue>; 2]> {
        let before = dns::capture(tx, before, &self.dns).await?;
        let after = dns::capture(tx, after, &self.dns).await?;
        Ok([
            before.native_artifact(self.node)?,
            after.native_artifact(self.node)?,
        ])
    }
}

#[allow(
    dead_code,
    reason = "Registration consumes prepared inputs in its writer"
)]
pub(super) struct Prepared {
    pub(super) request: RegistrationRequest,
    pub(super) placement: Placement,
    pub(super) report: Value,
    pub(super) key: Option<(String, String)>,
    pub(super) contributions: Option<Contributions>,
    pub(super) vpn: Option<VpnPublication>,
    pub(super) signed_protection_qualified: bool,
}

/// Resolve public access, request identity and the external observations before
/// the registration transaction. Mutable placement facts are checked again by the writer.
#[allow(
    dead_code,
    reason = "Registration is switched on as one endpoint after both response paths are ready"
)]
pub(super) async fn preflight(
    peer: SocketAddr,
    request_id: &str,
    headers: &HeaderMap,
    raw: &[u8],
) -> laravel::Result<Result<Preflight, Answer>> {
    let caller = match active_peer(peer).await? {
        Ok(caller) => caller,
        Err(answer) => return Ok(Err(answer)),
    };
    if !allows_serving(caller.id, caller.id).await? {
        return Ok(Err(error(
            StatusCode::FORBIDDEN,
            "node_access.required",
            "Node access is required.",
            json!({"consumer_node":{"id":caller.id,"name":caller.name},
                "serving_node":{"id":caller.id,"name":caller.name}}),
        )));
    }
    let key = match public_http::idempotency_key(headers) {
        Ok(key) => key.map(|value| {
            (
                value.to_owned(),
                public_http::operation_fingerprint(None, "[]", raw),
            )
        }),
        Err(answer) => return Ok(Err(answer)),
    };
    let db = gateway_db()?;
    if let Some((key, fingerprint)) = key.as_ref() {
        let mut observer = db.begin().await?;
        let replay = public_http::operation_replay(&mut observer, KIND, key, fingerprint).await?;
        let response = match replay {
            Ok(Some(id)) => Some(Ok(Preflight::Replay {
                node: caller.id,
                data: crate::firewall::operation_data(&mut observer, id, true).await?,
            })),
            Ok(None) => None,
            Err(answer) => Some(Err(answer)),
        };
        observer.commit().await?;
        if let Some(response) = response {
            return Ok(response);
        }
    }

    let request = match RegistrationRequest::validate(raw).await? {
        Ok(request) => request,
        Err(answer) => return Ok(Err(answer)),
    };
    let mut observer = db.begin().await?;
    let placement = resolve(&mut observer, caller.id, &request).await?;
    observer.commit().await?;
    let placement = match placement {
        Ok(placement) => placement,
        Err(answer) => return Ok(Err(answer)),
    };
    let report =
        match registration_checkout::read_report(placement.node, &placement.checkout).await? {
            Ok(report) => report,
            Err(answer) => return Ok(Err(answer)),
        };
    let evidence = match registration_checkout::check_report(
        &report,
        &placement.checkout,
        &placement.application,
        placement.repository_identity.as_deref(),
        &placement.user,
    ) {
        Ok(evidence) => evidence,
        Err(answer) => return Ok(Err(answer)),
    };
    if let Err(answer) = evidence.registration_facts(&placement.project_type) {
        return Ok(Err(answer));
    }
    if let Some(domain) = &request.domain
        && !placement.domain_suffix.as_deref().is_some_and(|suffix| {
            domain
                .trim_matches([' ', '\n', '\r', '\t', '\0', '\u{b}'])
                .to_lowercase()
                .strip_suffix(suffix)
                .is_some_and(|prefix| prefix.ends_with('.'))
        })
    {
        return Ok(Err(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "route.domain_invalid",
            "The registration domain must be within the Node TLD.",
            json!({}),
        )));
    }

    let contributions = request
        .fetch_contributions(request_id, placement.node)
        .await?;
    let vpn = if contributions.is_some() {
        let nodes = db
            .query(
                "select n.id from nodes n where n.status='active' and exists(
            select 1 from node_roles r where r.node_id=n.id and r.role='vpn' and r.status='active'
        ) order by n.id limit 2",
            )
            .select_as::<VpnNode>()
            .await?;
        match nodes.as_slice() {
            [] => None,
            [node] => {
                let separate_caddy = if node.id == placement.node {
                    None
                } else {
                    Some(
                        credential_admission::caddy_contributions(request_id, caller.id, node.id)
                            .await?,
                    )
                };
                Some(VpnPublication {
                    node: node.id,
                    separate_caddy,
                    dns: credential_admission::dns_contributions(request_id, caller.id).await?,
                })
            }
            _ => {
                return Ok(Err(unavailable(
                    "This Gateway cannot capture the Route publication for those Nodes.",
                )));
            }
        }
    } else {
        None
    };
    let signed_protection_qualified = evidence.protect_environment
        && !request.setup
        && request.domain.is_none()
        && super::registration_handoff::qualify_protection(placement.node).await;
    Ok(Ok(Preflight::Checkout(Box::new(Prepared {
        request,
        placement,
        report,
        key,
        contributions,
        vpn,
        signed_protection_qualified,
    }))))
}

async fn resolve(
    tx: &mut AnyTransaction<'_>,
    node_id: i64,
    request: &RegistrationRequest,
) -> laravel::Result<Result<Placement, Answer>> {
    let node = tx.query("select n.user, json_extract(n.settings,'$.apps.path') as apps,n.tld
        from nodes n where n.id=? and n.status='active' and n.platform='linux'
        and exists(select 1 from node_roles r where r.node_id=n.id and r.role='app-dev' and r.status='active')")
        .bind(node_id).select_one_as::<Node>().await?;
    let Some(node) = node else {
        return Ok(Err(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "instance.caller_not_app_dev",
            "Registration requires an active app-dev caller Node.",
            json!({}),
        )));
    };
    let Some(project_id) = request.project else {
        return Ok(Err(unavailable(
            "Registration requires a named Project and one in-place checkout under its configured apps path.",
        )));
    };
    let project = tx
        .query(
            "select slug,default_branch,root,type as project_type,repository_url,
        repository_identity,nested_fleet from projects where id=?",
        )
        .bind(project_id)
        .select_one_as::<Project>()
        .await?;
    let Some(project) = project else {
        return Ok(Err(error(
            StatusCode::NOT_FOUND,
            "http.404",
            "Resource not found.",
            json!({}),
        )));
    };
    if project.nested_fleet {
        return Ok(Err(unavailable(
            "Only instance:create makes Instances of a nested-fleet Project, as containers.",
        )));
    }
    let reservation = tx
        .query(
            "select id,project_id,name,root,registration_request_id,status
        from instances where node_id=? and checkout_path=? order by id limit 1",
        )
        .bind(node_id)
        .bind(&request.source_path)
        .select_one_as::<Reservation>()
        .await?;
    let Some(reservation) = reservation else {
        return Ok(Err(error(
            StatusCode::CONFLICT,
            "instance.container_required",
            "New host registration is unavailable. Use instance:create to create a container Instance.",
            json!({}),
        )));
    };
    let requested = request.name.as_deref().unwrap_or_else(|| {
        request
            .source_path
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .unwrap_or_default()
    });
    let name = if project.default_branch.as_deref() == Some(requested) {
        "default"
    } else {
        requested
    };
    let label = |c: u8| c.is_ascii_lowercase() || c.is_ascii_digit();
    if name.len() > 63
        || !name.bytes().next().is_some_and(label)
        || !name.bytes().last().is_some_and(label)
        || !name.bytes().all(|c| label(c) || c == b'-')
    {
        return Ok(Err(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "instance.name_invalid",
            "The Instance name must be a lowercase DNS label.",
            json!({}),
        )));
    }
    let root = request.root.as_deref().or(project.root.as_deref());
    let Some(root) =
        root.filter(|root| super::registration_request::valid_root(root, &project.project_type))
    else {
        return Ok(Err(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "project.root_invalid",
            "The Project root is invalid.",
            json!({}),
        )));
    };
    if !super::registration_checkout::storage_path(&request.source_path)
        || !node.apps.as_deref().is_some_and(|apps| {
            super::registration_checkout::storage_path(apps)
                && Path::new(&request.source_path)
                    .parent()
                    .is_some_and(|parent| parent == Path::new(&format!("{apps}/{}", project.slug)))
        })
    {
        return Ok(Err(unavailable(
            "Registration requires a named Project and one in-place checkout under its configured apps path.",
        )));
    }
    if !valid_owner(&node.user) {
        return Ok(Err(error(
            StatusCode::CONFLICT,
            "instance.source_owner_invalid",
            "Registration requires the configured Node account.",
            json!({}),
        )));
    }
    let registration = reservation.registration_request_id.filter(|_| {
        reservation.project_id == project_id
            && reservation.name == name
            && reservation.root.as_deref().or(project.root.as_deref()) == Some(root)
            && matches!(reservation.status.as_str(), "reserved" | "active")
    });
    let Some(registration) = registration else {
        return Ok(Err(error(
            StatusCode::CONFLICT,
            "instance.registration_conflict",
            "The checkout already belongs to another Instance intent.",
            json!({}),
        )));
    };
    let application = match root {
        "public" | "." => request.source_path.clone(),
        root => format!(
            "{}/{}",
            request.source_path,
            root.strip_suffix("/public").unwrap_or(root)
        ),
    };
    Ok(Ok(Placement {
        instance: reservation.id,
        registration,
        project: project_id,
        node: node_id,
        checkout: request.source_path.clone(),
        application,
        user: node.user,
        project_type: project.project_type,
        repository: project.repository_url,
        repository_identity: project.repository_identity,
        domain_suffix: node.tld,
    }))
}

/// Revalidate the checked placement and its exclusive checkout before recording effects.
#[allow(
    dead_code,
    reason = "The public registration writer revalidates the observer's placement"
)]
pub(super) async fn check_writer(
    tx: &mut AnyTransaction<'_>,
    placement: &Placement,
    request: &RegistrationRequest,
) -> laravel::Result<Result<(), Answer>> {
    match resolve(tx, placement.node, request).await? {
        Ok(current) if &current == placement => {}
        Err(answer) => return Ok(Err(answer)),
        Ok(_) => {
            return Ok(Err(error(
                StatusCode::CONFLICT,
                "instance.registration_conflict",
                "The checkout already belongs to another Instance intent.",
                json!({}),
            )));
        }
    }

    if let Some(domain) = &request.domain {
        let domain = domain
            .trim_matches([' ', '\n', '\r', '\t', '\0', '\u{b}'])
            .to_lowercase();
        let taken = tx.query("select id from routes r where r.domain=? and
            (r.project_id<>? or (select count(*) from route_targets t where t.route_id=r.id)<>1
             or not exists(select 1 from route_targets t where t.route_id=r.id and t.instance_id=?))")
            .bind(domain)
            .bind(placement.project)
            .bind(placement.instance)
            .scalar::<i64>()
            .await?;
        if taken.is_some() {
            return Ok(Err(error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "route.domain_conflict",
                "The Route domain is already owned.",
                json!({}),
            )));
        }
    }
    let different = tx
        .query(
            "select r.id from routes r join route_targets t on t.route_id=r.id
        where t.instance_id=? and r.domain<>? limit 1",
        )
        .bind(placement.instance)
        .bind(request.domain.as_deref().unwrap_or_default())
        .scalar::<i64>()
        .await?;
    if different.is_some() {
        return Ok(Err(error(
            StatusCode::CONFLICT,
            "instance.registration_conflict",
            "Retry registration with its reserved Route domain.",
            json!({}),
        )));
    }

    #[derive(laravel::db::FromRow)]
    struct Checkout {
        checkout_path: Option<String>,
    }
    let managed = tx
        .query("select checkout_path from instances where node_id=? and id<>?")
        .bind(placement.node)
        .bind(placement.instance)
        .select_as::<Checkout>()
        .await?;
    let path = Path::new(&placement.checkout);
    if managed
        .iter()
        .filter_map(|row| row.checkout_path.as_deref())
        .filter(|candidate| registration_checkout::storage_path(candidate))
        .map(Path::new)
        .any(|candidate| candidate.starts_with(path) || path.starts_with(candidate))
    {
        return Ok(Err(error(
            StatusCode::CONFLICT,
            "instance.source_conflict",
            &format!(
                "Checkout path [{}] overlaps another managed checkout on this node.",
                placement.checkout
            ),
            json!({}),
        )));
    }
    Ok(Ok(()))
}

fn valid_owner(user: &str) -> bool {
    user != "root"
        && user.len() <= 32
        && user
            .bytes()
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c == b'_')
        && user
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'_' | b'-'))
}

fn unavailable(message: &str) -> Answer {
    error(
        StatusCode::SERVICE_UNAVAILABLE,
        "operation.kind_unavailable",
        message,
        json!({}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn resolves_the_existing_checkout_and_ignores_a_stale_reservation() -> laravel::Result<()>
    {
        let file = tempfile::NamedTempFile::new()?;
        let path = format!("sqlite://{}", file.path().display());
        let application = laravel::Application::configure()
            .with_config(move |config, _| {
                config.database.add_connection(
                    "gateway",
                    laravel::config::database::ConnectionConfig::new(path),
                );
            })
            .create();
        application.scope(async || {
            let db = gateway_db()?;
            for sql in [
                "create table nodes(id integer,user text,settings text,tld text,status text,platform text)",
                "create table node_roles(node_id integer,role text,status text)",
                "create table projects(id integer,slug text,default_branch text,root text,type text,
                    repository_url text,repository_identity text,nested_fleet integer)",
                "create table routes(id integer, project_id integer, domain text)",
                "create table route_targets(route_id integer, instance_id integer)",
                "create table instances(id integer,node_id integer,project_id integer,name text,root text,
                    registration_request_id text,status text,checkout_path text)",
                r#"insert into nodes values(2,'orbit','{"apps":{"path":"/home/orbit/apps"}}','dev.test','active','linux')"#,
                "insert into node_roles values(2,'app-dev','active')",
                "insert into projects values(3,'app','main','web/public','laravel-app',
                    'https://example.test/team/app','example.test/team/app',0)",
                "insert into instances values(4,2,3,'default',null,'registration','reserved','/home/orbit/apps/app/main')",
            ] {
                db.query(sql).statement().await?;
            }
            let request = RegistrationRequest {
                source_path: "/home/orbit/apps/app/main".into(), project: Some(3), name: None,
                root: None, domain: None, setup: false,
            };
            let mut tx = db.begin().await?;
            let placement = resolve(&mut tx, 2, &request).await?.ok().unwrap();
            assert_eq!(placement.application, "/home/orbit/apps/app/main/web");
            assert_eq!(placement.registration, "registration");
            assert_eq!(placement.instance, 4);
            assert!(check_writer(&mut tx, &placement, &request).await?.is_ok());
            tx.query("insert into instances values (5,2,3,'other',null,null,'active','/home/orbit/apps/app/main/nested')")
                .statement().await?;
            assert_eq!(check_writer(&mut tx, &placement, &request).await?.unwrap_err().2,
                Some("instance.source_conflict"));
            tx.query("update instances set root='different/public' where id=4").statement().await?;
            assert_eq!(check_writer(&mut tx, &placement, &request).await?.unwrap_err().2,
                Some("instance.registration_conflict"));
            Ok(())
        }).await
    }

    #[test]
    fn registration_uses_the_stock_non_root_account_shape() {
        for user in ["orbit", "app_dev-1", "_daemon"] {
            assert!(valid_owner(user), "{user}");
        }
        for user in ["root", "", "Upper", "9user", "dot.name", "a/user"] {
            assert!(!valid_owner(user), "{user}");
        }
    }
}
