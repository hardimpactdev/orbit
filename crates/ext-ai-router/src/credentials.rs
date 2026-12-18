//! Hub-issued per-Instance AI Router credentials.
//!
//! Each credential is 32 random bytes, recorded by the Hub per Instance and never derived from a node seed, so the
//! Hub alone decides which Instance can reach models. A revocation is a durable record: a fetch, a wake, a
//! reconciliation, a restart or a node seed rotation never issues a revoked Instance a new credential; only
//! [`InstanceCredentials::reissue`] does. Every Instance has its own credential, so a clone never inherits its
//! source's.

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use laravel::crypt::Encrypted;
use orbit_ai_forwarder::{CredentialDecision, InstanceCredential};
use orbit_extension::{Host, HostResult, InstanceFacts, Refusal};
use sha2::{Digest as _, Sha256};

use crate::task_guard::{lock_key, marked, writable_instance};

const NOW: &str = "strftime('%Y-%m-%dT%H:%M:%fZ', 'now')";

/// The Hub's record of per-Instance AI Router credentials.
#[derive(Debug)]
pub struct InstanceCredentials;

impl InstanceCredentials {
    /// The current credential of an Instance on `node`, issued on its first fetch. A revoked Instance stays revoked.
    ///
    /// # Errors
    ///
    /// Refuses when the record cannot be read or written.
    pub async fn fetch(host: &dyn Host, node: &str, id: i64) -> HostResult<CredentialDecision> {
        let _lock = host.lock(crate::SLUG, &lock_key(id)).await?;
        let Some(instance) = host.instance(id).await? else {
            return Ok(CredentialDecision::InstanceDenied);
        };
        if !serves(&instance, node) {
            return Ok(CredentialDecision::InstanceDenied);
        }
        let row = read(host, id).await?;
        if let Some(Record {
            revoked: false,
            credential: Some(credential),
            guarded,
        }) = row
        {
            return Ok(CredentialDecision::Issued {
                instance_id: id,
                credential: InstanceCredential::new(credential.into_inner()),
                guarded,
            });
        }
        if row.as_ref().is_some_and(|row| row.revoked) {
            return Ok(CredentialDecision::Revoked);
        }
        let (credential, guarded) = issue(host, &instance).await?;
        Ok(CredentialDecision::Issued {
            instance_id: id,
            credential,
            guarded,
        })
    }

    /// Which Instance on `node` holds `credential`, and whether the Hub tagged it as guarded.
    ///
    /// # Errors
    ///
    /// Refuses when the record cannot be read.
    pub async fn verify(
        host: &dyn Host,
        node: &str,
        credential: &InstanceCredential,
    ) -> HostResult<CredentialDecision> {
        let Some(id) = credential.instance_id() else {
            return Ok(CredentialDecision::Unknown);
        };
        let Some(instance) = host.instance(id).await? else {
            return Ok(CredentialDecision::InstanceDenied);
        };
        if !serves(&instance, node) {
            return Ok(CredentialDecision::InstanceDenied);
        }
        let row = host
            .database()?
            .query(
                "SELECT credential_sha256, revoked_at IS NOT NULL, guarded
                 FROM ai_router_instance_credentials WHERE instance_id = ?1",
            )
            .bind(id)
            .select_one()
            .await
            .map_err(|_| unavailable())?;
        let Some(row) = row else {
            return Ok(CredentialDecision::Unknown);
        };
        let digest: Option<String> = row.try_get(0).map_err(|_| unavailable())?;
        let revoked: bool = row.try_get(1).map_err(|_| unavailable())?;
        let guarded: bool = row.try_get(2).map_err(|_| unavailable())?;
        Ok(if revoked {
            CredentialDecision::Revoked
        } else if digest.is_some_and(|digest| digest == sha256(credential.expose())) {
            CredentialDecision::Verified {
                instance_id: id,
                guarded,
            }
        } else {
            CredentialDecision::Unknown
        })
    }

    /// Revokes the Instance's credential durably, even one never issued. Only [`Self::reissue`] restores access.
    ///
    /// # Errors
    ///
    /// Refuses when the record cannot be written.
    pub async fn revoke(host: &dyn Host, id: i64) -> HostResult<()> {
        let _lock = host.lock(crate::SLUG, &lock_key(id)).await?;
        revoke(host, id).await
    }

    /// Issues the Instance a new random credential, ending a revocation and replacing any earlier credential.
    ///
    /// # Errors
    ///
    /// Refuses an Instance that is missing, a production Instance, or one that is not creating or active.
    pub async fn reissue(host: &dyn Host, id: i64) -> HostResult<()> {
        let _lock = host.lock(crate::SLUG, &lock_key(id)).await?;
        let instance = writable_instance(host, id).await?;
        issue(host, &instance).await.map(drop)
    }

    /// Whether the Hub tagged the Instance's container as guarded. An untagged Instance has no record or a cleared
    /// tag, and as a development or feature Instance can use every model.
    ///
    /// # Errors
    ///
    /// Refuses when the record cannot be read.
    pub async fn guarded(host: &dyn Host, id: i64) -> HostResult<bool> {
        Ok(read(host, id).await?.is_some_and(|row| row.guarded))
    }
}

struct Record {
    credential: Option<Encrypted<String>>,
    revoked: bool,
    guarded: bool,
}

