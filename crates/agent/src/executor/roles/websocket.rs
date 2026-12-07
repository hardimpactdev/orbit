//! websocket: the Reverb server Orbit runs (`hardimpactdev/orbit-reverb` at Orbit's pinned
//! ref), checked out into a release folder, linked to `/opt/<prefix>/websocket` and kept up by
//! `<prefix>-websocket.service` as the agent user, with Caddy in front.
//!
//! As in Orbit, the unit runs `orbit:reverb:start`, which loads its apps from a registry
//! endpoint over HTTPS and applies changes without a restart. Orbit's Reverb pulls the
//! Gateway's endpoint; here the node's Caddy serves it on `127.0.0.1:<websocket port + 1>`
//! from the snapshot the agent writes (`websocket.registry_apply`), with a self-signed
//! certificate Reverb trusts alone. The first snapshot is empty, so Reverb serves before the
//! Gateway sends its registry.

use super::{Owned, Settings, Step, caddy, pins, render, runtime, script};

const UNIT: &str = include_str!("../../../../../node/systemd/websocket.service");
const RELEASE: &str = include_str!("../../../../../node/scripts/reverb-release.sh");
const REGISTRY_SITE: &str = include_str!("../../../../../node/caddy/websocket-registry.caddy");
const REGISTRY_CERT: &str = include_str!("../../../../../node/scripts/registry-cert.sh");
const CADDY_RELOAD: &str = include_str!("../../../../../node/scripts/caddy-reload.sh");
const CADDY_DROPIN: &str =
    include_str!("../../../../../node/systemd/caddy-websocket-registry.conf");

/// The snapshot Reverb starts from before the Gateway sends its registry.
const EMPTY_SNAPSHOT: &str =
    r#"{"schema_version":1,"epoch":"unregistered","revision":1,"apps":[]}"#;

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

/// The registry endpoint's port: the port after Reverb's.
pub fn registry_port(s: &Settings) -> u16 {
    s.websocket_port + 1
}

/// `/var/lib/<prefix>/websocket-registry`, where the snapshot lives.
pub fn registry_dir(s: &Settings) -> String {
    format!("{}/websocket-registry", s.lib())
}

pub fn snapshot_path(s: &Settings) -> String {
    format!("{}/snapshot.json", registry_dir(s))
}

/// `REVERB_REGISTRY_TOKEN`, which Reverb sends and Caddy's registry site checks.
pub fn registry_env(s: &Settings) -> String {
    format!("{}/registry.env", conf(s))
}

/// `REVERB_NOTIFICATION_TOKEN`, with which the agent sends Reverb revision hints.
pub fn notification_env(s: &Settings) -> String {
    format!("{}/notification.env", conf(s))
}

/// `/etc/<prefix>/websocket-registry`: the endpoint's certificate, which Reverb reads, and its
/// key, which only Caddy reads.
fn tls_dir(s: &Settings) -> String {
    format!("{}/websocket-registry", s.etc())
}

fn registry_cert(s: &Settings) -> String {
    format!("{}/registry.crt", tls_dir(s))
}

fn registry_key(s: &Settings) -> String {
    format!("{}/registry.key", tls_dir(s))
}

fn registry_site(s: &Settings) -> String {
    format!("{}/caddy/sites/websocket-registry.caddy", s.etc())
}

/// The drop-in that gives the Caddy serving the node's sites the registry token: `<prefix>-caddy` or an adopted Caddy.
fn caddy_dropin(s: &Settings, server: &caddy::Server) -> String {
    server.dropin(&format!("{}-websocket-registry", s.prefix))
}

pub fn health_url(s: &Settings) -> String {
    format!("http://127.0.0.1:{}/", s.websocket_port)
}

pub fn install(s: &Settings) -> Vec<Step> {
    install_for(s, &caddy::server(s))
}

