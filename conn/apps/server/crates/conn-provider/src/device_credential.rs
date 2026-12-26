//! The credential an agent session's shells run device commands with, and what keeps it out of
//! everything the session reports. An agent, or a build it runs, may print its environment.

use std::collections::HashMap;

use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;

use crate::{McpServer, ProviderEvent, ThreadId, TurnItemId};

/// The variable an agent's processes carry their thread's device credential in. The command
/// `device_open` returns authenticates with it, so the command's text holds no secret.
pub const DEVICE_CREDENTIAL_ENV: &str = "CONN_DEVICE_CREDENTIAL";
const PREFIX: &str = "conn-device-";
const DIGITS: usize = 64;
/// From this many digits on, a cut credential is one too.
const MIN_DIGITS: usize = 8;
const REDACTED: &str = "[REDACTED]";

/// The device credential of the agent session that holds `bearer` for `/mcp`. It leads to no
/// other tool: `/mcp` does not take it, and the bearer cannot be read back from it.
pub fn device_credential(bearer: &str) -> String {
    let digest = conn_support::hmac::hmac_sha256(bearer.as_bytes(), b"conn device command");
    format!("{PREFIX}{}", conn_support::hex::hex(&digest))
}

/// The value of [`DEVICE_CREDENTIAL_ENV`] for a session with `servers`; `None` without device
/// tools.
pub fn session_device_credential(servers: &[McpServer]) -> Option<String> {
    let server = servers.iter().find(|server| server.device_tools)?;
    let (_, value) = server
        .headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("authorization"))?;
    value.strip_prefix("Bearer ").map(device_credential)
}

