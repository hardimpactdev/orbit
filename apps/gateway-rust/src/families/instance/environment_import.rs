//! Capture the checkout and serving release for an Instance environment import.

use laravel::{axum::http::StatusCode, db::AnyTransaction};
use serde_json::{Value, json};

use crate::activity_http::{Answer, error};
use crate::engine;

#[derive(laravel::db::FromRow)]
struct Placement {
    instance_id: i64,
    node_id: i64,
    instance_status: String,
    provisioning_step: Option<String>,
    node_status: String,
    checkout_path: Option<String>,
    user: Option<String>,
    production_user: Option<String>,
    production_home: Option<String>,
    release_started: Option<String>,
    release: Option<String>,
    root: Option<String>,
    laravel: Option<bool>,
    runtime: bool,
    development: bool,
    production: bool,
}

const PLACEMENT: &str = "select i.id as instance_id, i.node_id, i.status as instance_status, i.provisioning_step,
    n.status as node_status, i.checkout_path, n.user, i.production_user, i.production_home,
    i.production_release_started_at as release_started, i.production_release as release,
    coalesce(i.root, p.root) as root, i.source_is_laravel as laravel,
    exists(select 1 from instance_runtimes where instance_id=i.id) as runtime,
    (exists(select 1 from node_roles where node_id=n.id and role='app-dev')
        or (not exists(select 1 from node_roles where node_id=n.id and role in ('app-dev','app-prod'))
            and coalesce(json_extract(n.settings,'$.ci.places'),0)>0
            and exists(select 1 from node_roles where node_id=n.id and role='ci-runner' and status<>'removing'))) as development,
    exists(select 1 from node_roles where node_id=n.id and role='app-prod') as production
    from instances i join nodes n on n.id=i.node_id join projects p on p.id=i.project_id
    where i.id=?";

const ROUTE_CHECK: &str = "select count(*) as routes, coalesce(sum(case when
    r.status in ('active','activating') and r.replaced_by_route_id is null and r.replaces_route_id is null
    and r.failed_step is null and r.error_code is null and (
        r.replacement_step is null or (
            r.replacement_step in ('public-activated','ingress-firewall','cleanup')
            and r.publication='public' and r.node_id is null
            and exists(select 1 from clusters c where c.id=r.cluster_id and (
                r.kind='custom_proxy' or (c.state='active' and exists(
                    select 1 from node_roles a join nodes n on n.id=a.node_id
                    where a.cluster_id=c.id and a.role='router' and a.status='active' and n.status='active'))))
            and (select n.status from node_roles a join nodes n on n.id=a.node_id
                where a.cluster_id=r.cluster_id and a.role='ingress'
                and (a.status in ('active','provisioning') or (a.status='failed' and a.failed_step like 'converge:%'))
                order by a.id limit 1)='active'
        )
    ) then 0 else 1 end),0) as unready
    from routes r where r.web_root is null and exists(
        select 1 from route_targets t where t.route_id=r.id and t.instance_id=?)";

fn unavailable() -> Answer {
    error(
        StatusCode::CONFLICT,
        "env.owner_unavailable",
        "The Instance environment owner is not available for this operation.",
        json!({}),
    )
}

fn application_directory(checkout: &str, root: Option<&str>) -> String {
    let base = checkout.trim_end_matches('/');
    match root {
        None | Some("" | "." | "public") => base.to_owned(),
        Some(root) => format!("{base}/{}", root.strip_suffix("/public").unwrap_or(root)),
    }
}

fn safe_path(path: &str) -> bool {
    !path.contains(['\n', '\r'])
        && path.strip_prefix('/').is_some_and(|segments| {
            segments
                .split('/')
                .all(|segment| !matches!(segment, "" | "." | ".."))
        })
}

fn safe_user(user: &str) -> bool {
    let mut bytes = user.bytes();
    user.len() <= 32
        && bytes
            .next()
            .is_some_and(|byte| byte.is_ascii_lowercase() || byte == b'_')
        && bytes
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"_-".contains(&byte))
}

