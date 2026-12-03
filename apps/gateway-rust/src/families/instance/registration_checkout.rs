//! Check the Node's checkout report before recording registration facts.

use laravel::{axum::http::StatusCode, db::AnyTransaction};
use serde::Serialize;
use serde_json::{Value, json};

use crate::{
    activity_http::{Answer, error, gateway_db},
    engine,
};

#[allow(
    dead_code,
    reason = "The registration handler classifies the reported source"
)]
pub(super) struct CheckoutEvidence<'a> {
    pub(super) branch: Option<&'a str>,
    pub(super) commit: &'a str,
    pub(super) common: &'a str,
    pub(super) default_branch: Option<&'a str>,
    pub(super) origin: &'a str,
    pub(super) artisan: &'a str,
    pub(super) composer: Option<&'a str>,
    pub(super) protect_environment: bool,
}

#[allow(
    dead_code,
    reason = "The public registration handler qualifies the stored Node observation"
)]
pub(super) async fn read_report(
    node: i64,
    checkout: &str,
) -> laravel::Result<Result<Value, Answer>> {
    let absent = || {
        conflict(
            "instance.source_invalid",
            "Orbit can't verify the checkout: the Node agent has not reported it recently. Try again when the agent reports.",
        )
    };
    let report = gateway_db()?
        .query(
            "select f.data from node_facts f join nodes n on n.id=f.node_id
            where f.node_id=? and f.kind='checkout' and f.subject=?
            and n.status='active' and n.platform='linux'
            and length(n.wireguard_ip)>0 and length(n.ssh_host_fingerprint)>0",
        )
        .bind(node)
        .bind(checkout)
        .scalar::<String>()
        .await?;
    if crate::firewall_list::agent_view_state(node)["state"] != "online" {
        return Ok(Err(absent()));
    }
    Ok(report
        .and_then(|data| serde_json::from_str(&data).ok())
        .ok_or_else(absent))
}

#[allow(
    dead_code,
    reason = "The public registration handler checks the Node fact"
)]
pub(super) fn check_report<'a>(
    fact: &'a Value,
    checkout: &str,
    application: &str,
    repository_identity: Option<&str>,
    user: &str,
) -> Result<CheckoutEvidence<'a>, Answer> {
    let source_invalid = |message| conflict("instance.source_invalid", message);
    let owner_invalid = |message| conflict("instance.source_owner_invalid", message);
    if fact["application"].as_str() != Some(application) {
        return Err(source_invalid(
            "The agent has not reported the requested application directory.",
        ));
    }
    let linked = fact["linked"].as_bool();
    let common = fact["common_dir"]
        .as_str()
        .filter(|common| common.ends_with("/.git") && storage_path(common));
    let common = common
        .filter(|common| {
            fact["top_level"].as_str() == Some(checkout)
                && linked == Some(*common != format!("{checkout}/.git"))
                && fact["worktrees"]
                    .as_array()
                    .is_some_and(|trees| trees.iter().any(|tree| tree.as_str() == Some(checkout)))
        })
        .ok_or_else(|| {
            conflict(
                "instance.registration_conflict",
                "The path is not a checkout of its reported shared repository.",
            )
        })?;
    let origin = fact["origin"].as_str().unwrap_or_default();
    if identity(origin).as_deref() != repository_identity {
        return Err(conflict(
            "instance.source_identity_invalid",
            "The checkout origin is not the Project repository.",
        ));
    }
    if fact["owner"].as_str() != Some(user) {
        return Err(owner_invalid(
            "The checkout does not belong to the Node account.",
        ));
    }
    let commit = fact["head"].as_str().ok_or_else(|| {
        error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "instance.source_invalid",
            "The checkout has no commit.",
            json!({}),
        )
    })?;
    let environment = fact.get("env").ok_or_else(|| source_invalid(
        "Orbit can't verify the checkout environment permissions. Wait for an updated agent report.",
    ))?;
    let protect_environment = if environment.is_null() {
        false
    } else {
        if environment["kind"].as_str() != Some("regular") {
            return Err(source_invalid(
                "The checkout environment must be a regular file.",
            ));
        }
        if environment["owner"].as_str() != Some(user) {
            return Err(owner_invalid(
                "The checkout environment must belong to the Node account.",
            ));
        }
        // The Checkout fact schema accepts octal permissions of a regular file.
        !environment["mode"]
            .as_str()
            .and_then(|mode| u32::from_str_radix(mode, 8).ok())
            .is_some_and(|mode| mode & 0o077 == 0)
    };
    Ok(CheckoutEvidence {
        branch: fact["branch"].as_str(),
        commit,
        common,
        default_branch: fact["default_branch"].as_str(),
        origin,
        artisan: match fact["artisan"].as_str() {
            Some("regular") => "regular",
            Some("symlink") => "unsafe",
            _ => "absent",
        },
        composer: fact["composer"].as_str(),
        protect_environment,
    })
}

