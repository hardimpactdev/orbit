//! Hub-issued per-Instance AI Router credentials.
//!
//! Each credential is 32 random bytes, recorded by the Hub per Instance and never derived from a node seed, so the
//! Hub alone decides which Instance can reach models. A revocation is a durable record: a fetch, a wake, a
//! reconciliation, a restart or a node seed rotation never issues a revoked Instance a new credential; only
//! [`InstanceCredentials::reissue`] does. Every Instance has its own credential, so a clone never inherits its
//! source's.
//!
//! The Instance's node checks model requests against its own copy of the active credentials' digests once it has a router
//! key. Every change here updates that copy at once ([`crate::node_access`]).

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use laravel::crypt::Encrypted;
use orbit_ai_forwarder::{
    AccessChange, AccessState, CredentialDecision, HeldCredential, InstanceCredential,
};
use orbit_extension::{Host, HostResult, InstanceFacts, NodeFacts, Refusal};

use crate::{
    node_access::{self, Issue},
    task_guard::{lock_key, marked, writable_instance},
};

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
            let credential = InstanceCredential::new(credential.into_inner());
            let held = HeldCredential {
                digest: credential.digest(),
                guarded,
            };
            node_access::issued(host, node, id, held, Issue::Recorded).await;
            return Ok(CredentialDecision::Issued {
                instance_id: id,
                credential,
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

    /// Fills `state` with the development Instances the Hub records on `node`: all of them, whatever their state, with the
    /// digests of their active credentials and, on a Mac, the ones that never got one.
    ///
    /// # Errors
    ///
    /// Refuses when the records cannot be read.
    pub(crate) async fn on_node(node: &NodeFacts, state: &mut AccessState) -> HostResult<()> {
        let rows = orbit_hub_core::db::sql(
            "SELECT i.id, i.status = 'destroying', c.credential_sha256, coalesce(c.guarded, 0),
                    c.issued_at IS NULL AND c.revoked_at IS NULL,
                    EXISTS (SELECT 1 FROM instance_restricted_guests g WHERE g.instance_id = i.id)
             FROM instances i LEFT JOIN ai_router_instance_credentials c ON c.instance_id = i.id
             WHERE i.node = ?1 AND i.kind <> 'production'",
        )
        .map_err(|_| unavailable())?
        .bind(&node.name)
        .select()
        .await
        .map_err(|_| unavailable())?;
        for row in rows {
            let id: i64 = row.try_get(0).map_err(|_| unavailable())?;
            let destroying: bool = row.try_get(1).map_err(|_| unavailable())?;
            let digest: Option<String> = row.try_get(2).map_err(|_| unavailable())?;
            let guarded: bool = row.try_get(3).map_err(|_| unavailable())?;
            let never_issued: bool = row.try_get(4).map_err(|_| unavailable())?;
            let restricted: bool = row.try_get(5).map_err(|_| unavailable())?;
            state.instances.insert(id);
            if destroying {
                continue;
            }
            if let Some(digest) = digest {
                let credential = HeldCredential { digest, guarded };
                state.credentials.insert(id, credential);
            } else if node.platform == "macos" && never_issued {
                state.unissued.insert(id, restricted || guarded);
            }
        }
        Ok(())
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
                "SELECT credential_sha256, revoked_at IS NOT NULL, guarded, credential IS NULL AND issued_at IS NULL
                 FROM ai_router_instance_credentials WHERE instance_id = ?1",
            )
            .bind(id)
            .select_one()
            .await
            .map_err(|_| unavailable())?;
        let record = row
            .map(|row| -> HostResult<VerificationRecord> {
                Ok(VerificationRecord {
                    digest: row.try_get(0).map_err(|_| unavailable())?,
                    revoked: row.try_get(1).map_err(|_| unavailable())?,
                    guarded: row.try_get(2).map_err(|_| unavailable())?,
                    never_issued: row.try_get(3).map_err(|_| unavailable())?,
                })
            })
            .transpose()?;
        Ok(verification(&instance, credential, record))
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

    /// Proves that the Instance holds its own active credential before a task agent's turn reaches models: the Hub's
    /// record carries a non-empty credential that is bound to this Instance and matches its digest, is not revoked,
    /// and is tagged with the guard the Instance must pass. Turn preflight applies to Linux app-dev agents that provision
    /// Hub credentials. With the AI Router off or unconfigured, or on any other node (a macOS runner keeps its seed
    /// placeholders), nothing is required. It never issues, reissues or reveals a credential.
    ///
    /// # Errors
    ///
    /// Refuses an Instance without a credential yet or with an empty record (`ai_router.credential_missing`, which a
    /// later fetch by its node fixes), a revoked one (`ai_router.credential_revoked`, which only an explicit reissue
    /// ends), one that is not the Instance's own or not served by its node (`ai_router.credential_mismatch`), and a
    /// record that cannot be read (`ai_router.credentials_unavailable`).
    pub async fn ready(host: &dyn Host, id: i64) -> HostResult<()> {
        if !host.extension_enabled(crate::SLUG).await?
            || !crate::forwarding::configured(host).await?
        {
            return Ok(());
        }
        let _lock = host.lock(crate::SLUG, &lock_key(id)).await?;
        let Some(instance) = host.instance(id).await? else {
            return Err(mismatch(id));
        };
        // The credential table has no node column: the Instance's own node decides who holds its credential.
        let Some(node) = host.node(&instance.node).await? else {
            return Err(mismatch(id));
        };
        if !crate::forwarding::linux_app_dev(&node) {
            return Ok(());
        }
        if !serves(&instance, &node.name) {
            return Err(mismatch(id));
        }
        let guarded = assess(id, read_stored(host, id).await?)?;
        if guarded != guard_tag(host, &instance).await? {
            return Err(mismatch(id));
        }
        Ok(())
    }
}

/// Verification reads only the digest and metadata, never the encrypted secret.
struct VerificationRecord {
    digest: Option<String>,
    revoked: bool,
    guarded: bool,
    never_issued: bool,
}

fn verification(
    instance: &InstanceFacts,
    credential: &InstanceCredential,
    record: Option<VerificationRecord>,
) -> CredentialDecision {
    let instance_id = instance.id;
    let unissued = |guarded| CredentialDecision::Unissued {
        instance_id,
        guarded: instance.restricted || guarded,
    };
    let Some(record) = record else {
        return unissued(false);
    };
    if record.revoked {
        CredentialDecision::Revoked
    } else if record.never_issued && record.digest.is_none() {
        // A task guard can create a row before the first credential fetch.
        unissued(record.guarded)
    } else if record
        .digest
        .is_some_and(|digest| digest == credential.digest())
    {
        CredentialDecision::Verified {
            instance_id,
            guarded: record.guarded,
        }
    } else {
        CredentialDecision::Unknown
    }
}

/// The Hub's record of one Instance's credential as [`InstanceCredentials::ready`] checks it.
struct Stored {
    credential: Option<String>,
    digest: Option<String>,
    revoked: bool,
    guarded: bool,
}

async fn read_stored(host: &dyn Host, id: i64) -> HostResult<Option<Stored>> {
    let Some(row) = host
        .database()?
        .query(
            "SELECT credential, credential_sha256, revoked_at IS NOT NULL, guarded
             FROM ai_router_instance_credentials WHERE instance_id = ?1",
        )
        .bind(id)
        .select_one()
        .await
        .map_err(|_| unavailable())?
    else {
        return Ok(None);
    };
    let credential: Option<Encrypted<String>> = row.try_get(0).map_err(|_| unavailable())?;
    Ok(Some(Stored {
        credential: credential.map(Encrypted::into_inner),
        digest: row.try_get(1).map_err(|_| unavailable())?,
        revoked: row.try_get(2).map_err(|_| unavailable())?,
        guarded: row.try_get(3).map_err(|_| unavailable())?,
    }))
}

/// Checks that `stored` is Instance `id`'s own active credential, and answers the guard tag it carries.
fn assess(id: i64, stored: Option<Stored>) -> HostResult<bool> {
    let Some(stored) = stored else {
        return Err(missing(id));
    };
    if stored.revoked {
        return Err(Refusal::conflict(
            "ai_router.credential_revoked",
            format!(
                "The AI Router credential of Instance {id} is revoked, so its agent cannot reach models. Orbit never reissues a revoked credential on its own; an operator must reissue it."
            ),
        ));
    }
    // A guard tag written before the node fetched a credential leaves a record without one.
    let Some(credential) = stored
        .credential
        .filter(|credential| !credential.is_empty())
    else {
        return Err(missing(id));
    };
    let credential = InstanceCredential::new(credential);
    let own = credential.instance_id() == Some(id)
        && orbit_ai_forwarder::is_placeholder_for(
            credential.expose().as_bytes(),
            &format!("instance-{id}"),
        )
        && stored.digest == Some(credential.digest());
    if !own {
        return Err(mismatch(id));
    }
    Ok(stored.guarded)
}

fn missing(id: i64) -> Refusal {
    Refusal::new(
        503,
        "ai_router.credential_missing",
        format!(
            "Instance {id} holds no active AI Router credential yet, so its agent cannot reach models. Its node fetches one when it next provisions or wakes the Instance."
        ),
    )
}

fn mismatch(id: i64) -> Refusal {
    Refusal::conflict(
        "ai_router.credential_mismatch",
        format!(
            "The AI Router credential recorded for Instance {id} is not bound to it, its node or its model guard, so its agent cannot reach models. An operator must reissue it."
        ),
    )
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

/// Records a new credential and tells the Instance's node. Called with the Instance's lock held.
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
        .bind(credential.digest())
        .bind(guarded)
        .statement()
        .await
        .map_err(|_| unavailable())?;
    // Before the caller answers, so the node admits the credential by the time the container has it.
    let held = HeldCredential {
        digest: credential.digest(),
        guarded,
    };
    node_access::issued(host, &instance.node, instance.id, held, Issue::New).await;
    Ok((credential, guarded))
}

/// Records the revocation and tells the Instance's node. Called with the Instance's lock held.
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
    node_access::changed(host, id, AccessChange::Revoked { instance_id: id }).await;
    Ok(())
}

