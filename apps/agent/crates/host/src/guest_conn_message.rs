//! Submit one frozen first message or observe its exact acceptance in a guest Conn thread.

use chrono::{DateTime, SecondsFormat, Utc};
use orbit_executor_core::order::VerifiedOrder;
use serde::Deserialize;
use serde_json::{json, Value};
use zeroize::Zeroizing;

use crate::at::{self, At};
use crate::guest_conn_project::{inspect_descriptor, ProjectServer, Target};
use crate::private_file::private_contents;
use crate::{invalid, Failure, System};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    server: Target,
    incarnation: String,
    sealed: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope<T> {
    binding: Value,
    secret: T,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct FirstMessage {
    message_id: String,
    text: String,
    attachments: Vec<Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Launch {
    command_id: String,
    thread_id: String,
    project_id: String,
    title: String,
    generate_title: bool,
    model_selection: Value,
    runtime_mode: String,
    interaction_mode: String,
    workspace_strategy: Value,
    creation_source: String,
    initial_message: FirstMessage,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Expected {
    thread_id: String,
    project_id: String,
    message_id: String,
    message_sha256: String,
}

fn accepted_at(value: &Value) -> Option<String> {
    let time = DateTime::parse_from_rfc3339(value.as_str()?).ok()?;
    Some(
        time.with_timezone(&Utc)
            .to_rfc3339_opts(SecondsFormat::Millis, true),
    )
}

fn id(value: &str) -> bool {
    (1..=255).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b':' | b'.'))
}

fn unconfirmed() -> Failure {
    Failure::new(
        "conn.launch_first_message_unconfirmed",
        "Conn did not confirm the requested first message",
    )
}

fn credential_error() -> Failure {
    Failure::new(
        "conn.launch_private_input_invalid",
        "the sealed Conn message did not match its signed order",
    )
}

fn recipient_key(system: &impl System, recipient: &str) -> Result<Zeroizing<[u8; 32]>, Failure> {
    let key = private_contents(system, recipient, 32)
        .map_err(|_| credential_error())?
        .ok_or_else(credential_error)?;
    Ok(Zeroizing::new(
        <[u8; 32]>::try_from(key.as_slice()).map_err(|_| credential_error())?,
    ))
}

/// A public fingerprint identifying the ready local Conn recipient.
pub fn guest_thread_recipient(system: &impl System, recipient: &str) -> Option<String> {
    let key = recipient_key(system, recipient).ok()?;
    let public = crypto_box::SecretKey::from(*key).public_key();
    Some(crate::sha256(public.as_bytes()))
}

fn open<T: serde::de::DeserializeOwned>(
    system: &impl System,
    order: &VerifiedOrder,
    recipient: &str,
) -> Result<(At, Input, T), Failure> {
    if !at::objects(order.input(), &[&["server"]]) {
        return Err(invalid("Conn server"));
    }
    let (value, at) = at::take(order.input())?;
    let at = at.ok_or_else(|| invalid("at is required"))?;
    let input: Input = serde_json::from_value(value).map_err(|_| invalid("Conn message input"))?;
    let key = recipient_key(system, recipient)?;
    let bytes = Zeroizing::new(
        orbit_executor_core::seal::unseal(*key, &input.sealed).map_err(|_| credential_error())?,
    );
    let envelope: Envelope<T> = serde_json::from_slice(&bytes).map_err(|_| credential_error())?;
    let binding = json!({
        "action": order.action().name(), "operation": order.operation().as_str(),
        "target": order.target().as_str(), "incarnation": input.incarnation
    });
    if envelope.binding != binding {
        return Err(credential_error());
    }
    Ok((at, input, envelope.secret))
}

impl Launch {
    fn expected(&self) -> Result<Expected, Failure> {
        if !id(&self.command_id)
            || self.title.is_empty()
            || self.title.len() > 255
            || !self.initial_message.attachments.is_empty()
            || self.initial_message.text.is_empty()
            || !self.model_selection.is_object()
            || self.workspace_strategy != json!({"type": "root"})
            || !matches!(
                self.runtime_mode.as_str(),
                "approval-required" | "auto-accept-edits" | "auto" | "full-access"
            )
            || !matches!(self.interaction_mode.as_str(), "default" | "plan")
            || !id(&self.creation_source)
        {
            return Err(invalid("Conn first message"));
        }
        let expected = Expected {
            thread_id: self.thread_id.clone(),
            project_id: self.project_id.clone(),
            message_id: self.initial_message.message_id.clone(),
            message_sha256: crate::sha256(self.initial_message.text.as_bytes()),
        };
        expected.check()?;
        Ok(expected)
    }

    fn request(self) -> Value {
        json!({
            "commandId": self.command_id, "threadId": self.thread_id, "projectId": self.project_id,
            "title": self.title, "generateTitle": self.generate_title, "modelSelection": self.model_selection,
            "runtimeMode": self.runtime_mode, "interactionMode": self.interaction_mode,
            "workspaceStrategy": self.workspace_strategy, "creationSource": self.creation_source,
            "initialMessage": {"messageId": self.initial_message.message_id, "text": self.initial_message.text, "attachments": []}
        })
    }
}

impl Expected {
    fn check(&self) -> Result<(), Failure> {
        if !id(&self.thread_id)
            || !id(&self.project_id)
            || !id(&self.message_id)
            || self.message_sha256.len() != 64
            || !self
                .message_sha256
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        {
            return Err(invalid("Conn first message identity"));
        }
        Ok(())
    }

    fn same_text(&self, value: &Value) -> bool {
        value
            .as_str()
            .is_some_and(|text| crate::sha256(text.as_bytes()) == self.message_sha256)
    }

    /// One exact user message is evidence. Missing or contradictory evidence never confirms a send.
    fn initial(&self, projection: &Value) -> Result<Option<String>, Failure> {
        let thread = &projection["thread"];
        if thread["id"] != self.thread_id
            || thread["projectId"] != self.project_id
            || !thread["deletedAt"].is_null()
        {
            return Err(unconfirmed());
        }
        let mut matching = projection["messages"]
            .as_array()
            .ok_or_else(unconfirmed)?
            .iter()
            .filter(|message| message["id"] == self.message_id);
        let Some(message) = matching.next() else {
            return Ok(None);
        };
        if matching.next().is_some()
            || message["threadId"] != self.thread_id
            || message["role"] != "user"
            || !self.same_text(&message["text"])
        {
            return Err(unconfirmed());
        }
        accepted_at(&message["createdAt"])
            .map(Some)
            .ok_or_else(unconfirmed)
    }
}

/// Submit the signed first-message request once under the verified guest incarnation.
pub fn guest_thread_send(
    system: &impl System,
    order: &VerifiedOrder,
    recipient: &str,
) -> Result<Value, Failure> {
    let (at, input, launch): (_, _, Launch) = open(system, order, recipient)?;
    let expected = launch.expected()?;
    let request = launch.request();
    let server = ProjectServer::open(system, &at, &input.server)?;
    let (accepted, _) = server.with_session(
        true,
        Some(&input.incarnation),
        |runtime, mut transport, environment, version| {
            runtime.block_on(async {
                inspect_descriptor(&transport, environment, version).await?;
                let answer = transport
                    .rpc("orchestration.launchThread", &request)
                    .await
                    .map_err(|_| unconfirmed())?;
                let time = expected
                    .initial(&answer["projection"])?
                    .ok_or_else(unconfirmed)?;
                inspect_descriptor(&transport, environment, version).await?;
                Ok(time)
            })
        },
    )?;
    Ok(json!({"accepted_at": accepted, "incarnation": input.incarnation}))
}

/// Read acceptance of the signed message identity without submitting a message.
pub fn guest_thread_read(
    system: &impl System,
    order: &VerifiedOrder,
    recipient: &str,
) -> Result<Value, Failure> {
    let (at, input, expected): (_, _, Expected) = open(system, order, recipient)?;
    expected.check()?;
    let server = ProjectServer::open(system, &at, &input.server)?;
    let (accepted, _) = server.with_session(
        false,
        Some(&input.incarnation),
        |runtime, mut transport, environment, version| {
            runtime.block_on(async {
                inspect_descriptor(&transport, environment, version).await?;
                let projection = transport
                    .rpc(
                        "orchestration.getThreadProjection",
                        &json!({"threadId": expected.thread_id}),
                    )
                    .await?;
                let time = expected.initial(&projection)?.ok_or_else(unconfirmed)?;
                inspect_descriptor(&transport, environment, version).await?;
                Ok(time)
            })
        },
    )?;
    Ok(json!({"accepted_at": accepted, "incarnation": input.incarnation}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guest_conn_message_requires_one_exact_accepted_user_message() {
        let expected = Expected {
            thread_id: "thread".to_owned(),
            project_id: "project".to_owned(),
            message_id: "message".to_owned(),
            message_sha256: crate::sha256(b"first turn"),
        };
        let message = json!({"id": "message", "threadId": "thread", "role": "user", "text": "first turn", "createdAt": "2026-12-02T21:16:00+01:00"});
        let mut projection =
            json!({"thread": {"id": "thread", "projectId": "project"}, "messages": [message]});
        assert_eq!(
            expected.initial(&projection).expect("matches").as_deref(),
            Some("2026-12-02T20:16:00.000Z")
        );
        projection["messages"] = json!([]);
        assert_eq!(expected.initial(&projection).expect("bounded read"), None);
        projection["messages"] = json!([message.clone(), message.clone()]);
        assert!(expected.initial(&projection).is_err());
        projection["messages"] = json!([message]);
        projection["messages"][0]["text"] = json!("a different turn");
        assert!(expected.initial(&projection).is_err());
        projection["messages"][0]["text"] = json!("first turn");
        projection["thread"]["projectId"] = json!("different project");
        assert!(expected.initial(&projection).is_err());
    }
}
