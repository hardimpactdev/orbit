//! websocket: the Reverb server Orbit runs (`hardimpactdev/orbit-reverb` at Orbit's pinned
//! ref), checked out into a release folder, linked to `/opt/<prefix>/websocket` and kept up by
//! `<prefix>-websocket.service` as the agent user, with Caddy in front.
//!
//! Orbit starts `orbit:reverb:start`, which loads its apps from the Gateway's websocket
//! registry. This Gateway has no registry yet, so the unit runs Reverb's own `reverb:start`
//! on the same checkout; it serves and answers health checks with no apps.

use super::{Owned, Settings, Step, caddy, pins, render, runtime};

const UNIT: &str = include_str!("../../../../../node/systemd/websocket.service");
const RELEASE: &str = include_str!("../../../../../node/scripts/reverb-release.sh");

pub fn unit(s: &Settings) -> String {
    format!("{}-websocket.service", s.prefix)
}

/// `/opt/<prefix>/websocket`, the link to the current release.
pub fn path(s: &Settings) -> String {
    format!("{}/websocket", s.opt())
}

fn releases(s: &Settings) -> String {
    format!("{}.releases", path(s))
}

fn release(s: &Settings) -> String {
    format!("{}/{}", releases(s), pins::REVERB_REF)
}

fn conf(s: &Settings) -> String {
    format!("{}/websocket", s.etc())
}

fn env_file(s: &Settings) -> String {
    format!("{}/env", conf(s))
}

pub fn health_url(s: &Settings) -> String {
    format!("http://127.0.0.1:{}/", s.websocket_port)
}

pub fn install(s: &Settings) -> Vec<Step> {
    let flavor = runtime::Flavor::Development;
    let user = s.user().to_string();
    let php = runtime::php(s, flavor);
    let unit_path = format!("/etc/systemd/system/{}", unit(s));
    let mut steps = caddy::install(s);
    steps.extend(runtime::install(s, flavor));
    steps.extend([
        Step::Packages(vec!["git".into(), "unzip".into()]),
        Step::User {
            name: user.clone(),
            home: format!("{}/home", s.lib()),
        },
        Step::Dir(Owned::root(s.opt(), 0o755)),
        Step::Dir(Owned::new(releases(s), &user, &user, 0o755)),
        Step::Script {
            name: "reverb-release",
            body: RELEASE,
            args: vec![
                release(s),
                pins::REVERB_REPOSITORY.into(),
                pins::REVERB_REF.into(),
                php.clone(),
                runtime::composer(s, flavor),
            ],
            user: Some(user.clone()),
        },
        Step::Link {
            path: path(s),
            target: release(s),
        },
        Step::Dir(Owned::root(conf(s), 0o750)),
        Step::SecretFile {
            owned: Owned::new(env_file(s), "root", &user, 0o640),
            template: "APP_KEY={{secret}}\n".into(),
        },
        Step::File {
            owned: Owned::root(unit_path.clone(), 0o644),
            content: render(
                UNIT,
                &[
                    ("prefix", &s.prefix),
                    ("user", &user),
                    ("path", &path(s)),
                    ("php", &php),
                    ("port", &s.websocket_port.to_string()),
                    ("env_file", &env_file(s)),
                ],
            ),
            check: None,
        },
        Step::Service {
            unit: unit(s),
            restart_when: vec![
                unit_path,
                path(s),
                env_file(s),
                format!("{}/current", runtime::root(s, flavor)),
            ],
            reload: false,
        },
        Step::WaitHttp {
            url: health_url(s),
            secs: 60,
        },
    ]);
    steps
}

pub fn uninstall(s: &Settings) -> Vec<Step> {
    vec![
        Step::RemoveUnit { unit: unit(s) },
        Step::Remove { path: path(s) },
        Step::Remove { path: releases(s) },
        Step::Remove { path: conf(s) },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::roles::tests::settings;

    #[test]
    fn install_runs_reverb_from_the_runtime_php() {
        let mut s = settings("orbit-omega");
        s.websocket_port = 8791;
        let steps = install(&s);
        let unit = steps
            .iter()
            .find_map(|st| match st {
                Step::File { owned, content, .. }
                    if owned.path == "/etc/systemd/system/orbit-omega-websocket.service" =>
                {
                    Some(content.clone())
                }
                _ => None,
            })
            .expect("unit file");
        assert!(unit.contains("User=orbit-omega\n"));
        assert!(unit.contains(
            "ExecStart=/opt/orbit-omega-runtime/current/php/8.5/bin/php \
             /opt/orbit-omega/websocket/artisan reverb:start --host=127.0.0.1 --port=8791"
        ));
        assert!(unit.contains("EnvironmentFile=/etc/orbit-omega/websocket/env"));
        // orbit-reverb runs without a database: file cache and sessions, sync queue.
        assert!(unit.contains("CACHE_STORE=file SESSION_DRIVER=file QUEUE_CONNECTION=sync"));
        assert!(steps.iter().any(|st| matches!(st,
            Step::Script { name: "reverb-release", user: Some(u), args, .. }
                if u == "orbit-omega" && args[2] == pins::REVERB_REF)));
        assert_eq!(
            steps.last(),
            Some(&Step::WaitHttp {
                url: "http://127.0.0.1:8791/".into(),
                secs: 60
            })
        );
    }

    #[test]
    fn removal_leaves_the_agent_user() {
        let s = settings("orbit");
        let steps = uninstall(&s);
        assert_eq!(
            steps[0],
            Step::RemoveUnit {
                unit: "orbit-websocket.service".into()
            }
        );
        assert!(!steps.iter().any(|st| matches!(st, Step::RemoveUser { .. })));
    }
}
