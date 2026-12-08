//! Held sessions of an Instance's Conn Server: the Operations that issue and revoke them.
//!
//! - `conn.session_hold`: `conn:environment:session` found no held session for its caller, so the Instance's node issues
//!   one that lasts until revoked (`conn.session_issue`). The token comes back sealed to a key this Operation made and
//!   keeps as its secret, so it is plain text only here; it is stored encrypted with `APP_KEY`.
//! - `conn.pairing_revoke`: a consumer's access to a serving node ended, so every session it holds on that node's
//!   Instances is revoked there (`conn.session_revoke`), which closes its sockets at once.
//!
//! The access removal calls [`access_removed`] in its transaction (the sessions turn `revoking` and lose their token) and
//! [`revoke_access`] after it, which waits for the revoke. Ported from Orbit's `conn.session_hold` and
//! `conn.pairing_revoke` (`gw:families/conn_tasks/conn/public/held_session.rs`, `families/conn_tasks/access_revoke.rs`).

use crate::operations::JobError;

use std::time::Duration;

use chrono::Utc;
use futures::{StreamExt as _, future::join_all, stream};
use orbit_proto::{action, seal::SealKey};
use serde_json::{Value, json};
use uuid::Uuid;
use zeroize::Zeroizing;

use super::{JobResult, db_err, instances::instance_key, send_step};
use crate::{
    AppState,
    access::{AccessRemovalHook, HookFuture, Revocation},
    db::{self, conn as cdb, instances as idb},
};

pub const HOLD: &str = "conn.session_hold";
pub const REVOKE: &str = "conn.pairing_revoke";

/// The label the server shows for a held session: the node that holds it.
pub fn label(consumer: &str) -> String {
    format!("{consumer} via Orbit")
}

/// A new held session's subject, its own on the server.
pub fn subject() -> String {
    format!("orbit-held-{}", Uuid::new_v4().simple())
}

/// Issues the held session and stores its token. A failed issue leaves its subject for revocation.
pub async fn hold(state: AppState, held: i64) -> JobResult {
    let row = cdb::get_held(held)
        .await
        .map_err(db_err)?
        .ok_or("the held session was removed")?;
    // Access removal can mark the row during issuance, but its revoke must wait for the in-flight issue to settle.
    let _claim = state
        .locks
        .claim([instance_key(row.instance_id)], None)
        .await
        .expect("an untimed Instance claim waits until free");
    let row = cdb::get_held(held)
        .await
        .map_err(db_err)?
        .filter(|row| row.status == cdb::status::ISSUING)
        .ok_or_else(|| {
            JobError::coded(
                "node_access.required",
                "the held session was withdrawn before issue",
            )
        })?;
    match issue(&state, &row).await {
        Ok(out) => Ok(out),
        Err(error) => {
            cdb::mark_held_revoking(held, Utc::now())
                .await
                .map_err(db_err)?;
            if let Err(revoke_error) = revoke_instance_step(
                &state,
                row.instance_id,
                &row.consumer,
                "after-failure",
                None,
            )
            .await
            {
                tracing::warn!(held, error = %revoke_error, "conn: revoking a failed hold failed; the next hold retries");
            }
            Err(error)
        }
    }
}

async fn issue(state: &AppState, row: &cdb::Held) -> JobResult {
    let instance = idb::get(row.instance_id)
        .await
        .map_err(db_err)?
        .ok_or_else(|| format!("instance {} was removed", row.instance_id))?;
    // Keep this subject tracked even if access removal marks it revoking while we clear earlier holds.
    revoke_instance_step(
        state,
        row.instance_id,
        &row.consumer,
        "before-issue",
        Some(row.id),
    )
    .await?;
    // The key the token is sealed to lives only in this task: a Gateway restart fails the hold, and the caller holds again.
    let key = SealKey::generate();
    let params = json!({
        "instance_id": row.instance_id,
        "subject": row.subject,
        "label": label(&row.consumer),
        "seal_to": key.public(),
    });
    let out = send_step(
        state,
        &instance.node,
        action::CONN_SESSION_ISSUE,
        "issue",
        params,
    )
    .await?;
    let session_id = out["session_id"]
        .as_str()
        .ok_or_else(|| JobError::coded("conn.session_failed", "the node answered no session"))?;
    let sealed = out["sealed"].as_str().ok_or_else(|| {
        JobError::coded("conn.session_failed", "the node answered no sealed token")
    })?;
    let plain = Zeroizing::new(
        key.open_sealed(sealed)
            .map_err(|e| JobError::coded("conn.session_failed", format_args!("{e}")))?,
    );
    let token: Zeroizing<String> = Zeroizing::new(
        serde_json::from_slice::<Value>(&plain)
            .ok()
            .and_then(|v| v["token"].as_str().map(str::to_owned))
            .ok_or_else(|| {
                JobError::coded("conn.session_failed", "the sealed answer holds no token")
            })?,
    );
    if !cdb::set_held(row.id, session_id, &token, Utc::now())
        .await
        .map_err(db_err)?
    {
        // The consumer's access ended while the server issued it.
        return Err(JobError::coded(
            "node_access.required",
            format_args!(
                "{} lost access to {} while the session was issued",
                row.consumer, instance.node
            ),
        ));
    }
    Ok(json!({"instance_id": row.instance_id, "consumer": row.consumer, "session_id": session_id}))
}

