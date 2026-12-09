//! Role steps for the Docker daemon used by managed database servers.

use orbit_agent_database::server::active_servers_file;

use super::{Owned, Settings, Step};

const NONLOCAL_BIND: &str = "net.ipv4.ip_nonlocal_bind";

/// The sysctl file that keeps [`NONLOCAL_BIND`] on across a reboot: `/etc/sysctl.d/60-<prefix>-nonlocal-bind.conf`.
pub fn nonlocal_bind_file(s: &Settings) -> String {
    format!("/etc/sysctl.d/60-{}-nonlocal-bind.conf", s.prefix)
}

/// The role's Docker drop-in: `/etc/systemd/system/docker.service.d/<prefix>-database.conf`.
pub fn docker_dropin(s: &Settings) -> String {
    format!(
        "/etc/systemd/system/docker.service.d/{}-database.conf",
        s.prefix
    )
}

/// Docker starts at boot after Incus has brought up the Instance bridge its servers publish on. Incus is
/// socket-activated, so `After=` alone orders nothing: `Wants=` puts it in the boot. On a node without Incus both lines
/// name a unit that does not exist, and systemd ignores them.
const DOCKER_DROPIN: &str = "# Managed by Orbit. The database role writes this file.\n\
[Unit]\n\
# Database servers publish on the Instance bridge's address, which Incus brings up.\n\
Wants=incus.service\n\
After=incus.service\n";

/// Docker, a kernel setting and a drop-in so the servers come back after a reboot, and every server container
/// running. Docker restores each container at boot (restart `unless-stopped`) and does not retry a failed bind, so:
///
/// - `net.ipv4.ip_nonlocal_bind = 1` lets a server bind the Instance bridge's address before Incus brings it up, as
///   Orbit's node kernel policy sets it on every node;
/// - the drop-in starts Docker after Incus where the node has it;
/// - the last step starts a server container that is down anyway, and the drift check names each one.
pub fn install(s: &Settings) -> Vec<Step> {
    vec![
        Step::Sysctl {
            owned: Owned::root(nonlocal_bind_file(s), 0o644),
            key: NONLOCAL_BIND.into(),
            value: "1".into(),
        },
        Step::Packages(vec!["docker.io|docker-ce".into()]),
        Step::DropIn {
            owned: Owned::root(docker_dropin(s), 0o644),
            content: DOCKER_DROPIN.into(),
        },
        Step::Service {
            unit: "docker.service".into(),
            restart_when: vec![],
            reload_when: vec![],
        },
        Step::DatabaseServersRunning {
            prefix: s.prefix.clone(),
            active: active_servers_file(&s.state),
        },
    ]
}

/// Removes every server container of the role. Data volumes stay unless `purge`.
pub fn uninstall(s: &Settings, purge: bool) -> Vec<Step> {
    vec![
        Step::DatabaseRemove {
            prefix: s.prefix.clone(),
            purge,
        },
        Step::Remove {
            path: docker_dropin(s),
        },
        // Only the role's own file goes. The live kernel value stays until the next boot: another file under
        // /etc/sysctl.d may still ask for it.
        Step::Remove {
            path: nonlocal_bind_file(s),
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::roles::tests::settings;
    use orbit_agent_database::server::{Driver, server};

    #[test]
    fn the_role_installs_docker_and_pins_all_three_engines() {
        let s = settings("orbit-omega");
        let steps = install(&s);
        assert_eq!(steps.len(), 5);
        assert_eq!(steps[1], Step::Packages(vec!["docker.io|docker-ce".into()]));
        assert!(matches!(&steps[3], Step::Service { unit, .. } if unit == "docker.service"));

        let pg = server(&s.prefix, Driver::Pgsql, "main-pg", 5432);
        assert_eq!(pg.container, "orbit-omega-db-main-pg");
        assert!(pg.image.starts_with("postgres@sha256:"));

        let my = server(&s.prefix, Driver::Mysql, "main-my", 3306);
        assert_eq!(my.container, "orbit-omega-db-main-my");
        assert!(my.image.starts_with("mysql@sha256:"));

        let vk = server(&s.prefix, Driver::Redis, "main-vk", 6379);
        assert_eq!(vk.container, "orbit-omega-db-main-vk");
        assert!(vk.image.starts_with("valkey/valkey@sha256:"));
    }

    #[test]
    fn removal_keeps_data_unless_purged() {
        let s = settings("orbit");
        let kept = uninstall(&s, false);
        assert_eq!(kept.len(), 3);
        assert_eq!(
            kept[0],
            Step::DatabaseRemove {
                prefix: "orbit".into(),
                purge: false
            }
        );
        assert_eq!(
            uninstall(&s, true)[0],
            Step::DatabaseRemove {
                prefix: "orbit".into(),
                purge: true
            }
        );
    }

    #[test]
    fn servers_come_back_after_a_reboot() {
        let s = settings("orbit-omega");
        let steps = install(&s);
        assert_eq!(
            steps[0],
            Step::Sysctl {
                owned: Owned::root("/etc/sysctl.d/60-orbit-omega-nonlocal-bind.conf", 0o644),
                key: "net.ipv4.ip_nonlocal_bind".into(),
                value: "1".into(),
            }
        );
        let at = |want: &dyn Fn(&Step) -> bool| steps.iter().position(want).unwrap();
        let dropin = at(&|st| matches!(st, Step::DropIn { .. }));
        let Step::DropIn { owned, content } = &steps[dropin] else {
            unreachable!()
        };
        assert_eq!(
            owned.path,
            "/etc/systemd/system/docker.service.d/orbit-omega-database.conf"
        );
        assert!(content.contains("\n[Unit]\n"), "{content}");
        assert!(content.contains("\nWants=incus.service\n"), "{content}");
        assert!(content.contains("\nAfter=incus.service\n"), "{content}");
        let docker = at(&|st| matches!(st, Step::Service { unit, .. } if unit == "docker.service"));
        let running = at(&|st| {
            *st == Step::DatabaseServersRunning {
                prefix: "orbit-omega".into(),
                active: active_servers_file(&s.state),
            }
        });
        assert!(dropin < docker && docker < running, "{steps:?}");

        // Removing the role takes its own files and nothing else under /etc/sysctl.d.
        let removed = uninstall(&s, false);
        for path in [
            "/etc/systemd/system/docker.service.d/orbit-omega-database.conf",
            "/etc/sysctl.d/60-orbit-omega-nonlocal-bind.conf",
        ] {
            assert!(
                removed.contains(&Step::Remove { path: path.into() }),
                "{path}"
            );
        }
        assert!(!removed.iter().any(
            |st| matches!(st, Step::Remove { path } if path == "/etc/sysctl.d/60-orbit-nonlocal-bind.conf")
        ));
    }
}
