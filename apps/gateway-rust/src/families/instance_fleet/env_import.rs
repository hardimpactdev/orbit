//! Read a development checkout's environment through owner-guarded sealed ranges.
use std::time::Duration;

use orbit_nats::machine::{NodeCapabilities, Outcome};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{claim, end, gateway_db, incompatible, load};
use crate::engine::{node_report, now_ms, request_read};

const KIND: &str = "instance.env_import";
const PLAN: &str = "instance.env_import.host";
const LIMIT: u64 = 1024 * 1024;
const RANGE: u64 = 32 * 1024;

pub(super) const HANDLER: crate::families::EngineHandler = crate::families::EngineHandler {
    supports: |kind| kind == KIND,
    advance: |id, _| Box::pin(advance(id)),
    on_receipt: |_, _| Box::pin(async { Ok(()) }),
};

#[derive(laravel::db::FromRow)]
struct Checkout {
    checkout_path: String,
    user: String,
}

#[derive(Deserialize)]
struct File {
    state: String,
    #[serde(rename = "type")]
    kind: String,
    uid: u32,
    size: u64,
    sha256: String,
    content: Range,
}

#[derive(Deserialize)]
struct Range {
    offset: u64,
    length: u64,
    sealed: String,
}

impl File {
    fn matches(&self, uid: u32, offset: u64, previous: Option<&(u64, String)>) -> bool {
        self.state == "present"
            && self.kind == "file"
            && self.uid == uid
            && self.size <= LIMIT
            && offset <= self.size
            && self.sha256.len() == 64
            && self
                .sha256
                .bytes()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
            && previous.is_none_or(|(size, digest)| self.size == *size && self.sha256 == *digest)
            && self.content.offset == offset
            && self.content.length == RANGE.min(self.size - offset)
            && !self.content.sealed.is_empty()
    }
}

fn failure(code: &str) -> Value {
    json!({"status": "failed", "error_code": code})
}

async fn read(
    id: i64,
    node: i64,
    path: &str,
    user: &str,
    recipient: &str,
) -> laravel::Result<Value> {
    let report: NodeCapabilities =
        serde_json::from_value(node_report(node).await?).map_err(|_| incompatible())?;
    if !["account.read", "file.read"].iter().all(|action| {
        report.node_targets.iter().any(|name| name == action)
            && report.actions.iter().any(|name| name == action)
    }) || !report
        .features
        .iter()
        .any(|name| name == "file.read_sealed_guard")
    {
        return Ok(failure("operation.execution_forbidden"));
    }
    let Some(Outcome::Output { stdout }) =
        point(id, node, "account", "account.read", json!({"user": user})).await?
    else {
        return Ok(failure("env.import_source_missing"));
    };
    let account: Value = serde_json::from_str(&stdout).map_err(|_| incompatible())?;
    let Some(uid) = account["uid"]
        .as_u64()
        .and_then(|uid| u32::try_from(uid).ok())
        .filter(|_| account["state"] == "present" && account["user"] == user)
    else {
        return Ok(failure("operation.native_failed"));
    };
    let mut offset = 0;
    let mut identity = None;
    let mut ranges = Vec::new();
    loop {
        let receipt = point(
            id,
            node,
            &format!("read-{offset}"),
            "file.read",
            json!({
                "path": format!("{path}/.env"),
                "content": {"offset": offset, "length": RANGE},
                "seal_to": recipient,
                "guard": {"uid": uid, "max_size": LIMIT}
            }),
        )
        .await?;
        let answer: Value = match receipt {
            Some(Outcome::Output { stdout }) => {
                serde_json::from_str(&stdout).map_err(|_| incompatible())?
            }
            Some(Outcome::Failed { code, .. }) if code == "file.read_guard_unmet" => {
                return Ok(failure("env.import_source_missing"));
            }
            _ => return Ok(failure("operation.native_failed")),
        };
        if identity.is_none() && answer["state"] == "absent" {
            return Ok(failure("env.import_source_missing"));
        }
        let Ok(file) = serde_json::from_value::<File>(answer) else {
            return Ok(failure("env.import_unconfirmed"));
        };
        if !file.matches(uid, offset, identity.as_ref()) {
            return Ok(failure("env.import_unconfirmed"));
        }
        offset += file.content.length;
        ranges.push(file.content.sealed);
        if offset == file.size {
            return Ok(
                json!({"status": "succeeded", "size": file.size, "sha256": file.sha256, "read_orders": ranges.len() + 1, "sealed_ranges": ranges}),
            );
        }
        identity.get_or_insert((file.size, file.sha256));
    }
}

