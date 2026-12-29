//! Authorizes a dev Instance's on-demand credential against its current Project and node placement.

use orbit_proto::{
    github_credentials::{Reply, Request, valid_token},
    seal,
};

use super::token::{Access, cached_repository_token};
use super::{GitHubError, Repository};
use crate::db;

pub async fn answer(api: &str, node: &str, request: Request) -> Reply {
    let Ok(id) = i64::try_from(request.instance_id) else {
        return Reply::Denied;
    };
    let repository = match db::github::instance_repository(node, id).await {
        Ok(Some(identity)) => match Repository::parse(&identity) {
            Ok(repository) => repository,
            Err(_) => return Reply::Denied,
        },
        Ok(None) => return Reply::Denied,
        Err(_) => return Reply::Unavailable,
    };
    if request
        .repository_path
        .as_deref()
        .is_some_and(|path| !matches_path(&repository, path))
    {
        return Reply::Denied;
    }
    let Ok(Some(Some(key))) = db::node_seal_key(node).await else {
        return Reply::Unavailable;
    };
    match cached_repository_token(api, &repository, Access::Write).await {
        Ok(token) if valid_token(&token.token) => seal::seal(&key, token.token.as_bytes())
            .map(Reply::SealedToken)
            .unwrap_or(Reply::Unavailable),
        Err(GitHubError::Missing | GitHubError::NotInstalled) => Reply::Denied,
        Ok(_) | Err(_) => Reply::Unavailable,
    }
}

