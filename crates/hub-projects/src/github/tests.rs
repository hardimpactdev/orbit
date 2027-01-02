//! The App JWT, the read-token check, webhook signatures, repositories, installation rows and Required check states.

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{TimeDelta, Utc};
use hmac::{Hmac, Mac};
use ring::signature::{RSA_PKCS1_2048_8192_SHA256, UnparsedPublicKey};
use serde_json::{Value, json};
use sha2::Sha256;

use super::checks::{CheckRun, RequiredCheckState};
use super::repository::read_token;
use super::*;

/// A throwaway 2048-bit key made for these tests only; it belongs to no GitHub App.
pub use orbit_hub_test_support::github::TEST_KEY;
use orbit_hub_test_support::github::TEST_KEY_PKCS8;

/// Checks a JWT's signature against `pem`'s public key and answers its claims.
pub fn verified_claims(jwt: &str, pem: &str) -> Value {
    let key = rsa_key(pem).expect("a test key");
    let (input, signature) = jwt.rsplit_once('.').expect("a JWT");
    UnparsedPublicKey::new(&RSA_PKCS1_2048_8192_SHA256, key.public().as_ref())
        .verify(
            input.as_bytes(),
            &URL_SAFE_NO_PAD.decode(signature).expect("base64url"),
        )
        .expect("the signature verifies");
    let (header, claims) = input.split_once('.').expect("header and claims");
    let header: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(header).unwrap()).unwrap();
    assert_eq!(header, json!({"alg": "RS256", "typ": "JWT"}));
    serde_json::from_slice(&URL_SAFE_NO_PAD.decode(claims).unwrap()).unwrap()
}

#[test]
fn the_app_jwt_is_rs256_with_github_s_claims() {
    for pem in [TEST_KEY, TEST_KEY_PKCS8] {
        let jwt = app_jwt(42, pem, 1_000_000).unwrap();
        assert_eq!(
            verified_claims(&jwt, TEST_KEY),
            json!({"iat": 999_940, "exp": 1_000_540, "iss": "42"})
        );
    }
}

#[test]
fn a_key_that_is_not_rsa_signs_nothing() {
    for pem in [
        "",
        "not a key",
        "-----BEGIN RSA PRIVATE KEY-----\nAAAA\n-----END RSA PRIVATE KEY-----",
        "-----BEGIN PRIVATE KEY-----\n!!!\n-----END PRIVATE KEY-----",
    ] {
        assert_eq!(app_jwt(1, pem, 0), Err(GitHubError::Key));
    }
}

#[test]
fn credentials_never_show_their_key() {
    let c = Credentials::new(9, TEST_KEY.into());
    let shown = format!("{c:?}");
    assert!(shown.contains('9'));
    assert!(!shown.contains("PRIVATE KEY"));
}

fn mint(permissions: Value, lifetime: i64) -> Value {
    json!({
        "token": "ghs_test",
        "expires_at": (Utc::now() + TimeDelta::seconds(lifetime)).to_rfc3339(),
        "permissions": permissions,
    })
}

#[test]
fn a_read_token_grants_exactly_the_reads_asked_for() {
    let now = Utc::now();
    let ok = |reply: &Value| read_token(reply, &["checks"], now);
    assert_eq!(
        ok(&mint(json!({"checks": "read", "metadata": "read"}), 3000)),
        Ok("ghs_test".into())
    );
    assert_eq!(
        ok(&mint(json!({"checks": "read"}), 3000)),
        Ok("ghs_test".into())
    );
    for refused in [
        mint(json!({"checks": "write"}), 3000),
        mint(json!({"checks": "read", "contents": "read"}), 3000),
        mint(json!({"metadata": "read"}), 3000),
        mint(json!({"checks": "read", "metadata": "write"}), 3000),
        mint(json!({"checks": "read"}), 7200),
        mint(json!({"checks": "read"}), -10),
        json!({"token": "", "expires_at": now.to_rfc3339(), "permissions": {"checks": "read"}}),
        json!({"token": "x"}),
    ] {
        assert_eq!(ok(&refused), Err(GitHubError::Unavailable), "{refused}");
    }
}