/// The install steps with the Caddy `server` that serves the node's sites, which serves the registry endpoint too.
fn install_for(s: &Settings, server: &caddy::Server) -> Vec<Step> {
    let flavor = runtime::Flavor::Development;
    let user = s.user().to_string();
    let php = runtime::php(s, flavor);
    let unit_path = format!("/etc/systemd/system/{}", unit(s));
    let caddy_group = &server.group;
    let dropin = caddy_dropin(s, server);
    let mut steps = caddy::install_for(s, server);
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
        // The registry endpoint: tokens, certificate, the first snapshot and Caddy's site.
        Step::SecretFile {
            owned: Owned::root(registry_env(s), 0o600),
            template: "REVERB_REGISTRY_TOKEN={{secret}}\n".into(),
        },
        Step::SecretFile {
            owned: Owned::root(notification_env(s), 0o600),
            template: "REVERB_NOTIFICATION_TOKEN={{secret}}\n".into(),
        },
        Step::Packages(vec!["openssl".into()]),
        Step::Dir(Owned::root(tls_dir(s), 0o755)),
        script(
            "registry-cert",
            REGISTRY_CERT,
            vec![registry_cert(s), registry_key(s), caddy_group.clone()],
        ),
        Step::Dir(Owned::new(registry_dir(s), "root", caddy_group, 0o750)),
        Step::SecretFile {
            owned: Owned::new(snapshot_path(s), "root", caddy_group, 0o640),
            template: EMPTY_SNAPSHOT.into(),
        },
        Step::File {
            owned: Owned::new(registry_site(s), "root", caddy_group, 0o640),
            content: render(
                REGISTRY_SITE,
                &[
                    ("registry_port", &registry_port(s).to_string()),
                    ("cert", &registry_cert(s)),
                    ("key", &registry_key(s)),
                    ("registry_dir", &registry_dir(s)),
                    (
                        "runtime_socket",
                        &crate::observer::websocket_runtime::socket_path(s),
                    ),
                ],
            ),
            check: None,
        },
        Step::File {
            owned: Owned::root(dropin.clone(), 0o644),
            content: render(CADDY_DROPIN, &[("registry_env", &registry_env(s))]),
            check: None,
        },
        Step::Service {
            unit: server.unit.clone(),
            restart_when: vec![],
            reload_when: vec![registry_site(s), registry_env(s), dropin],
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
                    ("registry_env", &registry_env(s)),
                    ("notification_env", &notification_env(s)),
                    ("registry_url", &registry_url(s)),
                    ("process_id", unit(s).trim_end_matches(".service")),
                    ("registry_cert", &registry_cert(s)),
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
                registry_env(s),
                notification_env(s),
                format!("{}/current", runtime::root(s, flavor)),
            ],
            reload_when: vec![],
        },
        Step::WaitHttp {
            url: health_url(s),
            secs: 60,
        },
    ]);
    steps
}

/// The URL Reverb pulls its registry from.
pub fn registry_url(s: &Settings) -> String {
    format!("https://127.0.0.1:{}/websocket-registry", registry_port(s))
}

/// Reverb's listener for Instances in Caddy's `sites/`, which `websocket.registry_apply` writes.
pub const LISTENER_FILE: &str = "websocket-instances.caddy";

fn listener_site(s: &Settings) -> String {
    format!("{}/caddy/sites/{LISTENER_FILE}", s.etc())
}

pub fn uninstall(s: &Settings) -> Vec<Step> {
    uninstall_for(s, &caddy::server(s))
}

