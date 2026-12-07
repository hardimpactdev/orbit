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

use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use chrono::Utc;
use orbit_proto::{action, seal::SealKey};
use serde_json::{Value, json};
use uuid::Uuid;
use zeroize::Zeroizing;

use super::{JobResult, db_err, load_step, record_step, send_step};
use crate::{
    AppState,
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

/// The secret a hold keeps while it runs: the key its token is sealed to.
pub fn hold_secret() -> Value {
    json!({"seal_key": STANDARD.encode(SealKey::generate().to_bytes())})
}

fn seal_key(secret: &Value) -> Result<SealKey, String> {
    let bytes = secret["seal_key"]
        .as_str()
        .and_then(|k| STANDARD.decode(k).ok())
        .and_then(|b| <[u8; 32]>::try_from(b).ok())
        .ok_or("the hold's seal key is missing")?;
    Ok(SealKey::from_bytes(bytes))
}

const STEP_BEFORE_ISSUE: &str = "forward.before_issue";
const STEP_ROLLBACK_START: &str = "rollback.start";
const STEP_ROLLBACK_MARK: &str = "rollback.mark";
const STEP_ROLLBACK_REVOKE: &str = "rollback.revoke";

/// conn.session_hold: issues the held session of row `held` and stores its token. A failed issue leaves nothing held:
/// the row turns `revoking`, and a session the node may have issued goes with it. Rollback start and steps are
/// recorded in `operation_steps` so a Gateway restart mid-rollback continues revoking and never re-issues a session.
pub async fn hold(state: AppState, operation: Uuid, held: i64) -> JobResult {
    if let Some(rollback) = load_step(STEP_ROLLBACK_START).await? {
        return finish_hold_rollback(&state, held, &rollback).await;
    }
    let row = cdb::get_held(held)
        .await
        .map_err(db_err)?
        .ok_or("the held session was removed")?;
    match issue(&state, operation, &row).await {
        Ok(out) => Ok(out),
        Err(e) => {
            let rollback = json!({
                "error": e,
                "instance_id": row.instance_id,
                "consumer": row.consumer,
            });
            record_step(STEP_ROLLBACK_START, &rollback).await?;
            finish_hold_rollback(&state, held, &rollback).await
        }
    }
}

async fn finish_hold_rollback(state: &AppState, held: i64, rollback: &Value) -> JobResult {
    let error = rollback["error"]
        .as_str()
        .unwrap_or("conn.session_hold failed")
        .to_owned();
    let instance_id = rollback["instance_id"]
        .as_i64()
        .ok_or("conn.session_hold: recorded rollback has no instance_id")?;
    let consumer = rollback["consumer"]
        .as_str()
        .ok_or("conn.session_hold: recorded rollback has no consumer")?;
    if load_step(STEP_ROLLBACK_MARK).await?.is_none() {
        cdb::mark_held_revoking(held, Utc::now())
            .await
            .map_err(db_err)?;
        record_step(STEP_ROLLBACK_MARK, &json!({})).await?;
    }
    if load_step(STEP_ROLLBACK_REVOKE).await?.is_none() {
        if let Err(r) = revoke_instance_step(state, instance_id, consumer, "after-failure").await {
            tracing::warn!(held, error = %r, "conn: revoking a failed hold failed; the next hold retries");
        }
        record_step(STEP_ROLLBACK_REVOKE, &json!({})).await?;
    }
    Err(error)
}

async fn issue(state: &AppState, operation: Uuid, row: &cdb::Held) -> JobResult {
    let instance = idb::get(row.instance_id)
        .await
        .map_err(db_err)?
        .ok_or_else(|| format!("instance {} was removed", row.instance_id))?;
    // What an earlier hold of this consumer left to revoke goes first, so the server holds one session per hold.
    if load_step(STEP_BEFORE_ISSUE).await?.is_none() {
        revoke_instance_step(state, row.instance_id, &row.consumer, "before-issue").await?;
        record_step(STEP_BEFORE_ISSUE, &json!({})).await?;
    }
    let key = seal_key(&super::secret(operation).await?)?;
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
        .ok_or("conn.session_failed: the node answered no session")?;
    let sealed = out["sealed"]
        .as_str()
        .ok_or("conn.session_failed: the node answered no sealed token")?;
    let plain = Zeroizing::new(
        key.open_sealed(sealed)
            .map_err(|e| format!("conn.session_failed: {e}"))?,
    );
    let token: Zeroizing<String> = Zeroizing::new(
        serde_json::from_slice::<Value>(&plain)
            .ok()
            .and_then(|v| v["token"].as_str().map(str::to_owned))
            .ok_or("conn.session_failed: the sealed answer holds no token")?,
    );
    if !cdb::set_held(row.id, session_id, &token, Utc::now())
        .await
        .map_err(db_err)?
    {
        // The consumer's access ended while the server issued it.
        return Err(format!(
            "node_access.required: {} lost access to {} while the session was issued",
            row.consumer, instance.node
        ));
    }
    Ok(json!({"instance_id": row.instance_id, "consumer": row.consumer, "session_id": session_id}))
}

/// Revokes, on the Instance's server, every session of `consumer` that is `revoking`, and forgets them.
/// Uses an order step keyed by `instance_id` so a resumed fan-out never answers one Instance from another's journal.
pub async fn revoke_instance(state: &AppState, instance_id: i64, consumer: &str) -> JobResult {
    revoke_instance_step(
        state,
        instance_id,
        consumer,
        &format!("instance-{instance_id}"),
    )
    .await
}

async fn revoke_instance_step(
    state: &AppState,
    instance_id: i64,
    consumer: &str,
    step: &str,
) -> JobResult {
    let rows = cdb::revoking(instance_id, consumer).await.map_err(db_err)?;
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
    let mut results = Vec::with_capacity(instances.len());
    for id in instances {
        results.push(revoke_instance(&state, id, &consumer).await?);
    }
    Ok(json!({"consumer": consumer, "serving": serving, "instances": results}))
}

/// In the access removal's transaction: the consumer's sessions on the serving node's Instances turn `revoking` and lose
/// their token, so `conn:environment:session` never hands them out again.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "node:access:remove calls it; the nodes workstream lands that route"
    )
)]
pub async fn access_removed(consumer: &str, serving: &str) -> db::Result<()> {
    cdb::mark_revoking(consumer, serving, Utc::now()).await
}

