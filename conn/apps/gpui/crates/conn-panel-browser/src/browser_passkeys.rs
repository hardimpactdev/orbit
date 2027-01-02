//! Passkeys (WebAuthn) in the Browser panel, with Vault as the authenticator.
//!
//! Chromium in Alloy style has no WebAuthn UI, so Conn injects `browser_passkeys.js` into the main
//! frame of each HTTPS page. The shim sends `navigator.credentials.create/get` requests over the
//! console bridge, and the panel hands each one to the Vault Mac app
//! ([`conn_desktop::vault::VaultClient::passkey`]). Vault shows its own panel and does the
//! cryptography, as it does for its Chrome extension. This file holds the parts that decide what
//! may reach Vault:
//!
//! - The page's address always comes from the browser, never from a message. A message carries
//!   only the request options.
//! - Each page load has a random token that lives only in the main frame's shim. A message
//!   without it (a subframe, or a page that already went away) is refused with `SecurityError`.
//! - A page that is not HTTPS is refused with `SecurityError`.
//! - A tab runs one ceremony at a time. An explicit one takes the place of a conditional offer.
//!
//! A conditional request (`mediation: "conditional"`, which login pages make as they load) is a
//! passive offer: Vault shows a panel that never takes the keyboard, and only when it is unlocked
//! and has a match. Conn passes one on only while the panel is shown, and shows nothing itself.

use std::sync::{Arc, Mutex};

use conn_desktop::vault::{
    PASSKEY_OPTIONS_MAX_BYTES, PASSKEY_URL_MAX_BYTES, PasskeyError, PasskeyMode, https_origin,
};

const SHIM: &str = include_str!("browser_passkeys.js");
/// The string literal the shim ends with, quoted so the comment that names it stays as written.
const TOKEN_PLACEHOLDER: &str = "\"__CONN_PASSKEY_TOKEN__\"";
#[cfg(any(test, feature = "test-support"))]
const TOKEN_BYTES: usize = 16;
const ID_MAX_CHARS: usize = 64;

/// The token of the page the main frame shows now. The browser thread sets it when a document
/// starts, and the panel reads it.
pub(super) type SharedToken = Arc<Mutex<Option<String>>>;

/// A random token, or `None` when the system gives none (then no shim is injected). The host
/// mints a page's real tokens; this stands in for it where there is no host (tests).
#[cfg(any(test, feature = "test-support"))]
pub(super) fn new_token() -> Option<String> {
    use std::io::Read as _;
    let mut bytes = [0u8; TOKEN_BYTES];
    std::fs::File::open("/dev/urandom")
        .ok()?
        .read_exact(&mut bytes)
        .ok()?;
    use std::fmt::Write as _;
    Some(bytes.iter().fold(String::new(), |mut hex, byte| {
        let _ = write!(hex, "{byte:02x}");
        hex
    }))
}