fn sign(secret: &str, body: &[u8]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(body);
    format!(
        "sha256={}",
        data_encoding::HEXLOWER.encode(&mac.finalize().into_bytes())
    )
}

#[test]
fn webhook_signatures_are_checked_against_the_body_and_secret() {
    let body = br#"{"action":"created"}"#;
    let header = sign("a-webhook-secret", body);
    assert!(signature_valid(b"a-webhook-secret", body, Some(&header)));
    assert!(signature_valid(
        b"a-webhook-secret",
        body,
        Some(&header.to_uppercase().replacen("SHA256=", "sha256=", 1))
    ));
    assert!(!signature_valid(b"another-secret", body, Some(&header)));
    assert!(!signature_valid(b"a-webhook-secret", b"{}", Some(&header)));
    assert!(!signature_valid(b"a-webhook-secret", body, None));
    assert!(!signature_valid(
        b"a-webhook-secret",
        body,
        Some(&header.replacen("sha256=", "sha1=", 1))
    ));
    assert!(!signature_valid(
        b"a-webhook-secret",
        body,
        Some("sha256=zz")
    ));
    assert!(!signature_valid(b"a-webhook-secret", body, Some("sha256=")));
}

#[test]
fn repositories_come_from_a_project_identity_or_owner_and_name() {
    let r = Repository::parse("github.com/acme/shop.web").unwrap();
    assert_eq!((r.owner.as_str(), r.name.as_str()), ("acme", "shop.web"));
    assert_eq!(
        Repository::parse("acme/shop").unwrap().path(),
        "/repos/acme/shop"
    );
    for bad in [
        "acme",
        "github.com/acme",
        "acme/shop/x",
        "acme/..",
        "acme/sh op",
        "acme/shop?x",
        "/shop",
        "gitlab.com/acme/shop",
    ] {
        assert_eq!(
            Repository::parse(bad),
            Err(GitHubError::Invalid("repository")),
            "{bad}"
        );
    }
}

#[test]
fn installation_rows_belong_to_the_app_and_are_well_formed() {
    let row = json!({"id": 5, "app_id": 7, "account": {"login": "acme", "type": "Organization"},
        "repository_selection": "selected", "suspended_at": null});
    let i = installation(&row, 7).unwrap();
    assert_eq!(i.account, "acme");
    assert_eq!(i.account_type, OwnerType::Organization);
    assert_eq!(i.repositories, RepositorySelection::Selected);
    assert!(!i.suspended);
    let mut suspended = row.clone();
    suspended["suspended_at"] = json!("2026-12-01T00:00:00Z");
    assert!(installation(&suspended, 7).unwrap().suspended);
    assert_eq!(installation(&row, 8), Err(GitHubError::Unavailable));
    for (field, value) in [
        ("id", json!(0)),
        ("repository_selection", json!("some")),
        ("account", json!({"login": "acme", "type": "Bot"})),
    ] {
        let mut bad = row.clone();
        bad[field] = value;
        assert_eq!(
            installation(&bad, 7),
            Err(GitHubError::Unavailable),
            "{field}"
        );
    }
    let mut missing = row;
    missing.as_object_mut().unwrap().remove("suspended_at");
    assert_eq!(installation(&missing, 7), Err(GitHubError::Unavailable));
}

const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

fn run(name: &str, app: &str, sha: &str, status: &str, conclusion: Option<&str>) -> CheckRun {
    CheckRun {
        id: None,
        name: name.into(),
        status: Some(status.into()),
        conclusion: conclusion.map(Into::into),
        head_sha: Some(sha.into()),
        app_slug: Some(app.into()),
        url: None,
    }
}

