//! Typed access to a thread through the guest's own T3 orchestration API.

use std::fs::OpenOptions;
use std::io::Read as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::Path;

use base64::{engine::general_purpose::STANDARD, Engine as _};
use orbit_executor_core::{order::VerifiedOrder, seal};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use zeroize::Zeroizing;

use crate::{BlobRef, Failure, System, INCUS};

const TRANSPORT: &str = include_str!("t3_thread.mjs");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    project: String,
    name: String,
    generation: String,
    user: String,
    uid: u32,
    home: String,
    node: String,
    program: String,
    workspace: String,
    seal_to: Option<String>,
    sealed_text: Option<BlobRef>,
    request: Request,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    thread_id: String,
    message_id: String,
    runtime_mode: String,
    provider: String,
    model: String,
    options: Vec<ModelOption>,
    #[serde(default)]
    wait: bool,
    #[serde(default)]
    capture: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    run_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    command_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    question_ids: Option<Vec<String>>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelOption {
    id: String,
    value: Value,
}

fn invalid() -> Failure {
    Failure::new("t3.thread_input_invalid", "invalid guest thread input")
}

fn unavailable() -> Failure {
    Failure::new(
        "t3.thread_unavailable",
        "guest thread could not be observed",
    )
}

fn slug(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 63
        && value.as_bytes()[0].is_ascii_alphanumeric()
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
}

fn identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 200
        && value.as_bytes()[0].is_ascii_alphanumeric()
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.' | b':' | b'%'))
}

fn path(value: &str) -> bool {
    value.len() <= 4096
        && !value.contains(['\n', '\r', '\0'])
        && value.strip_prefix('/').is_some_and(|rest| {
            rest.split('/')
                .all(|part| !part.is_empty() && part.len() <= 255 && !matches!(part, "." | ".."))
        })
}

fn generation(value: &str) -> bool {
    let parts: Vec<_> = value.split('-').collect();
    parts.len() == 5
        && parts.iter().zip([8, 4, 4, 4, 12]).all(|(part, size)| {
            part.len() == size && part.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
        })
}

