//! Keeps an agent session's own credentials out of everything the session reports. They are in
//! the environment of its shells, which an agent, or a build it runs, may print.
//!
//! It knows the credentials by value, so the variable that carries one does not matter.

use std::collections::HashMap;

use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;

use crate::{McpServer, ProviderEvent, ThreadId, TurnItemId, device_credential};

/// From this many characters on, the start of a credential is one too: output is cut anywhere.
const MIN_CUT: usize = 16;
/// Anything shorter is no credential, and would take ordinary text away.
const MIN_SECRET: usize = 8;
const REDACTED: &str = "[REDACTED]";

/// Values that never leave a session. Its `Debug` prints none.
#[derive(Clone, Default)]
struct Secrets(Vec<String>);

impl std::fmt::Debug for Secrets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Secrets").field(&self.0.len()).finish()
    }
}

/// How much of one text could be decided.
enum End {
    /// Nothing follows it.
    Last,
    /// The next chunk may go on with a credential that starts at its end.
    Open,
}

impl Secrets {
    /// The start of `secret` that a text must hold for any of it to be redacted.
    fn start(secret: &str) -> &str {
        secret.get(..MIN_CUT).unwrap_or(secret)
    }

    /// `text` without the secrets, and how many of its bytes that covers: all of them, but for
    /// an [`End::Open`] text that stops inside what may be a secret.
    fn redact(&self, text: &str, end: &End) -> (String, usize) {
        let bytes = text.as_bytes();
        let mut out = String::with_capacity(text.len());
        let (mut at, mut kept) = (0, 0);
        while at < bytes.len() {
            let rest = bytes.get(at..).unwrap_or_default();
            let matched = |secret: &String| {
                let same = secret.bytes().zip(rest).take_while(|(a, b)| a == *b);
                (same.count(), secret.len())
            };
            // Secrets are ASCII, so what matches starts and ends between characters.
            let longest = self.0.iter().map(matched).max().unwrap_or_default();
            let (same, length) = longest;
            if same == rest.len() && same < length && matches!(end, End::Open) {
                break;
            }
            if same > 0 && (same == length || same >= MIN_CUT) {
                out.push_str(text.get(kept..at).unwrap_or_default());
                out.push_str(REDACTED);
                at += same;
                kept = at;
            } else {
                at += 1;
            }
        }
        out.push_str(text.get(kept..at).unwrap_or_default());
        (out, at)
    }

    fn redact_value(&self, value: Value) -> Value {
        let whole = |text: &str| self.redact(text, &End::Last).0;
        match value {
            Value::String(text) => Value::String(whole(&text)),
            Value::Array(items) => items.into_iter().map(|v| self.redact_value(v)).collect(),
            Value::Object(fields) => fields
                .into_iter()
                .map(|(key, value)| (whole(&key), self.redact_value(value)))
                .collect(),
            other => other,
        }
    }

    /// `value` with every text in it redacted; `None` only when it no longer has its type's
    /// shape.
    fn redacted<T: Serialize + DeserializeOwned>(&self, value: &T) -> Option<T> {
        serde_json::from_value(self.redact_value(serde_json::to_value(value).ok()?)).ok()
    }

    /// Whether the JSON of `value` holds one, without keeping the JSON.
    fn in_json<T: Serialize>(&self, value: &T) -> bool {
        let mut finder = Finder {
            secrets: self,
            found: false,
        };
        serde_json::to_writer(&mut finder, value).is_err() || finder.found
    }
}

/// Looks through JSON as it is written. The serializer writes text without escapes in one piece,
/// and no secret has a character that JSON escapes ([`EventRedactor::new`]).
struct Finder<'a> {
    secrets: &'a Secrets,
    found: bool,
}

impl std::io::Write for Finder<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.found = self.found
            || std::str::from_utf8(bytes).is_ok_and(|text| {
                let mut secrets = self.secrets.0.iter();
                secrets.any(|secret| text.contains(Secrets::start(secret)))
            });
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Takes one provider session's credentials out of its events, before anything streams or stores
/// them.
#[derive(Debug, Default)]
pub struct EventRedactor {
    secrets: Secrets,
    /// The end of a command's streamed output that may be the start of a credential: shorter
    /// than one, and only for commands whose output stopped there.
    held: HashMap<(ThreadId, TurnItemId), String>,
}

