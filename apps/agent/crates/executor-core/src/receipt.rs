//! The result line and the receipt: what the executor answers for each order, on its socket, as a signed read's reply, and in
//! the receipt the bus publishes; and what the Gateway reads back. One concrete type on both sides.
//!
//! A [`Line`] is one of three shapes, each with the fields the executor has always sent:
//!
//! - [`Ran`]: the executor's [`Reply`] for a verified order (`operation`, `action`, `target`, the journal's [`Outcome`] under
//!   `status`, `repeat`) and `node_clock_ms`. A sleep's outcome is sent as `done` with its `receipt`, as before.
//! - [`Refused`]: `{"status":"refused","reason",…}`. A stateless refusal carries `node_clock_ms` and, when the unverified
//!   payload decoded, its own `operation`, `action` and `target` values, whatever their type; a state refusal carries the
//!   verified `operation` and `first`: the stored first result of a replayed order, or `null` before it exists.
//! - [`Unrun`]: `{"status":"failed","code",…}` for an order that failed outside the executor's state: content it could not
//!   fetch, a panic, a result it could not encode.

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::action::Action;
use crate::executor::Reply;
use crate::ids::{OperationId, TargetId};
use crate::journal::Outcome;

/// One receipt on the bus: the Node and the order's result line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Receipt {
    /// The Node that answered. A reader takes the Node from the subject instead.
    pub node: String,
    /// The result line.
    pub line: Line,
}

/// One result line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
#[non_exhaustive]
pub enum Line {
    /// A verified order's result, or the stored result of an earlier order for its key.
    Ran(Ran),
    /// A refusal, by a stateless check or by the executor's state.
    Refused(Refused),
    /// A failure outside the executor's state.
    Unrun(Unrun),
}

/// A verified order's [`Reply`], with the Node's clock when it answered. The stored first result inside a replay refusal has
/// no clock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ran {
    /// The executor's reply.
    pub reply: Reply,
    /// The Node's clock, in Unix milliseconds.
    pub node_clock_ms: Option<u64>,
}

/// `{"status":"refused",…}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Refused {
    status: RefusedStatus,
    /// The refusal's code, such as `expired`, `bad_signature` or `replayed_nonce`.
    pub reason: String,
    /// The Operation: verified on a state refusal; on a stateless one, the payload's own value when it decoded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation: Option<serde_json::Value>,
    /// The payload's own action, on a stateless refusal whose payload decoded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<serde_json::Value>,
    /// The payload's own target, on a stateless refusal whose payload decoded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<serde_json::Value>,
    /// On a state refusal: `Some(Some(first))` with a replayed order's stored first result, `Some(None)` (`null`) without
    /// one. A stateless refusal has none.
    #[serde(default, deserialize_with = "present", skip_serializing_if = "Option::is_none")]
    pub first: Option<Option<Box<Ran>>>,
    /// The Node's clock, in Unix milliseconds.
    pub node_clock_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RefusedStatus {
    Refused,
}

/// `{"status":"failed","code",…}` outside the executor's state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unrun {
    status: FailedStatus,
    /// The failure's code.
    pub code: String,
    /// The verified Operation, when the order got that far.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation: Option<OperationId>,
    /// The verified action, when the order got that far.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<Action>,
    /// The verified target, when the order got that far.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<TargetId>,
    /// The Node's clock, in Unix milliseconds.
    pub node_clock_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum FailedStatus {
    Failed,
}

/// A field that is present, even as `null`, reads as `Some`.
fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(deserializer: D) -> Result<Option<T>, D::Error> {
    T::deserialize(deserializer).map(Some)
}

impl Line {
    /// A verified order's result.
    #[must_use]
    pub fn ran(reply: Reply, node_clock_ms: u64) -> Self {
        Self::Ran(Ran { reply, node_clock_ms: Some(node_clock_ms) })
    }

    /// A stateless refusal, before the order was verified.
    #[must_use]
    pub fn refused(reason: &str, node_clock_ms: u64) -> Self {
        Self::Refused(Refused {
            status: RefusedStatus::Refused,
            reason: reason.to_owned(),
            operation: None,
            action: None,
            target: None,
            first: None,
            node_clock_ms,
        })
    }

    /// A refusal by the executor's state for a verified order, with a replay's stored first result when it exists.
    #[must_use]
    pub fn state_refused(reason: &str, operation: &OperationId, first: Option<Reply>, node_clock_ms: u64) -> Self {
        Self::Refused(Refused {
            status: RefusedStatus::Refused,
            reason: reason.to_owned(),
            operation: Some(serde_json::Value::String(operation.as_str().to_owned())),
            action: None,
            target: None,
            first: Some(first.map(|reply| Box::new(Ran { reply, node_clock_ms: None }))),
            node_clock_ms,
        })
    }

