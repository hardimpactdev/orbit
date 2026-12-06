//! Read a development checkout's environment through owner-guarded sealed ranges.
use std::time::Duration;

use orbit_nats::machine::Outcome;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{claim, end, gateway_db, incompatible, load};
use crate::engine::{now_ms, request_read};
use crate::families::instance::admission::environment_import_available;

const KIND: &str = "instance.env_import";
const PLAN: &str = "instance.env_import.host";
const LIMIT: u64 = 1024 * 1024;
const RANGE: u64 = 32 * 1024;

pub(super) const HANDLER: crate::families::EngineHandler = crate::families::EngineHandler {
    supports: |kind| kind == KIND,
    advance: |id, _| Box::pin(advance(id)),
    on_receipt: |_, _| Box::pin(async { Ok(()) }),
};

struct Checkout {
    checkout_path: String,
    user: String,
}

/// The admitted host placement: `direct_import` names this Node, an absolute folder with no empty, `.` or `..` part and
/// no control character, and a Linux account name; `production_control` is absent. `None` for anything else.
fn host_placement(input: &Value, node: i64) -> Option<Checkout> {
    if !input["production_control"].is_null() || !input["replace"].is_boolean() {
        return None;
    }
    let plan = &input["direct_import"];
    let base = plan["base"].as_str()?;
    let user = plan["user"].as_str()?;
    let path_ok = base.len() <= 4096
        && base.starts_with('/')
        && base != "/"
        && !base.chars().any(char::is_control)
        && base
            .split('/')
            .skip(1)
            .all(|part| !part.is_empty() && part != "." && part != "..");
    let user_ok = (1..=32).contains(&user.len())
        && user
            .as_bytes()
            .first()
            .is_some_and(|c| c.is_ascii_lowercase() || *c == b'_')
        && user
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"_-".contains(&c));
    (plan["node_id"] == node && path_ok && user_ok).then(|| Checkout {
        checkout_path: base.to_owned(),
        user: user.to_owned(),
    })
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
    if !environment_import_available(node).await? {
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
    // Admission resolved the host placement (a development checkout or its application folder, or a production home, with
    // its owner, root included); the settlement resolves it again before it stores anything. Here the Instance and its Node
    // must still be active, on the admitted Node, with no container runtime and no production release container.
    let active = tx
        .query(
            "select i.id from instances i join nodes n on i.node_id=n.id
        where i.id=? and i.node_id=? and i.status='active' and i.provisioning_step='active' and n.status='active'
        and not exists (select 1 from instance_runtimes where instance_id=i.id)",
        )
        .bind(row.target_id)
        .bind(row.node_id)
        .scalar::<i64>()
        .await?
        .is_some();
    let checkout = host_placement(&input, row.node_id).filter(|_| active);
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

#[cfg(test)]
mod tests {
    use super::*;

    fn input(base: &str, user: &str) -> Value {
        json!({"instance_id": 3, "replace": false, "node_id": 7,
            "direct_import": {"node_id": 7, "base": base, "user": user}})
    }

    #[test]
    fn every_host_placement_with_a_safe_path_and_account_is_admitted() {
        for (base, user) in [
            ("/home/orbit/projects/shop", "orbit"),
            ("/home/orbit/projects/shop/apps/web", "orbit"),
            ("/srv/production/shop", "shop_prod"),
            ("/root/projects/tool", "root"),
        ] {
            let found = host_placement(&input(base, user), 7).expect(base);
            assert_eq!(
                (found.checkout_path.as_str(), found.user.as_str()),
                (base, user)
            );
        }
        let mut replace = input("/home/orbit/projects/shop", "orbit");
        replace["replace"] = json!(true);
        assert!(
            host_placement(&replace, 7).is_some(),
            "replace is a projection flag"
        );
    }

    #[test]
    fn another_node_an_unsafe_path_or_account_or_a_release_is_refused() {
        assert!(host_placement(&input("/home/orbit/shop", "orbit"), 8).is_none());
        for base in [
            "relative/shop",
            "/",
            "/home/../etc",
            "/home//shop",
            "/home/./shop",
            "/home/sh\nop",
        ] {
            assert!(host_placement(&input(base, "orbit"), 7).is_none(), "{base}");
        }
        for user in [
            "",
            "Orbit",
            "1orbit",
            "or bit",
            "a-very-long-user-name-that-is-over-32",
        ] {
            assert!(
                host_placement(&input("/home/orbit/shop", user), 7).is_none(),
                "{user}"
            );
        }
        let mut release = input("/srv/workspace/current", "orbit");
        release["production_control"] = json!({"instance_id": 3});
        assert!(host_placement(&release, 7).is_none());
        let mut missing = input("/home/orbit/shop", "orbit");
        missing
            .as_object_mut()
            .map(|fields| fields.remove("replace"));
        assert!(host_placement(&missing, 7).is_none());
    }
}