/// After the access removal: revokes the sessions [`access_removed`] marked, as a `conn.pairing_revoke` Operation, and
/// waits for it. Nothing to revoke starts no Operation. Answers the Operation's error when it failed; running it again
/// revokes what is left.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "node:access:remove calls it; the nodes workstream lands that route"
    )
)]
pub async fn revoke_access(state: &AppState, consumer: &str, serving: &str) -> Result<(), String> {
    if cdb::revoking_instances(consumer, serving)
        .await
        .map_err(db_err)?
        .is_empty()
    {
        return Ok(());
    }
    let (c, s) = (consumer.to_owned(), serving.to_owned());
    let op = super::start(
        state,
        serving,
        REVOKE,
        json!({"consumer": consumer, "serving": serving}),
        move |st| pairing_revoke(st, c, s),
    )
    .await
    .map_err(db_err)?;
    let wait = super::action_timeout(action::CONN_SESSION_REVOKE) + Duration::from_secs(30);
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        let now = db::get_operation(op.id).await.map_err(db_err)?;
        match now.as_ref().map(|o| o.status) {
            Some(db::Status::Succeeded) => return Ok(()),
            Some(db::Status::Running) if tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Some(db::Status::Running) => {
                return Err(format!(
                    "operation {} did not finish within {}s",
                    op.id,
                    wait.as_secs()
                ));
            }
            _ => {
                return Err(now
                    .and_then(|o| o.error)
                    .unwrap_or_else(|| format!("operation {} failed", op.id)));
            }
        }
    }
}
