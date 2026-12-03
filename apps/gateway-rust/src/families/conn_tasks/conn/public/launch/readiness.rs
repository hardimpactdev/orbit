//! Conn-specific qualification after the shared default Instance and access checks.
use laravel::{axum::http::StatusCode, db::AnyTransaction};
use serde_json::{Value, json};

use crate::activity_http::{Answer, error};

#[derive(laravel::db::FromRow)]
struct Project {
    slug: String,
    kind: String,
    source_access: String,
    default_branch: Option<String>,
    root: Option<String>,
    repository_url: Option<String>,
    source_profile_error: Option<String>,
    php_version: Option<String>,
}

#[derive(laravel::db::FromRow)]
struct Placement {
    status: String,
    platform: String,
    production: bool,
    development: bool,
}

pub(super) async fn qualify(
    tx: &mut AnyTransaction<'_>,
    project: i64,
    node: i64,
) -> laravel::Result<Option<Answer>> {
    let Some(project) = tx
        .query(
            "select slug, type as kind, source_access, default_branch, root, repository_url,
        source_profile_error, php_version from projects where id = ?",
        )
        .bind(project)
        .select_one_as::<Project>()
        .await?
    else {
        return Ok(Some(super::super::missing()));
    };
    if let Some(refusal) = source(&project)? {
        return Ok(Some(refusal));
    }
    let Some(placement) = tx.query("select n.status, n.platform,
        exists(select 1 from node_roles r where r.node_id = n.id and r.role = 'app-prod' and r.status = 'active') as production,
        exists(select 1 from node_roles r where r.node_id = n.id and r.role = 'app-dev' and r.status = 'active') as development
        from nodes n where id = ?").bind(node).select_one_as::<Placement>().await? else {
        return Ok(Some(super::super::missing()));
    };
    if let Some(refusal) = placement_refusal(&placement) {
        return Ok(Some(refusal));
    }
    if let Some(code) = project.source_profile_error {
        return Ok(Some((
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"error": {"code": code, "message": "Fix this Project's source metadata in Orbit.", "details": {}}}),
            None,
        )));
    }
    if matches!(project.kind.as_str(), "laravel-app" | "symfony-app")
        && let Some(refusal) = php_refusal(project.php_version.as_deref())?
    {
        return Ok(Some(refusal));
    }

    // Conn supplies the Instance lifecycle contribution whenever it is installed. It can
    // record the server even when reads and pairing are disabled.
    let router = tx.query("select id from nodes where id = (
        select cast(value as integer) from settings where scope_type = 'gateway' and scope_id = 0
            and key = 'ai_router.node_id' and is_secret = 0 and length(value) > 0 and value not glob '*[^0-9]*')
        and exists(select 1 from settings where scope_type = 'gateway' and scope_id = 0
            and key = 'ai_router.enabled' and value = '1' and is_secret = 0)")
        .scalar::<i64>().await?;
    let Some(router) = router else {
        return Ok(Some(model_refusal("ai_router.disabled")));
    };
    let guard = tx
        .query(
            "select json_extract(input, '$.intent.state') from operations
        where node_id = ? and kind in ('ai_router.task_guard', 'ai_router.model_forwarder')
            and status = 'succeeded' order by id desc limit 1",
        )
        .bind(router)
        .scalar::<String>()
        .await?;
    Ok((guard.as_deref() != Some("present")).then(|| model_refusal("ai_router.guard_missing")))
}

