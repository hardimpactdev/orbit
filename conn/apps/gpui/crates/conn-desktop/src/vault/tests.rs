use std::time::Instant;

use serde_json::{Value, json};

use super::fake::{FakeReply, FakeVault};
use super::*;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn client(fake: &FakeVault) -> VaultClient {
    VaultClient::with_transport(fake.clone()).with_own_slots()
}

fn database_json(id: &str) -> Value {
    json!({
        "id": id,
        "name": "Production",
        "driver": "postgresql",
        "host": "127.0.0.1",
        "port": 5432,
        "database": "app",
        "username": "readonly",
        "tls": "verify-full",
        "sshHost": "bastion.example.com",
        "sshPort": 22,
        "sshUser": "deploy",
        "organization": "Acme",
    })
}

/// Answers each request the way Vault does, by `mode`.
fn scripted_vault() -> FakeVault {
    FakeVault::new(|req| {
        let reply = match req["mode"].as_str() {
            Some("list-database") => {
                json!({"status": "databases", "databases": [database_json("item-1")]})
            }
            Some("database-credential") => {
                let mut db = database_json(req["itemID"].as_str().unwrap_or_default());
                db["password"] = json!("s3cr3t-password");
                db["tls"] = json!("required");
                json!({"status": "ok", "sshAgent": "/tmp/vault-agent.sock", "database": db})
            }
            Some("list-login") => json!({
                "status": "suggestions",
                "suggestions": [{"id": "ABC-123", "name": "GitHub", "username": "nick@example.com"}],
            }),
            Some("login-credential") => json!({
                "status": "ok",
                "itemID": req["itemID"],
                "credential": {"mode": req["field"], "password": "vault-login-pass"},
            }),
            Some("status") => json!({"status": "unlocked"}),
            _ => json!({"status": "locked"}),
        };
        FakeReply::Json(reply)
    })
}

#[tokio::test]
async fn lists_databases_and_fetches_credentials_and_logins() -> TestResult {
    let fake = scripted_vault();
    let client = client(&fake);

    let dbs = client.list_databases(false).await?;
    assert_eq!(dbs.len(), 1);
    assert_eq!(dbs[0].driver, VaultDatabaseDriver::Pgsql);
    assert_eq!(dbs[0].tls, VaultTls::VerifyFull);
    assert_eq!(dbs[0].organization.as_deref(), Some("Acme"));

    let cred = client.database_credential("item-1", true).await?;
    assert_eq!(cred.database.id, "item-1");
    assert_eq!(cred.password, "s3cr3t-password");
    assert_eq!(cred.ssh_agent.as_deref(), Some("/tmp/vault-agent.sock"));
    assert!(!format!("{cred:?}").contains("s3cr3t-password"));

    let http_logins = client.list_logins("http://example.com/login", false).await;
    assert_eq!(http_logins.status, VaultLoginsStatus::Ok);
    assert!(http_logins.items.is_empty());
    assert_eq!(fake.started(), 2, "a non-HTTPS page never reaches Vault");

    let https_logins = client.list_logins("https://github.com/login", false).await;
    assert_eq!(https_logins.status, VaultLoginsStatus::Ok);
    assert_eq!(https_logins.items.len(), 1);
    assert_eq!(https_logins.items[0].id, "abc-123");

    let lookup = client
        .login_credential(
            "https://github.com/login",
            "https://github.com",
            "abc-123",
            VaultLoginField::Password,
        )
        .await;
    assert_eq!(
        lookup,
        VaultLoginFillLookup::Value("vault-login-pass".to_owned())
    );
    assert_eq!(format!("{lookup:?}"), "Value(<redacted>)");

    let mismatch = client
        .login_credential(
            "https://evil.example/login",
            "https://github.com",
            "abc-123",
            VaultLoginField::Password,
        )
        .await;
    assert_eq!(mismatch, VaultLoginFillLookup::OriginMismatch);

    assert_eq!(client.login_status().await.status, VaultLoginsStatus::Ok);
    assert_eq!(fake.in_flight(), 0);
    assert_eq!(fake.settled(), fake.started());
    Ok(())
}

#[tokio::test]
async fn requests_are_version_one_with_only_the_fields_they_need() -> TestResult {
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
    let log = std::sync::Arc::clone(&seen);
    let fake = FakeVault::new(move |req| {
        log.lock().map(|mut l| l.push(req.clone())).ok();
        FakeReply::Json(json!({"status": "locked"}))
    });
    let client = client(&fake);
    let _ = client.login_status().await;
    let _ = client.list_databases(true).await;
    let seen = seen.lock().map_err(|_| "poisoned")?.clone();

    let status = &seen[0];
    assert_eq!(status["version"], 1);
    assert_eq!(status["kind"], "login");
    assert_eq!(status["mode"], "status");
    assert_eq!(status["allowUnlock"], false);
    for key in ["url", "itemID", "field"] {
        assert!(status.get(key).is_none(), "{status}");
    }
    assert!(status["id"].as_str().is_some_and(|id| id.len() == 36));
    assert_eq!(seen[1]["kind"], "database");
    assert_eq!(seen[1]["allowUnlock"], true);
    assert_ne!(seen[0]["id"], seen[1]["id"], "each request has its own id");
    Ok(())
}