#[expect(clippy::too_many_lines, reason = "The exchange keeps the admitted identity checks and receipt validation together")]
fn exchange(
    system: &impl System,
    value: &Value,
    action: &str,
    text: Option<&str>,
) -> Result<Value, Failure> {
    let input: Input = serde_json::from_value(value.clone()).map_err(|_| invalid())?;
    let request = &input.request;
    let valid_action = match action {
        "read" => {
            request.run_id.is_none()
                && request.command_id.is_none()
                && request.question_ids.is_none()
                && text.is_none()
                && input.sealed_text.is_none()
                && (!request.capture || input.seal_to.as_deref().is_some_and(seal::contributory))
        }
        "send" => {
            !request.wait
                && !request.capture
                && request.run_id.is_none()
                && request.command_id.is_none()
                && request.question_ids.is_none()
                && text.is_some_and(|text| !text.is_empty() && text.len() <= 400_000)
                && input.sealed_text.is_some()
        }
        "stop" => {
            !request.wait
                && !request.capture
                && text.is_none()
                && input.sealed_text.is_none()
                && request.run_id.as_deref().is_some_and(identifier)
                && request.command_id.as_deref().is_some_and(identifier)
                && request.question_ids.as_ref().is_none_or(|ids| {
                    !ids.is_empty()
                        && ids.len() <= 16
                        && ids.iter().all(|id| identifier(id))
                        && ids.windows(2).all(|pair| pair[0] < pair[1])
                })
        }
        _ => false,
    };
    if !valid_action
        || !slug(&input.project)
        || !slug(&input.name)
        || !slug(&input.user)
        || input.user == "root"
        || input.uid < 1000
        || !generation(&input.generation)
        || ![&input.home, &input.node, &input.program, &input.workspace]
            .iter()
            .all(|item| path(item))
        || !input.node.ends_with("/node")
        || !(input.program.ends_with("/t3") || input.program.ends_with("/conn-server"))
        || ![
            &request.thread_id,
            &request.message_id,
            &request.provider,
            &request.model,
        ]
        .iter()
        .all(|item| identifier(item))
        || !matches!(
            request.runtime_mode.as_str(),
            "approval-required" | "auto-accept-edits" | "auto" | "full-access"
        )
        || request.options.len() > 16
        || !request.options.iter().all(|option| {
            identifier(&option.id)
                && (option.value.is_boolean() || option.value.as_str().is_some_and(identifier))
        })
    {
        return Err(invalid());
    }

    let borrowed = [
        INCUS,
        "config",
        "get",
        &input.name,
        "volatile.uuid",
        "--project",
        &input.project,
    ];
    let generation = system
        .run(3, &borrowed.map(str::to_owned), None)
        .map_err(|_| unavailable())?;
    if generation.trim() != input.generation {
        return Err(Failure::new(
            "t3.thread_guest_changed",
            "guest generation changed",
        ));
    }

    let who = [
        INCUS,
        "exec",
        &input.name,
        "--project",
        &input.project,
        "--mode",
        "non-interactive",
        "--",
        "/usr/bin/getent",
        "passwd",
        &input.user,
    ];
    let account = system
        .run(3, &who.map(str::to_owned), None)
        .map_err(|_| unavailable())?;
    let fields = account.trim_end().split(':').collect::<Vec<_>>();
    if fields.len() != 7
        || fields[0] != input.user
        || fields[2].parse::<u32>().ok() != Some(input.uid)
        || fields[5] != input.home
    {
        return Err(unavailable());
    }
    let home = format!("HOME={}", input.home);
    let argv = [
        INCUS,
        "exec",
        &input.name,
        "--project",
        &input.project,
        "--mode",
        "non-interactive",
        "--cwd",
        &input.workspace,
        "--",
        "/usr/sbin/runuser",
        "-u",
        &input.user,
        "--",
        "/usr/bin/env",
        "-i",
        &home,
        "PATH=/usr/local/bin:/usr/bin:/bin",
        &input.node,
        "--input-type=module",
        "-e",
        TRANSPORT,
        "--",
        &input.program,
        action,
    ];
    let mut body = serde_json::to_value(request).map_err(|_| invalid())?;
    body["workspace"] = Value::String(input.workspace.clone());
    body["options"] = Value::Object(
        request
            .options
            .iter()
            .map(|option| (option.id.clone(), option.value.clone()))
            .collect(),
    );
    if let Some(text) = text {
        body["text"] = json!(text);
    }
    let stdin = Zeroizing::new(serde_json::to_vec(&body).map_err(|_| invalid())?);
    let output = system
        .run(58, &argv.map(str::to_owned), Some(&stdin))
        .map_err(|_| unavailable())?;
    if output.len() > 90_000 {
        return Err(unavailable());
    }
    let mut result: Value = serde_json::from_str(&output).map_err(|_| unavailable())?;
    let object = result.as_object_mut().ok_or_else(unavailable)?;
    let private = object.remove("private");
    if action == "read" && request.capture {
        if let Some(payload) = private.as_ref().filter(|value| value.is_object()) {
            let recipient = input.seal_to.as_deref().ok_or_else(invalid)?;
            let bytes = Zeroizing::new(serde_json::to_vec(payload).map_err(|_| unavailable())?);
            if bytes.len() > 40_000 {
                return Err(unavailable());
            }
            let sealed = seal::seal(recipient, &bytes).map_err(|_| unavailable())?;
            object.insert("sealed_result".to_owned(), Value::String(sealed));
        }
    }
    if result["thread_id"] != request.thread_id {
        return Err(unavailable());
    }
    Ok(result)
}

/// Reads one thread and optionally waits for the admitted message's run.
///
/// # Errors
/// Returns an error for invalid input or an unavailable guest thread.
pub fn read(system: &impl System, value: &Value) -> Result<Value, Failure> {
    exchange(system, value, "read", None)
}

/// Dispatches one message when the exact thread is idle at the admitted settings.
///
/// # Errors
/// Returns an error for invalid input, an unreadable sealed message, or a rejected guest exchange.
pub fn send(system: &impl System, order: &VerifiedOrder, key: &Path) -> Result<Value, Failure> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Envelope {
        context: Value,
        text: String,
    }

    let input: Input = serde_json::from_value(order.input().clone()).map_err(|_| invalid())?;
    let digest = input
        .sealed_text
        .as_ref()
        .map(|value| &value.blob.sha256)
        .ok_or_else(invalid)?;
    let ciphertext = system.blob(digest).map_err(|_| unavailable())?;
    if ciphertext.len() > 540_000 {
        return Err(invalid());
    }
    let mut binding = order.input().clone();
    binding["sealed_text"] = Value::Null;
    let context = json!({
        "action": order.action().name(), "step": order.operation().as_str(),
        "node": order.target().as_str(), "input": binding,
    });
    let recipient = read_recipient(key)?;
    let plaintext = Zeroizing::new(
        seal::unseal(
            *recipient,
            std::str::from_utf8(&ciphertext).map_err(|_| invalid())?,
        )
        .map_err(|_| invalid())?,
    );
    let envelope: Envelope = serde_json::from_slice(&plaintext).map_err(|_| invalid())?;
    let text = Zeroizing::new(envelope.text);
    if envelope.context != context {
        return Err(invalid());
    }
    exchange(system, order.input(), "send", Some(&text))
}