    /// A failure outside the executor's state, with as much of the verified order as it got to.
    #[must_use]
    pub fn unrun(code: &str, order: Option<(&OperationId, Action, &TargetId)>, node_clock_ms: u64) -> Self {
        Self::Unrun(Unrun {
            status: FailedStatus::Failed,
            code: code.to_owned(),
            operation: order.map(|(operation, _, _)| operation.clone()),
            action: order.map(|(_, action, _)| action),
            target: order.map(|(_, _, target)| target.clone()),
            node_clock_ms,
        })
    }

    /// The Operation the line names, when it names one as text: `<operation>:<step>` for an engine order.
    #[must_use]
    pub fn operation(&self) -> Option<&str> {
        match self {
            Self::Ran(ran) => Some(ran.reply.operation.as_str()),
            Self::Refused(refused) => refused.operation.as_ref().and_then(serde_json::Value::as_str),
            Self::Unrun(unrun) => unrun.operation.as_ref().map(OperationId::as_str),
        }
    }

    /// The line's `status`, as it is sent: a sleep's is `done`.
    #[must_use]
    pub fn status(&self) -> &'static str {
        match self {
            Self::Ran(ran) => status(&ran.reply.outcome),
            Self::Refused(_) => "refused",
            Self::Unrun(_) => "failed",
        }
    }

    /// The line sent instead of one that did not encode, which a result of the executor's own types does not do.
    #[must_use]
    pub fn unencodable(&self, node_clock_ms: u64) -> Self {
        Self::Unrun(Unrun {
            status: FailedStatus::Failed,
            code: "executor.result_unencodable".to_owned(),
            operation: self.operation().and_then(|operation| operation.parse().ok()),
            action: None,
            target: None,
            node_clock_ms,
        })
    }

    /// Whether the line is a refusal.
    #[must_use]
    pub fn is_refused(&self) -> bool {
        matches!(self, Self::Refused(_))
    }

    /// Adds the unverified payload's own `operation`, `action` and `target` to a stateless refusal, so the Gateway can route it.
    #[must_use]
    pub fn with_unverified(mut self, payload: &serde_json::Value) -> Self {
        if let Self::Refused(refused) = &mut self {
            refused.operation = payload.get("operation").cloned().or(refused.operation.take());
            refused.action = payload.get("action").cloned();
            refused.target = payload.get("target").cloned();
        }
        self
    }

    /// The line as JSON.
    ///
    /// # Errors
    ///
    /// When the line does not encode, which a result of the executor's own types does not do.
    pub fn to_value(&self) -> Result<serde_json::Value, serde_json::Error> {
        serde_json::to_value(self)
    }
}

/// The line as the socket and a signed read's reply send it: compact JSON.
impl std::fmt::Display for Line {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&serde_json::to_string(self).map_err(|_| std::fmt::Error)?)
    }
}

/// An outcome's `status` on the wire: a sleep's is `done`.
fn status(outcome: &Outcome) -> &'static str {
    match outcome {
        Outcome::Done | Outcome::Slept { .. } => "done",
        Outcome::Partial { .. } => "partial",
        Outcome::Failed { .. } => "failed",
        Outcome::Applied { .. } => "applied",
        Outcome::Output { .. } => "output",
    }
}

