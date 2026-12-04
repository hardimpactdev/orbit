//! Submit one frozen first message or observe its exact acceptance in a guest Conn thread.

use chrono::{DateTime, SecondsFormat, Utc};
use orbit_executor_core::order::VerifiedOrder;
use reqwest::Method;
use serde::Deserialize;
use serde_json::{Value, json};
use zeroize::Zeroizing;

use crate::at::{self, At};
use crate::guest_conn_project::{ProjectServer, Target, inspect_descriptor};
use crate::private_file::private_contents;
use crate::{Failure, System, invalid};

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
            || self.initial_message.text.is_empty()
            || !self.model_selection.is_object()
            || !self.workspace_strategy.is_object()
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
            "initialMessage": {"messageId": self.initial_message.message_id, "text": self.initial_message.text, "attachments": self.initial_message.attachments}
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

    fn history_acceptance(&self, page: &Value) -> Result<String, Failure> {
        let mut matches = page["items"]
            .as_array()
            .ok_or_else(unconfirmed)?
            .iter()
            .filter(|row| row["item"]["messageId"] == self.message_id);
        let row = matches.next().ok_or_else(unconfirmed)?;
        let item = &row["item"];
        if matches.next().is_some()
            || row["visibility"] != "local"
            || row["sourceThreadId"] != self.thread_id
            || item["threadId"] != self.thread_id
            || item["type"] != "user_message"
            || item["createdBy"] != "user"
            || !self.same_text(&item["text"])
        {
            return Err(unconfirmed());
        }
        accepted_at(&item["startedAt"]).ok_or_else(unconfirmed)
    }
}

/// Submit the signed first-message request once under the verified guest incarnation.
///
/// # Errors
/// Returns an error when the signed request is invalid, the guest identity changes,
/// or message submission and acceptance cannot be confirmed.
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
///
/// # Errors
/// Returns an error when the signed request or guest identity is invalid,
/// or acceptance cannot be read.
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
                let time = if let Some(time) = expected.initial(&projection)? {
                    time
                } else {
                    // Conn 0.7.0 indexes user messages by their turn-item ID.
                    // IDs were validated above and cannot escape the path or query.
                    let path = format!(
                        "/api/orchestration/threads/{}/window?entryId=turn-item%3A{}",
                        expected.thread_id, expected.message_id
                    );
                    let page = transport
                        .http(Method::GET, &path, true)
                        .await
                        .map_err(|_| unconfirmed())?;
                    expected.history_acceptance(&page)?
                };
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
    fn guest_conn_message_history_requires_one_exact_local_user_message() {
        let expected = Expected {
            thread_id: "thread".to_owned(),
            project_id: "project".to_owned(),
            message_id: "message".to_owned(),
            message_sha256: crate::sha256(b"first turn"),
        };
        let row = json!({"visibility": "local", "sourceThreadId": "thread", "item": {
            "messageId": "message", "threadId": "thread", "type": "user_message",
            "createdBy": "user", "text": "first turn", "startedAt": "2026-12-02T20:16:00Z"
        }});
        let mut page = json!({"items": [row]});
        assert_eq!(
            expected.history_acceptance(&page).expect("accepted"),
            "2026-12-02T20:16:00.000Z"
        );
        page["items"] = json!([row.clone(), row]);
        assert!(expected.history_acceptance(&page).is_err());
        page["items"] = json!([row]);
        page["items"][0]["item"]["text"] = json!("another turn");
        assert!(expected.history_acceptance(&page).is_err());
    }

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
        projection["messages"] = json!([message.clone(), message]);
        assert!(expected.initial(&projection).is_err());
        projection["messages"] = json!([message]);
        projection["messages"][0]["text"] = json!("a different turn");
        assert!(expected.initial(&projection).is_err());
        projection["messages"][0]["text"] = json!("first turn");
        projection["thread"]["projectId"] = json!("different project");
        assert!(expected.initial(&projection).is_err());
    }
}