fn uninstall_for(s: &Settings, server: &caddy::Server) -> Vec<Step> {
    vec![
        Step::RemoveUnit { unit: unit(s) },
        // The registry and listener sites go first, so a Caddy that stays for another role never loads them
        // without their certificate or upstream.
        Step::Remove {
            path: registry_site(s),
        },
        Step::Remove {
            path: listener_site(s),
        },
        Step::Remove {
            path: caddy_dropin(s, server),
        },
        script("caddy-reload", CADDY_RELOAD, vec![server.unit.clone()]),
        Step::Remove {
            path: registry_dir(s),
        },
        Step::Remove { path: path(s) },
        Step::Remove { path: releases(s) },
        Step::Remove { path: conf(s) },
        Step::Remove { path: tls_dir(s) },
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
             /opt/orbit-omega/websocket/artisan orbit:reverb:start --host=127.0.0.1 --port=8791"
        ));
        assert!(unit.contains("EnvironmentFile=/etc/orbit-omega/websocket/env"));
        assert!(unit.contains(
            "REVERB_REGISTRY_URL=https://127.0.0.1:8792/websocket-registry \
             REVERB_PROCESS_ID=orbit-omega-websocket \
             SSL_CERT_FILE=/etc/orbit-omega/websocket-registry/registry.crt"
        ));
        assert!(unit.contains("EnvironmentFile=/etc/orbit-omega/websocket/registry.env\n"));
        assert!(unit.contains("EnvironmentFile=/etc/orbit-omega/websocket/notification.env\n"));
        let site = steps
            .iter()
            .find_map(|st| match st {
                Step::File { owned, content, .. }
                    if owned.path == "/etc/orbit-omega/caddy/sites/websocket-registry.caddy" =>
                {
                    Some(content.clone())
                }
                _ => None,
            })
            .expect("registry site");
        assert!(site.contains("https://127.0.0.1:8792 {"));
        assert!(site.contains(
            "tls /etc/orbit-omega/websocket-registry/registry.crt /etc/orbit-omega/websocket-registry/registry.key"
        ));
        assert!(site.contains("root * /var/lib/orbit-omega/websocket-registry"));
        // Reverb's boots and reports reach the agent's runtime listener.
        assert!(
            site.contains(
                "reverse_proxy unix//var/lib/orbit-omega/websocket-registry/runtime.sock"
            )
        );
        // Caddy serves the registry before Reverb starts and pulls it.
        let service = |name: &str, watched: &str| {
            steps.iter().position(|st| {
                matches!(st, Step::Service { unit, restart_when, reload_when }
                    if unit == name
                        && restart_when.iter().chain(reload_when).any(|p| p.ends_with(watched)))
            })
        };
        let site_at = service("orbit-omega-caddy.service", "websocket-registry.caddy").unwrap();
        let reverb_at = service("orbit-omega-websocket.service", "registry.env").unwrap();
        assert!(site_at < reverb_at);
        assert!(steps.contains(&Step::SecretFile {
            owned: Owned::new(
                "/var/lib/orbit-omega/websocket-registry/snapshot.json",
                "root",
                "orbit-omega-caddy",
                0o640
            ),
            template: EMPTY_SNAPSHOT.into(),
        }));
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

    fn adopted() -> caddy::Server {
        caddy::Server {
            unit: "caddy.service".into(),
            caddyfile: "/etc/caddy/Caddyfile".into(),
            user: "caddy".into(),
            group: "caddy".into(),
            binary: "/usr/bin/caddy".into(),
            home: "/var/lib/caddy".into(),
            adopted: true,
        }
    }

    fn file<'a>(steps: &'a [Step], path: &str) -> &'a str {
        steps
            .iter()
            .find_map(|st| match st {
                Step::File { owned, content, .. } if owned.path == path => Some(content.as_str()),
                _ => None,
            })
            .unwrap_or_else(|| panic!("no file {path}"))
    }

    #[test]
    fn the_registry_token_reaches_orbits_own_caddy_by_a_dropin() {
        let s = settings("orbit-omega");
        let own = caddy::server(&s);
        assert!(!own.adopted);
        let steps = install_for(&s, &own);
        let dropin =
            "/etc/systemd/system/orbit-omega-caddy.service.d/orbit-omega-websocket-registry.conf";
        assert!(
            file(&steps, dropin)
                .contains("EnvironmentFile=-/etc/orbit-omega/websocket/registry.env\n")
        );
        assert!(steps.iter().any(|st| matches!(st,
            Step::Service { unit, reload_when, .. }
                if unit == "orbit-omega-caddy.service" && reload_when.iter().any(|p| p == dropin))));
    }

    #[test]
    fn install_on_an_adopted_caddy_uses_its_unit_group_and_a_dropin() {
        let s = settings("orbit-omega");
        let steps = install_for(&s, &adopted());
        // Nothing names the `<prefix>-caddy` account or unit, which an adopted node does not have.
        let plan = format!("{steps:?}");
        assert!(!plan.contains("orbit-omega-caddy"), "{plan}");
        // The adopted unit reads the registry token from a drop-in and reloads with it.
        let dropin = "/etc/systemd/system/caddy.service.d/orbit-omega-websocket-registry.conf";
        assert!(
            file(&steps, dropin)
                .contains("EnvironmentFile=-/etc/orbit-omega/websocket/registry.env\n")
        );
        let reload = steps
            .iter()
            .position(|st| {
                matches!(st,
                Step::Service { unit, reload_when, .. }
                    if unit == "caddy.service"
                        && reload_when.iter().any(|p| p == dropin)
                        && reload_when.iter().any(|p| p.ends_with("websocket-registry.caddy")))
            })
            .expect("the adopted Caddy reloads on the registry site and drop-in");
        let reverb = steps
            .iter()
            .position(|st| matches!(st, Step::Service { unit, .. } if unit == "orbit-omega-websocket.service"))
            .unwrap();
        assert!(reload < reverb);
        // The adopted Caddy's group reads the key, the snapshot and the site.
        assert!(steps.iter().any(|st| matches!(st,
            Step::Script { name: "registry-cert", args, .. } if args[2] == "caddy")));
        assert!(steps.contains(&Step::SecretFile {
            owned: Owned::new(
                "/var/lib/orbit-omega/websocket-registry/snapshot.json",
                "root",
                "caddy",
                0o640
            ),
            template: EMPTY_SNAPSHOT.into(),
        }));
        assert!(steps.contains(&Step::Dir(Owned::new(
            "/var/lib/orbit-omega/websocket-registry",
            "root",
            "caddy",
            0o750
        ))));
    }

    #[test]
    fn removal_on_an_adopted_caddy_drops_the_dropin_and_reloads_that_caddy() {
        let s = settings("orbit-omega");
        let steps = uninstall_for(&s, &adopted());
        let dropin = steps
            .iter()
            .position(|st| {
                *st == Step::Remove {
                    path: "/etc/systemd/system/caddy.service.d/orbit-omega-websocket-registry.conf"
                        .into(),
                }
            })
            .expect("drop-in removed");
        let reload = steps
            .iter()
            .position(|st| {
                matches!(st,
                Step::Script { name: "caddy-reload", args, .. } if args == &["caddy.service"])
            })
            .expect("the adopted Caddy reloads");
        assert!(dropin < reload);
        assert!(!format!("{steps:?}").contains("orbit-omega-caddy"));
    }

    /// Runs `reverb-release.sh` against a local repository, with a stand-in for PHP and Composer that writes the
    /// autoloader.
    struct ReleaseFixture {
        dir: tempfile::TempDir,
        rev: String,
    }

    impl ReleaseFixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let repo = dir.path().join("repo");
            let git = |args: &[&str]| {
                let out = std::process::Command::new("git")
                    .args(["-c", "user.name=t", "-c", "user.email=t@t", "-C"])
                    .arg(&repo)
                    .args(args)
                    .output()
                    .unwrap();
                assert!(out.status.success(), "{out:?}");
                String::from_utf8(out.stdout).unwrap()
            };
            std::fs::create_dir(&repo).unwrap();
            git(&["init", "--quiet"]);
            std::fs::write(repo.join("artisan"), "<?php\n").unwrap();
            git(&["add", "artisan"]);
            git(&["commit", "--quiet", "-m", "one"]);
            let rev = git(&["rev-parse", "HEAD"]).trim().to_owned();
            std::fs::write(
                dir.path().join("composer"),
                "mkdir -p vendor && echo '<?php' > vendor/autoload.php\n",
            )
            .unwrap();
            std::fs::create_dir(dir.path().join("releases")).unwrap();
            Self { dir, rev }
        }

        fn release(&self) -> std::path::PathBuf {
            self.dir.path().join("releases").join(&self.rev)
        }

        fn run(&self) -> std::process::Output {
            let p = |name: &str| self.dir.path().join(name).to_string_lossy().into_owned();
            std::process::Command::new("sh")
                .arg("-c")
                .arg(RELEASE)
                .arg("reverb-release")
                .args([
                    self.release().to_string_lossy().as_ref(),
                    &p("repo"),
                    &self.rev,
                    "sh",
                    &p("composer"),
                ])
                .output()
                .unwrap()
        }
    }

    #[test]
    fn a_release_cut_off_mid_clone_is_built_again() {
        let fx = ReleaseFixture::new();
        // A clone cut off before it fetched anything: the old script cloned straight to the release path and later
        // skipped the clone because `.git` existed.
        let cut = std::process::Command::new("git")
            .args(["init", "--quiet"])
            .arg(fx.release())
            .status()
            .unwrap();
        assert!(cut.success());
        let out = fx.run();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "changed");
        assert!(fx.release().join("vendor/autoload.php").is_file());
        assert!(fx.release().join("artisan").is_file());
        // The staging folder is gone and a second run keeps the release.
        let staged = fx
            .dir
            .path()
            .join("releases")
            .join(format!(".{}.stage", fx.rev));
        assert!(!staged.exists());
        let again = fx.run();
        assert_eq!(String::from_utf8_lossy(&again.stdout).trim(), "unchanged");
    }

    #[test]
    fn a_failed_build_never_shows_at_the_release_path() {
        let fx = ReleaseFixture::new();
        std::fs::write(fx.dir.path().join("composer"), "exit 7\n").unwrap();
        let out = fx.run();
        assert!(!out.status.success());
        assert!(!fx.release().exists());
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
        assert_eq!(
            steps[1],
            Step::Remove {
                path: "/etc/orbit/caddy/sites/websocket-registry.caddy".into()
            }
        );
        // Reverb's listener for Instances goes before Caddy reloads.
        assert_eq!(
            steps[2],
            Step::Remove {
                path: "/etc/orbit/caddy/sites/websocket-instances.caddy".into()
            }
        );
    }
}
