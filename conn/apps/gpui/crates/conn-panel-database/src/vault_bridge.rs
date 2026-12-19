//! Adapter between the GPUI-free `conn-database` crate and macOS's `conn_desktop::vault` bridge.
//!
//! Keeping this bridge in one small module ensures `conn-database` never depends on `conn-desktop`
//! and `conn-desktop` never pulls in `sqlx`.

use conn_database::api::{ConnectionSource, PanelConnection};
use conn_database::{
    CredentialFuture, DatabaseConnection, DatabaseCredentialResolver, DatabaseDriver, DatabaseSsh,
    DatabaseTls, ResolvedDatabaseCredential,
};
use conn_desktop::vault::{VaultClient, VaultDatabase, VaultDatabaseDriver, VaultTls};

fn map_driver(driver: VaultDatabaseDriver) -> DatabaseDriver {
    match driver {
        VaultDatabaseDriver::Mysql => DatabaseDriver::Mysql,
        VaultDatabaseDriver::Pgsql => DatabaseDriver::Pgsql,
        VaultDatabaseDriver::Sqlite => DatabaseDriver::Sqlite,
    }
}

fn map_tls(tls: VaultTls) -> DatabaseTls {
    match tls {
        VaultTls::Disabled => DatabaseTls::Disabled,
        VaultTls::Required => DatabaseTls::Required,
        VaultTls::VerifyCa => DatabaseTls::VerifyCa,
        VaultTls::VerifyFull => DatabaseTls::VerifyFull,
    }
}

/// Converts a [`VaultDatabase`] listing entry into a [`PanelConnection`] (never holds a password).
#[must_use]
pub(super) fn panel_connection_from_vault(db: &VaultDatabase) -> PanelConnection {
    PanelConnection {
        id: format!("vault:{}", db.id),
        name: db.name.clone(),
        source: ConnectionSource::Vault,
        connection: DatabaseConnection {
            driver: map_driver(db.driver),
            host: db.host.clone(),
            port: Some(db.port),
            database: db.database.clone(),
            username: db.username.clone(),
            password: String::new(),
            vault_item_id: Some(db.id.clone()),
            ssh: None,
        },
        ssh_host: db.ssh_host.clone(),
        organization: db.organization.clone(),
    }
}

/// Resolves `vault_item_id` database connections through the macOS Vault app bridge.
#[derive(Debug, Clone)]
pub(super) struct VaultCredentialResolver {
    vault: VaultClient,
}

impl VaultCredentialResolver {
    #[must_use]
    pub(super) fn new(vault: VaultClient) -> Self {
        Self { vault }
    }
}

impl DatabaseCredentialResolver for VaultCredentialResolver {
    fn resolve<'a>(&'a self, item_id: &'a str, allow_unlock: bool) -> CredentialFuture<'a> {
        let vault = self.vault.clone();
        let item_id = item_id.to_owned();
        Box::pin(async move {
            let cred = vault
                .database_credential(&item_id, allow_unlock)
                .await
                .map_err(|err| err.message)?;
            let ssh = cred.database.ssh_host.map(|host| DatabaseSsh {
                host,
                port: cred.database.ssh_port,
                user: cred.database.ssh_user,
                agent: cred.ssh_agent,
            });
            let connection = DatabaseConnection {
                driver: map_driver(cred.database.driver),
                host: cred.database.host,
                port: Some(cred.database.port),
                database: cred.database.database,
                username: cred.database.username,
                password: cred.password,
                vault_item_id: None,
                ssh,
            };
            Ok(ResolvedDatabaseCredential {
                connection,
                tls: Some(map_tls(cred.database.tls)),
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use conn_desktop::vault::fake::{FakeReply, FakeVault};
    use conn_desktop::vault::{TransportError, VaultClient};
    use serde_json::json;

    use super::*;

    fn resolver(fake: &FakeVault) -> VaultCredentialResolver {
        VaultCredentialResolver::new(VaultClient::with_transport(fake.clone()))
    }

    #[tokio::test]
    async fn resolves_a_vault_item_into_a_connection_with_its_tunnel() {
        let fake = FakeVault::new(|req| {
            assert_eq!(req["mode"], "database-credential", "{req}");
            assert_eq!(req["allowUnlock"], true, "{req}");
            FakeReply::Json(json!({
                "status": "ok",
                "sshAgent": "/tmp/vault-agent.sock",
                "database": {
                    "id": req["itemID"], "name": "Production", "driver": "mysql",
                    "host": "db.internal", "port": 3306, "database": "app",
                    "username": "readonly", "password": "s3cr3t", "tls": "verify-ca",
                    "sshHost": "bastion.example.com", "sshUser": "deploy",
                },
            }))
        });
        let resolved = resolver(&fake)
            .resolve("item-7", true)
            .await
            .expect("Vault resolves the item");
        assert_eq!(resolved.connection.driver, DatabaseDriver::Mysql);
        assert_eq!(resolved.connection.host, "db.internal");
        assert_eq!(resolved.connection.password, "s3cr3t");
        assert_eq!(resolved.connection.vault_item_id, None);
        assert_eq!(resolved.tls, Some(DatabaseTls::VerifyCa));
        let ssh = resolved.connection.ssh.as_ref().expect("an SSH tunnel");
        assert_eq!(ssh.host, "bastion.example.com");
        assert_eq!(ssh.agent.as_deref(), Some("/tmp/vault-agent.sock"));
        assert!(
            !format!("{resolved:?}").contains("s3cr3t"),
            "the password never prints"
        );
    }

    #[tokio::test]
    async fn an_unreachable_or_locked_vault_is_an_error_message() {
        let unavailable = FakeVault::always(FakeReply::Fail(TransportError::Unavailable));
        let message = resolver(&unavailable)
            .resolve("item-7", false)
            .await
            .expect_err("no Vault");
        assert!(message.contains("unavailable"), "{message}");

        let locked = FakeVault::always(FakeReply::Json(json!({"status": "locked"})));
        let message = resolver(&locked)
            .resolve("item-7", false)
            .await
            .expect_err("locked");
        assert!(message.contains("locked"), "{message}");
    }
}