impl<'a> CheckoutEvidence<'a> {
    /// Apply the source profile to the agent-verified checkout facts.
    #[allow(
        dead_code,
        reason = "The public registration handler freezes these facts"
    )]
    pub(super) fn registration_facts(&self, project_type: &str) -> Result<Facts<'a>, Answer> {
        let profile = classify(self.composer, self.artisan, project_type)?;
        let repository = self
            .origin
            .trim_end_matches('/')
            .rsplit(['/', ':'])
            .next()
            .unwrap_or_default();
        let lower_name = repository.to_lowercase();
        let name = lower_name.strip_suffix(".git").unwrap_or(&lower_name);
        let mut slug = String::new();
        let mut separated = false;
        for character in name.chars() {
            if character.is_ascii_lowercase() || character.is_ascii_digit() || character == '-' {
                if separated {
                    slug.push('-');
                    separated = false;
                }
                slug.push(character);
            } else {
                separated = true;
            }
        }
        if separated {
            slug.push('-');
        }
        let slug = slug.strip_prefix('-').unwrap_or(&slug);
        let slug = slug.strip_suffix('-').unwrap_or(slug).to_owned();
        Ok(Facts {
            registered: true,
            branch: self.branch,
            commit: self.commit,
            detached: self.branch.is_none(),
            digest: None,
            common: self.common,
            default_branch: self.default_branch,
            inferred_slug: slug,
            php_version: profile.php,
            laravel: profile.laravel,
        })
    }
}

#[derive(Debug, Eq, PartialEq)]
struct SourceProfile {
    php: Option<&'static str>,
    laravel: bool,
}

fn classify(
    composer: Option<&str>,
    entry: &str,
    project_type: &str,
) -> Result<SourceProfile, Answer> {
    let empty = SourceProfile {
        php: None,
        laravel: false,
    };
    let Some(composer) = composer.filter(|source| {
        !source
            .trim_matches([' ', '\t', '\n', '\r', '\0', '\u{b}'])
            .is_empty()
    }) else {
        return Ok(empty);
    };
    if project_type == "monorepo" {
        return Ok(empty);
    }
    if composer.len() > 1_048_576 {
        return Err(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "app-dev.source_metadata_unsafe",
            "The checkout metadata is unsafe.",
            json!({}),
        ));
    }
    let invalid = |code| {
        error(
            StatusCode::UNPROCESSABLE_ENTITY,
            code,
            "The development source metadata is invalid or unsupported.",
            json!({}),
        )
    };
    let version_invalid = || invalid("app-dev.php_version_unsupported");
    let source = serde_json::from_str::<Value>(composer)
        .ok()
        .filter(|value| value.is_object() || value.is_array())
        .ok_or_else(version_invalid)?;
    let require = &source["require"];
    let constraint = match &require["php"] {
        Value::Null => None,
        Value::String(constraint) => Some(constraint.as_str()),
        _ => return Err(version_invalid()),
    };
    let php = Some(crate::composer_constraint::select(constraint).map_err(|_| version_invalid())?);

    if project_type == "symfony-app" {
        let framework = require.get("symfony/framework-bundle");
        if entry == "unsafe"
            || (entry == "regular") != framework.is_some()
            || framework.is_some_and(|version| !version.is_string())
        {
            return Err(invalid("app-dev.symfony_source_invalid"));
        }
        return Ok(SourceProfile {
            php,
            laravel: false,
        });
    }

    let declarations: Vec<_> = [
        &require["laravel/framework"],
        &source["require-dev"]["laravel/framework"],
    ]
    .into_iter()
    .filter(|value| !value.is_null())
    .collect();
    let is_package = project_type == "laravel-package";
    if (!is_package && (entry == "unsafe" || (entry == "regular") != (declarations.len() == 1)))
        || declarations
            .first()
            .is_some_and(|version| !version.is_string())
    {
        return Err(invalid("app-dev.laravel_source_invalid"));
    }
    Ok(SourceProfile {
        php,
        laravel: !is_package && entry == "regular",
    })
}

fn conflict(code: &'static str, message: &str) -> Answer {
    error(StatusCode::CONFLICT, code, message, json!({}))
}

pub(super) fn storage_path(path: &str) -> bool {
    !path.bytes().any(|byte| byte.is_ascii_control())
        && path.strip_prefix('/').is_some_and(|segments| {
            segments
                .split('/')
                .all(|segment| !matches!(segment, "" | "." | ".."))
        })
}