impl Placement {
    fn intent(&self, replace: bool, selection_unconfirmed: bool) -> Result<Value, Answer> {
        if self.runtime {
            return Err(error(
                StatusCode::SERVICE_UNAVAILABLE,
                "operation.kind_unavailable",
                "This command does not reach an Instance in a container yet.",
                json!({}),
            ));
        }
        let release: Value = self
            .release
            .as_deref()
            .and_then(|release| serde_json::from_str(release).ok())
            .unwrap_or_default();
        let live = release["live"].as_str();
        let has_release = self.release_started.is_some() || self.release.is_some();
        let production = self.production && !self.development;
        if !production && has_release {
            return Err(error(
                StatusCode::CONFLICT,
                "deployment.identity_invalid",
                "The recorded release belongs to a different AppProd placement.",
                json!({}),
            ));
        }
        let target = if production && (self.release_started.is_some() || live.is_some()) {
            let Some(live) = live.filter(|_| !selection_unconfirmed) else {
                return Err(error(
                    StatusCode::CONFLICT,
                    "deployment.selection_unconfirmed",
                    "Wait for the serving production release to be confirmed before changing its runtime.",
                    json!({}),
                ));
            };
            let short: String = live.chars().take(12).collect();
            Some(
                json!({"instance_id": self.instance_id, "node_id": self.node_id,
                "project": "orbit-releases", "name": format!("instance-{}-{short}", self.instance_id), "release": live}),
            )
        } else {
            None
        };
        if self.instance_status != "active"
            || self.provisioning_step.as_deref() != Some("active")
            || self.development == self.production
        {
            return Err(unavailable());
        }
        let Some(laravel) = self.laravel else {
            return Err(error(
                StatusCode::CONFLICT,
                "instance.source_profile_missing",
                "The Instance has no recorded source profile and cannot be used.",
                json!({}),
            ));
        };
        if self.node_status != "active" {
            return Err(unavailable());
        }

        let checkout = self.checkout_path.as_deref().unwrap_or_default();
        let (path, user) = if target.is_some() {
            let root = self
                .root
                .as_deref()
                .filter(|root| root.ends_with("/public"));
            (
                application_directory("/srv/workspace/current", root),
                "orbit",
            )
        } else if production {
            let home = self.production_home.as_deref().unwrap_or_default();
            if !checkout.starts_with(&format!("{home}/releases/")) {
                return Err(unavailable());
            }
            (
                home.to_owned(),
                self.production_user.as_deref().unwrap_or_default(),
            )
        } else {
            let base = if laravel {
                application_directory(checkout, self.root.as_deref())
            } else {
                checkout.to_owned()
            };
            (base, self.user.as_deref().unwrap_or_default())
        };
        if !safe_path(&path) || !safe_user(user) {
            return Err(unavailable());
        }
        let mut input = json!({"instance_id": self.instance_id, "replace": replace,
            "direct_import": {"node_id": self.node_id, "base": path, "user": user}});
        if let Some(target) = target {
            input["production_control"] = target;
        }
        Ok(input)
    }
}

/// Read the frozen import intent under the caller’s write reservation.
pub(super) async fn capture(
    tx: &mut AnyTransaction<'_>,
    instance: i64,
    node: i64,
    replace: bool,
) -> laravel::Result<Result<Value, Answer>> {
    let Some(placement) = tx
        .query(PLACEMENT)
        .bind(instance)
        .select_one_as::<Placement>()
        .await?
    else {
        return Ok(Err(error(
            StatusCode::NOT_FOUND,
            "http.404",
            "Resource not found.",
            json!({}),
        )));
    };
    if placement.node_id != node {
        return Ok(Err(error(
            StatusCode::CONFLICT,
            "deployment.identity_invalid",
            "The Instance placement changed after admission.",
            json!({}),
        )));
    }
    let selection_unconfirmed = tx
        .query(
            "select exists(select 1 from operations where lock_key=?
        and json_extract(input,'$.production_release') is not null)",
        )
        .bind(format!("instance:{instance}"))
        .scalar::<bool>()
        .await?
        .unwrap_or_default();
    let input = match placement.intent(replace, selection_unconfirmed) {
        Ok(input) => input,
        Err(answer) => return Ok(Err(answer)),
    };
    #[derive(laravel::db::FromRow)]
    struct RouteCheck {
        routes: i64,
        unready: i64,
    }
    let check = tx
        .query(ROUTE_CHECK)
        .bind(instance)
        .select_one_as::<RouteCheck>()
        .await?
        .ok_or_else(|| engine::fail("engine.instance_plan_mismatch"))?;
    Ok(if check.routes > 1 || check.unready != 0 {
        Err(unavailable())
    } else {
        Ok(input)
    })
}