async fn point(
    id: i64,
    node: i64,
    name: &str,
    action: &str,
    input: Value,
) -> laravel::Result<Option<Outcome>> {
    request_read(id, node, name, action, input)
        .await?
        .map(serde_json::from_value)
        .transpose()
        .map_err(|_| incompatible())
}

async fn advance(id: i64) -> laravel::Result<()> {
    let db = gateway_db()?;
    let mut tx = db.begin().await?;
    let Some((row, input, mut state)) = load(&mut tx, id, KIND, PLAN).await? else {
        return Ok(());
    };
    if !state["engine"]["finished_ms"].is_null() {
        return Ok(());
    }
    let deadline = state["engine"]["deadline_ms"]
        .as_i64()
        .ok_or_else(incompatible)?;
    let checkout = tx.query("select i.checkout_path, n.user from instances i join nodes n on i.node_id=n.id
        where i.id=? and i.node_id=? and i.status='active' and i.provisioning_step='active'
        and i.source_is_laravel=0 and n.status='active'
        and exists (select 1 from node_roles where node_id=n.id and role='app-dev' and status='active')
        and not exists (select 1 from node_roles where node_id=n.id and role='app-prod' and status='active')
        and not exists (select 1 from instance_runtimes where instance_id=i.id)")
        .bind(row.target_id).bind(row.node_id).select_one_as::<Checkout>().await?;
    let checkout = checkout.filter(|checkout| {
        checkout.user != "root" && input["replace"] == false && input["production_control"].is_null()
            && input["direct_import"] == json!({"node_id": row.node_id, "base": checkout.checkout_path, "user": checkout.user})
    });
    let outcome = if row.cancel_requested_at.is_some() {
        Some(json!({"status": "cancelled", "error_code": null}))
    } else if now_ms() >= deadline {
        Some(failure("operation.timed_out"))
    } else if checkout.is_none() {
        Some(failure("operation.execution_forbidden"))
    } else {
        None
    };
    if let Some(outcome) = outcome {
        end(&mut tx, id, state, outcome).await?;
        tx.commit().await?;
        return Ok(());
    }
    let checkout = checkout.ok_or_else(incompatible)?;
    let recipient = state["engine"]["seal_recipient"]
        .as_str()
        .ok_or_else(incompatible)?
        .to_owned();
    claim(&mut tx, id, &row, &mut state).await?;
    tx.commit().await?;

    // Point reads are read-only and can be repeated after an interrupted HTTP delivery.
    let budget =
        u64::try_from((deadline - now_ms()).clamp(1, 7_000)).map_err(|_| incompatible())?;
    let outcome = tokio::time::timeout(
        Duration::from_millis(budget),
        read(
            id,
            row.node_id,
            &checkout.checkout_path,
            &checkout.user,
            &recipient,
        ),
    )
    .await
    .map_err(|_| incompatible())??;
    let mut tx = db.begin().await?;
    if let Some((current, _, state)) = load(&mut tx, id, KIND, PLAN).await?
        && state["engine"]["finished_ms"].is_null()
    {
        let outcome = if current.cancel_requested_at.is_some() {
            json!({"status": "cancelled", "error_code": null})
        } else if now_ms() >= deadline {
            failure("operation.timed_out")
        } else {
            outcome
        };
        end(&mut tx, id, state, outcome).await?;
    }
    tx.commit().await?;
    Ok(())
}