fn read_recipient(path: &Path) -> Result<Zeroizing<[u8; 32]>, Failure> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|_| unavailable())?;
    let metadata = file.metadata().map_err(|_| unavailable())?;
    if !metadata.is_file()
        || metadata.uid() != 0
        || metadata.mode() & 0o077 != 0
        || metadata.len() > 128
    {
        return Err(unavailable());
    }
    let mut encoded = Zeroizing::new(String::new());
    file.take(129)
        .read_to_string(&mut encoded)
        .map_err(|_| unavailable())?;
    let bytes = Zeroizing::new(
        STANDARD
            .decode(encoded.trim_end_matches('\n'))
            .map_err(|_| invalid())?,
    );
    Ok(Zeroizing::new(
        <[u8; 32]>::try_from(bytes.as_slice()).map_err(|_| invalid())?,
    ))
}

/// Interrupts only the run attached to the supplied thread message.
///
/// # Errors
/// Returns an error for invalid input or an unavailable guest thread.
pub fn stop(system: &impl System, value: &Value) -> Result<Value, Failure> {
    exchange(system, value, "stop", None)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const GENERATION: &str = "dd563f66-37b4-4a63-a99a-d19e79733291";

    struct Guest<'a>(&'a str);

    impl System for Guest<'_> {
        fn run(&self, _: u32, argv: &[String], stdin: Option<&[u8]>) -> Result<String, String> {
            if argv[1] == "config" || argv.iter().any(|arg| arg == "/usr/bin/getent") {
                if stdin.is_some() {
                    return Err("unexpected input to guest metadata read".to_owned());
                }
                return Ok(if argv[1] == "config" {
                    self.0.to_owned()
                } else {
                    "runner:x:1000:1000::/home/runner:/bin/bash\n".to_owned()
                });
            }
            if self.0 != GENERATION
                || !argv.windows(2).any(|args| args == ["-u", "runner"])
                || argv.iter().any(|arg| arg.contains("private prompt"))
            {
                return Err("unexpected guest command".to_owned());
            }
            let request: Value = serde_json::from_slice(stdin.ok_or("missing guest input")?)
                .map_err(|error| error.to_string())?;
            if request["text"] != "private prompt"
                || request["workspace"] != "/work"
                || request["runtime_mode"] != "full-access"
            {
                return Err("unexpected guest input".to_owned());
            }
            Ok(
                json!({"thread_id":"thread-fixture", "private":{"reply":"private reply"}})
                    .to_string(),
            )
        }

        fn blob(&self, _: &str) -> Result<Vec<u8>, String> {
            unreachable!()
        }

        fn read(&self, _: &str) -> Result<Vec<u8>, String> {
            unreachable!()
        }
    }

    fn input() -> Value {
        json!({
            "project": "test", "name": "guest", "generation": GENERATION,
            "user": "runner", "uid": 1000, "home": "/home/runner",
            "node": "/runtime/bin/node", "program": "/runtime/bin/t3", "workspace": "/work",
            "sealed_text": {"blob": {"sha256": "fixture"}},
            "request": {
                "thread_id": "thread-fixture", "message_id": "message-fixture",
                "runtime_mode": "full-access", "provider": "codex", "model": "chosen-model",
                "options": []
            }
        })
    }

    #[test]
    fn sends_prompt_on_stdin_and_never_returns_reply_in_submit_receipt() {
        let reply = exchange(&Guest(GENERATION), &input(), "send", Some("private prompt")).unwrap();
        assert_eq!(reply, json!({"thread_id":"thread-fixture"}));
    }

    #[test]
    fn refuses_changed_guest_before_entering_it() {
        let error = exchange(
            &Guest("old-generation"),
            &input(),
            "send",
            Some("private prompt"),
        )
        .unwrap_err();
        assert_eq!(error.code, "t3.thread_guest_changed");
    }
}