fn valid_token(token: &str) -> bool {
    !token.is_empty() && token.len() <= 64 && token.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

/// The id of the host's passkey template.
pub(super) const TEMPLATE_ID: &str = "conn-passkeys";

/// The passkey shim as the host injects it: in every HTTPS main-frame document before its own
/// scripts, with a fresh token of that document's own in place of the placeholder. The host hands
/// the token to Conn alone (`DocumentToken`) and forgets it at the next commit; a document
/// that is not HTTPS gets neither shim nor token.
pub(super) fn script_template() -> conn_web_proto::ScriptTokenTemplate {
    conn_web_proto::ScriptTokenTemplate {
        id: TEMPLATE_ID.to_owned(),
        source: SHIM.to_owned(),
        placeholder: TOKEN_PLACEHOLDER.to_owned(),
        world: conn_web_proto::ScriptWorld::Main,
        origins: conn_web_proto::ScriptOrigins::AnyHttps,
        all_frames: false,
    }
}

/// The shim for the page that holds `token`. `None` for a token that could not sit inside a script
/// string safely.
pub(super) fn shim_script(token: &str) -> Option<String> {
    valid_token(token).then(|| SHIM.replacen(TOKEN_PLACEHOLDER, &format!("\"{token}\""), 1))
}

/// Runs when the main frame starts a new document, on a browser thread. An HTTPS page gets a new
/// token and the shim. Any other page clears the token, so nothing it sends is answered.
#[cfg(any(test, feature = "test-support"))]
pub(super) fn document_script(url: &str, slot: &SharedToken) -> Option<String> {
    let token = https_origin(url).and_then(|_| new_token());
    let script = token.as_deref().and_then(shim_script);
    if let Ok(mut current) = slot.lock() {
        *current = script.as_ref().and(token);
    }
    script
}

/// What the shim says: a request to run, or the page cancelling one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PasskeyMessage {
    pub token: String,
    pub op: PasskeyOp,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum PasskeyOp {
    Start {
        id: String,
        mode: String,
        options: String,
        conditional: bool,
    },
    Abort {
        id: String,
    },
}

/// Reads the fields of a `passkey` console message. A malformed one is dropped.
pub(super) fn parse_message(
    token: String,
    op: &str,
    id: String,
    mode: String,
    options: String,
    conditional: bool,
) -> Option<PasskeyMessage> {
    let id_ok = !id.is_empty()
        && id.len() <= ID_MAX_CHARS
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_');
    if !id_ok {
        return None;
    }
    let op = match op {
        "start" => PasskeyOp::Start {
            id,
            mode,
            options,
            conditional,
        },
        "abort" => PasskeyOp::Abort { id },
        _ => return None,
    };
    Some(PasskeyMessage { token, op })
}

/// The script that answers the shim: the credential JSON, or the `DOMException` name.
pub(super) fn reply_script(id: &str, result: &Result<String, PasskeyError>) -> String {
    let id_json = serde_json::to_string(id).unwrap_or_else(|_| "\"\"".to_owned());
    let (ok, payload) = match result {
        Ok(credential) => (true, credential.as_str()),
        Err(error) => (false, error.name()),
    };
    let payload_json = serde_json::to_string(payload).unwrap_or_else(|_| "\"\"".to_owned());
    format!("window.__CONN_PASSKEY_REPLY__?.({id_json}, {ok}, {payload_json});")
}

/// A request that may go to Vault. Its URL is the browser's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Admitted {
    pub mode: PasskeyMode,
    pub url: String,
    pub options: String,
    pub conditional: bool,
}

/// The page a tab shows now, as the browser and the panel know it, never as a message says.
#[derive(Debug, Clone, Copy)]
pub(super) struct ShownPage<'a> {
    pub token: Option<&'a str>,
    pub url: &'a str,
    /// Whether the panel is on screen.
    pub visible: bool,
}

struct Ceremony {
    id: String,
    conditional: bool,
    task: Option<tokio::task::AbortHandle>,
}

/// One tab's passkey ceremony, if any.
#[derive(Default)]
pub(super) struct PasskeyGate {
    active: Option<Ceremony>,
}