/// Revokes, on the Instance's server, every session of `consumer` that is `revoking`, and forgets them.
/// Each Instance has its own order step in the revoke Operation.
async fn revoke_instance(state: &AppState, instance_id: i64, consumer: &str) -> JobResult {
    let _claim = state
        .locks
        .claim([instance_key(instance_id)], None)
        .await
        .expect("an untimed Instance claim waits until free");
    revoke_instance_step(
        state,
        instance_id,
        consumer,
        &format!("instance-{instance_id}"),
        None,
    )
    .await
}

async fn revoke_instance_step(
    state: &AppState,
    instance_id: i64,
    consumer: &str,
    step: &str,
    except: Option<i64>,
) -> JobResult {
    let mut rows = cdb::revoking(instance_id, consumer).await.map_err(db_err)?;
    rows.retain(|row| Some(row.id) != except);
    if rows.is_empty() {
        return Ok(json!({"instance_id": instance_id, "revoked": [], "absent": []}));
    }
    let ids: Vec<i64> = rows.iter().map(|r| r.id).collect();
    let Some(instance) = idb::get(instance_id).await.map_err(db_err)? else {
        // The Instance and its container are gone, and every session with them.
        cdb::delete_held(&ids).await.map_err(db_err)?;
        return Ok(json!({"instance_id": instance_id, "revoked": [], "absent": []}));
    };
    let subjects: Vec<&str> = rows.iter().map(|r| r.subject.as_str()).collect();
    let out = send_step(
        state,
        &instance.node,
        action::CONN_SESSION_REVOKE,
        step,
        json!({"instance_id": instance_id, "subjects": subjects}),
    )
    .await?;
    cdb::delete_held(&ids).await.map_err(db_err)?;
    Ok(json!({
        "instance_id": instance_id,
        "revoked": out["revoked"],
        "absent": out["absent"],
    }))
}

/// conn.pairing_revoke: every session `consumer` holds on Instances of `serving` that is `revoking`, revoked there.
pub async fn pairing_revoke(state: AppState, consumer: String, serving: String) -> JobResult {
    let instances = cdb::revoking_instances(&consumer, &serving)
        .await
        .map_err(db_err)?;
    // A server that cannot be reached must not leave the consumer connected on other Instances.
    let mut results = Vec::new();
    let mut errors = Vec::new();
    for result in join_all(
        instances
            .into_iter()
            .map(|id| revoke_instance(&state, id, &consumer)),
    )
    .await
    {
        match result {
            Ok(result) => results.push(result),
            Err(error) => errors.push(error),
        }
    }
    if !errors.is_empty() {
        let message = errors
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("; ");
        return Err(message.into());
    }
    Ok(json!({"consumer": consumer, "serving": serving, "instances": results}))
}

/// In the access removal's transaction: the consumer's sessions on the serving node's Instances turn `revoking` and lose
/// their token, so `conn:environment:session` never hands them out again.
pub async fn access_removed(consumer: &str, serving: &str) -> db::Result<()> {
    if consumer == serving {
        return Ok(());
    }
    cdb::mark_revoking(consumer, serving, Utc::now()).await
}

/// In the transfer's cutover transaction, withdraw sessions whose consumers cannot follow the Instance.
pub(crate) async fn transfer_removed(
    instance_id: i64,
    destination: &str,
) -> db::Result<Vec<cdb::Revocation>> {
    let now = Utc::now();
    for (id, consumer) in cdb::open_consumers(instance_id).await? {
        if db::node_removal::claimed(&consumer).await?
            || !crate::access::allows(&consumer, destination).await?
        {
            cdb::mark_held_revoking(id, now).await?;
        }
    }
    cdb::transfer_revocations(instance_id).await
}

/// Revokes a transfer's recorded subjects on a server it holds through the Instance Operation lock.
pub(crate) async fn revoke_transfer(
    state: &AppState,
    instance_id: i64,
    node: &str,
    step: &str,
    revocations: &[cdb::Revocation],
) -> Result<(), crate::operations::JobError> {
    for (batch, rows) in revocations.chunks(256).enumerate() {
        let subjects: Vec<_> = rows.iter().map(|r| &r.subject).collect();
        send_step(
            state,
            node,
            action::CONN_SESSION_REVOKE,
            &format!("{step}-{batch}"),
            json!({"instance_id": instance_id, "subjects": subjects}),
        )
        .await?;
    }
    Ok(())
}

