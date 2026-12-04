//! Fixed CI-runner hold commands on the owner Node of a prepared copy.

use std::{path::PathBuf, time::Duration};

use crate::{activity_http::gateway_db, families::node_tool::control_ssh};

pub(in crate::families) enum Hold {
    Take { places: u32 },
    Release,
}

impl Hold {
    fn command(&self, instance: i64) -> laravel::Result<String> {
        if instance <= 0 {
            return Err(crate::engine::fail("engine.instance_plan_mismatch"));
        }
        let prefix =
            "/usr/bin/sudo -n /usr/bin/timeout 240 /usr/local/libexec/orbit-ci-runner-hold";
        Ok(match self {
            Self::Take { places } if *places > 0 => {
                format!("{prefix} hold instance-{instance} {places}")
            }
            Self::Take { .. } => return Err(crate::engine::fail("engine.instance_plan_mismatch")),
            // The native removal skips the release when the role's script has
            // already been removed from the Node.
            Self::Release => format!(
                "if [ -x /usr/local/libexec/orbit-ci-runner-hold ]; then {prefix} release instance-{instance}; fi"
            ),
        })
    }

    /// Calls the deployed, idempotent hold script with the same copy identity
    /// on every retry. Call outside the Gateway write transaction.
    pub(in crate::families) async fn execute(
        &self,
        node: i64,
        instance: i64,
    ) -> laravel::Result<()> {
        #[derive(laravel::db::FromRow)]
        struct Target {
            address: String,
            user: String,
            algorithm: String,
            public_key: String,
            fingerprint: String,
        }

        let command = self.command(instance)?;
        let unavailable = || crate::engine::fail("instance.ci_hold_unavailable");
        let target = gateway_db()?
            .query(
                "select n.wireguard_ip as address,n.user,n.ssh_host_key_type as algorithm,
                    n.ssh_host_key as public_key,n.ssh_host_fingerprint as fingerprint
                 from nodes n join instances i on i.node_id=n.id
                 where n.id=? and n.status='active' and i.id=? and i.task_workspace_owner_id is not null
                    and n.wireguard_ip is not null and n.ssh_host_key_type is not null
                    and n.ssh_host_key is not null and n.ssh_host_fingerprint is not null",
            )
            .bind(node)
            .bind(instance)
            .select_one_as::<Target>()
            .await?
            .ok_or_else(unavailable)?;
        target
            .address
            .parse::<std::net::IpAddr>()
            .map_err(|_| unavailable())?;
        let home = std::env::var_os("ORBIT_HOME").ok_or_else(unavailable)?;
        let identity = PathBuf::from(home).join("ssh/id_ed25519");
        let endpoint = control_ssh::Endpoint::new(&target.address, 22, &target.user)
            .map_err(|_| unavailable())?;
        let key = control_ssh::HostKey::approved(
            &format!("{} {}", target.algorithm, target.public_key),
            &target.fingerprint,
        )
        .map_err(|_| unavailable())?;
        let ssh = control_ssh::SshIdentity::configured(&identity).map_err(|_| unavailable())?;
        let budget = Duration::from_secs(250);
        ssh.read(
            &endpoint,
            &key,
            &command,
            &[],
            8192,
            tokio::time::Instant::now() + budget,
            budget,
        )
        .await
        .map_err(|_| unavailable())?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uses_only_the_deployed_hold_script_and_typed_copy_identity() {
        let hold = Hold::Take { places: 5 }.command(41).unwrap();
        assert_eq!(
            hold,
            "/usr/bin/sudo -n /usr/bin/timeout 240 /usr/local/libexec/orbit-ci-runner-hold hold instance-41 5"
        );
        assert!(Hold::Take { places: 0 }.command(41).is_err());
        assert!(Hold::Release.command(-1).is_err());
        assert_eq!(
            Hold::Release.command(41).unwrap(),
            "if [ -x /usr/local/libexec/orbit-ci-runner-hold ]; then /usr/bin/sudo -n /usr/bin/timeout 240 /usr/local/libexec/orbit-ci-runner-hold release instance-41; fi"
        );
    }
}