impl PasskeyGate {
    /// Whether a person started a ceremony Vault has not answered. The toolbar shows this one only:
    /// a conditional offer is silent.
    pub(super) fn is_explicit_active(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|active| !active.conditional)
    }

    /// Whether Vault holds any request of this tab, a conditional offer included.
    pub(super) fn has_any_active(&self) -> bool {
        self.active.is_some()
    }

    /// Decides whether a `start` message may reach Vault. An admitted request takes the place of
    /// a conditional offer, whose Vault call stops here.
    pub(super) fn admit(
        &mut self,
        page: ShownPage<'_>,
        message_token: &str,
        id: &str,
        mode: &str,
        options: &str,
        conditional: bool,
    ) -> Result<Admitted, PasskeyError> {
        if page.token != Some(message_token) {
            // A subframe cannot read the token, and a page that already went away has an old one.
            return Err(PasskeyError::Security);
        }
        if https_origin(page.url).is_none() || page.url.len() > PASSKEY_URL_MAX_BYTES {
            return Err(PasskeyError::Security);
        }
        let mode = match mode {
            "passkey-create" => PasskeyMode::Create,
            "passkey-get" => PasskeyMode::Get,
            _ => return Err(PasskeyError::NotSupported),
        };
        if conditional && mode == PasskeyMode::Create {
            return Err(PasskeyError::NotSupported);
        }
        if options.is_empty() || options.len() > PASSKEY_OPTIONS_MAX_BYTES {
            return Err(PasskeyError::NotSupported);
        }
        if self.is_explicit_active() || (conditional && !page.visible) {
            return Err(PasskeyError::NotAllowed);
        }
        self.cancel();
        self.active = Some(Ceremony {
            id: id.to_owned(),
            conditional,
            task: None,
        });
        Ok(Admitted {
            mode,
            url: page.url.to_owned(),
            options: options.to_owned(),
            conditional,
        })
    }

    /// Remembers the task that talks to Vault, so cancelling can stop it.
    pub(super) fn attach(&mut self, id: &str, task: tokio::task::AbortHandle) {
        match self.active.as_mut() {
            Some(active) if active.id == id => active.task = Some(task),
            _ => task.abort(),
        }
    }

    /// Ends the ceremony `id`. `false` when it is not the live one, so its answer is stale.
    pub(super) fn finish(&mut self, id: &str) -> bool {
        if self.active.as_ref().is_some_and(|active| active.id == id) {
            self.active = None;
            true
        } else {
            false
        }
    }

    /// The page withdrew its request. Stopping the task closes the pipe to Vault, which ends
    /// the ceremony there.
    pub(super) fn abort(&mut self, page_token: Option<&str>, message_token: &str, id: &str) {
        if page_token == Some(message_token) && self.active.as_ref().is_some_and(|a| a.id == id) {
            self.cancel();
        }
    }

    /// Ends a conditional offer without an answer: the panel is no longer on screen. A ceremony a
    /// person started goes on.
    pub(super) fn cancel_conditional(&mut self) {
        if !self.is_explicit_active() {
            self.cancel();
        }
    }

    /// Ends any ceremony without an answer: the page went away, or the tab closed.
    pub(super) fn cancel(&mut self) {
        if let Some(Ceremony {
            task: Some(task), ..
        }) = self.active.take()
        {
            task.abort();
        }
    }
}

/// A stand-in Vault: tests never reach the real one. The `publicKey` of the request's options says
/// what it does: `hang` never answers, `error` answers with that error name, and anything else
/// yields a credential that names the mode and the URL Vault was given, and `conditional` as it was
/// sent when it was.
#[cfg(any(test, feature = "test-support"))]
pub(super) fn stub_vault() -> conn_desktop::vault::fake::FakeVault {
    use conn_desktop::vault::fake::{FakeReply, FakeVault};
    use serde_json::{Value, json};
    FakeVault::new(|request| {
        let options: Value = request["options"]
            .as_str()
            .and_then(|options| serde_json::from_str(options).ok())
            .unwrap_or_default();
        let key = &options["publicKey"];
        if key.get("hang").is_some() {
            return FakeReply::Hang;
        }
        FakeReply::Json(match key["error"].as_str() {
            Some(name) => json!({"status": "error", "error": name}),
            None => {
                let mut credential = json!({"mode": request["mode"], "url": request["url"]});
                if let Some(conditional) = request.get("conditional") {
                    credential["conditional"] = conditional.clone();
                }
                json!({"status": "ok", "passkey": credential.to_string()})
            }
        })
    })
}

#[cfg(test)]
mod tests {
    use conn_desktop::vault::VaultClient;

    use super::*;

    const URL: &str = "https://example.com/login";
    const OPTIONS: &str = r#"{"publicKey":{}}"#;