fn source(project: &Project) -> laravel::Result<Option<Answer>> {
    if project.source_access == "gh_cli" {
        return Ok(Some(error(
            StatusCode::SERVICE_UNAVAILABLE,
            "operation.kind_unavailable",
            "Use GitHub App source access for this Project in Orbit.",
            json!({}),
        )));
    }
    let invalid = "Set a valid repository, default branch and root for this Project in Orbit.";
    if !project.default_branch.as_deref().is_some_and(branch)
        || !project
            .root
            .as_deref()
            .is_some_and(|root| root_valid(root, &project.kind))
    {
        return Ok(Some(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "project.source_defaults_incomplete",
            invalid,
            json!({}),
        )));
    }
    let Some(origin) = project.repository_url.as_deref() else {
        return Ok(Some(error(
            StatusCode::CONFLICT,
            "project.repository_required",
            invalid,
            json!({}),
        )));
    };
    let illegal = pcre2::bytes::RegexBuilder::new()
        .utf(true)
        .build(r"[\p{Z}\p{C}]")?;
    let scp = pcre2::bytes::Regex::new(r"\Agit@[^:?#]+:[^?#]+\z")?;
    let parseable = !illegal.is_match(origin.as_bytes())?
        && (scp.is_match(origin.as_bytes())?
            || reqwest::Url::parse(origin).is_ok_and(|url| {
                url.host_str().is_some()
                    && origin
                        .split_once("://")
                        .is_some_and(|(_, rest)| rest.contains('/'))
                    && url.query().is_none()
                    && url.fragment().is_none()
                    && url.password().is_none()
                    && (url.scheme() == "ssh"
                        || (url.scheme() == "https"
                            && !origin
                                .split_once("://")
                                .unwrap_or_default()
                                .1
                                .split('/')
                                .next()
                                .unwrap_or_default()
                                .contains('@')))
            }));
    if !parseable {
        return Err(std::io::Error::other(format!(
            "Invalid Git origin for Project [{}]",
            project.slug
        ))
        .into());
    }
    Ok(None)
}

fn branch(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && name != "HEAD"
        && !name.starts_with('-')
        && !name.ends_with('.')
        && !name.contains("..")
        && !name.contains("@{")
        && !name.bytes().any(|byte| {
            matches!(
                byte,
                0..=32 | 127 | b'~' | b'^' | b':' | b'?' | b'*' | b'[' | b'\\'
            )
        })
        && name
            .split('/')
            .all(|part| !part.is_empty() && !part.starts_with('.') && !part.ends_with(".lock"))
}

fn root_valid(root: &str, kind: &str) -> bool {
    (root == "." && matches!(kind, "laravel-package" | "node-package"))
        || (root.len() <= 255
            && root.split('/').all(|segment| {
                !matches!(segment, "" | "." | "..")
                    && segment
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
            }))
}

fn placement_refusal(node: &Placement) -> Option<Answer> {
    let (status, code, message) = if node.production {
        (
            StatusCode::CONFLICT,
            "instance.candidate_required",
            "Use a development Node without an active app-prod role.",
        )
    } else if node.status != "active" || node.platform != "linux" {
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            "instance.node_inactive",
            "Use an active Linux Node for this Project's default Instance.",
        )
    } else if !node.development {
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            "instance.node_not_app_dev",
            "Add the app-dev role to the default Instance's Node.",
        )
    } else {
        return None;
    };
    Some(error(status, code, message, json!({})))
}

fn php_refusal(version: Option<&str>) -> laravel::Result<Option<Answer>> {
    const MESSAGE: &str =
        "Set a supported PHP version for this Project and update its container runtime.";
    let Some(version) = version else {
        return Ok(Some(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "project.source_defaults_incomplete",
            MESSAGE,
            json!({}),
        )));
    };
    let recipe = instance_recipe()?;
    Ok(recipe["php"]["versions"][version]["url"]
        .as_str()
        .is_none()
        .then(|| {
            error(
                StatusCode::CONFLICT,
                "instance.host_unavailable",
                MESSAGE,
                json!({}),
            )
        }))
}

pub(super) fn instance_recipe() -> laravel::Result<Value> {
    let checkout = std::env::var("ORBIT_GATEWAY_CHECKOUT")
        .unwrap_or_else(|_| "/home/orbit/orbit/apps/gateway".into());
    let checkout = std::path::Path::new(&checkout);
    let deployed = checkout
        .parent()
        .and_then(std::path::Path::parent)
        .is_some_and(std::path::Path::is_symlink);
    let recipe = if deployed {
        serde_json::from_slice::<Value>(&std::fs::read(
            checkout.join("resources/machine-software/core.yaml"),
        )?)?
    } else {
        serde_json::from_str::<Value>(include_str!(
            "../../../../../../../gateway/resources/machine-software/core.yaml"
        ))?
    };
    Ok(recipe["instances"].clone())
}

