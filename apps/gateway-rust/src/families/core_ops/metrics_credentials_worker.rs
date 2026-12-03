//! Settles the admitted rotation under its persisted Metrics role and credential fence.

use laravel::db::AnyTransaction;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::net::{IpAddr, SocketAddr};
use tokio::sync::Mutex;

use super::metrics_credentials_reset::{GatewayGrafana, Rotation, rotate};

pub(super) const ACTIVE_KEY: &str = "metrics.grafana.admin_password";
pub(super) const PENDING_KEY: &str = "metrics.grafana.pending_admin_password";
const PLAN: &str = "metrics.credentials_reset";
static ROTATION: Mutex<()> = Mutex::const_new(());

pub(super) fn for_kind(kind: &str) -> bool {
    kind == PLAN
}

pub(super) async fn protected_setting(
    tx: &mut AnyTransaction<'_>,
    node: i64,
    key: &str,
) -> laravel::Result<Option<(String, String)>> {
    let value = tx.query("select value from settings where scope_type = 'node' and scope_id = ? and key = ? and is_secret = 1 and value is not null")
        .bind(node).bind(key).scalar::<String>().await?;
    Ok(value.and_then(|encrypted| {
        let plaintext = laravel::crypt::decrypt_string(&encrypted).ok()?;
        (!plaintext.is_empty() && plaintext.len() <= 1024 && !plaintext.contains('\0'))
            .then_some((encrypted, plaintext))
    }))
}

async fn promote(
    tx: &mut AnyTransaction<'_>,
    node: i64,
    old: &str,
    new: &str,
) -> laravel::Result<()> {
    let removed = tx.query("delete from settings where scope_type = 'node' and scope_id = ? and key = ? and is_secret = 1 and value = ?")
        .bind(node).bind(PENDING_KEY).bind(new).statement().await?;
    let changed = tx.query("update settings set value = ?, updated_at = datetime('now') where scope_type = 'node' and scope_id = ? and key = ? and is_secret = 1 and value = ?")
        .bind(new).bind(node).bind(ACTIVE_KEY).bind(old).statement().await?;
    if removed.rows_affected() != 1 || changed.rows_affected() != 1 {
        return Err(crate::engine::fail("metrics.credential_generation_changed"));
    }
    Ok(())
}

#[derive(laravel::db::FromRow)]
struct Claim {
    node_id: i64,
    input: String,
    state: String,
    status: String,
    sequence: i64,
    cancelled: i64,
    lock_key: Option<String>,
}