#[derive(laravel::db::FromRow)]
pub(crate) struct SignedCheckout {
    pub(crate) checkout_path: String,
    pub(crate) user: String,
}

/// Qualify a host checkout for the sealed executor branch, both before admission and before reading.
pub(crate) async fn signed_checkout(
    tx: &mut AnyTransaction<'_>,
    instance: i64,
    node: i64,
) -> laravel::Result<Option<SignedCheckout>> {
    tx.query("select i.checkout_path, n.user from instances i join nodes n on i.node_id=n.id
        where i.id=? and i.node_id=? and i.status='active' and i.provisioning_step='active'
        and i.source_is_laravel=0 and n.status='active' and n.user<>'root'
        and exists (select 1 from node_roles where node_id=n.id and role='app-dev' and status='active')
        and not exists (select 1 from node_roles where node_id=n.id and role='app-prod')
        and not exists (select 1 from instance_runtimes where instance_id=i.id)")
        .bind(instance).bind(node).select_one_as().await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn development() -> Placement {
        Placement {
            instance_id: 7,
            node_id: 4,
            instance_status: "active".into(),
            provisioning_step: Some("active".into()),
            node_status: "active".into(),
            checkout_path: Some("/home/orbit/site".into()),
            user: Some("orbit".into()),
            production_user: None,
            production_home: None,
            release_started: None,
            release: None,
            root: Some("app/public".into()),
            laravel: Some(true),
            runtime: false,
            development: true,
            production: false,
        }
    }

    #[test]
    fn import_freezes_the_application_path_and_preserves_replace() {
        let mut placement = development();
        let intent = placement.intent(true, false).unwrap();
        assert_eq!(intent["replace"], true);
        assert_eq!(
            intent["direct_import"],
            json!({
                "node_id": 4, "base": "/home/orbit/site/app", "user": "orbit"
            })
        );
        placement.laravel = Some(false);
        assert_eq!(
            placement.intent(false, false).unwrap()["direct_import"]["base"],
            "/home/orbit/site"
        );
        placement.runtime = true;
        assert_eq!(
            placement.intent(false, false).unwrap_err().1["error"]["code"],
            "operation.kind_unavailable"
        );
    }

    #[test]
    fn production_uses_the_confirmed_release_or_the_admitted_home() {
        let mut placement = development();
        placement.production = true;
        placement.development = false;
        placement.production_home = Some("/srv/site".into());
        placement.production_user = Some("deployer".into());
        placement.checkout_path = Some("/srv/site/releases/initial".into());
        let ordinary = placement.intent(false, false).unwrap();
        assert_eq!(
            ordinary["direct_import"],
            json!({
                "node_id": 4, "base": "/srv/site", "user": "deployer"
            })
        );
        placement.release_started = Some("2026-12-03 15:00:00".into());
        let unavailable = placement.intent(false, false).unwrap_err();
        assert_eq!(
            unavailable.1["error"]["code"],
            "deployment.selection_unconfirmed"
        );
        placement.release = Some(r#"{"live":"aaaabbbbccccddddeeeeffff0000111122223333"}"#.into());
        let serving = placement.intent(true, false).unwrap();
        assert_eq!(
            serving["production_control"]["name"],
            "instance-7-aaaabbbbcccc"
        );
        assert_eq!(
            serving["direct_import"],
            json!({
                "node_id": 4, "base": "/srv/workspace/current/app", "user": "orbit"
            })
        );
        assert!(placement.intent(false, true).is_err());
    }
}
