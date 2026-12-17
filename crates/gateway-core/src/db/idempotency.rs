//! Stored `Idempotency-Key` receipts: `(caller, scope, key)` -> Operation id and request fingerprint.
//!
//! Ported from Orbit's `operations.idempotency_key`, `idempotency_fingerprint`, and
//! `idempotency_secret_verifier` (ADR 0229). Keyed Operations are never pruned, so stored keys never
//! expire and survive Gateway restarts.
//!
//! A keyed request stores its receipt in the transaction that records its Operation
//! ([`admitting`]). A Gateway that stops after it admitted the Operation therefore still has the
//! key, and a receipt that cannot be stored admits no Operation: a retry never starts a second one.

use std::sync::Mutex;

use chrono::{DateTime, Utc};
use laravel::db::Row;
use serde_json::Value;
use uuid::Uuid;

use super::{Encrypted, Operation, Result, encrypt, sql, time, ts};

/// Whether `key` is a valid Orbit `Idempotency-Key` (1 to 128 ASCII chars from `A-Za-z0-9._:-`).
#[must_use]
pub fn is_valid_key(key: &str) -> bool {
    (1..=128).contains(&key.len())
        && key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._:-".contains(&byte))
}

/// A pending receipt for a synchronous Cluster command.
#[derive(Clone)]
pub struct ClusterKey {
    pub caller: String,
    pub scope: &'static str,
    pub key: String,
    pub fingerprint: String,
}

impl ClusterKey {
    pub async fn find(&self) -> Result<Option<(String, Value)>> {
        sql("SELECT fingerprint, response FROM cluster_idempotency_keys
             WHERE caller = ?1 AND scope = ?2 AND key = ?3")?
        .bind(&self.caller)
        .bind(self.scope)
        .bind(&self.key)
        .select_one()
        .await?
        .map(|r| Ok((r.try_get(0)?, super::json(&r, 1)?)))
        .transpose()
    }

    /// Called within the transaction that produced the response.
    pub async fn save(&self, response: &Value) -> Result<()> {
        sql(
            "INSERT INTO cluster_idempotency_keys (caller, scope, key, fingerprint, response)
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )?
        .bind(&self.caller)
        .bind(self.scope)
        .bind(&self.key)
        .bind(&self.fingerprint)
        .bind(response.to_string())
        .statement()
        .await?;
        Ok(())
    }
}

/// One recorded `Idempotency-Key` receipt for an admitted Operation.
#[derive(Clone)]
pub struct Record {
    pub caller: String,
    pub scope: String,
    pub key: String,
    pub fingerprint: String,
    /// Encrypted full-body fingerprint for endpoints that accept secret fields; never exposed.
    pub secret_verifier: Option<Encrypted<String>>,
    pub operation_id: Uuid,
    pub created_at: DateTime<Utc>,
}

impl std::fmt::Debug for Record {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Record")
            .field("caller", &self.caller)
            .field("scope", &self.scope)
            .field("key", &self.key)
            .field("fingerprint", &self.fingerprint)
            .field("has_secret_verifier", &self.secret_verifier.is_some())
            .field("operation_id", &self.operation_id)
            .field("created_at", &self.created_at)
            .finish()
    }
}

/// Parameters for inserting a new idempotency receipt.
#[derive(Debug, Clone, Copy)]
pub struct NewRecord<'a> {
    pub caller: &'a str,
    pub scope: &'a str,
    pub key: &'a str,
    pub fingerprint: &'a str,
    pub secret_verifier: Option<&'a str>,
    pub operation_id: Uuid,
}

fn row(r: &Row) -> Result<Record> {
    let op_id: String = r.try_get(5)?;
    let operation_id = op_id
        .parse()
        .map_err(|e| laravel::Error::msg(format!("stored operation id {op_id:?}: {e}")))?;
    Ok(Record {
        caller: r.try_get(0)?,
        scope: r.try_get(1)?,
        key: r.try_get(2)?,
        fingerprint: r.try_get(3)?,
        secret_verifier: r.try_get::<Option<Encrypted<String>>>(4)?,
        operation_id,
        created_at: time(r, 6)?,
    })
}