fn redact(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some((before, after)) = rest.split_once(PREFIX) {
        out.push_str(before);
        let digits = after.bytes().take(DIGITS);
        let digits = digits.take_while(u8::is_ascii_hexdigit).count();
        if digits >= MIN_DIGITS {
            out.push_str(REDACTED);
            rest = after.get(digits..).unwrap_or_default();
        } else {
            out.push_str(PREFIX);
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

/// Where the end of `text` may be the start of a credential that goes on in the next chunk.
fn unfinished(text: &str) -> usize {
    // A whole credential's own last digits start no other.
    let mut from = 0;
    if let Some(at) = text.rfind(PREFIX) {
        from = at + PREFIX.len();
        let digits = text.get(from..).unwrap_or_default().bytes().take(DIGITS);
        let digits = digits.take_while(u8::is_ascii_hexdigit).count();
        if digits == DIGITS {
            from += DIGITS;
        } else if from + digits == text.len() {
            return at;
        }
    }
    let rest = text.get(from..).unwrap_or_default();
    let started = (1..PREFIX.len())
        .rev()
        .find(|n| PREFIX.get(..*n).is_some_and(|start| rest.ends_with(start)));
    text.len() - started.unwrap_or(0)
}

/// Sees whether JSON holds the prefix without keeping the JSON. No character of the prefix is
/// escaped, so the serializer writes it in one piece.
#[derive(Default)]
struct Finder(bool);

impl std::io::Write for Finder {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0 || std::str::from_utf8(bytes).is_ok_and(|text| text.contains(PREFIX));
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn redact_value(value: Value) -> Value {
    match value {
        Value::String(text) => Value::String(redact(&text)),
        Value::Array(items) => items.into_iter().map(redact_value).collect(),
        Value::Object(fields) => fields
            .into_iter()
            .map(|(key, value)| (redact(&key), redact_value(value)))
            .collect(),
        other => other,
    }
}

/// `value` with every text in it redacted; `None` only when it no longer has its type's shape.
fn redacted<T: Serialize + DeserializeOwned>(value: &T) -> Option<T> {
    serde_json::from_value(redact_value(serde_json::to_value(value).ok()?)).ok()
}

/// Takes device credentials out of one provider session's events, before anything streams or
/// stores them.
#[derive(Debug, Default)]
pub struct EventRedactor {
    /// The end of a command's streamed output that may be half a credential: shorter than one,
    /// and only for commands whose output stopped there.
    held: HashMap<(ThreadId, TurnItemId), String>,
}

impl EventRedactor {
    /// The event as it may be shown.
    pub fn event(&mut self, event: ProviderEvent) -> ProviderEvent {
        if let ProviderEvent::CommandOutputDelta {
            thread_id,
            item_id,
            chunk,
        } = event
        {
            let chunk = self.output(&thread_id, &item_id, &chunk);
            return ProviderEvent::CommandOutputDelta {
                thread_id,
                item_id,
                chunk,
            };
        }
        let mut finder = Finder::default();
        if serde_json::to_writer(&mut finder, &event).is_ok() && !finder.0 {
            return event;
        }
        let shown = match event {
            // Its evidence is no part of its JSON.
            ProviderEvent::NativeCommandExit {
                turn_item,
                evidence,
            } => redacted(&turn_item).map(|turn_item| ProviderEvent::NativeCommandExit {
                turn_item,
                evidence,
            }),
            event => redacted(&event),
        };
        // Only texts change, so an event keeps its shape. One that did not would show nothing.
        shown.unwrap_or_else(|| {
            eprintln!("conn-provider: left out an event that could not be redacted");
            ProviderEvent::BackgroundTaskProgress
        })
    }

    fn output(&mut self, thread_id: &ThreadId, item_id: &TurnItemId, chunk: &str) -> String {
        let key = (thread_id.clone(), item_id.clone());
        let mut text = self.held.remove(&key).unwrap_or_default();
        text.push_str(chunk);
        let held = text.split_off(unfinished(&text));
        if !held.is_empty() {
            self.held.insert(key, held);
        }
        redact(&text)
    }

    /// The rest of a command's streamed output, once the command has ended.
    pub fn finish(&mut self, thread_id: &str, item_id: &str) -> Option<String> {
        let key = (ThreadId::from(thread_id), TurnItemId::from(item_id));
        self.held.remove(&key).map(|held| redact(&held))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DesktopAccess;
    use serde_json::json;

    #[test]
    fn device_command_credential_is_the_sessions_own() {
        let server = |device_tools| McpServer {
            name: "conn".into(),
            url: "http://127.0.0.1:1/mcp".into(),
            headers: vec![("authorization".into(), "Bearer synthetic".into())],
            desktop: DesktopAccess::default(),
            device_tools,
        };
        assert_eq!(
            session_device_credential(&[server(false)]),
            None,
            "no devices"
        );
        let credential = session_device_credential(&[server(true)]).unwrap();
        assert_eq!(credential, device_credential("synthetic"));
        assert_ne!(credential, device_credential("other"));
        assert!(!credential.contains("synthetic"));
    }

    fn delta(chunk: &str) -> ProviderEvent {
        ProviderEvent::CommandOutputDelta {
            thread_id: "t".into(),
            item_id: "i".into(),
            chunk: chunk.into(),
        }
    }

    /// Streams `chunks` of one command and returns what came out, and each piece of it.
    fn streamed<'a>(chunks: impl IntoIterator<Item = &'a str>) -> String {
        let mut redactor = EventRedactor::default();
        let mut out = String::new();
        for chunk in chunks {
            let ProviderEvent::CommandOutputDelta { chunk, .. } = redactor.event(delta(chunk))
            else {
                panic!("a delta stays a delta");
            };
            out.push_str(&chunk);
        }
        out.push_str(&redactor.finish("t", "i").unwrap_or_default());
        assert!(redactor.held.is_empty());
        out
    }

    #[test]
    fn device_command_credentials_leave_streamed_output_wherever_it_is_split() {
        let credential = device_credential("synthetic");
        let dump = format!("é=1\nA={credential}\nB=conn-device-x\nC={credential}{credential}");
        let clean = "é=1\nA=[REDACTED]\nB=conn-device-x\nC=[REDACTED][REDACTED]";
        for at in (0..=dump.len()).filter(|at| dump.is_char_boundary(*at)) {
            let (first, second) = dump.split_at(at);
            assert_eq!(streamed([first, second]), clean, "split at {at}");
        }
        // Whatever digit a credential ends with.
        for bearer in 0..64 {
            let credential = device_credential(&bearer.to_string());
            assert_eq!(streamed([credential.as_str(), " end"]), "[REDACTED] end");
        }
        let singles: Vec<String> = dump.chars().map(String::from).collect();
        assert_eq!(streamed(singles.iter().map(String::as_str)), clean);
        // Output that ends inside one, and output that only looks like the start of one.
        let cut = credential.get(..40).unwrap();
        assert_eq!(streamed(["A=", cut]), "A=[REDACTED]");
        assert_eq!(
            streamed(["the conn-dev", "ices crate", " conn"]),
            "the conn-devices crate conn"
        );
    }

    #[test]
    fn device_command_credentials_leave_every_other_event() {
        let credential = device_credential("synthetic");
        let mut redactor = EventRedactor::default();
        let request = |text: &str| {
            let request = crate::ContinuationRequest {
                thread_id: "t".into(),
                provider_thread_id: "p".into(),
                detail: Some(format!("ended: {text}")),
                notification: Some(json!({ "summary": [text], text: 1 })),
                delivery: None,
            };
            ProviderEvent::ContinuationRequested(request)
        };
        assert_eq!(redactor.event(request(&credential)), request(REDACTED));
        let plain = request("nothing to hide");
        assert_eq!(redactor.event(plain.clone()), plain);
    }
}