impl Serialize for Ran {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut value = serde_json::to_value(&self.reply).map_err(serde::ser::Error::custom)?;
        if matches!(self.reply.outcome, Outcome::Slept { .. }) {
            value["status"] = "done".into();
        }
        if let Some(clock) = self.node_clock_ms {
            value["node_clock_ms"] = clock.into();
        }
        value.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Ran {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error as _;
        let mut value = serde_json::Value::deserialize(deserializer)?;
        let map = value.as_object_mut().ok_or_else(|| D::Error::custom("a result line is an object"))?;
        let node_clock_ms = match map.remove("node_clock_ms") {
            None => None,
            Some(clock) => Some(clock.as_u64().ok_or_else(|| D::Error::custom("node_clock_ms is not a clock"))?),
        };
        // A sleep's result is sent as `done` with its `receipt`.
        if map.get("status").and_then(serde_json::Value::as_str) == Some("done") && map.contains_key("receipt") {
            map.insert("status".to_owned(), "slept".into());
        }
        let reply = Reply::deserialize(value).map_err(D::Error::custom)?;
        Ok(Self { reply, node_clock_ms })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn reply(outcome: Outcome) -> Reply {
        Reply {
            operation: "12:ensure-0".parse().expect("operation"),
            action: Action::UfwEnsureRule,
            target: "7".parse().expect("target"),
            outcome,
            repeat: false,
        }
    }

    /// Each shape against the line the executor sent before it was typed (`json!` in the server and the bus), field for
    /// field, and back.
    #[test]
    fn every_line_keeps_its_wire_fields_and_reads_back() {
        let ids = json!({"operation": "12:ensure-0", "action": "ufw.ensure_rule", "target": "7"});
        let with = |extra: serde_json::Value| {
            let mut line = ids.clone();
            line.as_object_mut().expect("object").extend(extra.as_object().expect("object").clone());
            line
        };
        let cases = [
            (Line::ran(reply(Outcome::Applied { changes: 1 }), 5),
                with(json!({"status": "applied", "changes": 1, "repeat": false, "node_clock_ms": 5}))),
            (Line::ran(Reply { repeat: true, ..reply(Outcome::Applied { changes: 0 }) }, 5),
                with(json!({"status": "applied", "changes": 0, "repeat": true, "node_clock_ms": 5}))),
            (Line::ran(reply(Outcome::failed("firewall.backend_inactive")), 5),
                with(json!({"status": "failed", "code": "firewall.backend_inactive", "repeat": false, "node_clock_ms": 5}))),
            (Line::ran(reply(Outcome::Failed { code: "git.failed".into(), detail: Some("tail".into()) }), 5),
                with(json!({"status": "failed", "code": "git.failed", "detail": "tail", "repeat": false, "node_clock_ms": 5}))),
            (Line::ran(reply(Outcome::Done), 5), with(json!({"status": "done", "repeat": false, "node_clock_ms": 5}))),
            (Line::ran(reply(Outcome::Slept { receipt: json!({"reclaim_us": 3}) }), 5),
                with(json!({"status": "done", "receipt": {"reclaim_us": 3}, "repeat": false, "node_clock_ms": 5}))),
            (Line::ran(reply(Outcome::Partial { code: "instance.restore_x".into() }), 5),
                with(json!({"status": "partial", "code": "instance.restore_x", "repeat": false, "node_clock_ms": 5}))),
            (Line::ran(reply(Outcome::Output { stdout: "{}".into() }), 5),
                with(json!({"status": "output", "stdout": "{}", "repeat": false, "node_clock_ms": 5}))),
            (Line::refused("expired", 5), json!({"status": "refused", "reason": "expired", "node_clock_ms": 5})),
            (Line::refused("bad_signature", 5).with_unverified(&json!({"operation": 4, "action": "x", "target": ["y"], "nonce": "n"})),
                json!({"status": "refused", "reason": "bad_signature", "operation": 4, "action": "x", "target": ["y"], "node_clock_ms": 5})),
            (Line::state_refused("replayed_nonce", &"12:ensure-0".parse().expect("op"), None, 5),
                json!({"status": "refused", "reason": "replayed_nonce", "operation": "12:ensure-0", "first": null, "node_clock_ms": 5})),
            (Line::state_refused("replayed_nonce", &"12:ensure-0".parse().expect("op"), Some(reply(Outcome::Applied { changes: 1 })), 5),
                json!({"status": "refused", "reason": "replayed_nonce", "operation": "12:ensure-0",
                    "first": with(json!({"status": "applied", "changes": 1, "repeat": false})), "node_clock_ms": 5})),
            (Line::state_refused("journal_write_failed", &"12:ensure-0".parse().expect("op"), None, 5),
                json!({"status": "refused", "reason": "journal_write_failed", "operation": "12:ensure-0", "first": null, "node_clock_ms": 5})),
            (Line::unrun("blob.missing", Some((&"12:ensure-0".parse().expect("op"), Action::UfwEnsureRule, &"7".parse().expect("target"))), 5),
                with(json!({"status": "failed", "code": "blob.missing", "node_clock_ms": 5}))),
            (Line::unrun("executor.panicked", None, 5), json!({"status": "failed", "code": "executor.panicked", "node_clock_ms": 5})),
        ];
        for (line, wire) in cases {
            assert_eq!(line.to_value().expect("encodes"), wire, "{line:?}");
            let text = serde_json::to_string(&Receipt { node: "7".into(), line: line.clone() }).expect("receipt");
            let back: Receipt = serde_json::from_str(&text).expect("reads");
            assert_eq!(back.line, line, "{text}");
            assert_eq!(serde_json::from_value::<Line>(wire).expect("the old wire reads"), line);
        }
    }

    #[test]
    fn a_line_names_its_operation_and_status() {
        let line = Line::ran(reply(Outcome::Slept { receipt: json!({}) }), 1);
        assert_eq!((line.operation(), line.status()), (Some("12:ensure-0"), "done"));
        assert_eq!(Line::refused("expired", 1).operation(), None);
        assert_eq!(Line::refused("expired", 1).with_unverified(&json!({"operation": "3:a"})).operation(), Some("3:a"));
    }
}
