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
        db::insert_node("dev", "h", &["app-dev".into()], Utc::now())
            .await
            .unwrap();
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
    async fn a_foreign_repository_or_node_gets_no_token(app: Application) {
        let key = dev_node().await;
        let shop = instance_on("dev", "shop", "laravel-app", "active").await;
        let other = instance_on("dev", "other", "laravel-app", "active").await;
        let github = FakeGitHub::start();
        store_app(TEST_KEY).await;
        let mut state = (*app.resolve::<crate::AppState>().await).clone();
        state.github_api = github.api.as_str().into();
        crate::objects::answer_nodes(&state, |api, node, request| {
            Box::pin(answer(api, node, request))
        });
        let ask = async |from: &str, node: &str, request: Request| {
            let subject = orbit_bus_proto::fleet::to_hub(orbit_proto::ask::GITHUB_CREDENTIAL, node);
            let from = orbit_bus_proto::Principal::Node(from.into());
            let body = serde_json::to_vec(&request).unwrap().into();
            state
                .asks
                .answer(&subject, &from, Default::default(), body)
                .await
        };
        for (node, request) in [
            ("dev", request(shop, Some("a/other"))),
            ("dev", request(other, Some("a/shop.git"))),
            ("other", request(shop, None)),
        ] {
            let payload = ask(node, node, request).await.unwrap();
            assert!(matches!(
                serde_json::from_slice(&payload).unwrap(),
                Reply::Denied
            ));
        }
        assert!(ask("other", "dev", request(shop, None)).await.is_err());
        assert!(github.mints().is_empty());

        let payload = ask("dev", "dev", request(shop, None)).await.unwrap();
        assert!(!payload.windows(4).any(|chunk| chunk == b"ghs_"));
        let Reply::SealedToken(sealed) = serde_json::from_slice(&payload).unwrap() else {
            panic!("the assigned node should receive a sealed token");
        };
        assert!(seal::SealKey::generate().open_sealed(&sealed).is_err());
        assert_eq!(key.open_sealed(&sealed).unwrap(), b"ghs_test_1");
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