#[test]
fn a_required_check_passes_only_on_github_actions_runs_of_that_commit() {
    let ok = run("CI", "github-actions", SHA, "completed", Some("success"));
    let of = |runs: &[CheckRun]| RequiredCheckState::of(runs, SHA, "CI");
    assert_eq!(of(&[]), RequiredCheckState::Missing);
    assert_eq!(
        of(&[run(
            "Docs",
            "github-actions",
            SHA,
            "completed",
            Some("success")
        )]),
        RequiredCheckState::Missing
    );
    assert_eq!(of(std::slice::from_ref(&ok)), RequiredCheckState::Passed);
    assert_eq!(
        of(&[
            ok.clone(),
            run("CI", "github-actions", SHA, "in_progress", None)
        ]),
        RequiredCheckState::Pending
    );
    assert_eq!(
        of(&[
            ok.clone(),
            run("CI", "github-actions", SHA, "completed", Some("failure"))
        ]),
        RequiredCheckState::Failed
    );
    // Another App with checks: write cannot report the commit green, nor can a run of another commit.
    assert_eq!(
        of(&[
            ok.clone(),
            run("CI", "other-app", SHA, "completed", Some("success"))
        ]),
        RequiredCheckState::Failed
    );
    let other = "f".repeat(40);
    assert_eq!(
        of(&[
            ok,
            run("CI", "github-actions", &other, "completed", Some("success"))
        ]),
        RequiredCheckState::Failed
    );
    assert_eq!(
        of(&[run(
            "CI",
            "github-actions",
            SHA,
            "completed",
            Some("skipped")
        )]),
        RequiredCheckState::Failed
    );
}

#[test]
fn manifest_codes_carry_only_safe_characters() {
    assert!(valid_code("a1b2-c3_d4"));
    for bad in ["", "a/b", "a?b", "a b", "../x", &"a".repeat(4097)] {
        assert!(!valid_code(bad), "{bad}");
    }
}

#[test]
fn shas_and_check_names_are_checked() {
    assert!(checks::valid_sha(SHA));
    assert!(!checks::valid_sha(&SHA.to_uppercase()));
    assert!(!checks::valid_sha(&SHA[..39]));
    assert!(checks::valid_check_name("CI / test"));
    assert!(!checks::valid_check_name(" CI"));
    assert!(!checks::valid_check_name(""));
    assert!(!checks::valid_check_name(&"x".repeat(256)));
}

#[laravel::test(app = crate::app::testing)]
async fn a_transient_mint_failure_keeps_other_grants_and_allows_retry() {
    use laravel::http::client;
    use orbit_hub_test_support::github::store_app;
    use read_cache::{Permission, ReadCache};

    store_app(TEST_KEY).await;
    let cache = ReadCache::default();
    let repo = Repository::parse("a/shop").unwrap();
    let http = client::fake()
        .with("*/installation", json!({"id": 5}))
        .with(
            "*/access_tokens",
            client::sequence()
                .push(mint(json!({"contents": "read"}), 3500))
                .push(503)
                .push(mint(json!({"checks": "read"}), 3500)),
        )
        .prevent_stray_requests();
    let read = |permission| cache.token(DEFAULT_API, &repo, permission);
    read(Permission::Contents).await.unwrap();
    assert_eq!(
        read(Permission::Checks).await.unwrap_err(),
        GitHubError::Unavailable
    );
    read(Permission::Contents).await.unwrap();
    read(Permission::Checks).await.unwrap();
    http.assert_sent_count(4);
}

#[laravel::test(app = crate::app::testing)]
async fn the_read_cache_tells_a_reused_token_from_a_minted_one() {
    use laravel::http::client;
    use orbit_hub_test_support::github::store_app;
    use read_cache::{Permission, ReadCache, TokenOrigin};

    store_app(TEST_KEY).await;
    let cache = ReadCache::default();
    let repo = Repository::parse("a/shop").unwrap();
    let http = client::fake()
        .with("*/installation", json!({"id": 5}))
        .with("*/access_tokens", mint(json!({"contents": "read"}), 3500))
        .prevent_stray_requests();
    for forgotten in [false, true] {
        if forgotten {
            cache.forget(&repo);
        }
        for expected in [TokenOrigin::Minted, TokenOrigin::Cached] {
            let (_, origin) = cache
                .token_with_origin(DEFAULT_API, &repo, Permission::Contents)
                .await
                .unwrap();
            assert_eq!(origin, expected);
        }
    }
    http.assert_sent_count(4);
}