fn identity(origin: &str) -> Option<String> {
    if origin.is_empty()
        || origin.contains(['?', '#'])
        || origin.contains("REDACTED@")
        || origin.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return None;
    }
    let (host, path) = if let Some(scp) = origin.strip_prefix("git@") {
        let (host, path) = scp.split_once(':')?;
        if host.is_empty() || path.is_empty() {
            return None;
        }
        (host, path)
    } else {
        let (scheme, address) = origin.split_once("://")?;
        let (authority, path) = address.split_once('/')?;
        match scheme {
            "https" if !authority.contains('@') => {}
            "ssh"
                if !authority
                    .split_once('@')
                    .is_some_and(|(user, _)| user.contains(':')) => {}
            _ => return None,
        }
        let url = reqwest::Url::parse(origin).ok()?;
        // Keep the original path. URL normalization folds dot segments, unlike Git identity.
        let host = url.host_str()?.to_owned();
        return Some(format!("{}/{}", host.to_ascii_lowercase(), git_path(path)));
    };
    Some(format!("{}/{}", host.to_ascii_lowercase(), git_path(path)))
}

fn git_path(path: &str) -> &str {
    let path = path.trim_matches('/');
    path.strip_suffix(".git")
        .unwrap_or(path)
        .trim_end_matches('/')
}

/// Facts frozen at admission, for both record-only activation and native settlement.
#[derive(Serialize)]
#[allow(
    dead_code,
    reason = "Registration admission and settlement share these facts"
)]
pub(super) struct Facts<'a> {
    pub(super) registered: bool,
    pub(super) branch: Option<&'a str>,
    pub(super) commit: &'a str,
    pub(super) detached: bool,
    pub(super) digest: Option<&'a str>,
    pub(super) common: &'a str,
    pub(super) default_branch: Option<&'a str>,
    pub(super) inferred_slug: String,
    pub(super) php_version: Option<&'a str>,
    pub(super) laravel: bool,
}

