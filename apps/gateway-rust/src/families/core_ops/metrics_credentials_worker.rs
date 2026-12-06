//! Rotates the Grafana administrator password through the Metrics Node's executor, under the persisted Metrics role and
//! credential fence. One step, `rotate`, sends `grafana.admin_password.rotate` with both password generations sealed to the
//! Node's recorded recipient key (`nodes.executor_database_recipient`). The pending generation is promoted only after the
//! executor observed it log in as the administrator. Any other end keeps the pending generation for the next reset.

use laravel::db::AnyTransaction;
use orbit_executor_core::{action::Action, order::MAX_EXPIRY_AHEAD_MS, seal};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;

use crate::engine::{self, StepRow, receipt_bound};

pub(super) const ACTIVE_KEY: &str = "metrics.grafana.admin_password";
pub(super) const PENDING_KEY: &str = "metrics.grafana.pending_admin_password";
pub(super) const KIND: &str = "metrics.credentials_reset";
pub(super) const FENCE: &str = "metrics:role";
pub(super) const STEP: &str = "rotate";
pub(super) const ACTION: Action = Action::GrafanaAdminPasswordRotate;
/// Grafana serves its API on the Metrics Node's WireGuard address on this port, as the Metrics container plan sets it.
const GRAFANA_PORT: u16 = 3000;
/// The administrator the Metrics container plan creates (`GF_SECURITY_ADMIN_USER`).
const GRAFANA_USER: &str = "admin";
const STEP_BUDGET_MS: i64 = 60_000;
const RESEND_MS: i64 = 20_000;
static ROTATION: Mutex<()> = Mutex::const_new(());