async fn read(host: &dyn Host, id: i64) -> HostResult<Option<Record>> {
    let Some(row) = host
        .database()?
        .query(
            "SELECT credential, revoked_at IS NOT NULL, guarded
             FROM ai_router_instance_credentials WHERE instance_id = ?1",
        )
        .bind(id)
        .select_one()
        .await
        .map_err(|_| unavailable())?
    else {
        return Ok(None);
    };
    Ok(Some(Record {
        credential: row.try_get(0).map_err(|_| unavailable())?,
        revoked: row.try_get(1).map_err(|_| unavailable())?,
        guarded: row.try_get(2).map_err(|_| unavailable())?,
    }))
}

/// A development Instance served by `node`. Production Instances never reach models through a forwarder.
fn serves(instance: &InstanceFacts, node: &str) -> bool {
    !instance.production && instance.node == node && instance.status != "destroying"
}

/// Whether the container must pass its task guard: a restricted task Instance always, and any Instance whose task
/// guard is written. Called with the Instance's lock held.
async fn guard_tag(host: &dyn Host, instance: &InstanceFacts) -> HostResult<bool> {
    Ok(instance.restricted || marked(host, instance.id).await?)
}

async fn issue(
    host: &dyn Host,
    instance: &InstanceFacts,
) -> HostResult<(InstanceCredential, bool)> {
    let credential = generate(instance.id)?;
    let guarded = guard_tag(host, instance).await?;
    let sealed = crate::lifecycle::encrypt(credential.expose().to_owned()).await?;
    host.database()?
        .query(laravel::db::AssertSqlSafe(format!(
            "INSERT INTO ai_router_instance_credentials
                 (instance_id, credential, credential_sha256, guarded, issued_at, revoked_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, {NOW}, NULL, {NOW})
             ON CONFLICT (instance_id) DO UPDATE SET
                 credential = excluded.credential, credential_sha256 = excluded.credential_sha256,
                 guarded = excluded.guarded, issued_at = excluded.issued_at, revoked_at = NULL,
                 updated_at = excluded.updated_at"
        )))
        .bind(instance.id)
        .bind(sealed)
        .bind(sha256(credential.expose()))
        .bind(guarded)
        .statement()
        .await
        .map_err(|_| unavailable())?;
    Ok((credential, guarded))
}

/// Records the revocation. Called with the Instance's lock held.
pub(crate) async fn revoke(host: &dyn Host, id: i64) -> HostResult<()> {
    host.database()?
        .query(laravel::db::AssertSqlSafe(format!(
            "INSERT INTO ai_router_instance_credentials (instance_id, revoked_at, updated_at)
             VALUES (?1, {NOW}, {NOW})
             ON CONFLICT (instance_id) DO UPDATE SET
                 credential = NULL, credential_sha256 = NULL,
                 revoked_at = coalesce(revoked_at, excluded.revoked_at), updated_at = excluded.updated_at"
        )))
        .bind(id)
        .statement()
        .await
        .map_err(|_| unavailable())?;
    Ok(())
}

/// Records the Hub's guard tag after the task guard was written or removed. Called with the Instance's lock held;
/// it never issues or restores a credential.
pub(crate) async fn retag(host: &dyn Host, id: i64) -> HostResult<()> {
    let guarded = match host.instance(id).await? {
        Some(instance) => guard_tag(host, &instance).await?,
        None => marked(host, id).await?,
    };
    host.database()?
        .query(laravel::db::AssertSqlSafe(format!(
            "INSERT INTO ai_router_instance_credentials (instance_id, guarded, updated_at)
             VALUES (?1, ?2, {NOW})
             ON CONFLICT (instance_id) DO UPDATE SET
                 guarded = excluded.guarded, updated_at = excluded.updated_at"
        )))
        .bind(id)
        .bind(guarded)
        .statement()
        .await
        .map_err(|_| unavailable())?;
    Ok(())
}

fn generate(id: i64) -> HostResult<InstanceCredential> {
    let mut secret = [0_u8; 32];
    getrandom::fill(&mut secret).map_err(|_| unavailable())?;
    Ok(InstanceCredential::new(format!(
        "instance-{id}.{}",
        URL_SAFE_NO_PAD.encode(secret)
    )))
}

fn sha256(credential: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(credential.as_bytes()))
}

fn unavailable() -> Refusal {
    Refusal::new(
        503,
        "ai_router.credentials_unavailable",
        "The Instance's AI Router credential could not be read or recorded.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_credentials_are_random_orbit_placeholders_for_their_instance() {
        let first = generate(12).unwrap();
        let second = generate(12).unwrap();
        assert_ne!(first, second);
        for credential in [&first, &second] {
            assert_eq!(credential.instance_id(), Some(12));
            assert!(orbit_ai_forwarder::is_placeholder_for(
                credential.expose().as_bytes(),
                "instance-12"
            ));
            assert!(orbit_ai_forwarder::is_orbit_placeholder(
                credential.expose().as_bytes()
            ));
        }
        assert_ne!(sha256(first.expose()), sha256(second.expose()));
    }

    #[test]
    fn only_development_instances_on_the_requesting_node_are_served() {
        let instance = InstanceFacts {
            id: 3,
            project_id: 1,
            node: "dev".into(),
            name: "default".into(),
            branch: None,
            domain: None,
            production: false,
            restricted: false,
            status: "active".into(),
            power: "running".into(),
            busy: false,
        };
        assert!(serves(&instance, "dev"));
        assert!(!serves(&instance, "other"));
        assert!(!serves(
            &InstanceFacts {
                production: true,
                ..instance.clone()
            },
            "dev"
        ));
        assert!(!serves(
            &InstanceFacts {
                status: "destroying".into(),
                ..instance
            },
            "dev"
        ));
    }
}