/// Retry every pending Conn revoke before the caller records the Instance awake.
/// The caller holds the Instance so this cannot race a hold or transfer.
pub(crate) async fn revoke_pending(
    state: &AppState,
    instance: &idb::Instance,
) -> Result<(), String> {
    let rows = cdb::transfer_revocations(instance.id)
        .await
        .map_err(db_err)?;
    for batch in rows.chunks(256) {
        let subjects: Vec<_> = batch.iter().map(|row| &row.subject).collect();
        // A later wake or a resumed Operation can see a different batch of subjects.
        // Use a fresh order ID so an earlier receipt cannot acknowledge those subjects.
        super::send_order(
            state,
            &instance.node,
            action::CONN_SESSION_REVOKE,
            json!({"instance_id": instance.id, "subjects": subjects}),
            Uuid::new_v4().to_string(),
        )
        .await
        .map_err(|e| e.to_string())?;
        let ids: Vec<_> = batch.iter().map(|row| row.id).collect();
        cdb::delete_held(&ids).await.map_err(db_err)?;
    }
    Ok(())
}

/// Recover pending revokes once after interrupted Operations have released their records.
/// A stopped or frozen server leaves its subjects pending for its next wake.
pub(crate) async fn retry_revocations_after_restart(state: &AppState) -> db::Result<()> {
    let rows =
        db::sql("SELECT DISTINCT instance_id FROM conn_held_sessions WHERE status = 'revoking'")?
            .select()
            .await?;
    let ids = rows
        .iter()
        .map(|row| row.try_get(0))
        .collect::<Result<Vec<i64>, _>>()?;
    stream::iter(ids)
        .for_each_concurrent(8, |id| async move {
            let _claim = state
                .locks
                .claim([instance_key(id)], None)
                .await
                .expect("an untimed Instance claim waits until free");
            let result = async {
                if let Some(instance) = idb::get(id).await.map_err(db_err)? {
                    revoke_pending(state, &instance).await?;
                }
                Ok::<(), String>(())
            }
            .await;
            if let Err(error) = result {
                tracing::warn!(instance = id, %error, "retry Conn revocations after restart");
            }
        })
        .await;
    Ok(())
}

/// After the access removal: revokes the sessions [`access_removed`] marked, as a `conn.pairing_revoke` Operation, and
/// waits for it. Nothing to revoke starts no Operation. Answers the Operation's error when it failed; running it again
/// revokes what is left.
pub async fn revoke_access(state: &AppState, consumer: &str, serving: &str) -> Result<(), String> {
    if cdb::revoking_instances(consumer, serving)
        .await
        .map_err(db_err)?
        .is_empty()
    {
        return Ok(());
    }
    let wait = super::action_timeout(action::CONN_SESSION_REVOKE) + Duration::from_secs(30);
    let mut op = super::record(
        serving,
        REVOKE,
        json!({"consumer": consumer, "serving": serving}),
    )
    .await
    .map_err(db_err)?;
    let steps = super::Steps {
        operation: op.id,
        sent: Default::default(),
        run: Default::default(),
    };
    let result = super::STEPS
        .scope(steps, async {
            tokio::time::timeout(
                wait,
                pairing_revoke(state.clone(), consumer.into(), serving.into()),
            )
            .await
            .unwrap_or_else(|_| Err(format!("Conn revocation exceeded {}s", wait.as_secs()).into()))
        })
        .await;
    super::conclude(&mut op, result);
    db::finish_operation(&op).await.map_err(db_err)?;
    op.error.map_or(Ok(()), Err)
}

/// Ends the Conn sessions affected by a grant removal or an identity change.
pub(crate) struct AccessRemoval;

impl AccessRemovalHook for AccessRemoval {
    fn removed<'a>(&'a self, consumer: &'a str, serving: &'a str) -> HookFuture<'a> {
        Box::pin(access_removed(consumer, serving))
    }

    fn revoke<'a>(
        &'a self,
        state: &'a AppState,
        node: &'a str,
        change: Revocation<'a>,
    ) -> HookFuture<'a> {
        Box::pin(async move {
            let edges = match change {
                Revocation::Grant { serving } => vec![(node.to_owned(), serving.to_owned())],
                Revocation::Identity => {
                    db::transaction(async |_| {
                        let edges = cdb::identity_session_edges(node).await?;
                        for (consumer, serving) in &edges {
                            cdb::mark_revoking(consumer, serving, Utc::now()).await?;
                        }
                        Ok(edges)
                    })
                    .await?
                }
            };
            let results = join_all(
                edges
                    .iter()
                    .map(|(consumer, serving)| revoke_access(state, consumer, serving)),
            )
            .await;
            let errors: Vec<_> = results.into_iter().filter_map(Result::err).collect();
            if errors.is_empty() {
                Ok(())
            } else {
                Err(laravel::Error::msg(errors.join("; ")))
            }
        })
    }
}