fn model_refusal(code: &'static str) -> Answer {
    error(
        StatusCode::CONFLICT,
        code,
        "Set up the model router and apply its guard in Orbit.",
        json!({}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_checks_match_branch_and_project_root_rules() {
        assert!(branch("release/český"));
        for reserved in [
            "HEAD",
            "-topic",
            "test/.hidden",
            "test//topic",
            "topic.lock",
            "x@{y",
            "x..y",
        ] {
            assert!(!branch(reserved), "{reserved}");
        }
        assert!(root_valid(".", "node-package"));
        assert!(!root_valid(".", "laravel-app"));
        assert!(root_valid("app/public", "laravel-app"));
        assert!(!root_valid("app/../public", "laravel-app"));
    }

    #[test]
    fn production_placement_refusal_precedes_host_status() {
        let mut node = Placement {
            status: "inactive".into(),
            platform: "linux".into(),
            production: true,
            development: false,
        };
        assert_eq!(
            placement_refusal(&node).unwrap().2,
            Some("instance.candidate_required")
        );
        node.production = false;
        assert_eq!(
            placement_refusal(&node).unwrap().2,
            Some("instance.node_inactive")
        );
        node.status = "active".into();
        assert_eq!(
            placement_refusal(&node).unwrap().2,
            Some("instance.node_not_app_dev")
        );
        node.development = true;
        assert!(placement_refusal(&node).is_none());
    }

    #[tokio::test]
    async fn launch_requires_the_latest_successful_model_guard_to_be_present() -> laravel::Result<()>
    {
        let file = tempfile::NamedTempFile::new()?;
        let url = format!("sqlite://{}", file.path().display());
        let application = laravel::Application::configure()
            .replace_env(laravel::config::Env::default())
            .with_config(move |config, _| {
                config.database.add_connection(
                    "gateway",
                    laravel::config::database::ConnectionConfig::new(url),
                );
            })
            .create();
        application.scope(async || {
            let db = crate::activity_http::gateway_db()?;
            for statement in [
                "create table projects (id integer primary key, slug text, type text, source_access text, default_branch text,
                    root text, repository_url text, source_profile_error text, php_version text)",
                "insert into projects values (1,'fixture','node-package','github_app','main','.','https://github.com/orbit/fixture',null,null)",
                "create table nodes (id integer primary key, status text, platform text)",
                "insert into nodes values (2,'active','linux'), (3,'active','linux')",
                "create table node_roles (node_id integer, role text, status text)",
                "insert into node_roles values (2,'app-dev','active')",
                "create table settings (scope_type text, scope_id integer, key text, value text, is_secret integer)",
                "insert into settings values ('gateway',0,'ai_router.enabled','1',0), ('gateway',0,'ai_router.node_id','3',0)",
                "create table operations (id integer primary key, node_id integer, kind text, status text, input text)",
                r#"insert into operations values
                    (1,3,'ai_router.task_guard','succeeded','{"intent":{"state":"present"}}'),
                    (2,3,'ai_router.model_forwarder','succeeded','{"intent":{"state":"absent"}}'),
                    (3,3,'ai_router.task_guard','failed','{"intent":{"state":"present"}}')"#,
            ] {
                db.query(statement).statement().await?;
            }
            let mut tx = db.begin().await?;
            assert_eq!(qualify(&mut tx, 1, 2).await?.unwrap().2, Some("ai_router.guard_missing"));
            tx.query("update operations set status = 'succeeded' where id = 3").statement().await?;
            assert!(qualify(&mut tx, 1, 2).await?.is_none());
            Ok(())
        }).await
    }
}