pub(super) fn for_kind(kind: &str) -> bool {
    kind == KIND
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

/// The Node's recorded executor recipient key, when it is a usable X25519 public key. A converge reports it and the Gateway
/// records it on the Node (docs/reference/executor.md#the-database-recipient-key).
pub(super) async fn recipient(
    tx: &mut AnyTransaction<'_>,
    node: i64,
) -> laravel::Result<Option<String>> {
    Ok(tx
        .query("select executor_database_recipient from nodes where id = ?")
        .bind(node)
        .scalar::<Option<String>>()
        .await?
        .flatten()
        .filter(|key| seal::contributory(key)))
}

/// Records the single `rotate` step of an admitted reset.
pub(super) async fn admit_step(
    tx: &mut AnyTransaction<'_>,
    id: i64,
    node: i64,
) -> laravel::Result<()> {
    tx.query(
        r#"insert into operation_engine_steps (operation_id, name, node_id, action, target, "after", status, sends, budget_ms,
            resend_ms, optional, on_failure, success, created_at, updated_at)
         values (?, ?, ?, ?, ?, '[]', 'pending', 0, ?, ?, 0, 0, 'output', ?, ?)"#,
    )
    .bind(id)
    .bind(STEP)
    .bind(node)
    .bind(ACTION.name())
    .bind(node.to_string())
    .bind(STEP_BUDGET_MS)
    .bind(RESEND_MS)
    .bind(engine::now())
    .bind(engine::now())
    .statement()
    .await?;
    Ok(())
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
        return Err(engine::fail("metrics.credential_generation_changed"));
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

fn invalid() -> laravel::Error {
    engine::fail("metrics.credential_binding_invalid")
}

const LOAD: &str = "select node_id, input, state, status, sequence, (cancel_requested_at is not null) as cancelled, lock_key
    from operations where id = ? and kind = 'metrics.credentials_reset' and operation_version = 1
    and target_type = 'metrics' and target_id = node_id and parent_operation_id is null";

/// The admitted binding: its claim, parsed state and input, and deadline. `None` once the Operation has ended.
struct Bound {
    claim: Claim,
    state: Value,
    input: Value,
    deadline: i64,
    step: StepRow,
}

async fn bound(tx: &mut AnyTransaction<'_>, id: i64) -> laravel::Result<Option<Bound>> {
    let claim = tx
        .query(LOAD)
        .bind(id)
        .select_one_as::<Claim>()
        .await?
        .ok_or_else(invalid)?;
    if engine::TERMINAL.contains(&claim.status.as_str()) {
        return Ok(None);
    }
    let state: Value = serde_json::from_str(&claim.state).map_err(|_| invalid())?;
    let input: Value = serde_json::from_str(&claim.input).map_err(|_| invalid())?;
    let deadline = state["engine"]["deadline_ms"]
        .as_i64()
        .filter(|ms| *ms > 0)
        .ok_or_else(invalid)?;
    if state["engine"]["owner"] != "rust"
        || state["engine"]["local_plan"] != KIND
        || state["swamp_run_id"] != format!("engine-{id}")
        || !matches!(claim.status.as_str(), "queued" | "running")
        || claim.lock_key.as_deref() != Some(FENCE)
        || input["pending_fingerprint"].as_str().is_none()
        || input["address"]
            .as_str()
            .and_then(|value| value.parse::<std::net::IpAddr>().ok())
            .is_none()
    {
        return Err(invalid());
    }
    let step = engine::steps(tx, id)
        .await?
        .into_iter()
        .find(|step| {
            step.name == STEP
                && step.action == ACTION.name()
                && step.node_id == claim.node_id
                && step.target == claim.node_id.to_string()
        })
        .ok_or_else(invalid)?;
    Ok(Some(Bound {
        claim,
        state,
        input,
        deadline,
        step,
    }))
}

/// The executor's answer: whether the pending password logged in as the administrator.
fn verified(output: &str) -> Option<bool> {
    let value: Value = serde_json::from_str(output).ok()?;
    let object = value.as_object()?;
    (object.len() == 1).then(|| object.get("verified")?.as_bool())?
}

enum Next {
    Wait,
    Send,
    Settle {
        status: &'static str,
        code: Option<&'static str>,
    },
}

fn next(bound: &Bound, now: i64) -> Next {
    let step = &bound.step;
    match step.status.as_str() {
        "done" => {
            return if step.output.as_deref().and_then(verified) == Some(true) {
                Next::Settle {
                    status: "succeeded",
                    code: None,
                }
            } else {
                Next::Settle {
                    status: "failed",
                    code: Some("operation.native_failed"),
                }
            };
        }
        "failed" => {
            return Next::Settle {
                status: "failed",
                code: Some("operation.native_failed"),
            };
        }
        _ => {}
    }
    // A sent order may already have changed the password. Ending here keeps the pending generation, and the next reset
    // checks it first, so cancellation and the deadline stay safe after a send.
    if bound.claim.cancelled != 0 {
        return Next::Settle {
            status: "cancelled",
            code: None,
        };
    }
    if now >= bound.deadline {
        return Next::Settle {
            status: "failed",
            code: Some("operation.timed_out"),
        };
    }
    let replayable = receipt_bound::within_replay_window(
        step.first_order_expires_ms,
        now.saturating_add(MAX_EXPIRY_AHEAD_MS as i64),
    );
    if step.status == "pending" || (replayable && step.resend_at_ms.is_some_and(|at| now >= at)) {
        Next::Send
    } else {
        Next::Wait
    }
}

/// What one send needs outside the writer: the signed order's input and its sealed secret.
struct Send {
    node: i64,
    step: StepRow,
    input: Value,
    recipient: String,
    secret: Value,
}

pub(super) async fn advance(id: i64, _deadline_event: bool) -> laravel::Result<()> {
    let _rotation = ROTATION.lock().await;
    loop {
        let Some(send) = step_forward(id).await? else {
            return Ok(());
        };
        let Send {
            node,
            step,
            input,
            recipient,
            secret,
        } = send;
        let signed = engine::sign_order_with(
            id,
            STEP,
            node,
            ACTION.name(),
            &node.to_string(),
            input,
            |payload| {
                let envelope = json!({"binding":{
                    "action":payload.action, "operation":payload.operation.as_str(),
                    "node":payload.node.as_str(), "nonce":payload.nonce.to_string(), "input":payload.input,
                },"secret":secret});
                payload.input["sealed"] = json!(
                    seal::seal(&recipient, envelope.to_string().as_bytes())
                        .map_err(|_| engine::fail("metrics.credentials_unsealable"))?
                );
                Ok(())
            },
        );
        // An order that could not be signed fails its step before any publication; settle it on the next pass.
        if !receipt_bound::publish_signed_step(id, &step, signed, FENCE, i64::MAX).await? {
            return Ok(());
        }
    }
}

/// One transition under the writer: settle, wait, or record a send and return what to publish.
async fn step_forward(id: i64) -> laravel::Result<Option<Send>> {
    let _writer = engine::WRITER.lock().await;
    let mut tx = crate::activity_http::gateway_db()?.begin().await?;
    engine::claim(&mut tx, id).await?;
    let Some(mut bound) = bound(&mut tx, id).await? else {
        return Ok(None);
    };
    let now = engine::now_ms();
    match next(&bound, now) {
        Next::Wait => Ok(None),
        Next::Settle { status, code } => {
            settle(&mut tx, id, &mut bound, status, code, now).await?;
            tx.commit().await?;
            Ok(None)
        }
        Next::Send => {
            let node = bound.claim.node_id;
            let fingerprint = bound.input["pending_fingerprint"]
                .as_str()
                .ok_or_else(invalid)?
                .to_owned();
            let recipient = recipient(&mut tx, node).await?;
            let active = protected_setting(&mut tx, node, ACTIVE_KEY).await?;
            let pending = protected_setting(&mut tx, node, PENDING_KEY).await?;
            let ready = match (&recipient, &active, &pending) {
                (Some(_), Some((_, active)), Some((_, pending))) => {
                    active != pending
                        && hex::encode(Sha256::digest(pending.as_bytes())) == fingerprint
                }
                _ => false,
            };
            if !ready {
                settle(
                    &mut tx,
                    id,
                    &mut bound,
                    "failed",
                    Some("operation.native_failed"),
                    now,
                )
                .await?;
                tx.commit().await?;
                return Ok(None);
            }
            let sends = bound.step.sends + 1;
            let resend = now.saturating_add(bound.step.resend_ms);
            tx.query(
                "update operation_engine_steps set status='sent', sends=?, resend_at_ms=?,
                  first_sent_ms=coalesce(first_sent_ms,?), updated_at=? where id=?",
            )
            .bind(sends)
            .bind(resend)
            .bind(now)
            .bind(engine::now())
            .bind(bound.step.id)
            .statement()
            .await?;
            if bound.claim.status == "queued" {
                bound.state["engine"]["started_ms"] = json!(now);
                bound.state["engine"]["start_pending"] = json!(false);
                tx.query("update operations set status = 'running', sequence = sequence + 1, current_step = ?,
                          state = ?, started_at = datetime(? / 1000, 'unixepoch'), updated_at = datetime(? / 1000, 'unixepoch')
                          where id = ?")
                    .bind(STEP).bind(bound.state.to_string()).bind(now).bind(now).bind(id).statement().await?;
                crate::firewall_notices::operation(&mut tx, id, false, true).await?;
            }
            tx.commit().await?;
            let address = bound.input["address"].as_str().ok_or_else(invalid)?;
            let mut step = bound.step;
            step.status = "sent".into();
            step.sends = sends;
            step.resend_at_ms = Some(resend);
            let (Some(recipient), Some((_, active)), Some((_, pending))) =
                (recipient, active, pending)
            else {
                return Err(invalid());
            };
            Ok(Some(Send {
                node,
                step,
                input: json!({"address":address, "port":GRAFANA_PORT, "user":GRAFANA_USER, "pending_sha256":fingerprint}),
                recipient,
                secret: json!({"active":active, "pending":pending}),
            }))
        }
    }
}

/// Ends the Operation. A success promotes the pending generation in the same transaction; any other end keeps it.
async fn settle(
    tx: &mut AnyTransaction<'_>,
    id: i64,
    bound: &mut Bound,
    status: &'static str,
    code: Option<&'static str>,
    now: i64,
) -> laravel::Result<()> {
    let node = bound.claim.node_id;
    if status == "succeeded" {
        let (old, _) = protected_setting(tx, node, ACTIVE_KEY)
            .await?
            .ok_or_else(invalid)?;
        let (new, _) = protected_setting(tx, node, PENDING_KEY)
            .await?
            .ok_or_else(invalid)?;
        promote(tx, node, &old, &new).await?;
    }
    if !matches!(bound.step.status.as_str(), "done" | "failed") {
        tx.query(
            "update operation_engine_steps set status = ?, done_ms = ?, error_code = ?, resend_at_ms = null, updated_at = ?
             where id = ?",
        )
        .bind(if status == "cancelled" { "skipped" } else { "failed" })
        .bind(now)
        .bind(code)
        .bind(engine::now())
        .bind(bound.step.id)
        .statement()
        .await?;
    }
    bound.state["engine"]["start_pending"] = json!(false);
    bound.state["engine"]["finished_ms"] = json!(now);
    let result = match (status, code) {
        ("succeeded", _) => Some(json!({"reset": true})),
        (_, Some(code)) => Some(json!({"error_code": code})),
        _ => None,
    };
    let failed_step = (status == "failed").then_some(STEP);
    let updated = tx
        .query(
            "update operations set status = ?, error_code = ?, result = ?, state = ?, current_step = null, failed_step = ?,
        finished_at = datetime(? / 1000, 'unixepoch'),
        lock_key = null, sequence = sequence + 1, updated_at = datetime(? / 1000, 'unixepoch')
        where id = ? and sequence = ? and status = ? and lock_key = ?",
        )
        .bind(status)
        .bind(code)
        .bind(result.map(|value| value.to_string()))
        .bind(bound.state.to_string())
        .bind(failed_step)
        .bind(now)
        .bind(now)
        .bind(id)
        .bind(bound.claim.sequence)
        .bind(&bound.claim.status)
        .bind(FENCE)
        .statement()
        .await?;
    if updated.rows_affected() != 1 {
        return Err(invalid());
    }
    crate::firewall_notices::operation(tx, id, false, true).await
}

/// A receipt for the `rotate` step: record it, then settle.
pub(super) async fn on_receipt(node: i64, line: Value) -> laravel::Result<()> {
    let Some((id, name)) = engine::receipt_step(&line)? else {
        return Ok(());
    };
    if name != STEP {
        return Ok(());
    }
    {
        let _writer = engine::WRITER.lock().await;
        let mut tx = crate::activity_http::gateway_db()?.begin().await?;
        engine::claim(&mut tx, id).await?;
        let Some(bound) = bound(&mut tx, id).await? else {
            return Ok(());
        };
        if bound.step.node_id != node || bound.step.status != "sent" {
            return Ok(());
        }
        let identity = format!("{id}:{STEP}");
        if let Some(receipt) =
            receipt_bound::result(&bound.step, &line, &identity, "output", |stdout| {
                verified(stdout).is_some()
            })
        {
            receipt_bound::record(&mut tx, &bound.step, receipt).await?;
        }
        tx.commit().await?;
    }
    advance(id, false).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_exact_verified_answer_counts() {
        assert_eq!(verified(r#"{"verified":true}"#), Some(true));
        assert_eq!(verified(r#"{"verified":false}"#), Some(false));
        assert_eq!(verified(r#"{"verified":"true"}"#), None);
        assert_eq!(verified(r#"{"verified":true,"password":"x"}"#), None);
        assert_eq!(verified("not json"), None);
    }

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

    #[tokio::test]
    async fn the_recipient_comes_from_the_node_record_and_must_be_usable() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let database = format!("sqlite://{}", file.path().display());
        let app = laravel::Application::configure()
            .replace_env(laravel::config::Env::default())
            .with_config(move |config, _| {
                config.database.add_connection(
                    "gateway",
                    laravel::config::database::ConnectionConfig::new(database),
                );
            })
            .create();
        app.scope(async || {
            use base64::Engine as _;
            let db = crate::activity_http::gateway_db().unwrap();
            db.query(
                "create table nodes (id integer primary key, executor_database_recipient text)",
            )
            .statement()
            .await
            .unwrap();
            let usable = base64::engine::general_purpose::STANDARD.encode([7_u8; 32]);
            let zero = base64::engine::general_purpose::STANDARD.encode([0_u8; 32]);
            for (id, key) in [
                (1_i64, Some(usable.as_str())),
                (2, Some(zero.as_str())),
                (3, None),
            ] {
                db.query("insert into nodes values (?, ?)")
                    .bind(id)
                    .bind(key)
                    .statement()
                    .await
                    .unwrap();
            }
            let mut tx = db.begin().await.unwrap();
            assert_eq!(
                recipient(&mut tx, 1).await.unwrap().as_deref(),
                Some(usable.as_str())
            );
            assert!(recipient(&mut tx, 2).await.unwrap().is_none());
            assert!(recipient(&mut tx, 3).await.unwrap().is_none());
            assert!(recipient(&mut tx, 4).await.unwrap().is_none());
        })
        .await;
    }
}
