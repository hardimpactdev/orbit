use crate::route_engine::Step;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

pub(crate) const KIND: &str = "node.worker_known_hosts";
pub(crate) const PLAN: &str = "worker_known_hosts.first_pin.v1";
pub(crate) const WRITE: &str = "write-known-hosts";
pub(crate) const VERIFY: &str = "verify-known-hosts";
const PATH: &str = "/home/orbit/.ssh/known_hosts";

#[derive(Deserialize)]
pub(crate) struct Input {
    intent: Intent,
    worker_known_hosts: Scope,
}

#[derive(Deserialize)]
struct Intent {
    control_node_id: i64,
    known_hosts_content: String,
    digest: String,
}

#[derive(Deserialize)]
struct Scope {
    worker_id: i64,
    group: String,
    uid: u32,
    gid: u32,
    previous_digest: String,
    signer_sha256: String,
    expires_ms: i64,
}

impl Input {
    pub(crate) fn matches(&self, node: Option<i64>, target: i64, deadline: &Value) -> bool {
        let scope = &self.worker_known_hosts;
        scope.worker_id > 0
            && node == Some(scope.worker_id)
            && target == scope.worker_id
            && self.intent.control_node_id == scope.worker_id
            && deadline.as_i64() == Some(scope.expires_ms)
    }

    pub(crate) fn matches_step(&self, step: &Step) -> bool {
        step.node_id == self.worker_known_hosts.worker_id
            && step.target == step.node_id.to_string()
            && match step.name.as_str() {
                WRITE => step.action == "file.ensure" && step.after.is_empty(),
                VERIFY => step.action == "file.read" && step.after == [WRITE],
                _ => false,
            }
    }

    pub(crate) fn hold(&self) -> String {
        format!("worker_known_hosts:{}", self.worker_known_hosts.worker_id)
    }

    pub(crate) fn deadline(&self) -> i64 {
        self.worker_known_hosts.expires_ms
    }

    pub(crate) fn signer(&self) -> &str {
        &self.worker_known_hosts.signer_sha256
    }

    pub(crate) fn order_input(&self, step: &Step) -> laravel::Result<Value> {
        let intent = &self.intent;
        let scope = &self.worker_known_hosts;
        if !self.matches_step(step) {
            return Err(crate::engine::fail("engine.order_invalid"));
        }
        if step.name == VERIFY {
            return Ok(json!({"path": PATH}));
        }
        if intent.known_hosts_content.len() > 1_000_000
            || sha256(intent.known_hosts_content.as_bytes()) != intent.digest
        {
            return Err(crate::engine::fail("engine.order_invalid"));
        }
        Ok(json!({
            "state": "file",
            "path": PATH,
            "owner": {"user": "orbit", "group": scope.group, "mode": "0600"},
            "from_sha256": scope.previous_digest,
            "content": {"blob": {"content": intent.known_hosts_content}},
        }))
    }

    pub(crate) fn evidence(&self, stdout: &str) -> bool {
        let scope = &self.worker_known_hosts;
        serde_json::from_str::<Value>(stdout).is_ok_and(|value| {
            value
                == json!({
                    "state": "present", "type": "file", "sha256": self.intent.digest,
                    "uid": scope.uid, "gid": scope.gid, "mode": "0600",
                })
        })
    }

    pub(crate) fn result(&self) -> Value {
        json!({"known_hosts_ready":true,"digest":self.intent.digest})
    }
}

pub(crate) fn sha256(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(content: &str) -> Input {
        serde_json::from_value(json!({
            "intent": {"control_node_id": 8, "known_hosts_content": content, "digest": sha256(content.as_bytes())},
            "worker_known_hosts": {"worker_id": 8, "uid": 1001, "gid": 1002, "group": "orbit",
                "previous_digest": sha256(b"old\n"), "signer_sha256": sha256(b"key"), "expires_ms": 10000}
        })).expect("admitted input")
    }

    fn step(name: &str, action: &str, after: Vec<String>) -> Step {
        Step {
            name: name.into(),
            node_id: 8,
            action: action.into(),
            target: "8".into(),
            after,
            budget_ms: 60_000,
            resend_ms: 10_000,
        }
    }

    #[test]
    fn exact_public_bytes_and_predecessor_go_only_to_the_bound_file() {
        let content = "10.0.0.10 ssh-ed25519 a\n10.0.0.2 ssh-ed25519 b\n";
        let mut input = input(content);
        let mut write = step(WRITE, "file.ensure", vec![]);
        let order = input.order_input(&write).expect("write input");
        assert_eq!(order["content"]["blob"]["content"], content);
        assert_eq!(order["path"], PATH);
        assert_eq!(
            order["owner"],
            json!({"user":"orbit", "group":"orbit", "mode":"0600"})
        );
        assert_eq!(order["from_sha256"], sha256(b"old\n"));
        write.target = "9".into();
        assert!(input.order_input(&write).is_err());
        write.target = "8".into();
        input.intent.known_hosts_content.pop();
        assert!(input.order_input(&write).is_err());
    }

    #[test]
    fn read_requires_all_six_fields_with_their_exact_types() {
        let input = input("");
        let read = step(VERIFY, "file.read", vec![WRITE.into()]);
        assert_eq!(
            input.order_input(&read).expect("read input"),
            json!({"path": PATH})
        );
        let exact = json!({"state":"present", "type":"file", "sha256":sha256(b""),
            "uid":1001, "gid":1002, "mode":"0600"});
        assert!(input.evidence(&exact.to_string()));
        for (field, wrong) in [
            ("state", json!("absent")),
            ("type", json!("link")),
            ("sha256", json!(sha256(b"wrong"))),
            ("uid", json!("1001")),
            ("gid", json!(1001)),
            ("mode", json!(600)),
        ] {
            let mut answer = exact.clone();
            answer[field] = wrong;
            assert!(!input.evidence(&answer.to_string()), "{field}");
        }
    }
}