fn matches_path(repository: &Repository, path: &str) -> bool {
    let Some((owner, name)) = path.trim_matches('/').split_once('/') else {
        return false;
    };
    if !repository.owner.eq_ignore_ascii_case(owner) {
        return false;
    }
    let bytes = name.as_bytes();
    name.eq_ignore_ascii_case(&repository.name)
        || bytes
            .split_at_checked(repository.name.len())
            .is_some_and(|(stem, suffix)| {
                stem.eq_ignore_ascii_case(repository.name.as_bytes())
                    && suffix.eq_ignore_ascii_case(b".git")
            })
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use chrono::Utc;
    use laravel::Application;
    use serde_json::json;

    use super::*;
    use crate::api::tests::instance_on;
    use crate::github::{
        tests::TEST_KEY,
        token::cache_tests::{FakeGitHub, store_app},
    };

    async fn dev_node() -> seal::SealKey {
        // Agents from before the identities, which ask under their nodes' names.
        for node in ["dev", "other"] {
            db::insert_node(node, "h", &["app-dev".into()], Utc::now())
                .await
                .unwrap();
            db::node_wire::test_legacy(node, None).await;
        }
        let key = seal::SealKey::generate();
        db::record_seal_key("dev", &key.public()).await.unwrap();
        key
    }

    fn request(id: i64, path: Option<&str>) -> Request {
        Request {
            instance_id: id.try_into().unwrap(),
            repository_path: path.map(str::to_owned),
        }
    }

    async fn token(api: &str, key: &seal::SealKey, instance: i64, path: Option<&str>) -> String {
        match answer(api, "dev", request(instance, path)).await {
            Reply::SealedToken(token) => {
                String::from_utf8(key.open_sealed(&token).unwrap()).unwrap()
            }
            Reply::Denied => panic!("the assigned Instance's repository was refused"),
            Reply::Unavailable => panic!("the fake GitHub token was unavailable"),
        }
    }

    #[laravel::test(app = crate::app::testing)]
    async fn a_creating_instance_gets_write_access_to_its_project_only(_app: Application) {
        let key = dev_node().await;
        let shop = instance_on("dev", "shop", "laravel-app", "creating").await;
        let github = FakeGitHub::start();
        store_app(TEST_KEY).await;

        assert_eq!(
            token(&github.api, &key, shop, Some("A/SHOP.git/")).await,
            "ghs_test_1"
        );
        assert_eq!(
            github.mints(),
            [json!({"repositories": ["shop"], "permissions": {
                "contents": "write", "pull_requests": "write"
            }})]
        );
    }

    #[laravel::test(app = crate::app::testing)]
    async fn the_relay_refuses_a_foreign_repo_node_or_inbox(app: Application) {
        let key = dev_node().await;
        let shop = instance_on("dev", "shop", "laravel-app", "active").await;
        let other = instance_on("dev", "other", "laravel-app", "active").await;
        let github = FakeGitHub::start();
        store_app(TEST_KEY).await;
        let state = app.resolve::<crate::AppState>().await;
        let prefix = state.subject_prefix.as_ref();
        let mut headers = async_nats::HeaderMap::new();
        headers.insert(orbit_proto::github_credentials::REQUEST_HEADER, "1");
        let relay = |node: &str, inbox: &str, request: Request| async_nats::Message {
            subject: orbit_proto::subject::object_read(prefix, node).into(),
            reply: Some(inbox.to_owned().into()),
            payload: serde_json::to_vec(&request).unwrap().into(),
            headers: Some(headers.clone()),
            status: None,
            description: None,
            length: 0,
        };
        let nats = &state.nats;
        let api = github.api.as_str();
        let ask = |msg| async move {
            let mut requests = orbit_hub_core::node_requests::NodeRequests::fixture(
                nats,
                orbit_proto::subject::object_read_all(prefix),
                [msg],
            );
            let request = requests.next().await?;
            crate::objects::answer(
                nats,
                prefix,
                Some((api, |api, node, request| {
                    Box::pin(answer(api, node, request))
                })),
                None,
                &request,
            )
            .await
            .unwrap()
        };
        for request in [
            relay("dev", "_INBOX.dev.a", request(shop, Some("a/other"))),
            relay("dev", "_INBOX.dev.a", request(other, Some("a/shop.git"))),
            relay("other", "_INBOX.other.a", request(shop, None)),
        ] {
            let (_, payload) = ask(request).await.unwrap();
            assert!(matches!(
                serde_json::from_slice(&payload).unwrap(),
                Reply::Denied
            ));
        }
        let stolen = relay("dev", "_INBOX.other.a", request(shop, None));
        assert!(ask(stolen).await.is_none());
        assert!(github.mints().is_empty());

        let valid = relay("dev", "_INBOX.dev.a", request(shop, None));
        let (_, payload) = ask(valid).await.unwrap();
        assert!(!payload.windows(4).any(|chunk| chunk == b"ghs_"));
        let Reply::SealedToken(sealed) = serde_json::from_slice(&payload).unwrap() else {
            panic!("the assigned node should receive a sealed token");
        };
        assert!(seal::SealKey::generate().open_sealed(&sealed).is_err());
        assert_eq!(key.open_sealed(&sealed).unwrap(), b"ghs_test_1");
    }

    #[laravel::test(app = crate::app::testing)]
    #[ignore = "requires ORBIT_TEST_NATS_SERVER"]
    async fn live_nats_an_authenticated_agent_gets_a_sealed_reply_over_core_nats(
        _app: Application,
    ) {
        use nkeys::KeyPair;

        use orbit_proto::{github_credentials as wire, subject};

        let dev_key = KeyPair::new_user();
        let other_key = KeyPair::new_user();
        let live =
            crate::nats_auth::tests::Live::start(&[("dev", &dev_key), ("other", &other_key)]).await;
        let key = dev_node().await;
        let shop = instance_on("dev", "shop", "laravel-app", "active").await;
        let github = FakeGitHub::start();
        store_app(TEST_KEY).await;

        let app_state = live.hub.clone();
        let requests = crate::objects::node_requests(&app_state, "alt")
            .await
            .unwrap();
        app_state.flush().await.unwrap();
        let api = github.api.clone();
        let relay = laravel::task::spawn(async move {
            crate::objects::relay(
                app_state,
                "alt",
                Some((&api, |api, node, request| {
                    Box::pin(answer(api, node, request))
                })),
                None,
                requests,
            )
            .await
        });

        let dev = live.node("dev", &dev_key).await;
        let other = live.node("other", &other_key).await;
        let mut headers = async_nats::HeaderMap::new();
        headers.insert(wire::REQUEST_HEADER, wire::VERSION);
        let body = serde_json::to_vec(&request(shop, Some("a/shop.git"))).unwrap();
        let denied = other
            .request_with_headers(
                subject::object_read("alt", "other"),
                headers.clone(),
                body.clone().into(),
            )
            .await
            .unwrap();
        assert!(matches!(
            serde_json::from_slice(&denied.payload).unwrap(),
            Reply::Denied
        ));
        let answer = dev
            .request_with_headers(subject::object_read("alt", "dev"), headers, body.into())
            .await
            .unwrap();
        let Reply::SealedToken(sealed) = serde_json::from_slice(&answer.payload).unwrap() else {
            panic!("the authenticated node should receive a sealed token");
        };
        assert_eq!(key.open_sealed(&sealed).unwrap(), b"ghs_test_1");
        assert_eq!(github.mints().len(), 1);
        assert!(live.violations().is_empty());
        relay.abort();
    }

    #[laravel::test(app = crate::app::testing)]
    async fn github_credentials_hit_the_cache_and_refresh_after_sleep(_app: Application) {
        let key = dev_node().await;
        let shop = instance_on("dev", "shop", "laravel-app", "active").await;
        let github = FakeGitHub::start();
        store_app(TEST_KEY).await;
        let first = token(&github.api, &key, shop, Some("a/shop.git")).await;
        assert_eq!(token(&github.api, &key, shop, None).await, first);
        assert_eq!(github.mints().len(), 1);
        db::instances::set_power(shop, db::instances::power::ASLEEP, Utc::now())
            .await
            .unwrap();
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(45 * 60)).await;
        tokio::time::resume();
        assert_eq!(github.mints().len(), 1);
        db::instances::set_power(shop, db::instances::power::AWAKE, Utc::now())
            .await
            .unwrap();
        assert_ne!(token(&github.api, &key, shop, None).await, first);
        assert_eq!(github.mints().len(), 2);
    }
}
