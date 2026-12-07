//! database: a PostgreSQL server in Docker, as Orbit runs a database server: image
//! `postgres:18`, data volume at `/var/lib/postgresql`, restart `unless-stopped`, peer auth on
//! the socket and SCRAM on TCP. The root password is generated on the node, kept in a 0600
//! file and given to the first start only.

use super::{Owned, Settings, Step, pins, script};

const UP: &str = include_str!("../../../../../node/scripts/postgres-up.sh");
const DOWN: &str = include_str!("../../../../../node/scripts/postgres-down.sh");

/// Orbit's `DatabaseServerProcess::POSTGRES_INITDB_ARGS`.
const INITDB_ARGS: &str = "--auth-local=peer --auth-host=scram-sha-256";

pub fn container(s: &Settings) -> String {
    format!("{}-postgres", s.prefix)
}

pub fn volume(s: &Settings) -> String {
    format!("{}-postgres-data", s.prefix)
}

fn conf(s: &Settings) -> String {
    format!("{}/postgres", s.etc())
}

/// The root password file: `POSTGRES_PASSWORD` plus the initdb arguments.
pub fn env_file(s: &Settings) -> String {
    format!("{}/root.env", conf(s))
}

pub fn install(s: &Settings) -> Vec<Step> {
    vec![
        Step::Packages(vec!["docker.io|docker-ce".into()]),
        Step::Service {
            unit: "docker.service".into(),
            restart_when: vec![],
            reload: false,
        },
        Step::Dir(Owned::root(s.etc(), 0o755)),
        Step::Dir(Owned::root(conf(s), 0o700)),
        Step::SecretFile {
            owned: Owned::root(env_file(s), 0o600),
            template: format!(
                "POSTGRES_PASSWORD={{{{secret}}}}\nPOSTGRES_INITDB_ARGS={INITDB_ARGS}\n"
            ),
        },
        script(
            "postgres-up",
            UP,
            vec![
                container(s),
                volume(s),
                pins::POSTGRES_IMAGE.into(),
                s.postgres_port.to_string(),
                env_file(s),
            ],
        ),
    ]
}

/// Removes the server container. The data volume and the root password stay unless `purge`,
/// so adding the role again finds its data.
pub fn uninstall(s: &Settings, purge: bool) -> Vec<Step> {
    let mut steps = vec![script(
        "postgres-down",
        DOWN,
        vec![container(s), volume(s), purge.to_string()],
    )];
    if purge {
        steps.push(Step::Remove { path: conf(s) });
    }
    steps
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::roles::tests::settings;

    #[test]
    fn install_runs_postgres_18_with_a_generated_password() {
        let s = settings("orbit-omega");
        let steps = install(&s);
        assert_eq!(steps[0], Step::Packages(vec!["docker.io|docker-ce".into()]));
        let Some(Step::SecretFile { owned, template }) = steps.get(4) else {
            panic!("{steps:?}")
        };
        assert_eq!(owned.path, "/etc/orbit-omega/postgres/root.env");
        assert_eq!(owned.mode, 0o600);
        assert!(template.starts_with("POSTGRES_PASSWORD={{secret}}\n"));
        assert!(template.contains("--auth-host=scram-sha-256"));
        let Some(Step::Script { name, args, .. }) = steps.last() else {
            panic!("{steps:?}")
        };
        assert_eq!(*name, "postgres-up");
        assert_eq!(
            args,
            &[
                "orbit-omega-postgres",
                "orbit-omega-postgres-data",
                "postgres:18",
                "5432",
                "/etc/orbit-omega/postgres/root.env"
            ]
        );
    }

    #[test]
    fn removal_keeps_data_unless_purged() {
        let s = settings("orbit");
        let kept = uninstall(&s, false);
        assert_eq!(kept.len(), 1);
        let Step::Script { args, .. } = &kept[0] else {
            panic!("{kept:?}")
        };
        assert_eq!(args[2], "false");
        let purged = uninstall(&s, true);
        assert!(purged.contains(&Step::Remove {
            path: "/etc/orbit/postgres".into()
        }));
    }
}
