use laravel::{axum::http::StatusCode, db::AnyTransaction};
use serde_json::json;

use super::App;
use crate::{
    activity_http::{Answer, error},
    families::instance::environment,
};

#[derive(laravel::db::FromRow)]
struct Target {
    instance_id: i64,
    status: String,
    provisioning_step: Option<String>,
    source_is_laravel: Option<bool>,
    checkout_path: String,
    root: Option<String>,
    user: String,
    production_home: Option<String>,
    production_user: Option<String>,
    placement: Option<String>,
    domain: Option<String>,
    route_id: Option<i64>,
}

pub(super) async fn update_targets(
    tx: &mut AnyTransaction<'_>,
    app: &App,
    secret: &str,
) -> laravel::Result<Result<Vec<i64>, Answer>> {
    let targets = tx.query(
        "select i.id as instance_id, i.status, i.provisioning_step, i.source_is_laravel, i.checkout_path,
            coalesce(i.root,p.root) as root, n.user, i.production_home, i.production_user,
            (select case
                when count(*)=1 then min(role)
                when count(*)=0 and coalesce(json_extract(n.settings,'$.ci.places'),0)>0 and exists(
                    select 1 from node_roles ci where ci.node_id=n.id and ci.role='ci-runner' and ci.status<>'removing'
                ) then 'app-dev' end
             from node_roles a where a.node_id=n.id and a.role in ('app-dev','app-prod')) as placement,
            r.domain, t.route_id
         from websocket_app_targets t join instances i on i.id=t.instance_id
         join nodes n on n.id=i.node_id join projects p on p.id=i.project_id
         left join routes r on r.id=t.route_id
         where t.websocket_app_id=? order by i.id"
    ).bind(app.id).select_as::<Target>().await?;
    let mut ids = Vec::with_capacity(targets.len());
    for target in targets {
        if let Err(answer) = validate_owner(tx, &target).await? {
            return Ok(Err(answer));
        }
        let host = target.domain.as_deref().unwrap_or("reverb.orbit");
        let port = if target.route_id.is_some() {
            "443"
        } else {
            "8443"
        };
        let values = [
            ("BROADCAST_CONNECTION", "reverb"),
            ("REVERB_APP_ID", app.app_id.as_str()),
            ("REVERB_APP_KEY", app.key.as_str()),
            ("REVERB_APP_SECRET", secret),
            ("REVERB_HOST", host),
            ("REVERB_PORT", port),
            ("REVERB_SCHEME", "https"),
        ];
        if let Err(answer) = environment::put_many(tx, target.instance_id, &values).await? {
            return Ok(Err(answer));
        }
        ids.push(target.instance_id);
    }
    Ok(Ok(ids))
}

async fn validate_owner(
    tx: &mut AnyTransaction<'_>,
    target: &Target,
) -> laravel::Result<Result<(), Answer>> {
    let unavailable = || {
        error(
            StatusCode::CONFLICT,
            "env.owner_unavailable",
            "The Instance environment owner is not available for this operation.",
            json!({}),
        )
    };
    if target.status != "active"
        || target.provisioning_step.as_deref() != Some("active")
        || target.placement.is_none()
    {
        return Ok(Err(unavailable()));
    }
    let Some(laravel) = target.source_is_laravel else {
        return Ok(Err(error(
            StatusCode::CONFLICT,
            "instance.source_profile_missing",
            "The Instance has no recorded source profile and cannot be used.",
            json!({}),
        )));
    };
    let invalid_route = tx.query(
        "select count(*)>1 or coalesce(max(
            r.status not in ('active','activating') or r.replaced_by_route_id is not null or r.replaces_route_id is not null
            or r.failed_step is not null or r.error_code is not null
            or (r.replacement_step is not null and not coalesce((
                r.replacement_step in ('public-activated','ingress-firewall','cleanup')
                and r.publication='public' and r.node_id is null and exists(
                    select 1 from clusters c where c.id=r.cluster_id and (r.kind='custom_proxy' or c.state='active')
                    and (r.kind='custom_proxy' or (
                        select n.status from node_roles a join nodes n on n.id=a.node_id
                        where a.cluster_id=c.id and a.role='router' and a.status='active' order by a.id limit 1
                    )='active')
                    and (
                        select n.status from node_roles a join nodes n on n.id=a.node_id
                        where a.cluster_id=c.id and a.role='ingress'
                        and (a.status in ('active','provisioning') or (a.status='failed' and substr(a.failed_step,1,9)='converge:'))
                        order by a.id limit 1
                    )='active'
                )),0))
        ),0)
        from routes r where r.web_root is null and exists(
            select 1 from route_targets t where t.route_id=r.id and t.instance_id=?
        )"
    ).bind(target.instance_id).scalar::<bool>().await?.unwrap_or(true);
    if invalid_route || (target.route_id.is_some() && target.domain.is_none()) {
        return Ok(Err(unavailable()));
    }
    let (path, user) = if target.placement.as_deref() == Some("app-prod") {
        let (Some(home), Some(user)) = (&target.production_home, &target.production_user) else {
            return Ok(Err(unavailable()));
        };
        if !target
            .checkout_path
            .starts_with(&format!("{home}/releases/"))
        {
            return Ok(Err(unavailable()));
        }
        (home.to_owned(), user)
    } else {
        let mut path = target.checkout_path.clone();
        if laravel {
            let root = target.root.as_deref().unwrap_or("");
            let root = root.strip_suffix("/public").unwrap_or(root);
            path.truncate(path.trim_end_matches('/').len());
            if !matches!(root, "." | "" | "public") {
                path.push('/');
                path.push_str(root);
            }
        }
        (path, &target.user)
    };
    let valid_path = !path.contains(['\n', '\r'])
        && path.strip_prefix('/').is_some_and(|path| {
            path.split('/')
                .all(|segment| !matches!(segment, "" | "." | ".."))
        });
    let valid_user = user.len() <= 32
        && user
            .as_bytes()
            .first()
            .is_some_and(|b| b.is_ascii_lowercase() || *b == b'_')
        && user
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'));
    Ok(if valid_path && valid_user {
        Ok(())
    } else {
        Err(unavailable())
    })
}