/// Record observed source facts before capturing registration effects. An active
/// checkout can be registered again with the same reservation, as in PHP.
#[allow(
    dead_code,
    reason = "The registration writer captures effects from the reserved checkout"
)]
pub(super) async fn reserve(
    tx: &mut AnyTransaction<'_>,
    instance: i64,
    node: i64,
    checkout: &str,
    registration: &str,
    facts: &Facts<'_>,
    setup: bool,
) -> laravel::Result<()> {
    let layout = if facts.common == format!("{checkout}/.git") {
        "checkout"
    } else {
        "worktree"
    };
    let updated = tx.query("update instances set source_layout=?, branch=?, branch_override=?, starting_commit=?,
        selected_php_version=?, source_is_laravel=?, registration_source_digest=?, registration_detached=?,
        registration_common_repository_path=?, status='reserved', first_setup_pending=?, updated_at=?
        where id=? and node_id=? and checkout_path=? and registration_request_id=? and status in ('reserved','active')
        returning id")
        .bind(layout)
        .bind(facts.branch).bind(facts.branch).bind(facts.commit)
        .bind(facts.php_version).bind(facts.laravel).bind(facts.digest).bind(facts.detached)
        .bind(facts.common).bind(setup).bind(engine::now())
        .bind(instance).bind(node).bind(checkout).bind(registration)
        .scalar::<i64>().await?;
    if updated != Some(instance) {
        return Err(laravel::abort_with(409, "instance.registration_conflict"));
    }
    Ok(())
}

/// Settle the verified checkout on the same writer that applies its registration result.
#[allow(
    dead_code,
    reason = "The synchronous registration and native settlement share this writer"
)]
pub(super) async fn activate(
    tx: &mut AnyTransaction<'_>,
    instance: i64,
    node: i64,
    checkout: &str,
    registration: &str,
    facts: &Facts<'_>,
) -> laravel::Result<()> {
    reserve(tx, instance, node, checkout, registration, facts, false).await?;
    let now = engine::now();
    tx.query(
        "update instances set status='active', provisioning_step='active',
        registration_completed_at=?, failed_step=null, error_code=null, updated_at=? where id=?",
    )
    .bind(&now)
    .bind(&now)
    .bind(instance)
    .statement()
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_composer_source_with_the_shared_php_constraint_matcher() {
        let laravel = r#"{"require":{"php":"~8.4.0","laravel/framework":"^13.0"}}"#;
        assert_eq!(
            classify(Some(laravel), "regular", "laravel-app").unwrap(),
            SourceProfile {
                php: Some("8.4"),
                laravel: true
            },
        );
        assert_eq!(
            classify(Some(laravel), "regular", "laravel-package").unwrap(),
            SourceProfile {
                php: Some("8.4"),
                laravel: false
            },
        );
        assert_eq!(
            classify(Some(laravel), "unsafe", "monorepo").unwrap(),
            SourceProfile {
                php: None,
                laravel: false
            },
        );
        assert_eq!(
            classify(Some(laravel), "unsafe", "laravel-app")
                .unwrap_err()
                .2,
            Some("app-dev.laravel_source_invalid"),
        );
        assert_eq!(
            classify(
                Some(r#"{"require":{"php":"^7.4"}}"#),
                "absent",
                "laravel-package"
            )
            .unwrap_err()
            .2,
            Some("app-dev.php_version_unsupported"),
        );
        assert_eq!(
            classify(
                Some(r#"{"require":{"php":"^8.4","symfony/framework-bundle":"^8"}}"#),
                "regular",
                "symfony-app"
            )
            .unwrap(),
            SourceProfile {
                php: Some("8.5"),
                laravel: false
            },
        );
    }

    #[tokio::test]
    async fn activation_requires_the_same_reservation_and_uses_the_callers_transaction()
    -> laravel::Result<()> {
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
                "create table instances(id integer primary key,node_id integer,checkout_path text,
                 registration_request_id text,status text,source_layout text,branch text,branch_override text,
                 starting_commit text,selected_php_version text,source_is_laravel boolean,
                 registration_source_digest text,registration_detached boolean,
                 registration_common_repository_path text,provisioning_step text,
                 registration_completed_at text,first_setup_pending boolean,failed_step text,error_code text,updated_at text)",
                "insert into instances(id,node_id,checkout_path,registration_request_id,status,first_setup_pending)
                 values(2,3,'/checkout','reservation','reserved',1)",
            ] {
                db.query(sql).statement().await?;
            }
            let facts = Facts {
                registered: true, branch: Some("main"), commit: "abc", detached: false,
                digest: None, common: "/checkout/.git", default_branch: Some("main"),
                inferred_slug: "app".to_owned(), php_version: Some("8.5"), laravel: true,
            };
            let mut tx = db.begin().await?;
            assert!(activate(&mut tx, 2, 3, "/checkout", "stale", &facts).await.is_err());
            activate(&mut tx, 2, 3, "/checkout", "reservation", &facts).await?;
            let applied = tx.query("select count(*) from instances where id=2 and status='active'
                and provisioning_step='active' and first_setup_pending=0 and branch='main'
                and starting_commit='abc' and registration_completed_at is not null")
                .scalar::<i64>().await?;
            assert_eq!(applied, Some(1));
            reserve(&mut tx, 2, 3, "/checkout", "reservation", &facts, true).await?;
            let retry = tx.query("select count(*) from instances where id=2 and status='reserved'
                and first_setup_pending=1 and selected_php_version='8.5'
                and registration_completed_at is not null")
                .scalar::<i64>().await?;
            assert_eq!(retry, Some(1));

            tx.rollback().await?;
            assert_eq!(db.query("select status from instances where id=2").scalar::<String>().await?.as_deref(), Some("reserved"));
            Ok(())
        }).await
    }

    #[test]
    fn report_checks_checkout_identity_and_environment_before_activation() {
        let checkout = "/home/orbit/apps/site/default";
        let application = format!("{checkout}/app");
        let mut fact = json!({
            "application": application, "top_level": checkout,
            "common_dir": "/home/orbit/apps/site/base/.git", "linked": true,
            "worktrees": [checkout], "origin": "git@Example.test:org/site.git",
            "owner": "orbit", "head": "abc", "branch": null, "artisan": "symlink",
            "env": {"kind":"regular", "owner":"orbit", "mode":"0644"},
        });
        fn check(fact: &Value) -> Result<CheckoutEvidence<'_>, Answer> {
            check_report(
                fact,
                "/home/orbit/apps/site/default",
                "/home/orbit/apps/site/default/app",
                Some("example.test/org/site"),
                "orbit",
            )
        }
        let evidence = check(&fact).ok().unwrap();
        assert_eq!(evidence.branch, None);
        assert_eq!(evidence.artisan, "unsafe");
        assert!(evidence.protect_environment);

        fact["env"]["mode"] = json!("0600");
        assert!(!check(&fact).ok().unwrap().protect_environment);
        fact["env"]["owner"] = json!("other");
        assert_eq!(
            check(&fact).err().unwrap().2,
            Some("instance.source_owner_invalid")
        );
        fact.as_object_mut().unwrap().remove("env");
        assert_eq!(
            check(&fact).err().unwrap().2,
            Some("instance.source_invalid")
        );
        fact["origin"] = json!("https://example.test/other/site.git");
        assert_eq!(
            check(&fact).err().unwrap().2,
            Some("instance.source_identity_invalid")
        );
    }
}