pub(super) async fn advance(id: i64, deadline_event: bool) -> laravel::Result<()> {
    let invalid = || crate::engine::fail("metrics.credential_binding_invalid");
    let _rotation = ROTATION.lock().await;
    let db = crate::activity_http::gateway_db()?;
    let load = "select node_id, input, state, status, sequence, (cancel_requested_at is not null) as cancelled, lock_key
        from operations where id = ? and kind = 'metrics.credentials_reset' and operation_version = 1
        and target_type = 'metrics' and target_id = node_id and parent_operation_id is null";
    let writer = crate::engine::WRITER.lock().await;
    let mut tx = db.begin().await?;
    crate::engine::claim(&mut tx, id).await?;
    let mut claim = tx
        .query(load)
        .bind(id)
        .select_one_as::<Claim>()
        .await?
        .ok_or_else(invalid)?;
    let input: Value = serde_json::from_str(&claim.input).map_err(|_| invalid())?;
    let mut state: Value = serde_json::from_str(&claim.state).map_err(|_| invalid())?;
    let deadline = state["engine"]["deadline_ms"]
        .as_i64()
        .filter(|ms| *ms > 0)
        .ok_or_else(invalid)?;
    if state["engine"]["owner"] != "rust"
        || state["engine"]["local_plan"] != PLAN
        || state["swamp_run_id"] != format!("engine-{id}")
    {
        return Err(invalid());
    }
    if matches!(
        claim.status.as_str(),
        "succeeded" | "failed" | "cancelled" | "interrupted"
    ) {
        return Ok(());
    }
    if !matches!(claim.status.as_str(), "queued" | "running")
        || state["engine"]["start_pending"] != true
        || claim.lock_key.as_deref() != Some("metrics:role")
    {
        return Err(invalid());
    }
    let now = crate::engine::now_ms();
    if deadline_event && now < deadline && claim.cancelled == 0 {
        return Ok(());
    }
    let fingerprint = input["pending_fingerprint"].as_str().ok_or_else(invalid)?;
    let source: IpAddr = state["engine"]["source"]
        .as_str()
        .and_then(|value| value.parse().ok())
        .ok_or_else(invalid)?;
    let target: IpAddr = input["address"]
        .as_str()
        .and_then(|value| value.parse().ok())
        .ok_or_else(invalid)?;
    let node = claim.node_id;
    let active = protected_setting(&mut tx, node, ACTIVE_KEY).await?;
    let pending = protected_setting(&mut tx, node, PENDING_KEY).await?;
    let eligible = claim.cancelled == 0 && now < deadline;
    if eligible && claim.status == "queued" {
        state["engine"]["started_ms"] = json!(now);
        claim.state = state.to_string();
        tx.query("update operations set status = 'running', sequence = sequence + 1,
                  state = ?, started_at = datetime(? / 1000, 'unixepoch'), updated_at = datetime(? / 1000, 'unixepoch')
                  where id = ?")
            .bind(&claim.state).bind(now).bind(now).bind(id).statement().await?;
        claim.status = "running".into();
        crate::firewall_notices::operation(&mut tx, id, false, true).await?;
    }
    tx.commit().await?;
    drop(writer);

    let mut verified = false;
    if eligible
        && let (Some((_, active)), Some((_, pending))) = (&active, &pending)
        && hex::encode(Sha256::digest(pending.as_bytes())) == fingerprint
    {
        let mut grafana = GatewayGrafana {
            source,
            target: SocketAddr::new(target, 3000),
            active,
            pending,
        };
        verified = rotate(&mut grafana).await == Rotation::Verified;
    }

    let _writer = crate::engine::WRITER.lock().await;
    let mut tx = db.begin().await?;
    crate::engine::claim(&mut tx, id).await?;
    let current = tx
        .query(load)
        .bind(id)
        .select_one_as::<Claim>()
        .await?
        .ok_or_else(invalid)?;
    if current.status != claim.status
        || current.lock_key != claim.lock_key
        || current.input != claim.input
        || current.state != claim.state
    {
        return Err(invalid());
    }
    let finished = crate::engine::now_ms();
    let (status, error, result) = if verified {
        let (old, _) = active.ok_or_else(invalid)?;
        let (new, _) = pending.ok_or_else(invalid)?;
        promote(&mut tx, node, &old, &new).await?;
        ("succeeded", None, Some(json!({"reset": true})))
    } else if current.cancelled != 0 {
        ("cancelled", None, None)
    } else {
        let code = if finished >= deadline {
            "operation.timed_out"
        } else {
            "operation.native_failed"
        };
        ("failed", Some(code), Some(json!({"error_code": code})))
    };
    state["engine"]["start_pending"] = json!(false);
    state["engine"]["finished_ms"] = json!(finished);
    let updated = tx
        .query(
            "update operations set status = ?, error_code = ?, result = ?, state = ?,
        finished_at = datetime(? / 1000, 'unixepoch'),
        lock_key = null, sequence = sequence + 1, updated_at = datetime(? / 1000, 'unixepoch')
        where id = ? and sequence = ? and status = ? and lock_key = 'metrics:role'",
        )
        .bind(status)
        .bind(error)
        .bind(result.map(|value| value.to_string()))
        .bind(state.to_string())
        .bind(finished)
        .bind(finished)
        .bind(id)
        .bind(current.sequence)
        .bind(&current.status)
        .statement()
        .await?;
    if updated.rows_affected() != 1 {
        return Err(invalid());
    }
    crate::firewall_notices::operation(&mut tx, id, false, true).await?;
    tx.commit().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn promotion_requires_both_protected_generations_in_the_same_transaction() {
        use laravel::crypt::{self, Cipher, Encrypter};

        let file = tempfile::NamedTempFile::new().unwrap();
        let database = format!("sqlite://{}", file.path().display());
        let app = laravel::Application::configure()
            .replace_env(laravel::config::Env::default())
            .with_config(move |config, _| {
                config.app.key = Some(Encrypter::generate_key(Cipher::Aes256Cbc));
                config.database.add_connection(
                    "gateway",
                    laravel::config::database::ConnectionConfig::new(database),
                );
            })
            .create();
        app.scope(async || {
            let db = crate::activity_http::gateway_db().unwrap();
            db.query("create table settings (scope_type text, scope_id integer, key text, value text, is_secret integer, updated_at text)")
                .statement().await.unwrap();
            let old = crypt::encrypt_string("fixture-current").unwrap();
            let new = crypt::encrypt_string("fixture-pending").unwrap();
            for (key, value, secret) in [(ACTIVE_KEY, &old, 1_i64), (PENDING_KEY, &new, 1), ("other", &new, 0)] {
                db.query("insert into settings values ('node', 4, ?, ?, ?, null)")
                    .bind(key).bind(value).bind(secret).statement().await.unwrap();
            }
            let mut tx = db.begin().await.unwrap();
            assert!(protected_setting(&mut tx, 4, "other").await.unwrap().is_none());
            assert!(promote(&mut tx, 4, "stale-ciphertext", &new).await.is_err());
            tx.rollback().await.unwrap();

            let mut tx = db.begin().await.unwrap();
            assert_eq!(protected_setting(&mut tx, 4, ACTIVE_KEY).await.unwrap().unwrap().1, "fixture-current");
            assert_eq!(protected_setting(&mut tx, 4, PENDING_KEY).await.unwrap().unwrap().1, "fixture-pending");
            promote(&mut tx, 4, &old, &new).await.unwrap();
            tx.commit().await.unwrap();

            let mut tx = db.begin().await.unwrap();
            assert_eq!(protected_setting(&mut tx, 4, ACTIVE_KEY).await.unwrap().unwrap().1, "fixture-pending");
            assert!(protected_setting(&mut tx, 4, PENDING_KEY).await.unwrap().is_none());
        }).await;
    }
}