#[laravel::test(app = crate::app::testing)]
async fn newly_signed_app_jwts_observe_the_same_mint_backoff() {
    use laravel::http::client;
    let http = client::fake()
        .with(
            "*/access_tokens",
            client::response().status(403).header("retry-after", "60"),
        )
        .prevent_stray_requests();
    let credentials = Credentials::new(42, TEST_KEY.to_owned());
    let now = Utc::now().timestamp();
    for timestamp in [now, now + 1] {
        let jwt = credentials.jwt_at(timestamp).await.unwrap();
        let mint = request(
            client::reqwest::Method::POST,
            DEFAULT_API,
            "/app/installations/5/access_tokens",
        )
        .token(jwt);
        assert!(matches!(
            send_for_token(mint).await,
            Err(TokenError::RateLimited(_))
        ));
    }
    http.assert_sent_count(1);
    let snapshot = orbit_github_api::GitHubApi::resolve_current()
        .await
        .snapshot();
    assert_eq!(snapshot.quotas[0].scope, "app:42");
    assert_eq!(snapshot.callers[0].caller, "github.token_mint");
    assert_eq!(snapshot.callers[0].shed, 1);

    // An unbound JWT with the same issuer cannot share or read App 42's backoff bucket.
    let unbound = app_jwt(42, TEST_KEY, now + 2).unwrap();
    let mint = request(
        client::reqwest::Method::POST,
        DEFAULT_API,
        "/app/installations/5/access_tokens",
    )
    .token(unbound);
    assert!(matches!(
        send_for_token(mint).await,
        Err(TokenError::RateLimited(_))
    ));
    http.assert_sent_count(2);
}

/// An account can have more repositories than any number of pages that someone thought of.
#[laravel::test(app = crate::app::testing)]
async fn a_repository_is_public_wherever_the_listing_has_it() {
    use laravel::http::client;
    let credentials = Credentials::new(42, TEST_KEY.to_owned());
    let row = |name: &str, private: bool| json!({"full_name": name, "private": private});
    let listed = async |wanted: &str, last: Value| {
        let mut pages = client::sequence();
        for page in 1..=10 {
            let rows: Vec<_> = (0..100)
                .map(|index| row(&format!("acme/r-{page}-{index}"), false))
                .collect();
            pages = pages.push(json!({"total_count": 1001, "repositories": rows}));
        }
        let http = client::fake()
            .with(
                "*/app/installations?*",
                json!([{
                    "id": 5, "app_id": 42, "account": {"login": "acme", "type": "Organization"},
                    "repository_selection": "all", "suspended_at": null,
                }]),
            )
            .with("*/access_tokens", mint(json!({"metadata": "read"}), 3500))
            .with(
                "*/installation/repositories?*",
                pages.push(json!({"total_count": 1001, "repositories": [last]})),
            )
            .prevent_stray_requests();
        let wanted = Repository::parse(wanted).unwrap();
        let public = is_public(DEFAULT_API, &credentials, &wanted).await.unwrap();
        let sent: Vec<_> = http
            .sent()
            .iter()
            .map(|request| request.url().to_string())
            .collect();
        assert_eq!(sent.len(), 13);
        (public, sent)
    };
    let (public, sent) = listed("acme/shop", row("acme/shop", false)).await;
    assert!(public);
    let (private, same) = listed("acme/shop", row("acme/shop", true)).await;
    assert!(!private);
    assert_eq!(sent, same);
    // All of the pages are read also for one of the first, so their number tells nothing.
    let (first, same) = listed("acme/r-1-0", row("acme/shop", true)).await;
    assert!(first);
    assert_eq!(sent, same);
    assert!(!listed("acme/absent", row("acme/shop", false)).await.0);
}
