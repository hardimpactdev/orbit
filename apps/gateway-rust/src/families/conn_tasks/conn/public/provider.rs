use laravel::{axum::http::StatusCode, db::AnyTransaction};
use serde_json::{Value, json};

use crate::activity_http::{Answer, error};

pub(super) struct Operation<'a> {
    pub(super) kind: &'static str,
    pub(super) target_type: &'static str,
    pub(super) target_id: i64,
    pub(super) gateway: i64,
    pub(super) input: Value,
    pub(super) key: Option<&'a str>,
    pub(super) fingerprint: Option<&'a str>,
    pub(super) lock: Option<String>,
    pub(super) socket: &'a str,
    pub(super) admin_snapshot: &'a str,
}

impl Operation<'_> {
    pub(super) async fn stage(
        self,
        tx: &mut AnyTransaction<'_>,
    ) -> laravel::Result<Result<i64, Answer>> {
        let now = crate::engine::now();
        let inserted = tx.query("insert into operations (operation_version, kind, target_type, target_id, node_id,
        input, state, status, sequence, attempts, triggered_by, idempotency_key, idempotency_fingerprint, lock_key, created_at, updated_at)
        values (1, ?, ?, ?, ?, ?, '[]', 'queued', 1, 0, 'operator', ?, ?, ?, ?, ?) returning id")
        .bind(self.kind).bind(self.target_type).bind(self.target_id).bind(self.gateway).bind(self.input.to_string())
        .bind(self.key).bind(self.fingerprint).bind(self.lock).bind(&now).bind(&now)
        .insert_returning_id().await;
        let operation = match inserted {
            Ok(Some(id)) => id,
            Err(reason) if reason.to_string().contains("operations.lock_key") => {
                return Ok(Err(conflict(
                    "operation.target_busy",
                    "Another Operation owns this target.",
                )));
            }
            Err(reason) if reason.to_string().contains("operation.version_deprecated") => {
                return Ok(Err(conflict(
                    "operation.version_deprecated",
                    "This Gateway cannot admit the selected Operation version.",
                )));
            }
            Err(reason) => return Err(reason),
            Ok(None) => {
                return Err(
                    std::io::Error::other("Conn provider Operation insert returned no ID").into(),
                );
            }
        };
        // Preserve the existing Laravel ciphertext, so the public listener never opens the credential.
        let state = json!({
            "swamp_run_id": format!("engine-{operation}"),
            "engine": {"owner": "rust", "conn_socket": self.socket, "conn_admin_snapshot": self.admin_snapshot, "conn_public_admission": true},
        });
        tx.query("update operations set state = ?, sequence = 2 where id = ?")
            .bind(state.to_string())
            .bind(operation)
            .statement()
            .await?;
        tx.query("insert into conn_provider_starts (operation_id) values (?)")
            .bind(operation)
            .statement()
            .await?;
        Ok(Ok(operation))
    }
}

fn conflict(code: &'static str, detail: &'static str) -> Answer {
    error(StatusCode::CONFLICT, code, detail, json!({}))
}
