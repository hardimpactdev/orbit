//! Shared PHP-FPM pools from the qualified Route catalog.

use std::collections::BTreeMap;

use serde_json::{Value, json};

use super::caddy::RouteSite;

#[derive(Clone)]
pub(crate) struct Pool {
    pub version: String,
    pub production_account: Option<(String, String)>,
}

/// One pool per application directory, even when several Routes use it.
pub(crate) fn render(user: &str, sites: &[RouteSite]) -> laravel::Result<Value> {
    let invalid = || laravel::abort_with(409, "app-dev.php_version_unsupported");
    let mut versions = BTreeMap::<&str, BTreeMap<&str, String>>::new();
    for site in sites {
        let Some(pool) = &site.shared_php else {
            continue;
        };
        if !supported(&pool.version) {
            return Err(invalid());
        }
        let socket = site.php_socket.as_deref().ok_or_else(invalid)?;
        let name = socket
            .strip_prefix("/run/php/")
            .and_then(|path| path.strip_suffix(".sock"))
            .ok_or_else(invalid)?;
        let configs = versions.entry(pool.version.as_str()).or_default();
        configs
            .entry(name)
            .or_insert_with(|| configuration(user, site, pool, name, socket));
    }
    let configurations: BTreeMap<_, _> = versions
        .into_iter()
        .map(|(version, pools)| (version, pools.into_values().collect::<Vec<_>>().join("\n")))
        .collect();
    Ok(json!({"configurations":configurations,"account_user":user}))
}

fn supported(version: &str) -> bool {
    let Some((major, minor)) = version.split_once('.') else {
        return false;
    };
    let number = |value: &str| {
        if (value.starts_with('0') && value.len() > 1)
            || !value.bytes().all(|byte| byte.is_ascii_digit())
        {
            return None;
        }
        value.parse::<u32>().ok()
    };
    number(major)
        .zip(number(minor))
        .is_some_and(|version| version >= (8, 4))
}

fn configuration(user: &str, site: &RouteSite, pool: &Pool, name: &str, socket: &str) -> String {
    let (user, group, directory, max_children, clear, home_env, validate, revalidate) =
        if let Some((user, home)) = &pool.production_account {
            (
                user.as_str(),
                user.as_str(),
                site.checkout_path.clone(),
                20,
                "yes",
                format!("env[HOME] = {home}\nenv[USER] = {user}\n"),
                0,
                "php_admin_value[opcache.revalidate_freq] = 0\n",
            )
        } else {
            let root = super::checkout::application_directory(&site.document_root);
            let checkout = site.checkout_path.trim_end_matches('/');
            let directory = if root.is_empty() {
                checkout.to_owned()
            } else {
                format!("{checkout}/{root}")
            };
            (
                user,
                "__ORBIT_NODE_GROUP__",
                directory,
                10,
                "no",
                String::new(),
                1,
                "",
            )
        };
    format!(
        "[{name}]\nuser = {user}\ngroup = {group}\nlisten = {socket}\nlisten.owner = {user}\nlisten.group = caddy\nlisten.mode = 0660\npm = ondemand\npm.max_children = {max_children}\npm.process_idle_timeout = 10s\npm.max_requests = 500\nchdir = {directory}\ncatch_workers_output = yes\nclear_env = {clear}\n{home_env}env[PATH] = /usr/local/bin:/opt/orbit/composer/vendor/bin:/usr/bin:/bin\nphp_admin_value[opcache.validate_timestamps] = {validate}\n{revalidate}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shares_an_application_pool_and_preserves_a_neighbor() {
        let site = |pool: &str, root: &str| RouteSite {
            checkout_path: "/home/orbit/app/current".into(),
            document_root: root.into(),
            php_socket: Some(format!("/run/php/{pool}.sock")),
            shared_php: Some(Pool {
                version: "8.5".into(),
                production_account: None,
            }),
            ..Default::default()
        };
        let copy = site("orbit-app-instance-1", "apps/web/public");
        let neighbor = site("orbit-app-instance-2", "public");
        let before = render("orbit", &[copy.clone(), copy, neighbor.clone()]).unwrap();
        let configurations = before["configurations"]["8.5"].as_str().unwrap();
        assert_eq!(configurations.matches("[orbit-app-instance-1]").count(), 1);
        assert!(
            configurations.starts_with(
                "[orbit-app-instance-1]\nuser = orbit\ngroup = __ORBIT_NODE_GROUP__\n"
            )
        );
        assert!(configurations.contains("chdir = /home/orbit/app/current/apps/web\n"));
        let after = render("orbit", &[neighbor]).unwrap();
        assert!(configurations.ends_with(after["configurations"]["8.5"].as_str().unwrap()));
        assert_eq!(after["account_user"], "orbit");
        assert!(!supported("08.5"));
        assert!(!supported("8.3"));
    }
}