impl EventRedactor {
    /// For a session with `servers`: their bearers and the device credential, and the
    /// `inherited` credentials that agents get with the server's own environment.
    pub fn new(servers: &[McpServer], inherited: &[String]) -> Self {
        let bearers = servers.iter().flat_map(|server| &server.headers);
        let bearers = bearers
            .filter(|(name, _)| name.eq_ignore_ascii_case("authorization"))
            .map(|(_, value)| value.strip_prefix("Bearer ").unwrap_or(value));
        let mut secrets: Vec<String> = bearers
            .flat_map(|bearer| [bearer.to_owned(), device_credential(bearer)])
            .chain(inherited.iter().cloned())
            // What a header can carry as a token, which JSON never escapes.
            .filter(|secret| {
                let plain = |b: u8| b.is_ascii_graphic() && b != b'"' && b != b'\\';
                secret.len() >= MIN_SECRET && secret.bytes().all(plain)
            })
            .collect();
        secrets.sort();
        secrets.dedup();
        Self {
            secrets: Secrets(secrets),
            held: HashMap::new(),
        }
    }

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
        if !self.secrets.in_json(&event) {
            return event;
        }
        let shown = match event {
            // Its evidence is no part of its JSON.
            ProviderEvent::NativeCommandExit {
                turn_item,
                evidence,
            } => {
                let shown = self.secrets.redacted(&turn_item);
                shown.map(|turn_item| ProviderEvent::NativeCommandExit {
                    turn_item,
                    evidence,
                })
            }
            // Their JSON does not tell them from other rows.
            ProviderEvent::SpeechMessageUpdated { message } => self
                .secrets
                .redacted(&message)
                .map(|message| ProviderEvent::SpeechMessageUpdated { message }),
            ProviderEvent::SpeechItemUpdated { turn_item } => self
                .secrets
                .redacted(&turn_item)
                .map(|turn_item| ProviderEvent::SpeechItemUpdated { turn_item }),
            event => self.secrets.redacted(&event),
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
        let (shown, covered) = self.secrets.redact(&text, &End::Open);
        let held = text.split_off(covered);
        if !held.is_empty() {
            self.held.insert(key, held);
        }
        shown
    }

    /// The rest of a command's streamed output, once the command has ended.
    pub fn finish(&mut self, thread_id: &str, item_id: &str) -> Option<String> {
        let key = (ThreadId::from(thread_id), TurnItemId::from(item_id));
        let held = self.held.remove(&key)?;
        Some(self.secrets.redact(&held, &End::Last).0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const BEARER: &str = "4f1c0c9a7be24d18synthetic-mcp-bearer";
    const KEY: &str = "instance-7.synthetic-forwarder-key";

    fn redactor() -> EventRedactor {
        let server = McpServer {
            name: "conn".into(),
            url: "http://127.0.0.1:1/mcp".into(),
            headers: vec![("Authorization".into(), format!("Bearer {BEARER}"))],
            desktop: crate::DesktopAccess::default(),
            device_tools: true,
        };
        EventRedactor::new(&[server], &[KEY.to_owned(), String::new(), "short".into()])
    }

    /// Streams `chunks` of one command and returns what came out.
    fn streamed<'a>(chunks: impl IntoIterator<Item = &'a str>) -> String {
        let mut redactor = redactor();
        let mut out = String::new();
        for chunk in chunks {
            let event = redactor.event(ProviderEvent::CommandOutputDelta {
                thread_id: "t".into(),
                item_id: "i".into(),
                chunk: chunk.into(),
            });
            let ProviderEvent::CommandOutputDelta { chunk, .. } = event else {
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
        let device = device_credential(BEARER);
        let dump = format!(
            "é=1\nA=Bearer {BEARER}\nB={device}{device}\nORBIT={KEY}\nTOKEN={KEY}\nshort instance-7.é"
        );
        let clean = "é=1\nA=Bearer [REDACTED]\nB=[REDACTED][REDACTED]\nORBIT=[REDACTED]\nTOKEN=[REDACTED]\nshort instance-7.é";
        for at in (0..=dump.len()).filter(|at| dump.is_char_boundary(*at)) {
            let (first, second) = dump.split_at(at);
            assert_eq!(streamed([first, second]), clean, "split at {at}");
        }
        let singles: Vec<String> = dump.chars().map(String::from).collect();
        assert_eq!(streamed(singles.iter().map(String::as_str)), clean);
        // Output that ends inside one, and output that only looks like the start of one.
        for secret in [BEARER, KEY, &device] {
            assert_eq!(streamed(["A=", &secret[..20]]), "A=[REDACTED]");
        }
        assert_eq!(
            streamed(["the conn-dev", "ices crate, instance", "-7"]),
            "the conn-devices crate, instance-7"
        );
    }

    #[test]
    fn device_command_credentials_leave_every_other_event() {
        let mut redactor = redactor();
        assert_eq!(format!("{redactor:?}").matches("synthetic").count(), 0);
        let request = |text: &str| {
            ProviderEvent::ContinuationRequested(crate::ContinuationRequest {
                thread_id: "t".into(),
                provider_thread_id: "p".into(),
                detail: Some(format!("ended:\n{text}")),
                notification: Some(json!({ "summary": [text], text: 1 })),
                delivery: None,
            })
        };
        for secret in [BEARER, KEY, &device_credential(BEARER), &KEY[..18]] {
            assert_eq!(redactor.event(request(secret)), request(REDACTED));
        }
        let plain = request("nothing to hide on instance-7");
        assert_eq!(redactor.event(plain.clone()), plain);
    }
}