    /// Ceremonies in tests go through the real `VaultClient`; only the transport is a stand-in.
    #[tokio::test]
    async fn ceremonies_run_through_the_vault_client_and_its_transport() {
        let vault = stub_vault();
        let client = VaultClient::with_transport(vault.clone());
        let credential = client
            .passkey(PasskeyMode::Create, URL, OPTIONS, None, false)
            .await
            .expect("the stand-in answers");
        let credential: serde_json::Value =
            serde_json::from_str(&credential).expect("a JSON credential");
        assert_eq!(credential["mode"], "passkey-create");
        assert_eq!(credential["url"], URL);
        assert_eq!(credential.get("conditional"), None);

        let refused = client
            .passkey(
                PasskeyMode::Get,
                URL,
                r#"{"publicKey":{"error":"InvalidStateError"}}"#,
                None,
                false,
            )
            .await;
        assert_eq!(refused, Err(PasskeyError::InvalidState));

        // Aborting the ceremony task, as `PasskeyGate::cancel` does, ends the exchange.
        let hanging = tokio::spawn({
            let client = client.clone();
            async move {
                client
                    .passkey(
                        PasskeyMode::Get,
                        URL,
                        r#"{"publicKey":{"hang":true}}"#,
                        None,
                        true,
                    )
                    .await
            }
        });
        while vault.in_flight() == 0 {
            tokio::task::yield_now().await;
        }
        hanging.abort();
        assert!(hanging.await.is_err_and(|err| err.is_cancelled()));
        assert_eq!(vault.in_flight(), 0, "the exchange ended with the task");
        assert_eq!(vault.dropped(), 1);
        assert_eq!(vault.settled(), 2);
    }

