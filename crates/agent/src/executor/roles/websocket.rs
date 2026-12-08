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

use orbit_host::CaddyReload;

use super::{
    Owned, Settings, Step, access, caddy, instances, pins, render, reverb_release, runtime, script,
};

const UNIT: &str = include_str!("../../../../../node/systemd/websocket.service");
const REGISTRY_SITE: &str = include_str!("../../../../../node/caddy/websocket-registry.caddy");
const REGISTRY_CERT: &str = include_str!("../../../../../node/scripts/registry-cert.sh");
const CADDY_DROPIN: &str = include_str!("../../../../../node/systemd/caddy-websocket.conf");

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

const REGISTRY_FILE: &str = "websocket-registry.caddy";

fn registry_site(s: &Settings) -> String {
    format!("{}/caddy/sites/{REGISTRY_FILE}", s.etc())
}

/// The drop-in that gives the Caddy serving the node's sites the registry token: `<prefix>-caddy` or an adopted Caddy.
fn caddy_dropin(s: &Settings, server: &caddy::Server) -> String {
    server.dropin(&format!("{}-websocket", s.prefix))
}

/// The ufw rule that lets Instance containers reach Reverb's private listener on the bridge's address
/// (comment `<bridge>-websocket`).
pub fn ufw_rule(s: &Settings, gateway: &str) -> (&'static str, Vec<String>) {
    instances::bridge_tcp_rule(
        &instances::bridge(s),
        gateway,
        "websocket",
        access::INSTANCE_REVERB_PORT,
    )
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
        // Composer's home and cache for the builds.
        Step::Dir(Owned::new(
            format!("{}/.home", releases(s)),
            &user,
            &user,
            0o755,
        )),
        Step::ReverbRelease(reverb_release::Release {
            install: path(s),
            user: user.clone(),
            repository: pins::REVERB_REPOSITORY.into(),
            reference: pins::REVERB_REF.into(),
            php: php.clone(),
            composer: runtime::composer(s, flavor),
        }),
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
        Step::Caddy(caddy::Publish::Site {
            owned: Owned::new(registry_site(s), "root", caddy_group, 0o640),
            sites_dir: format!("{}/caddy/sites", s.etc()),
            name: REGISTRY_FILE.into(),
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
            server: server.clone(),
            lock: caddy::lock_path(s),
            reload: CaddyReload::None,
        }),
        Step::Dir(Owned::root(server.dropin_dir(), 0o755)),
        Step::File {
            owned: Owned::root(dropin.clone(), 0o644),
            content: render(CADDY_DROPIN, &[("registry_env", &registry_env(s))]),
            check: None,
        },
        Step::Caddy(caddy::Publish::Service {
            unit: server.unit.clone(),
            restart_when: vec![],
            reload_when: vec![registry_site(s), registry_env(s), dropin],
            lock: caddy::lock_path(s),
        }),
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
        Step::BridgeFirewall(instances::BridgeFirewall {
            bridge: instances::bridge(s),
            tag: "websocket",
            state: instances::BridgeFirewallState::Present {
                port: access::INSTANCE_REVERB_PORT,
            },
        }),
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

pub fn uninstall(s: &Settings) -> Vec<Step> {
    uninstall_for(s, &caddy::server(s))
}

fn uninstall_for(s: &Settings, server: &caddy::Server) -> Vec<Step> {
    let dropin = caddy_dropin(s, server);
    vec![
        Step::RemoveUnit { unit: unit(s) },
        // Remove the Caddy drop-in first, then remove the registry and listener sites, daemon-reload, and reload the
        // serving Caddy under Orbit's Caddy publication lock before removing certificates and state.
        Step::Remove {
            path: dropin.clone(),
        },
        Step::Caddy(caddy::Publish::RemoveSites {
            sites_dir: format!("{}/caddy/sites", s.etc()),
            names: vec![REGISTRY_FILE.into(), LISTENER_FILE.into()],
            server: server.clone(),
            lock: caddy::lock_path(s),
            reload_when: vec![dropin],
        }),
        Step::BridgeFirewall(instances::BridgeFirewall {
            bridge: instances::bridge(s),
            tag: "websocket",
            state: instances::BridgeFirewallState::Absent,
        }),
        Step::Remove {
            path: registry_dir(s),
        },
        Step::Remove { path: path(s) },
        Step::Remove { path: releases(s) },
        Step::Remove {
            path: reverb_release::lock_path(&path(s)),
        },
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
                Step::Caddy(caddy::Publish::Site { owned, content, .. })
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
        // Caddy serves the registry (under its publication lock) before Reverb starts and pulls it.
        let service = |name: &str, watched: &str| {
            steps.iter().position(|st| match st {
                Step::Service {
                    unit,
                    restart_when,
                    reload_when,
                }
                | Step::Caddy(caddy::Publish::Service {
                    unit,
                    restart_when,
                    reload_when,
                    ..
                }) => {
                    unit == name
                        && restart_when
                            .iter()
                            .chain(reload_when)
                            .any(|p| p.ends_with(watched))
                }
                _ => false,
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
            Step::ReverbRelease(r)
                if r.user == "orbit-omega"
                    && r.install == "/opt/orbit-omega/websocket"
                    && r.reference == pins::REVERB_REF
                    && r.composer.ends_with("composer.phar"))));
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

    fn file(steps: &[Step], path: &str) -> String {
        steps
            .iter()
            .find_map(|st| match st {
                Step::File { owned, content, .. } if owned.path == path => Some(content.clone()),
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
        let dropin = "/etc/systemd/system/orbit-omega-caddy.service.d/orbit-omega-websocket.conf";
        assert!(
            file(&steps, dropin)
                .contains("EnvironmentFile=-/etc/orbit-omega/websocket/registry.env\n")
        );
        assert!(steps.iter().any(|st| matches!(
            st,
            Step::Caddy(caddy::Publish::Service {
                unit,
                reload_when,
                lock,
                ..
            }) if unit == "orbit-omega-caddy.service"
                && reload_when.iter().any(|p| p == dropin)
                && lock == "/run/lock/orbit-omega/caddy.lock"
        )));
    }

    #[test]
    fn caddy_starts_after_incus_and_restarts_until_the_bridge_address_exists() {
        // Reverb's listener for Instances binds the bridge's address, which Incus brings up. Incus is socket-activated, so
        // at boot After= alone orders nothing: Wants= puts Incus in the boot so Caddy starts behind its bridge.
        for server in [caddy::server(&settings("orbit-omega")), adopted()] {
            let steps = install_for(&settings("orbit-omega"), &server);
            let dropin = file(&steps, &server.dropin("orbit-omega-websocket"));
            assert!(dropin.contains("\nWants=incus.service\n"), "{dropin}");
            assert!(dropin.contains("\nAfter=incus.service\n"), "{dropin}");
            assert!(dropin.contains("\nStartLimitIntervalSec=0\n"), "{dropin}");
            assert!(dropin.contains("\nRestart=on-failure\n"), "{dropin}");
            assert!(dropin.contains("\nRestartSec=2\n"), "{dropin}");
        }
    }

    #[test]
    fn install_on_an_adopted_caddy_uses_its_unit_group_and_a_dropin() {
        let s = settings("orbit-omega");
        let steps = install_for(&s, &adopted());
        // Nothing names the `<prefix>-caddy` account or unit, which an adopted node does not have.
        let plan = format!("{steps:?}");
        assert!(!plan.contains("orbit-omega-caddy"), "{plan}");
        // The adopted unit reads the registry token from a drop-in and reloads with it under the Caddy lock.
        let dropin = "/etc/systemd/system/caddy.service.d/orbit-omega-websocket.conf";
        // An adopted unit has no drop-in folder yet: the role makes it before the drop-in.
        let dir = steps
            .iter()
            .position(|st| {
                *st == Step::Dir(Owned::root("/etc/systemd/system/caddy.service.d", 0o755))
            })
            .expect("drop-in folder");
        let written = steps
            .iter()
            .position(|st| matches!(st, Step::File { owned, .. } if owned.path == dropin))
            .unwrap();
        assert!(dir < written);
        assert!(
            file(&steps, dropin)
                .contains("EnvironmentFile=-/etc/orbit-omega/websocket/registry.env\n")
        );
        let reload = steps
            .iter()
            .position(|st| {
                matches!(
                    st,
                    Step::Caddy(caddy::Publish::Service {
                        unit,
                        reload_when,
                        lock,
                        ..
                    }) if unit == "caddy.service"
                        && lock == "/run/lock/orbit-omega/caddy.lock"
                        && reload_when.iter().any(|p| p == dropin)
                        && reload_when
                            .iter()
                            .any(|p| p.ends_with("websocket-registry.caddy"))
                )
            })
            .expect("the adopted Caddy reloads on the registry site and drop-in");
        let reverb = steps
            .iter()
            .position(|st| {
                matches!(st, Step::Service { unit, .. } if unit == "orbit-omega-websocket.service")
            })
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
        let dropin_path = "/etc/systemd/system/caddy.service.d/orbit-omega-websocket.conf";
        let dropin = steps
            .iter()
            .position(|st| {
                *st == Step::Remove {
                    path: dropin_path.into(),
                }
            })
            .expect("drop-in removed");
        let remove_sites = steps
            .iter()
            .position(|st| {
                matches!(
                    st,
                    Step::Caddy(caddy::Publish::RemoveSites {
                        sites_dir,
                        names,
                        server,
                        lock,
                        reload_when,
                    }) if sites_dir == "/etc/orbit-omega/caddy/sites"
                        && names == &["websocket-registry.caddy", "websocket-instances.caddy"]
                        && server.unit == "caddy.service"
                        && lock == "/run/lock/orbit-omega/caddy.lock"
                        && reload_when == &[dropin_path]
                )
            })
            .expect("the adopted Caddy removes sites and reloads under the Caddy lock");
        assert!(dropin < remove_sites);
        assert!(!format!("{steps:?}").contains("orbit-omega-caddy"));
        // The release folders and their install lock go with the role.
        for path in [
            "/opt/orbit-omega/websocket",
            "/opt/orbit-omega/websocket.releases",
            "/opt/orbit-omega/websocket.install.lock",
        ] {
            assert!(
                steps.contains(&Step::Remove { path: path.into() }),
                "{path}"
            );
        }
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
        // The drop-in goes, then both websocket site files go and Caddy reloads under the Caddy publication lock.
        assert_eq!(
            steps[1],
            Step::Remove {
                path: "/etc/systemd/system/orbit-caddy.service.d/orbit-websocket.conf".into()
            }
        );
        assert!(matches!(
            &steps[2],
            Step::Caddy(caddy::Publish::RemoveSites { sites_dir, names, lock, .. })
                if sites_dir == "/etc/orbit/caddy/sites"
                    && names == &["websocket-registry.caddy", "websocket-instances.caddy"]
                    && lock == "/run/lock/orbit/caddy.lock"
        ));
    }

    #[test]
    fn install_and_removal_manage_the_bridge_ufw_rule_for_reverb_8443() {
        let s = settings("orbit-omega");
        assert_eq!(
            ufw_rule(&s, "10.253.4.1"),
            (
                "websocket",
                "allow in on orbitomegainst0 to 10.253.4.1 port 8443 proto tcp"
                    .split(' ')
                    .map(str::to_owned)
                    .collect()
            )
        );
        let added = install(&s);
        assert!(
            added.contains(&Step::BridgeFirewall(instances::BridgeFirewall {
                bridge: "orbitomegainst0".into(),
                tag: "websocket",
                state: instances::BridgeFirewallState::Present { port: 8443 },
            }))
        );
        let removed = uninstall(&s);
        assert!(
            removed.contains(&Step::BridgeFirewall(instances::BridgeFirewall {
                bridge: "orbitomegainst0".into(),
                tag: "websocket",
                state: instances::BridgeFirewallState::Absent,
            }))
        );
    }
}
