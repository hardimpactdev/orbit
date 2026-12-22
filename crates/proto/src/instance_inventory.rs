//! A single, complete node inventory for destructive reconciliation. Conn relay interest is unrelated.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Only the authenticated agent may publish on its Node's subject.
pub fn subject(prefix: &str, node: &str) -> String {
    format!("{prefix}.agent.{node}.instance_inventory")
}

/// Generated after local discovery for one bounded Core NATS exchange.
#[derive(Debug, Serialize, Deserialize)]
pub struct Request {
    request_id: Uuid,
}

/// Only a successful full read produces a reply. All fields are required, even for zero rows.
#[derive(Debug, Serialize, Deserialize)]
pub struct Reply {
    node: String,
    request_id: Uuid,
    complete: bool,
    count: usize,
    instance_ids: Vec<u64>,
}

impl Request {
    /// Never reuse a request across snapshots or retries.
    pub fn fresh() -> Self {
        Self {
            request_id: Uuid::new_v4(),
        }
    }

    /// The responder takes the Node exclusively from the validated subject.
    pub fn complete(self, node: &str, instance_ids: Vec<u64>) -> Reply {
        Reply {
            node: node.to_owned(),
            request_id: self.request_id,
            complete: true,
            count: instance_ids.len(),
            instance_ids,
        }
    }

    /// Accept only this exchange's full set of positive SQLite row IDs.
    pub fn validate(&self, node: &str, payload: &[u8]) -> Result<HashSet<u64>, &'static str> {
        let reply: Reply =
            serde_json::from_slice(payload).map_err(|_| "malformed Instance inventory")?;
        if !crate::is_subject_token(node)
            || reply.node != node
            || reply.request_id != self.request_id
        {
            return Err("unrelated Instance inventory");
        }
        let mut ids = HashSet::new();
        if !reply.complete
            || reply.count != reply.instance_ids.len()
            || !reply
                .instance_ids
                .into_iter()
                .all(|id| id > 0 && i64::try_from(id).is_ok() && ids.insert(id))
        {
            return Err("incomplete or invalid Instance inventory");
        }
        Ok(ids)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn instance_inventory_subject_and_complete_empty() {
        assert_eq!(subject("alt", "mac"), "alt.agent.mac.instance_inventory");
        let request = Request::fresh();
        let received: Request =
            serde_json::from_slice(&serde_json::to_vec(&request).unwrap()).unwrap();
        let payload = serde_json::to_vec(&received.complete("mac", vec![])).unwrap();
        assert_eq!(request.validate("mac", &payload), Ok(HashSet::new()));
        assert!(request.validate("other", &payload).is_err());
        assert!(Request::fresh().validate("mac", &payload).is_err());
    }

    #[test]
    fn instance_inventory_rejects_missing_partial_or_malformed_evidence() {
        let request = Request::fresh();
        let valid = json!({"request_id": request.request_id, "node":"mac", "complete":true,
                           "count":2, "instance_ids":[7,9]});
        let check = |value: &serde_json::Value| {
            request.validate("mac", &serde_json::to_vec(value).unwrap())
        };
        assert_eq!(check(&valid), Ok(HashSet::from([7, 9])));
        for key in valid.as_object().unwrap().keys() {
            let mut missing = valid.clone();
            missing.as_object_mut().unwrap().remove(key);
            assert!(check(&missing).is_err(), "{key}");
        }
        for (key, value) in [
            ("complete", json!(false)),
            ("count", json!(3)),
            ("instance_ids", json!([7])),
            ("instance_ids", json!([7, 7])),
            ("instance_ids", json!([0, 9])),
            ("instance_ids", json!([7, -1])),
            ("instance_ids", json!([7, u64::MAX])),
            ("request_id", json!("bad")),
        ] {
            let mut bad = valid.clone();
            bad[key] = value;
            assert!(check(&bad).is_err(), "{bad}");
        }
        let mut truncated = serde_json::to_vec(&valid).unwrap();
        truncated.pop();
        assert!(request.validate("mac", &truncated).is_err());
        assert!(request.validate("mac", b"").is_err());
    }
}