    const PAGE: ShownPage<'static> = ShownPage {
        token: Some("tok"),
        url: URL,
        visible: true,
    };

    fn admit(gate: &mut PasskeyGate, id: &str) -> Result<Admitted, PasskeyError> {
        gate.admit(PAGE, "tok", id, "passkey-get", OPTIONS, false)
    }

    fn offer(gate: &mut PasskeyGate, id: &str) -> Result<Admitted, PasskeyError> {
        gate.admit(PAGE, "tok", id, "passkey-get", OPTIONS, true)
    }

    /// A task that waits for Vault for ever, held by the ceremony `id`.
    fn wait_for_vault(gate: &mut PasskeyGate, id: &str) -> tokio::task::JoinHandle<()> {
        let task = tokio::spawn(std::future::pending::<()>());
        gate.attach(id, task.abort_handle());
        task
    }

    #[test]
    fn the_shim_gets_the_page_token_and_nothing_else_changes() {
        let script = shim_script("abc123").expect("a plain token fits");
        assert!(script.ends_with("})(\"abc123\");\n"), "{script}");
        assert!(!script.contains(TOKEN_PLACEHOLDER));
        assert_eq!(script.len() + TOKEN_PLACEHOLDER.len(), SHIM.len() + 6 + 2);
        for bad in ["", "a\"b", "a b", "a');alert(1);('", &"a".repeat(65)] {
            assert_eq!(shim_script(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn the_host_template_runs_in_https_main_frames_only() {
        let template = script_template();
        assert_eq!(template.id, TEMPLATE_ID);
        assert_eq!(template.origins, conn_web_proto::ScriptOrigins::AnyHttps);
        assert!(!template.all_frames, "main frames only");
        assert_eq!(template.world, conn_web_proto::ScriptWorld::Main);
        assert_eq!(
            template
                .source
                .matches(template.placeholder.as_str())
                .count(),
            1,
            "the host replaces exactly one placeholder"
        );
    }

    #[test]
    fn tokens_are_random_hex() {
        let first = new_token().expect("the system has randomness");
        let second = new_token().expect("the system has randomness");
        assert_eq!(first.len(), TOKEN_BYTES * 2);
        assert!(first.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert_ne!(first, second);
        assert!(shim_script(&first).is_some());
    }

    #[test]
    fn only_https_pages_get_a_shim_and_a_token() {
        let slot = SharedToken::default();
        let script = document_script(URL, &slot).expect("an HTTPS page gets the shim");
        let token = slot.lock().unwrap().clone().expect("and a token");
        assert!(script.contains(&format!("\"{token}\"")));
        // The next page has its own token.
        document_script(URL, &slot).expect("another page");
        assert_ne!(slot.lock().unwrap().clone(), Some(token));
        // A page that is not HTTPS gets neither, and the old token stops working.
        for url in [
            "http://example.com/",
            "about:blank",
            "file:///tmp/a.html",
            "https://user:pw@example.com/",
            "garbage",
        ] {
            assert_eq!(document_script(url, &slot), None, "{url}");
            assert_eq!(*slot.lock().unwrap(), None, "{url}");
        }
    }

    #[test]
    fn parses_messages_and_drops_malformed_ones() {
        let start = parse_message(
            "tok".into(),
            "start",
            "request-1".into(),
            "passkey-get".into(),
            OPTIONS.into(),
            true,
        );
        assert_eq!(
            start,
            Some(PasskeyMessage {
                token: "tok".into(),
                op: PasskeyOp::Start {
                    id: "request-1".into(),
                    mode: "passkey-get".into(),
                    options: OPTIONS.into(),
                    conditional: true,
                },
            })
        );
        let abort = parse_message(
            "tok".into(),
            "abort",
            "request-1".into(),
            String::new(),
            String::new(),
            false,
        );
        assert_eq!(
            abort.map(|message| message.op),
            Some(PasskeyOp::Abort {
                id: "request-1".into()
            })
        );
        for (op, id) in [
            ("launch", "request-1"),
            ("start", ""),
            ("start", "a\"b"),
            ("start", "a b"),
            ("start", &"x".repeat(ID_MAX_CHARS + 1)),
        ] {
            assert_eq!(
                parse_message(
                    "tok".into(),
                    op,
                    id.into(),
                    String::new(),
                    String::new(),
                    false
                ),
                None,
                "{op} {id:?}"
            );
        }
    }

    #[test]
    fn replies_carry_the_credential_or_the_error_name() {
        assert_eq!(
            reply_script("r-1", &Ok(r#"{"id":"a\"b"}"#.to_owned())),
            r#"window.__CONN_PASSKEY_REPLY__?.("r-1", true, "{\"id\":\"a\\\"b\"}");"#
        );
        for (error, name) in [
            (PasskeyError::NotAllowed, "NotAllowedError"),
            (PasskeyError::InvalidState, "InvalidStateError"),
            (PasskeyError::Security, "SecurityError"),
            (PasskeyError::NotSupported, "NotSupportedError"),
            (PasskeyError::Abort, "AbortError"),
        ] {
            assert_eq!(
                reply_script("r-1", &Err(error)),
                format!("window.__CONN_PASSKEY_REPLY__?.(\"r-1\", false, \"{name}\");")
            );
        }
    }

    #[test]
    fn a_request_from_the_page_goes_to_vault_with_the_browsers_url() {
        let mut gate = PasskeyGate::default();
        let admitted = admit(&mut gate, "r-1").expect("the top frame's request runs");
        assert_eq!(admitted.mode, PasskeyMode::Get);
        assert_eq!(admitted.url, URL);
        assert_eq!(admitted.options, OPTIONS);
        assert!(gate.has_any_active());
        assert!(!admitted.conditional);
        let create =
            PasskeyGate::default().admit(PAGE, "tok", "r-2", "passkey-create", OPTIONS, false);
        assert_eq!(
            create.map(|admitted| admitted.mode),
            Ok(PasskeyMode::Create)
        );
    }

    #[test]
    fn a_subframe_or_stale_page_is_a_security_error() {
        let mut gate = PasskeyGate::default();
        // The subframe cannot read the token.
        for conditional in [false, true] {
            for wrong in ["", "guess", "TOK"] {
                assert_eq!(
                    gate.admit(PAGE, wrong, "r-1", "passkey-get", OPTIONS, conditional),
                    Err(PasskeyError::Security),
                    "{wrong:?}"
                );
            }
            // A page the browser has no token for (not HTTPS, or none made yet).
            let page = ShownPage {
                token: None,
                ..PAGE
            };
            assert_eq!(
                gate.admit(page, "tok", "r-1", "passkey-get", OPTIONS, conditional),
                Err(PasskeyError::Security)
            );
        }
        assert!(!gate.has_any_active(), "nothing started");
    }

    #[test]
    fn a_page_that_is_not_https_is_a_security_error() {
        let mut gate = PasskeyGate::default();
        let long = format!("https://example.com/{}", "a".repeat(PASSKEY_URL_MAX_BYTES));
        for url in [
            "http://example.com/",
            "about:blank",
            "https://user:pw@example.com/",
            "",
            &long,
        ] {
            for conditional in [false, true] {
                let page = ShownPage { url, ..PAGE };
                assert_eq!(
                    gate.admit(page, "tok", "r-1", "passkey-get", OPTIONS, conditional),
                    Err(PasskeyError::Security),
                    "{url:?}"
                );
            }
        }
        assert!(!gate.has_any_active());
    }

    #[test]
    fn unsupported_requests_are_refused_before_vault() {
        let mut gate = PasskeyGate::default();
        for (mode, options) in [
            ("passkey-delete", OPTIONS),
            ("", OPTIONS),
            ("passkey-get", ""),
        ] {
            assert_eq!(
                gate.admit(PAGE, "tok", "r-1", mode, options, false),
                Err(PasskeyError::NotSupported),
                "{mode:?} {options:?}"
            );
        }
        let big = "x".repeat(PASSKEY_OPTIONS_MAX_BYTES + 1);
        assert_eq!(
            gate.admit(PAGE, "tok", "r-1", "passkey-get", &big, false),
            Err(PasskeyError::NotSupported)
        );
        assert_eq!(
            gate.admit(PAGE, "tok", "r-1", "passkey-create", OPTIONS, true),
            Err(PasskeyError::NotSupported),
            "there is no conditional creation"
        );
        assert!(!gate.has_any_active());
    }

    #[test]
    fn a_tab_runs_one_ceremony_at_a_time() {
        let mut gate = PasskeyGate::default();
        admit(&mut gate, "r-1").expect("the first runs");
        assert_eq!(admit(&mut gate, "r-2"), Err(PasskeyError::NotAllowed));
        // The refusal leaves the first alone.
        assert!(gate.has_any_active());
        assert!(!gate.finish("r-2"));
        assert!(gate.finish("r-1"));
        assert!(!gate.has_any_active());
        admit(&mut gate, "r-3").expect("a new one runs once the slot is free");
    }

    #[test]
    fn finishing_twice_or_with_another_id_is_stale() {
        let mut gate = PasskeyGate::default();
        admit(&mut gate, "r-1").unwrap();
        assert!(!gate.finish("other"));
        assert!(gate.finish("r-1"));
        assert!(!gate.finish("r-1"));
    }

    #[tokio::test]
    async fn cancelling_stops_the_task_that_waits_for_vault() {
        let mut gate = PasskeyGate::default();
        admit(&mut gate, "r-1").unwrap();
        let task = tokio::spawn(std::future::pending::<()>());
        gate.attach("r-1", task.abort_handle());
        // An abort from a subframe (wrong token) or for another request changes nothing.
        gate.abort(Some("tok"), "guess", "r-1");
        gate.abort(Some("tok"), "tok", "other");
        assert!(gate.has_any_active());
        assert!(!task.is_finished());
        gate.abort(Some("tok"), "tok", "r-1");
        assert!(!gate.has_any_active());
        assert!(task.await.unwrap_err().is_cancelled());

        // A new page cancels the live ceremony.
        admit(&mut gate, "r-2").unwrap();
        let task = tokio::spawn(std::future::pending::<()>());
        gate.attach("r-2", task.abort_handle());
        gate.cancel();
        assert!(!gate.has_any_active());
        assert!(task.await.unwrap_err().is_cancelled());
        // Its answer, if one still comes, is stale.
        assert!(!gate.finish("r-2"));
    }

    #[test]
    fn a_conditional_offer_is_admitted_as_one_and_never_shows_in_the_toolbar() {
        let mut gate = PasskeyGate::default();
        let admitted = offer(&mut gate, "c-1").expect("a shown login page may offer");
        assert!(admitted.conditional);
        assert_eq!(admitted.mode, PasskeyMode::Get);
        assert_eq!(admitted.url, URL);
        assert!(gate.has_any_active());
        assert!(!gate.is_explicit_active());
        assert!(gate.finish("c-1"));
        assert!(!gate.has_any_active());
    }

    #[test]
    fn a_panel_off_screen_gets_no_conditional_offer() {
        let mut gate = PasskeyGate::default();
        let hidden = ShownPage {
            visible: false,
            ..PAGE
        };
        assert_eq!(
            gate.admit(hidden, "tok", "c-1", "passkey-get", OPTIONS, true),
            Err(PasskeyError::NotAllowed)
        );
        assert!(!gate.has_any_active());
        gate.admit(hidden, "tok", "r-1", "passkey-get", OPTIONS, false)
            .expect("an explicit ceremony does not depend on it");
    }

    #[tokio::test]
    async fn an_explicit_ceremony_takes_the_place_of_a_conditional_offer() {
        for mode in ["passkey-get", "passkey-create"] {
            let mut gate = PasskeyGate::default();
            offer(&mut gate, "c-1").unwrap();
            let passive = wait_for_vault(&mut gate, "c-1");
            gate.admit(PAGE, "tok", "r-1", mode, OPTIONS, false)
                .expect("an offer never blocks a person");
            assert!(gate.is_explicit_active());
            assert!(passive.await.unwrap_err().is_cancelled());
            // Whatever still comes for the offer is stale and leaves the ceremony alone.
            assert!(!gate.finish("c-1"));
            gate.abort(Some("tok"), "tok", "c-1");
            assert!(gate.is_explicit_active());
            assert!(gate.finish("r-1"));
        }
    }

    #[tokio::test]
    async fn a_refused_start_leaves_the_conditional_offer_alone() {
        let mut gate = PasskeyGate::default();
        offer(&mut gate, "c-1").unwrap();
        let passive = wait_for_vault(&mut gate, "c-1");
        assert_eq!(
            gate.admit(PAGE, "guess", "r-1", "passkey-get", OPTIONS, false),
            Err(PasskeyError::Security)
        );
        tokio::task::yield_now().await;
        assert!(!passive.is_finished());
        assert!(gate.finish("c-1"));
    }

    #[tokio::test]
    async fn a_conditional_offer_during_an_explicit_ceremony_is_declined() {
        let mut gate = PasskeyGate::default();
        admit(&mut gate, "r-1").unwrap();
        let explicit = wait_for_vault(&mut gate, "r-1");
        assert_eq!(offer(&mut gate, "c-1"), Err(PasskeyError::NotAllowed));
        tokio::task::yield_now().await;
        assert!(!explicit.is_finished());
        assert!(gate.is_explicit_active());
        assert!(gate.finish("r-1"));
    }

    #[tokio::test]
    async fn a_newer_conditional_offer_cancels_the_last_one() {
        let mut gate = PasskeyGate::default();
        offer(&mut gate, "c-1").unwrap();
        let first = wait_for_vault(&mut gate, "c-1");
        offer(&mut gate, "c-2").expect("the newer one runs");
        assert!(first.await.unwrap_err().is_cancelled());
        assert!(!gate.finish("c-1"));
        assert!(gate.finish("c-2"));
    }

    #[tokio::test]
    async fn hiding_ends_an_offer_only_and_cancelling_ends_both() {
        let mut gate = PasskeyGate::default();
        offer(&mut gate, "c-1").unwrap();
        let passive = wait_for_vault(&mut gate, "c-1");
        gate.cancel_conditional();
        assert!(!gate.has_any_active());
        assert!(passive.await.unwrap_err().is_cancelled());

        offer(&mut gate, "c-2").unwrap();
        let passive = wait_for_vault(&mut gate, "c-2");
        gate.cancel();
        assert!(!gate.has_any_active());
        assert!(passive.await.unwrap_err().is_cancelled());

        admit(&mut gate, "r-1").unwrap();
        gate.cancel_conditional();
        assert!(gate.is_explicit_active(), "a person started this one");
        gate.cancel();
        assert!(!gate.has_any_active());
    }

    #[tokio::test]
    async fn a_task_for_a_ceremony_that_ended_is_stopped_at_once() {
        let mut gate = PasskeyGate::default();
        let task = tokio::spawn(std::future::pending::<()>());
        gate.attach("gone", task.abort_handle());
        assert!(task.await.unwrap_err().is_cancelled());
    }
}