/// Records the Hub's guard tag after the task guard was written or removed. Called with the Instance's lock held;
/// it never issues or restores a credential.
pub(crate) async fn retag(host: &dyn Host, id: i64) -> HostResult<()> {
    let guarded = match host.instance(id).await? {
        Some(instance) => guard_tag(host, &instance).await?,
        None => marked(host, id).await?,
    };
    let before = read(host, id).await?.is_some_and(|row| row.guarded);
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
    if before != guarded {
        let change = AccessChange::Tagged {
            instance_id: id,
            guarded,
        };
        node_access::changed(host, id, change).await;
    }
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

    fn digest(credential: &str) -> String {
        InstanceCredential::new(credential.to_owned()).digest()
    }

    fn task_vm() -> InstanceFacts {
        InstanceFacts {
            id: 42,
            project_id: 1,
            node: "mac".into(),
            name: "task".into(),
            branch: None,
            domain: None,
            production: false,
            restricted: true,
            status: "active".into(),
            power: "awake".into(),
            busy: false,
            starting_commit: None,
            vm_template: Some("mac-base".into()),
        }
    }

    #[test]
    fn mac_credential_only_absent_and_guard_only_records_are_unissued() {
        let vm = task_vm();
        let key = generate(vm.id).unwrap();
        let unissued = CredentialDecision::Unissued {
            instance_id: vm.id,
            guarded: true,
        };
        let check = |record| verification(&vm, &key, record);
        assert_eq!(check(None), unissued);
        let empty = || VerificationRecord {
            digest: None,
            revoked: false,
            guarded: true,
            never_issued: true,
        };
        assert_eq!(check(Some(empty())), unissued);
        assert_eq!(
            check(Some(VerificationRecord {
                revoked: true,
                ..empty()
            })),
            CredentialDecision::Revoked
        );
        assert_eq!(
            check(Some(VerificationRecord {
                never_issued: false,
                ..empty()
            })),
            CredentialDecision::Unknown
        );
        let issued = || VerificationRecord {
            digest: Some(key.digest()),
            never_issued: false,
            ..empty()
        };
        assert_eq!(
            check(Some(issued())),
            CredentialDecision::Verified {
                instance_id: vm.id,
                guarded: true
            }
        );
        let placeholder =
            InstanceCredential::new(orbit_ai_forwarder::placeholder("seed", "instance-42"));
        assert_eq!(
            verification(&vm, &placeholder, Some(issued())),
            CredentialDecision::Unknown
        );
    }

    #[test]
    fn mac_credential_production_instance_refused() {
        let mut vm = task_vm();
        assert!(serves(&vm, "mac"));
        assert!(!serves(&vm, "other"));
        vm.production = true;
        assert!(!serves(&vm, "mac"));
    }

    #[test]
    fn mac_credential_revoked_after_destroy() {
        let mut vm = task_vm();
        vm.status = "destroying".into();
        assert!(!serves(&vm, "mac"));
    }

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
        assert_ne!(first.digest(), second.digest());
    }

    /// Instance `id`'s own active record, issued as the Hub issues one.
    fn issued(id: i64) -> Stored {
        let credential = generate(id).unwrap().expose().to_owned();
        Stored {
            digest: Some(digest(&credential)),
            credential: Some(credential),
            revoked: false,
            guarded: true,
        }
    }

    fn code(result: HostResult<bool>) -> &'static str {
        result.expect_err("a refusal").code
    }

    #[test]
    fn readiness_accepts_the_instances_own_active_credential_and_answers_its_guard_tag() {
        // `ready` compares the tag with the one the Instance's guard needs.
        assert!(assess(7, Some(issued(7))).unwrap());
        let untagged = Stored {
            guarded: false,
            ..issued(7)
        };
        assert!(!assess(7, Some(untagged)).unwrap());
    }

    #[test]
    fn readiness_refuses_a_missing_record_and_an_empty_guarded_one() {
        assert_eq!(code(assess(7, None)), "ai_router.credential_missing");
        // What `retag` writes before the node fetches a credential.
        let empty = Stored {
            credential: None,
            digest: None,
            revoked: false,
            guarded: true,
        };
        assert_eq!(code(assess(7, Some(empty))), "ai_router.credential_missing");
        let blank = Stored {
            credential: Some(String::new()),
            digest: Some(digest("")),
            revoked: false,
            guarded: true,
        };
        assert_eq!(code(assess(7, Some(blank))), "ai_router.credential_missing");
    }

    #[test]
    fn readiness_refuses_a_revoked_credential() {
        let revoked = Stored {
            credential: None,
            digest: None,
            revoked: true,
            guarded: true,
        };
        let refusal = assess(7, Some(revoked)).unwrap_err();
        assert_eq!(refusal.code, "ai_router.credential_revoked");
        assert_eq!(refusal.status, 409);
        // Even a record that somehow kept its credential is refused once revoked.
        let kept = Stored {
            revoked: true,
            ..issued(7)
        };
        assert_eq!(code(assess(7, Some(kept))), "ai_router.credential_revoked");
    }

    #[test]
    fn readiness_refuses_another_instances_credential_and_a_digest_mismatch() {
        // A copy that holds its source's credential.
        assert_eq!(
            code(assess(7, Some(issued(8)))),
            "ai_router.credential_mismatch"
        );
        let swapped = Stored {
            digest: issued(7).digest,
            ..issued(7)
        };
        assert_eq!(
            code(assess(7, Some(swapped))),
            "ai_router.credential_mismatch"
        );
        let not_orbit = Stored {
            digest: Some(digest("instance-7.personal")),
            credential: Some("instance-7.personal".into()),
            revoked: false,
            guarded: true,
        };
        assert_eq!(
            code(assess(7, Some(not_orbit))),
            "ai_router.credential_mismatch"
        );
    }

    #[test]
    fn readiness_refusals_never_carry_the_credential() {
        let stored = issued(8);
        let secret = stored.credential.clone().unwrap();
        let refusal = assess(7, Some(stored)).unwrap_err();
        assert!(!refusal.message.contains(&secret));
        assert!(!refusal.message.contains(secret.split('.').nth(1).unwrap()));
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
            starting_commit: None,
            vm_template: None,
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