#[tokio::test]
async fn login_status_reports_locked_and_unexpected_answers() {
    let locked = FakeVault::always(FakeReply::Json(json!({"status": "locked"})));
    let response = client(&locked).login_status().await;
    assert_eq!(response.status, VaultLoginsStatus::Locked);
    assert!(response.items.is_empty());
    assert_eq!(response.error, None);

    let odd = FakeVault::always(FakeReply::Json(json!({"status": "surprise"})));
    let response = client(&odd).login_status().await;
    assert_eq!(response.status, VaultLoginsStatus::Error);
    assert!(response.error.is_some());
}

#[tokio::test(start_paused = true)]
async fn a_status_check_gives_up_at_the_passive_deadline() {
    let fake = FakeVault::always(FakeReply::Hang);
    // Even with the full interactive allowance, a check that never prompts stops at 15 s.
    let client = client(&fake);
    let started = tokio::time::Instant::now();
    let response = client.login_status().await;
    assert_eq!(response.status, VaultLoginsStatus::Error);
    assert_eq!(started.elapsed(), PASSIVE_TIMEOUT);
    assert_eq!(fake.dropped(), 1, "the timed-out exchange was cancelled");
    assert_eq!(fake.in_flight(), 0);
}

#[tokio::test(start_paused = true)]
async fn deadlines_are_fifteen_seconds_passive_and_125_interactive() {
    assert_eq!(PASSIVE_TIMEOUT, Duration::from_secs(15));
    assert_eq!(INTERACTIVE_TIMEOUT, Duration::from_secs(125));
    let fake = FakeVault::always(FakeReply::Hang);
    let client = client(&fake);

    let started = tokio::time::Instant::now();
    let err = client.list_databases(false).await.unwrap_err();
    assert_eq!(started.elapsed(), PASSIVE_TIMEOUT);
    assert_eq!(err.kind, VaultErrorKind::Error);
    assert!(err.message.contains("in time"), "{}", err.message);

    let started = tokio::time::Instant::now();
    let err = client
        .database_credential("item-1", true)
        .await
        .unwrap_err();
    assert_eq!(started.elapsed(), INTERACTIVE_TIMEOUT);
    assert!(err.message.contains("in time"), "{}", err.message);

    let started = tokio::time::Instant::now();
    let outcome = client
        .passkey(
            PasskeyMode::Get,
            "https://example.com/",
            PASSKEY_OPTIONS,
            None,
            false,
        )
        .await;
    assert_eq!(outcome, Err(PasskeyError::NotAllowed));
    assert_eq!(started.elapsed(), INTERACTIVE_TIMEOUT);
    assert_eq!(fake.dropped(), 3);
    assert_eq!(fake.in_flight(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_custom_timeout_only_ever_shortens_the_deadline() {
    let fake = FakeVault::always(FakeReply::Hang);

    let longer = client(&fake).with_timeout(Duration::from_secs(3600));
    let started = tokio::time::Instant::now();
    let _ = longer.list_databases(true).await;
    assert_eq!(started.elapsed(), INTERACTIVE_TIMEOUT);

    let shorter = client(&fake).with_timeout(Duration::from_secs(2));
    let started = tokio::time::Instant::now();
    let _ = shorter.list_databases(true).await;
    assert_eq!(started.elapsed(), Duration::from_secs(2));
    let started = tokio::time::Instant::now();
    let _ = shorter.list_databases(false).await;
    assert_eq!(started.elapsed(), Duration::from_secs(2));
}

#[tokio::test(start_paused = true)]
async fn at_most_eight_calls_are_in_flight_and_cancelling_frees_every_slot() {
    let fake = FakeVault::always(FakeReply::Hang);
    let client = client(&fake);
    let calls: Vec<_> = (0..20)
        .map(|_| {
            let client = client.clone();
            tokio::spawn(async move { client.list_databases(true).await })
        })
        .collect();
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(fake.in_flight(), MAX_IN_FLIGHT);
    assert_eq!(fake.started(), MAX_IN_FLIGHT, "the rest wait for a slot");
    assert_eq!(client.slots.available_permits(), 0);

    for call in &calls {
        call.abort();
    }
    for call in calls {
        assert!(call.await.is_err_and(|err| err.is_cancelled()));
    }
    assert_eq!(fake.in_flight(), 0);
    assert_eq!(fake.dropped(), MAX_IN_FLIGHT);
    assert_eq!(fake.settled(), 0);
    assert_eq!(client.slots.available_permits(), MAX_IN_FLIGHT);
    assert_eq!(fake.peak(), MAX_IN_FLIGHT);
}

#[tokio::test(start_paused = true)]
async fn waiting_calls_run_as_slots_free_up() {
    let fake = FakeVault::always(FakeReply::after(
        Duration::from_secs(1),
        FakeReply::Json(json!({"status": "databases", "databases": []})),
    ));
    let client = client(&fake);
    let started = tokio::time::Instant::now();
    let calls: Vec<_> = (0..20)
        .map(|_| {
            let client = client.clone();
            tokio::spawn(async move { client.list_databases(true).await })
        })
        .collect();
    for call in calls {
        assert!(matches!(call.await, Ok(Ok(list)) if list.is_empty()));
    }
    // Twenty one-second calls, eight at a time: three rounds.
    assert_eq!(started.elapsed(), Duration::from_secs(3));
    assert_eq!(fake.peak(), MAX_IN_FLIGHT);
    assert_eq!(fake.settled(), 20);
    assert_eq!(client.slots.available_permits(), MAX_IN_FLIGHT);
}

#[tokio::test(start_paused = true)]
async fn the_deadline_includes_the_wait_for_a_slot() {
    let fake = FakeVault::always(FakeReply::Hang);
    let client = client(&fake);
    let holders: Vec<_> = (0..MAX_IN_FLIGHT)
        .map(|_| {
            let client = client.clone();
            tokio::spawn(async move { client.list_databases(true).await })
        })
        .collect();
    tokio::time::sleep(Duration::from_secs(1)).await;

    let started = tokio::time::Instant::now();
    let err = client.list_databases(false).await.unwrap_err();
    assert_eq!(started.elapsed(), PASSIVE_TIMEOUT);
    assert!(err.message.contains("in time"));
    assert_eq!(fake.started(), MAX_IN_FLIGHT, "it never reached Vault");
    for holder in holders {
        holder.abort();
    }
}

#[tokio::test]
async fn every_way_a_call_ends_releases_its_slot() {
    let outcomes = [
        FakeReply::Json(json!({"status": "locked"})),
        FakeReply::Fail(TransportError::Unavailable),
        FakeReply::Fail(TransportError::Refused),
        FakeReply::Fail(TransportError::Interrupted),
        FakeReply::Raw(b"not json".to_vec()),
        FakeReply::Raw(Vec::new()),
    ];
    for reply in outcomes {
        let fake = FakeVault::always(reply.clone());
        let client = client(&fake);
        for _ in 0..(MAX_IN_FLIGHT * 2) {
            let _ = client.list_databases(false).await;
        }
        assert_eq!(client.slots.available_permits(), MAX_IN_FLIGHT, "{reply:?}");
        assert_eq!(fake.settled(), MAX_IN_FLIGHT * 2, "{reply:?}");
        assert_eq!(fake.in_flight(), 0, "{reply:?}");
    }
}

#[tokio::test]
async fn dropping_a_call_cancels_its_exchange() {
    let fake = FakeVault::always(FakeReply::Hang);
    let client = client(&fake);
    let dropped =
        tokio::time::timeout(Duration::from_millis(50), client.list_databases(true)).await;
    assert!(dropped.is_err());
    assert_eq!(fake.dropped(), 1);
    assert_eq!(fake.in_flight(), 0);
    assert_eq!(client.slots.available_permits(), MAX_IN_FLIGHT);
}

#[tokio::test]
async fn transport_failures_map_to_the_error_kinds() {
    let kind_of = |error| async move {
        let fake = FakeVault::always(FakeReply::Fail(error));
        client(&fake).list_databases(false).await.unwrap_err()
    };
    let unavailable = kind_of(TransportError::Unavailable).await;
    assert_eq!(unavailable.kind, VaultErrorKind::Unavailable);
    assert!(unavailable.message.contains("unavailable"));
    let refused = kind_of(TransportError::Refused).await;
    assert_eq!(refused.kind, VaultErrorKind::Error);
    assert!(refused.message.contains("refused"));
    assert_eq!(
        kind_of(TransportError::Interrupted).await.kind,
        VaultErrorKind::Error
    );

    let fake = FakeVault::always(FakeReply::Fail(TransportError::Unavailable));
    let status = client(&fake).login_status().await;
    assert_eq!(status.status, VaultLoginsStatus::Unavailable);
    assert_eq!(status.error.as_deref(), Some(UNAVAILABLE));
    let logins = client(&fake)
        .list_logins("https://example.com/", false)
        .await;
    assert_eq!(logins.status, VaultLoginsStatus::Unavailable);
    let fill = client(&fake)
        .login_credential(
            "https://example.com/",
            "https://example.com",
            "abc",
            VaultLoginField::Username,
        )
        .await;
    assert_eq!(fill, VaultLoginFillLookup::ProviderUnavailable);
    let passkey = client(&fake)
        .passkey(
            PasskeyMode::Get,
            "https://example.com/",
            PASSKEY_OPTIONS,
            None,
            false,
        )
        .await;
    assert_eq!(passkey, Err(PasskeyError::NotAllowed));
}

#[tokio::test]
async fn replies_must_be_bounded_json_for_this_request() {
    let too_big = {
        let mut reply = br#"{"status":"locked","pad":""#.to_vec();
        reply.resize(MAX_FRAME + 1, b'a');
        reply
    };
    for (label, reply) in [
        ("empty", FakeReply::Raw(Vec::new())),
        ("not json", FakeReply::Raw(b"nonsense".to_vec())),
        ("too large", FakeReply::Raw(too_big)),
        (
            "another request's reply",
            FakeReply::Json(
                json!({"id": "00000000-0000-4000-8000-000000000000", "status": "databases", "databases": []}),
            ),
        ),
        (
            "no id",
            FakeReply::Raw(br#"{"status":"databases","databases":[]}"#.to_vec()),
        ),
    ] {
        let fake = FakeVault::always(reply);
        let err = client(&fake).list_databases(false).await.unwrap_err();
        assert_eq!(err.kind, VaultErrorKind::Error, "{label}");
        assert_eq!(err.message, INVALID_REPLY, "{label}");
    }

    // The largest reply Vault may send is still read.
    let fake = FakeVault::new(|req| {
        let head = format!(
            r#"{{"id":"{}","status":"databases","databases":[],"pad":""#,
            req["id"].as_str().unwrap_or_default()
        );
        let mut reply = head.into_bytes();
        reply.resize(MAX_FRAME - 2, b'a');
        reply.extend_from_slice(b"\"}");
        FakeReply::Raw(reply)
    });
    assert_eq!(client(&fake).list_databases(false).await, Ok(Vec::new()));
}

#[tokio::test]
async fn an_oversized_request_never_reaches_vault() {
    let fake = scripted_vault();
    let huge = "a".repeat(MAX_FRAME);
    let err = client(&fake)
        .database_credential(&huge, false)
        .await
        .unwrap_err();
    assert_eq!(err.kind, VaultErrorKind::Error);
    assert!(err.message.contains("too large"));
    let logins = client(&fake)
        .list_logins(&format!("https://example.com/{huge}"), false)
        .await;
    assert_eq!(logins.status, VaultLoginsStatus::Error);
    assert_eq!(fake.started(), 0);
}

#[test]
fn a_request_frame_never_prints_its_payload() {
    let frame = VaultRequestFrame::new("id-1".to_owned(), br#"{"password":"hunter2"}"#.to_vec());
    let shown = format!("{frame:?}");
    assert!(shown.contains("id-1"));
    assert!(!shown.contains("hunter2"), "{shown}");
    assert!(shown.contains("22 bytes"), "{shown}");
}

/// A 1 × 1 PNG, base64.
const TINY_PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";

#[test]
fn a_login_icon_is_a_small_base64_png_or_nothing() {
    use base64::Engine as _;
    let png = decode_login_icon(TINY_PNG).expect("a valid icon");
    assert!(png.starts_with(&PNG_SIGNATURE));

    assert_eq!(decode_login_icon(""), None, "empty");
    assert_eq!(decode_login_icon("not base64 !!"), None, "invalid base64");
    let text = base64::engine::general_purpose::STANDARD.encode(b"GIF89a plus more bytes");
    assert_eq!(decode_login_icon(&text), None, "not a PNG");
    let signature_only = base64::engine::general_purpose::STANDARD.encode(PNG_SIGNATURE);
    assert_eq!(decode_login_icon(&signature_only), None, "no image data");
    let mut huge = PNG_SIGNATURE.to_vec();
    huge.resize(MAX_ICON_BYTES + 1, 0);
    let huge = base64::engine::general_purpose::STANDARD.encode(huge);
    assert!(huge.len() > MAX_ICON_BASE64);
    assert_eq!(decode_login_icon(&huge), None, "oversized");
    let mut largest = PNG_SIGNATURE.to_vec();
    largest.resize(MAX_ICON_BYTES, 0);
    let largest = base64::engine::general_purpose::STANDARD.encode(largest);
    assert!(largest.len() <= MAX_ICON_BASE64);
    assert!(decode_login_icon(&largest).is_some(), "the largest allowed");
}

#[tokio::test]
async fn logins_carry_an_icon_only_when_vault_sent_a_valid_one() {
    let fake = FakeVault::always(FakeReply::Json(json!({
        "status": "suggestions",
        "suggestions": [
            {"id": "AAA", "name": "With icon", "username": "a@example.com", "icon": TINY_PNG},
            {"id": "BBB", "name": "No icon", "username": "b@example.com"},
            {"id": "CCC", "name": "Bad icon", "username": "c@example.com", "icon": "!!not-base64!!"},
            {"id": "DDD", "name": "Wrong type", "username": "d@example.com", "icon": "R0lGODlhAQABAAAAACw="},
        ],
    })));
    let logins = client(&fake)
        .list_logins("https://example.com/login", false)
        .await;
    assert_eq!(logins.status, VaultLoginsStatus::Ok);
    let icons: Vec<(&str, bool)> = logins
        .items
        .iter()
        .map(|item| (item.title.as_str(), item.icon_png.is_some()))
        .collect();
    assert_eq!(
        icons,
        vec![
            ("With icon", true),
            ("No icon", false),
            ("Bad icon", false),
            ("Wrong type", false),
        ],
        "a bad icon never drops the login"
    );
    assert!(
        logins.items[0]
            .icon_png
            .as_deref()
            .is_some_and(|png| png.starts_with(&PNG_SIGNATURE))
    );
}

const PASSKEY_OPTIONS: &str =
    r#"{"publicKey":{"challenge":"AAAAAAAAAAAAAAAAAAAAAA","rpId":"example.com"}}"#;

/// A fake Vault that checks the request is exactly the contract's shape, then answers with
/// `reply(&request)`.
fn passkey_vault(reply: impl Fn(&Value) -> Value + Send + Sync + 'static) -> FakeVault {
    FakeVault::new(move |req| {
        let mut keys: Vec<&str> = req
            .as_object()
            .map(|map| map.keys().map(String::as_str).collect())
            .unwrap_or_default();
        keys.sort_unstable();
        // Vault takes `conditional` on a `passkey-get` only.
        let ok_conditional = match req.get("conditional") {
            None => true,
            Some(value) => value.is_boolean() && req["mode"] == "passkey-get",
        };
        keys.retain(|key| *key != "conditional");
        let base = ["id", "kind", "mode", "options", "url", "version"];
        let with_anchor = ["anchor", "id", "kind", "mode", "options", "url", "version"];
        let ok_anchor = match req.get("anchor") {
            None => true,
            Some(Value::Object(anchor)) => {
                let mut keys: Vec<&str> = anchor.keys().map(String::as_str).collect();
                keys.sort_unstable();
                keys == ["height", "width", "x", "y"] && anchor.values().all(Value::is_number)
            }
            Some(_) => false,
        };
        let ok_shape = ok_anchor
            && ok_conditional
            && (keys == base || keys == with_anchor)
            && req["version"] == 1
            && req["kind"] == "passkey"
            && matches!(req["mode"].as_str(), Some("passkey-create" | "passkey-get"))
            && req["options"].is_string();
        FakeReply::Json(if ok_shape {
            reply(req)
        } else {
            json!({"status": "error", "error": "NotSupportedError"})
        })
    })
}

#[test]
fn passkey_modes_and_errors_use_the_contract_names() {
    assert_eq!(PasskeyMode::Create.as_str(), "passkey-create");
    assert_eq!(PasskeyMode::Get.as_str(), "passkey-get");
    for error in [
        PasskeyError::NotAllowed,
        PasskeyError::InvalidState,
        PasskeyError::Security,
        PasskeyError::NotSupported,
        PasskeyError::Abort,
    ] {
        assert_eq!(PasskeyError::from_name(error.name()), error);
    }
    assert_eq!(PasskeyError::from_name("Locked"), PasskeyError::NotAllowed);
    assert_eq!(PasskeyError::from_name(""), PasskeyError::NotAllowed);
}

#[test]
fn parses_passkey_replies() {
    let ok = br#"{"id":"1","status":"ok","passkey":"{\"id\":\"abc\",\"type\":\"public-key\"}"}"#;
    assert_eq!(
        parse_passkey_reply(ok).as_deref(),
        Ok(r#"{"id":"abc","type":"public-key"}"#)
    );
    let named = |name: &str| {
        parse_passkey_reply(
            format!(r#"{{"id":"1","status":"error","error":"{name}","message":"x"}}"#).as_bytes(),
        )
    };
    assert_eq!(named("InvalidStateError"), Err(PasskeyError::InvalidState));
    assert_eq!(named("SecurityError"), Err(PasskeyError::Security));
    assert_eq!(named("NotSupportedError"), Err(PasskeyError::NotSupported));
    assert_eq!(named("AbortError"), Err(PasskeyError::Abort));
    assert_eq!(named("NotAllowedError"), Err(PasskeyError::NotAllowed));
    assert_eq!(named("Surprise"), Err(PasskeyError::NotAllowed));
    // An error with no name, a missing credential, a credential that is not an object, an
    // unknown status and a frame that is not JSON all refuse.
    for bad in [
        &br#"{"id":"1","status":"error"}"#[..],
        br#"{"id":"1","status":"ok"}"#,
        br#"{"id":"1","status":"ok","passkey":"[1]"}"#,
        br#"{"id":"1","status":"ok","passkey":"not json"}"#,
        br#"{"id":"1","status":"locked"}"#,
        b"nonsense",
    ] {
        assert_eq!(parse_passkey_reply(bad), Err(PasskeyError::NotAllowed));
    }
}

#[tokio::test]
async fn passkey_request_has_exactly_the_contract_fields() -> TestResult {
    let fake = passkey_vault(
        |req| json!({"status": "ok", "passkey": json!({"mode": req["mode"], "url": req["url"], "options": req["options"]}).to_string()}),
    );
    let client = client(&fake);
    let url = "https://example.com/login?next=%2F";
    for mode in [PasskeyMode::Get, PasskeyMode::Create] {
        let credential = client
            .passkey(mode, url, PASSKEY_OPTIONS, None, false)
            .await
            .map_err(|err| err.name())?;
        let value: Value = serde_json::from_str(&credential)?;
        assert_eq!(value["mode"], mode.as_str());
        assert_eq!(value["url"], url);
        assert_eq!(value["options"], PASSKEY_OPTIONS);
    }
    Ok(())
}

#[test]
fn anchor_needs_finite_sane_numbers_and_a_positive_size() {
    assert_eq!(
        PasskeyAnchor::new(100.0, 200.5, 900.0, 700.0),
        Some(PasskeyAnchor {
            x: 100.0,
            y: 200.5,
            width: 900.0,
            height: 700.0
        })
    );
    // A second display sits at negative coordinates.
    assert!(PasskeyAnchor::new(-1920.0, -300.0, 1920.0, 1080.0).is_some());
    for bad in [
        PasskeyAnchor::new(f64::NAN, 0.0, 10.0, 10.0),
        PasskeyAnchor::new(0.0, f64::INFINITY, 10.0, 10.0),
        PasskeyAnchor::new(0.0, 0.0, f64::NEG_INFINITY, 10.0),
        PasskeyAnchor::new(0.0, 0.0, 0.0, 10.0),
        PasskeyAnchor::new(0.0, 0.0, 10.0, -1.0),
        PasskeyAnchor::new(1.0e12, 0.0, 10.0, 10.0),
        PasskeyAnchor::new(0.0, -1.0e12, 10.0, 10.0),
    ] {
        assert_eq!(bad, None);
    }
}

#[test]
fn passkey_request_serialises_the_anchor_and_conditional_only_when_set()
-> Result<(), serde_json::Error> {
    let build = |anchor, conditional| {
        serde_json::to_value(PasskeyBridgeRequest {
            version: 1,
            id: "11111111-1111-1111-1111-111111111111",
            kind: "passkey",
            mode: PasskeyMode::Get.as_str(),
            url: "https://example.com/login",
            options: PASSKEY_OPTIONS,
            anchor,
            conditional,
        })
    };
    let plain = build(None, false)?;
    assert!(plain.get("anchor").is_none(), "{plain}");
    assert!(plain.get("conditional").is_none(), "{plain}");
    let mut conditional = build(None, true)?;
    assert_eq!(conditional["conditional"], true);
    // Nothing else tells the two apart.
    conditional
        .as_object_mut()
        .map(|map| map.remove("conditional"));
    assert_eq!(conditional, plain);
    let anchored = build(PasskeyAnchor::new(100.0, 200.0, 900.5, 700.0), false)?;
    assert_eq!(
        anchored["anchor"],
        json!({"x": 100.0, "y": 200.0, "width": 900.5, "height": 700.0})
    );
    // Everything else is the contract's shape, with or without it.
    let mut keys: Vec<_> = anchored
        .as_object()
        .map(|map| map.keys().cloned().collect())
        .unwrap_or_default();
    keys.sort();
    assert_eq!(
        keys,
        ["anchor", "id", "kind", "mode", "options", "url", "version"]
    );
    Ok(())
}

#[tokio::test]
async fn passkey_request_carries_the_anchor_to_vault() -> TestResult {
    let fake = passkey_vault(
        |req| json!({"status": "ok", "passkey": json!({"anchor": req.get("anchor")}).to_string()}),
    );
    let client = client(&fake);
    let anchor = PasskeyAnchor::new(-1920.0, 40.5, 1500.0, 900.0);
    let credential = client
        .passkey(
            PasskeyMode::Get,
            "https://example.com/",
            PASSKEY_OPTIONS,
            anchor,
            false,
        )
        .await
        .map_err(|err| err.name())?;
    let value: Value = serde_json::from_str(&credential)?;
    assert_eq!(
        value["anchor"],
        json!({"x": -1920.0, "y": 40.5, "width": 1500.0, "height": 900.0})
    );
    // A hand-built bad rect never leaves Conn.
    let bad = PasskeyAnchor {
        x: f64::NAN,
        y: 0.0,
        width: 10.0,
        height: 10.0,
    };
    let credential = client
        .passkey(
            PasskeyMode::Get,
            "https://example.com/",
            PASSKEY_OPTIONS,
            Some(bad),
            false,
        )
        .await
        .map_err(|err| err.name())?;
    let value: Value = serde_json::from_str(&credential)?;
    assert!(value["anchor"].is_null(), "{value}");
    Ok(())
}

#[tokio::test]
async fn passkey_refuses_a_reply_to_another_request() {
    let fake = FakeVault::always(FakeReply::Json(
        json!({"id": "other", "status": "ok", "passkey": "{}"}),
    ));
    let outcome = client(&fake)
        .passkey(
            PasskeyMode::Get,
            "https://example.com/",
            PASSKEY_OPTIONS,
            None,
            false,
        )
        .await;
    assert_eq!(outcome, Err(PasskeyError::NotAllowed));
}

#[tokio::test]
async fn passkey_error_names_reach_the_caller() {
    for (name, expected) in [
        ("InvalidStateError", PasskeyError::InvalidState),
        ("SecurityError", PasskeyError::Security),
        ("NotSupportedError", PasskeyError::NotSupported),
        ("NotAllowedError", PasskeyError::NotAllowed),
    ] {
        let fake =
            passkey_vault(move |_| json!({"status": "error", "error": name, "message": "no"}));
        let outcome = client(&fake)
            .passkey(
                PasskeyMode::Create,
                "https://example.com/",
                PASSKEY_OPTIONS,
                None,
                false,
            )
            .await;
        assert_eq!(outcome, Err(expected), "{name}");
    }
}

#[tokio::test]
async fn passkey_sends_conditional_only_for_a_conditional_get() -> TestResult {
    let fake = passkey_vault(
        |req| json!({"status": "ok", "passkey": json!({"sent": req.get("conditional")}).to_string()}),
    );
    let client = client(&fake);
    let url = "https://example.com/";
    for (mode, conditional, sent) in [
        (PasskeyMode::Get, true, json!(true)),
        (PasskeyMode::Get, false, Value::Null),
        (PasskeyMode::Create, false, Value::Null),
    ] {
        let credential = client
            .passkey(mode, url, PASSKEY_OPTIONS, None, conditional)
            .await
            .map_err(|err| err.name())?;
        let value: Value = serde_json::from_str(&credential)?;
        assert_eq!(value["sent"], sent, "{mode:?}");
    }
    assert_eq!(fake.started(), 3);
    assert_eq!(
        client
            .passkey(PasskeyMode::Create, url, PASSKEY_OPTIONS, None, true)
            .await,
        Err(PasskeyError::NotSupported)
    );
    assert_eq!(
        fake.started(),
        3,
        "a conditional create never reaches Vault"
    );
    Ok(())
}

/// A person may still use the passive panel, so the offer waits as long as a ceremony does.
#[tokio::test(start_paused = true)]
async fn a_conditional_passkey_has_the_whole_ceremony_window() {
    let fake = FakeVault::always(FakeReply::Hang);
    let started = tokio::time::Instant::now();
    let outcome = client(&fake)
        .passkey(
            PasskeyMode::Get,
            "https://example.com/",
            PASSKEY_OPTIONS,
            None,
            true,
        )
        .await;
    assert_eq!(outcome, Err(PasskeyError::NotAllowed));
    assert_eq!(started.elapsed(), INTERACTIVE_TIMEOUT);
    assert_eq!(fake.in_flight(), 0);
}

/// An older Vault ends the exchange without a reply.
#[tokio::test]
async fn passkey_without_a_reply_is_not_allowed() {
    let fake = FakeVault::always(FakeReply::Fail(TransportError::Refused));
    let outcome = client(&fake)
        .passkey(
            PasskeyMode::Get,
            "https://example.com/",
            PASSKEY_OPTIONS,
            None,
            false,
        )
        .await;
    assert_eq!(outcome, Err(PasskeyError::NotAllowed));
}

#[tokio::test]
async fn passkey_timeout_is_not_allowed() {
    let fake = FakeVault::always(FakeReply::Hang);
    let started = Instant::now();
    let outcome = client(&fake)
        .with_timeout(Duration::from_millis(100))
        .passkey(
            PasskeyMode::Get,
            "https://example.com/",
            PASSKEY_OPTIONS,
            None,
            false,
        )
        .await;
    assert_eq!(outcome, Err(PasskeyError::NotAllowed));
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(fake.dropped(), 1);
}

/// The default wait covers a person using Touch ID, far beyond the 15 s status cap.
#[test]
fn passkey_waits_for_a_person() {
    assert_eq!(VaultClient::new().timeout, INTERACTIVE_TIMEOUT);
    assert!(INTERACTIVE_TIMEOUT >= Duration::from_secs(120));
}

#[tokio::test]
async fn passkey_refuses_before_reaching_vault() {
    let fake = passkey_vault(|_| json!({"status": "ok", "passkey": "{}"}));
    let client = client(&fake);
    for url in [
        "http://example.com/",
        "https://user:pw@example.com/",
        "about:blank",
        "not a url",
    ] {
        assert_eq!(
            client
                .passkey(PasskeyMode::Get, url, PASSKEY_OPTIONS, None, false)
                .await,
            Err(PasskeyError::Security),
            "{url}"
        );
    }
    let long_url = format!("https://example.com/{}", "a".repeat(PASSKEY_URL_MAX_BYTES));
    assert_eq!(
        client
            .passkey(PasskeyMode::Get, &long_url, PASSKEY_OPTIONS, None, false)
            .await,
        Err(PasskeyError::Security)
    );
    for options in ["", &"x".repeat(PASSKEY_OPTIONS_MAX_BYTES + 1)] {
        assert_eq!(
            client
                .passkey(
                    PasskeyMode::Get,
                    "https://example.com/",
                    options,
                    None,
                    false
                )
                .await,
            Err(PasskeyError::NotSupported)
        );
    }
    assert_eq!(fake.started(), 0, "none of these reached Vault");
}

/// `VaultClient` over the real XPC transport, against an in-process stand-in for Vault's
/// Connected Apps service (`conn_vault_xpc::fixture`).
#[cfg(target_os = "macos")]
mod over_xpc {
    use conn_vault_xpc::fixture::{Fixture, Mode};

    use super::super::xpc::ConnectedAppsTransport;
    use super::*;

    fn xpc_client(fixture: &Fixture) -> VaultClient {
        VaultClient::with_transport(ConnectedAppsTransport::new(fixture.client())).with_own_slots()
    }

    fn frame() -> VaultRequestFrame {
        let id = next_request_id();
        let payload = json!({"version": 1, "id": id, "kind": "status", "mode": "status"});
        VaultRequestFrame::new(id, payload.to_string().into_bytes())
    }

    async fn settled(fixture: &Fixture, calls: i64) {
        let started = Instant::now();
        loop {
            let stats = fixture.stats();
            if stats.unsettled_calls == 0 && stats.settled_calls == calls && stats.active == 0 {
                return;
            }
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "never settled: {stats:?}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn a_call_goes_through_discovery_and_one_session() -> TestResult {
        let fixture = Fixture::start(Mode::Echo(Duration::ZERO)).ok_or("fixture")?;
        let client = xpc_client(&fixture);
        let request = frame();
        let sent = request.payload().to_vec();
        assert_eq!(client.call(request, PASSIVE_TIMEOUT).await?, sent);
        settled(&fixture, 1).await;
        let stats = fixture.stats();
        assert_eq!(
            (stats.discoveries, stats.frames, stats.challenges_answered),
            (1, 1, 1)
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn at_most_eight_xpc_calls_reach_vault_at_once() -> TestResult {
        let fixture = Fixture::start(Mode::Echo(Duration::from_millis(400))).ok_or("fixture")?;
        let client = xpc_client(&fixture);
        let calls: Vec<_> = (0..20)
            .map(|_| {
                let client = client.clone();
                tokio::spawn(async move { client.call(frame(), INTERACTIVE_TIMEOUT).await })
            })
            .collect();
        for call in calls {
            assert!(call.await?.is_ok(), "every call is answered in turn");
        }
        settled(&fixture, 20).await;
        let stats = fixture.stats();
        assert_eq!(
            stats.max_active, 8,
            "Vault sees at most eight calls at once: {stats:?}"
        );
        assert_eq!(client.slots.available_permits(), MAX_IN_FLIGHT);
        Ok(())
    }

    #[tokio::test]
    async fn a_timeout_cancels_the_session_and_frees_the_slot() -> TestResult {
        // The deadline covers the session's setup too. Under load (other XPC tests' sessions
        // queued on the same listeners) it can pass before the fixture has even accepted the
        // session: then nothing reached Vault and there is no session to end. Such an attempt
        // still times out and frees its slot; the scenario runs again on a fresh fixture until
        // the frame reached Vault before the deadline, and only then is the cancel checked.
        for _ in 0..20 {
            let fixture = Fixture::start(Mode::Hang).ok_or("fixture")?;
            let client = xpc_client(&fixture).with_timeout(Duration::from_millis(300));
            let err = client
                .call(frame(), Duration::from_millis(300))
                .await
                .unwrap_err();
            assert_eq!(err.message, TIMED_OUT);
            settled(&fixture, 1).await;
            assert_eq!(client.slots.available_permits(), MAX_IN_FLIGHT);
            if fixture.stats().frames == 0 {
                continue;
            }
            let started = Instant::now();
            while fixture.stats().sessions_ended < 1 {
                assert!(
                    started.elapsed() < Duration::from_secs(5),
                    "session never ended: {:?}",
                    fixture.stats()
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            return Ok(());
        }
        Err("no attempt reached Vault before its deadline".into())
    }

    #[tokio::test]
    async fn xpc_failures_map_to_the_error_kinds() -> TestResult {
        for (mode, expected) in [
            (Mode::NoEndpoint, VaultError::unavailable(UNAVAILABLE)),
            (
                Mode::Refuse,
                VaultError::new(VaultErrorKind::Error, REFUSED),
            ),
            (
                Mode::DropAfterChallenge,
                VaultError::new(VaultErrorKind::Error, INTERRUPTED),
            ),
            (
                Mode::Oversized,
                VaultError::new(VaultErrorKind::Error, INTERRUPTED),
            ),
        ] {
            let fixture = Fixture::start(mode).ok_or("fixture")?;
            let client = xpc_client(&fixture);
            assert_eq!(
                client.call(frame(), PASSIVE_TIMEOUT).await,
                Err(expected),
                "{mode:?}"
            );
            settled(&fixture, 1).await;
            assert_eq!(client.slots.available_permits(), MAX_IN_FLIGHT, "{mode:?}");
        }
        Ok(())
    }

    /// The default client only ever talks XPC to Vault's pinned service. This unsigned test
    /// executable is no trusted caller (and Vault may not be installed), so it learns that Vault
    /// is unavailable, with no process spawned and no other transport tried.
    #[tokio::test]
    async fn the_default_client_reports_vault_unavailable_to_an_unsigned_caller() {
        let response = VaultClient::new().login_status().await;
        assert_eq!(response.status, VaultLoginsStatus::Unavailable);
    }
}

#[cfg(not(target_os = "macos"))]
#[tokio::test]
async fn off_macos_the_default_client_reports_vault_unavailable() {
    let response = VaultClient::new().login_status().await;
    assert_eq!(response.status, VaultLoginsStatus::Unavailable);
}

#[test]
fn an_interactive_request_counts_as_a_ceremony_until_it_ends() {
    let guard = super::InteractiveGuard::begin();
    assert!(super::interactive_in_flight() >= 1);
    drop(guard);
}

/// An offer a login page leaves open must not hold up Conn's idle work. Other tests count
/// ceremonies in the same process, so this waits for a moment with none: with the offer counted
/// there would never be one.
#[tokio::test]
async fn a_conditional_passkey_does_not_count_as_a_ceremony() -> TestResult {
    let fake = FakeVault::always(FakeReply::Hang);
    let client = client(&fake);
    let run = |conditional| {
        let client = client.clone();
        tokio::spawn(async move {
            client
                .passkey(
                    PasskeyMode::Get,
                    "https://example.com/",
                    PASSKEY_OPTIONS,
                    None,
                    conditional,
                )
                .await
        })
    };
    let offer = run(true);
    tokio::time::timeout(Duration::from_secs(30), async {
        while fake.in_flight() == 0 || super::interactive_in_flight() > 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await?;
    assert_eq!(fake.in_flight(), 1, "the offer is still open");
    let explicit = run(false);
    while fake.in_flight() < 2 {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    assert!(super::interactive_in_flight() >= 1);
    offer.abort();
    explicit.abort();
    Ok(())
}