/// Looks up a stored receipt for `(caller, scope, key)`.
pub async fn find(caller: &str, scope: &str, key: &str) -> Result<Option<Record>> {
    sql(
        "SELECT caller, scope, key, fingerprint, secret_verifier, operation_id, created_at
         FROM operation_idempotency_keys
         WHERE caller = ?1 AND scope = ?2 AND key = ?3",
    )?
    .bind(caller)
    .bind(scope)
    .bind(key)
    .select_one()
    .await?
    .as_ref()
    .map(row)
    .transpose()
}

/// Looks up all stored receipts referencing `operation_id`.
pub async fn find_by_operation(operation_id: Uuid) -> Result<Vec<Record>> {
    sql(
        "SELECT caller, scope, key, fingerprint, secret_verifier, operation_id, created_at
         FROM operation_idempotency_keys
         WHERE operation_id = ?1
         ORDER BY rowid ASC",
    )?
    .bind(operation_id.to_string())
    .select()
    .await?
    .iter()
    .map(row)
    .collect()
}

/// Whether `caller` already used `key` for another WebSocket registry operation (`websocket.*`).
pub async fn has_other_websocket_key(
    caller: &str,
    key: &str,
    excluding_scope: &str,
) -> Result<bool> {
    let found: Option<i64> = sql("SELECT 1 FROM operation_idempotency_keys
         WHERE caller = ?1 AND key = ?2 AND scope LIKE 'websocket.%' AND scope != ?3
         LIMIT 1")?
    .bind(caller)
    .bind(key)
    .bind(excluding_scope)
    .scalar()
    .await?;
    Ok(found.is_some())
}

/// Records the receipt of a request whose answer names an Operation the request's own task did
/// not record ([`admitting`] returned another Operation, or none). Points the key at that
/// Operation, also when the request recorded another one first.
pub async fn store(new: &NewRecord<'_>, now: DateTime<Utc>) -> Result<()> {
    let verifier = match new.secret_verifier {
        Some(v) => Some(encrypt(v.to_owned()).await?),
        None => None,
    };
    sql("INSERT INTO operation_idempotency_keys
            (caller, scope, key, fingerprint, secret_verifier, operation_id, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT (caller, scope, key) DO UPDATE SET
            fingerprint = excluded.fingerprint,
            secret_verifier = excluded.secret_verifier,
            operation_id = excluded.operation_id")?
    .bind(new.caller)
    .bind(new.scope)
    .bind(new.key)
    .bind(new.fingerprint)
    .bind(&verifier)
    .bind(new.operation_id.to_string())
    .bind(ts(now))
    .update()
    .await?;
    Ok(())
}

/// A request's fingerprint, given the input of the Operation it admits. A streamed upload is known
/// only by the hash its Operation records. `None` leaves the receipt to [`store`].
pub type FingerprintOf = Box<dyn Fn(&Value) -> Option<String> + Send + Sync>;

/// The receipt of a keyed request, before the request admitted its Operation.
pub struct Pending {
    pub caller: String,
    pub scope: &'static str,
    pub key: String,
    pub fingerprint: FingerprintOf,
    pub secret_verifier: Option<Encrypted<String>>,
}

struct Admission {
    pending: Pending,
    /// The Operation that took the receipt.
    admitted: Mutex<Option<Uuid>>,
}

tokio::task_local! {
    /// The receipt of the keyed request this task serves; `None` inside [`unkeyed`].
    static ADMISSION: Option<Admission>;
}

/// Runs `work` outside the keyed request's admission: an internal Operation it records (such as the
/// `conn.pairing_revoke` an access removal starts) never takes the caller's `Idempotency-Key`.
pub async fn unkeyed<T>(work: impl Future<Output = T>) -> T {
    ADMISSION.scope(None, work).await
}

/// Runs a keyed request's handler. The first Operation the handler records takes `pending` as its
/// receipt, in one transaction ([`super::insert_operation`]). Returns that Operation's id, or
/// `None` when the handler recorded none.
pub async fn admitting<T>(pending: Pending, handler: impl Future<Output = T>) -> (T, Option<Uuid>) {
    let admission = Admission {
        pending,
        admitted: Mutex::new(None),
    };
    ADMISSION
        .scope(Some(admission), async {
            let answer = handler.await;
            let admitted =
                ADMISSION.with(|admission| admission.as_ref().and_then(Admission::admitted));
            (answer, admitted)
        })
        .await
}

impl Admission {
    fn admitted(&self) -> Option<Uuid> {
        *self.admitted.lock().expect("admitted Operation")
    }
}

/// The transaction that recorded `op` rolled back, its receipt with it: the keyed request this task serves has yet to
/// record its Operation again.
pub fn rolled_back(op: Uuid) {
    let _ = ADMISSION.try_with(|admission| {
        if let Some(admission) = admission {
            let mut admitted = admission.admitted.lock().expect("admitted Operation");
            if *admitted == Some(op) {
                *admitted = None;
            }
        }
    });
}

/// Whether this task serves a keyed request that has yet to record its Operation.
pub(super) fn awaits_operation() -> bool {
    ADMISSION
        .try_with(|admission| {
            admission
                .as_ref()
                .is_some_and(|admission| admission.admitted().is_none())
        })
        .unwrap_or(false)
}

/// Gives the current request's receipt to `op`, which the caller just inserted. An error must
/// roll that insert back: the Operation never runs without its key.
pub(super) async fn admit(op: &Operation) -> Result<()> {
    let Ok(Some(insert)) =
        ADMISSION.try_with(|admission| admission.as_ref().and_then(|admission| admission.take(op)))
    else {
        return Ok(());
    };
    let stored = async { insert?.insert().await }.await;
    if stored.is_err() {
        let _ = ADMISSION.try_with(|admission| {
            if let Some(admission) = admission {
                *admission.admitted.lock().expect("admitted Operation") = None;
            }
        });
    }
    stored.map(drop)
}

impl Admission {
    /// Marks `op` as the Operation that takes the receipt and returns the receipt's insert. `None`
    /// when another Operation took it, when `op` is not of the key's scope (an internal Operation the
    /// handler starts before or beside its own), or when the fingerprint is not known from `op`'s input.
    fn take(&self, op: &Operation) -> Option<Result<laravel::db::Query<'static>>> {
        let mut admitted = self.admitted.lock().expect("admitted Operation");
        if admitted.is_some() {
            return None;
        }
        let pending = &self.pending;
        if op.kind != pending.scope {
            return None;
        }
        let fingerprint = (pending.fingerprint)(&op.input)?;
        *admitted = Some(op.id);
        Some(
            sql("INSERT INTO operation_idempotency_keys
                    (caller, scope, key, fingerprint, secret_verifier, operation_id, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)")
            .map(|insert| {
                insert
                    .bind(&pending.caller)
                    .bind(pending.scope)
                    .bind(&pending.key)
                    .bind(fingerprint)
                    .bind(&pending.secret_verifier)
                    .bind(op.id.to_string())
                    .bind(ts(op.created_at))
            }),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn pending(scope: &'static str) -> Pending {
        Pending {
            caller: "10.0.0.1@node".into(),
            scope,
            key: "k1".into(),
            fingerprint: Box::new(|_| Some("fp".into())),
            secret_verifier: None,
        }
    }

    /// An Operation of another kind that a keyed handler records first (an internal `conn.pairing_revoke`), or one
    /// recorded [`unkeyed`], never takes the caller's key: the handler's own Operation does.
    #[laravel::test(app = crate::testing::testing)]
    async fn only_an_operation_of_the_keys_scope_takes_it() {
        crate::db::insert_node("a", "10.0.0.5", &[], Utc::now())
            .await
            .unwrap();
        let ((internal, escaped, own), admitted) = admitting(pending("node.role_remove"), async {
            let internal = crate::operations::record("a", "conn.pairing_revoke", json!({}))
                .await
                .unwrap();
            let escaped = unkeyed(crate::operations::record(
                "a",
                "node.role_remove",
                json!({"role": "x"}),
            ))
            .await
            .unwrap();
            let own = crate::operations::record("a", "node.role_remove", json!({"role": "y"}))
                .await
                .unwrap();
            (internal, escaped, own)
        })
        .await;
        assert_eq!(admitted, Some(own.id));
        let stored = find("10.0.0.1@node", "node.role_remove", "k1")
            .await
            .unwrap()
            .expect("the key is stored");
        assert_eq!(stored.operation_id, own.id);
        assert_ne!(stored.operation_id, internal.id);
        assert_ne!(stored.operation_id, escaped.id);
        assert!(
            find("10.0.0.1@node", "conn.pairing_revoke", "k1")
                .await
                .unwrap()
                .is_none()
        );
    }
}
