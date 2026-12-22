mod assets;
pub mod baseline;
pub mod chromium;
pub mod manifest;
pub mod signing;

pub use assets::{Binary, Download, Platform};
pub use chromium::{
    ChromiumDiscovery, ChromiumInspection, ChromiumPinFile, ChromiumPinPolicy,
    ChromiumPublishError, ChromiumVerificationError, DownloadedUpstreamTarball,
    ExistingChromiumRelease, PublishedChromiumAsset, UpstreamDownloadError,
    VerifiedChromiumRelease,
};
pub use signing::{
    ArtifactDownloadError, CHECKS_VERDICT_JOB_NAME, DownloadedArtifactZip,
    OPERATOR_SIGNING_REPOSITORY, PolarRevalidation, ProductContract, ProductDiscovery,
    REQUIRED_CHECKS_JOB_NAME, SigningInspection, SigningProduct, SigningSettledWatermarks,
    SigningVerificationError, SigningWatermark, VAULT_SIGNING_REPOSITORY, VerifiedCiSigningInput,
    evaluate_commander_ios_revalidation, evaluate_ios_product_revalidation,
};

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use laravel::http::{StatusCode, client::reqwest::Method};

use super::checks::{RequiredCheckState, check_runs, valid_check_name, valid_sha};
use super::repository::{CANDIDATES, Commit, repository_installation, repository_read_token};
use super::{
    Credentials, GitHubError, PAGE_SIZE, PAGES, Repository, Result, ok_json, request, send,
};

pub const DEFAULT_REPOSITORY: &str = "hardimpactdev/orbit";
pub const DEFAULT_CHECK: &str = "Required checks";
pub const BRANCH: &str = "main";
pub const BUILDS_TAG: &str = "builds-main";
pub const CHECK_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Clone, Debug)]
pub struct Settings {
    repository: Repository,
    pub check: String,
}

impl Settings {
    pub fn new(repository: &str, check: String) -> Result<Self> {
        if !valid_check_name(&check) {
            return Err(GitHubError::Invalid("check name"));
        }
        Ok(Self {
            repository: Repository::parse(repository)?,
            check,
        })
    }

    pub fn matches_repository(&self, repository: &str) -> bool {
        repository.split_once('/').is_some_and(|(owner, name)| {
            self.repository.owner.eq_ignore_ascii_case(owner)
                && self.repository.name.eq_ignore_ascii_case(name)
        })
    }

    pub async fn inspect(
        &self,
        api: &str,
        deployed: &str,
        failed: &HashSet<String>,
    ) -> Result<Inspection> {
        Source::open(self, api)
            .await?
            .inspect(Binary::Gateway, Some(deployed), failed)
            .await
    }

    /// The newest first-parent commit on main with a verified check result and an agent build.
    pub async fn latest_green_agent(&self, api: &str) -> Result<Option<String>> {
        self.newer_green_agent(api, None).await
    }

    /// Finds the newest green agent build that advances the last rolled-out commit.
    pub async fn newer_green_agent(
        &self,
        api: &str,
        previous: Option<&str>,
    ) -> Result<Option<String>> {
        Ok(Source::open(self, api)
            .await?
            .inspect(
                Binary::Agent(Platform::LinuxX86_64),
                previous,
                &HashSet::new(),
            )
            .await?
            .green)
    }

    /// The newest first-parent commit on main with a verified check result and an `orbit-dns` build. CI publishes
    /// `orbit-dns` only when it changes, so its newest build is found on its own, never next to the agent's.
    pub async fn latest_green_dns(&self, api: &str) -> Result<Option<String>> {
        Ok(Source::open(self, api)
            .await?
            .inspect(Binary::Dns, None, &HashSet::new())
            .await?
            .green)
    }

    /// The newest first-parent commit on main with a verified check result and a Linux Station build.
    pub async fn latest_green_station(&self, api: &str) -> Result<Option<String>> {
        self.newer_green_station(api, None).await
    }

    /// Finds the newest green Linux Station build that advances the last active commit.
    pub async fn newer_green_station(
        &self,
        api: &str,
        previous: Option<&str>,
    ) -> Result<Option<String>> {
        Ok(Source::open(self, api)
            .await?
            .inspect(
                Binary::Station(Platform::LinuxX86_64),
                previous,
                &HashSet::new(),
            )
            .await?
            .green)
    }

    pub async fn manual_is_older(&self, api: &str, target: &str, current: &str) -> Result<bool> {
        let source = Source::open(self, api).await?;
        if source.descends_from(current, target).await? {
            return Ok(true);
        }
        Ok(source
            .inspect(Binary::Gateway, Some(target), &HashSet::new())
            .await?
            .green
            .is_some())
    }

    /// Returns whether `commit` equals `base` or descends from `base` on protected `refs/heads/main`.
    ///
    /// First confirms `commit` is reachable on `refs/heads/main` (without sending `base` to GitHub
    /// if `commit` is not on `main`). When `commit` is on `main` and `base` is not yet present on
    /// GitHub (`404 Not Found` on `/compare`), returns `Ok(false)` cleanly; transient GitHub errors
    /// propagate as `Err(GitHubError::Unavailable)` so callers defer with retry.
    pub async fn is_same_or_descendant_on_main(
        &self,
        api: &str,
        commit: &str,
        base: &str,
    ) -> Result<bool> {
        if !valid_sha(commit) || !valid_sha(base) {
            return Err(GitHubError::Invalid("commit"));
        }
        let source = Source::open(self, api).await?;
        let source = &source;
        let rows = source.commits(&format!("refs/heads/{BRANCH}")).await?;
        is_same_or_descendant_on_main_with(
            &rows,
            commit,
            base,
            |head, ancestor| async move { source.descends_from(&head, &ancestor).await },
            |head, ancestor| async move { source.descends_from_optional_base(&head, &ancestor).await },
        )
        .await
    }
}

struct Source<'a> {
    settings: &'a Settings,
    api: &'a str,
    token: String,
}

async fn token_for_repository(
    repository: &Repository,
    api: &str,
    permissions: &[&str],
) -> Result<String> {
    let credentials = Credentials::stored().await?;
    let installation = repository_installation(api, &credentials, repository).await?;
    repository_read_token(api, &credentials, installation, repository, permissions).await
}

async fn token(settings: &Settings, api: &str, permissions: &[&str]) -> Result<String> {
    token_for_repository(&settings.repository, api, permissions).await
}

impl<'a> Source<'a> {
    async fn open(settings: &'a Settings, api: &'a str) -> Result<Self> {
        Self::open_with(settings, api, &["contents", "checks"]).await
    }

    async fn open_with(settings: &'a Settings, api: &'a str, permissions: &[&str]) -> Result<Self> {
        Ok(Self {
            settings,
            api,
            token: token(settings, api, permissions).await?,
        })
    }

    async fn commits(&self, start: &str) -> Result<Vec<Commit>> {
        let path = format!("{}/commits", self.settings.repository.path());
        let reply = send(
            request(Method::GET, self.api, &path)
                .token(&self.token)
                .query([("sha", start)])
                .query([("per_page", PAGE_SIZE)]),
        )
        .await?;
        serde_json::from_value(ok_json(&reply)?).map_err(|_| GitHubError::Unavailable)
    }

    async fn inspect(
        &self,
        binary: Binary,
        deployed: Option<&str>,
        failed: &HashSet<String>,
    ) -> Result<Inspection> {
        let builds = assets::Builds::open(self.settings, self.api, self.token.clone()).await?;
        newest_green(
            |start| async move { self.commits(&start).await },
            deployed,
            |sha| !failed.contains(sha) && builds.contains(binary, sha),
            |sha| async move { self.passed(&sha).await },
            |sha, base| async move { self.descends_from(&sha, &base).await },
        )
        .await
    }

    async fn passed(&self, sha: &str) -> Result<bool> {
        let runs = check_runs(
            self.api,
            &self.token,
            &self.settings.repository,
            sha,
            &self.settings.check,
        )
        .await?;
        Ok(RequiredCheckState::of(&runs, sha, &self.settings.check) == RequiredCheckState::Passed)
    }

    async fn descends_from(&self, head: &str, base: &str) -> Result<bool> {
        self.compare_descends_from(head, base, UnknownBase::Unavailable)
            .await
    }

    async fn descends_from_optional_base(&self, head: &str, base: &str) -> Result<bool> {
        self.compare_descends_from(head, base, UnknownBase::NotAncestor)
            .await
    }

    async fn compare_descends_from(
        &self,
        head: &str,
        base: &str,
        unknown_base: UnknownBase,
    ) -> Result<bool> {
        if !valid_sha(head) || !valid_sha(base) {
            return Err(GitHubError::Invalid("commit"));
        }
        let path = format!(
            "{}/compare/{base}...{head}",
            self.settings.repository.path()
        );
        let reply = send(
            request(Method::GET, self.api, &path)
                .token(&self.token)
                .query([("per_page", 1)]),
        )
        .await?;
        parse_compare_descends_from(&reply, base, unknown_base)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum UnknownBase {
    Unavailable,
    NotAncestor,
}

fn parse_compare_descends_from(
    reply: &super::Answer,
    base: &str,
    unknown_base: UnknownBase,
) -> Result<bool> {
    if unknown_base == UnknownBase::NotAncestor && reply.status() == StatusCode::NOT_FOUND {
        return Ok(false);
    }
    let data = ok_json(reply)?;
    let merge_base = data["merge_base_commit"]["sha"]
        .as_str()
        .filter(|sha| valid_sha(sha));
    if data["base_commit"]["sha"] != base || merge_base.is_none() {
        return Err(GitHubError::Unavailable);
    }
    match data["status"].as_str() {
        Some("ahead") if merge_base == Some(base) => Ok(true),
        Some("behind" | "identical" | "diverged") => Ok(false),
        _ => Err(GitHubError::Unavailable),
    }
}

async fn is_same_or_descendant_on_main_with<DM, MF, DB, BF>(
    main_rows: &[Commit],
    commit: &str,
    base: &str,
    descends_main: DM,
    descends_base: DB,
) -> Result<bool>
where
    DM: FnOnce(String, String) -> MF,
    MF: Future<Output = Result<bool>>,
    DB: FnOnce(String, String) -> BF,
    BF: Future<Output = Result<bool>>,
{
    let main_head = main_rows
        .first()
        .map(|row| row.sha.as_str())
        .filter(|sha| valid_sha(sha))
        .ok_or(GitHubError::Unavailable)?;

    // First prove `commit` is reachable on protected `refs/heads/main`.
    let on_main = if commit == main_head || main_rows.iter().any(|row| row.sha == commit) {
        true
    } else {
        descends_main(main_head.to_owned(), commit.to_owned()).await?
    };
    if !on_main {
        return Ok(false);
    }
    if commit == base {
        return Ok(true);
    }
    descends_base(commit.to_owned(), base.to_owned()).await
}

#[derive(Debug)]
pub struct Inspection {
    pub head: String,
    pub green: Option<String>,
}

/// GitHub includes merged branches in commit listings. Follow links, restarting each
/// page at the missing first parent so neither side commits nor a moving main change the walk.
async fn newest_green<C, P, D>(
    mut page: impl FnMut(String) -> C,
    deployed: Option<&str>,
    eligible: impl Fn(&str) -> bool,
    mut passed: impl FnMut(String) -> P,
    descends: impl FnOnce(String, String) -> D,
) -> Result<Inspection>
where
    C: Future<Output = Result<Vec<Commit>>> + Send,
    P: Future<Output = Result<bool>> + Send,
    D: Future<Output = Result<bool>> + Send,
{
    let mut rows = page(format!("refs/heads/{BRANCH}")).await?;
    let head = rows.first().ok_or(GitHubError::Unavailable)?.sha.clone();
    let mut at = head.clone();
    let mut inspection = Inspection { head, green: None };
    let mut seen = HashSet::new();
    let mut checks = 0;
    for number in 1..=PAGES {
        if rows.len() > PAGE_SIZE || rows.first().is_none_or(|row| row.sha != at) {
            return Err(GitHubError::Unavailable);
        }
        let mut parents = HashMap::new();
        for row in rows {
            if !valid_sha(&row.sha)
                || row.parents.iter().any(|parent| !valid_sha(&parent.sha))
                || parents
                    .insert(row.sha, row.parents.into_iter().next())
                    .is_some()
            {
                return Err(GitHubError::Unavailable);
            }
        }
        while let Some(parent) = parents.remove(&at) {
            if deployed == Some(&at) {
                return Ok(inspection);
            }
            if !seen.insert(at.clone()) {
                return Err(GitHubError::Unavailable);
            }
            // The publisher retains 20 builds per binary. Unbuilt commits cost no checks.
            if eligible(&at) {
                if passed(at.clone()).await? {
                    // A side deployment may be absent from these pages. If the newest
                    // green commit doesn't descend from it, no earlier ancestor can.
                    if let Some(base) = deployed
                        && !descends(at.clone(), base.into()).await?
                    {
                        return Ok(inspection);
                    }
                    inspection.green = Some(at);
                    return Ok(inspection);
                }
                checks += 1;
                if checks == CANDIDATES {
                    return Ok(inspection);
                }
            }
            let Some(parent) = parent else {
                return Ok(inspection);
            };
            at = parent.sha;
        }
        if deployed == Some(&at) || number == PAGES {
            break;
        }
        rows = page(at.clone()).await?;
    }
    Ok(inspection)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::repository::Parent;

    const HEAD: &str = "1111111111111111111111111111111111111111";
    const SIDE: &str = "2222222222222222222222222222222222222222";
    const FAILED: &str = "3333333333333333333333333333333333333333";
    const GREEN: &str = "4444444444444444444444444444444444444444";
    const DEPLOYED: &str = "5555555555555555555555555555555555555555";

    fn commit(sha: &str, parents: &[&str]) -> Commit {
        Commit {
            sha: sha.into(),
            parents: parents
                .iter()
                .map(|sha| Parent { sha: (*sha).into() })
                .collect(),
        }
    }

    #[laravel::test(app = crate::app::testing)]
    async fn selective_agent_build_survives_27_unbuilt_first_parents() {
        use axum::{Json, Router, extract::Query, routing::get};
        use laravel::http::client;
        use serde_json::json;

        // Both builds span asset pages. Only the Gateway has another (excluded) build at HEAD.
        let assets = async |Query(query): Query<HashMap<String, usize>>| {
            let agent = format!("orbit-agent-{GREEN}-linux-x86_64.tar.gz");
            let gateway = format!("orbit-gateway-{GREEN}-linux-x86_64");
            let excluded = format!("orbit-gateway-{HEAD}-linux-x86_64");
            let names = match query["page"] {
                1 => {
                    let mut names: Vec<_> = (0..96).map(|i| format!("other-{i}")).collect();
                    names.extend([agent, gateway, format!("{excluded}.sha256"), excluded]);
                    names
                }
                2 => vec![format!("{agent}.sha256"), format!("{gateway}.sha256")],
                _ => panic!("unexpected asset page"),
            };
            Json(names.into_iter().enumerate().map(|(i, name)| json!({
                "name": name, "id": query["page"] * 100 + i, "size": 1, "state": "uploaded"
            })).collect::<Vec<_>>())
        };
        let routes = Router::new()
            .route(
                "/repos/a/shop/releases/tags/builds-main",
                get(async || Json(json!({"id": 5}))),
            )
            .route("/repos/a/shop/releases/5/assets", get(assets));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });

        let mut history = vec![json!({"sha": GREEN, "parents": [{"sha": DEPLOYED}]})];
        for i in 0..27 {
            let sha = if i == 26 {
                HEAD.into()
            } else {
                format!("{i:040x}")
            };
            history.push(json!({"sha": sha, "parents": [{"sha": history[i]["sha"]}]}));
        }
        history.reverse();
        let http = client::fake()
            .with("*/repos/a/shop/commits?*", json!(history))
            .with(&format!("*/commits/{GREEN}/check-runs?*"), json!({
                "total_count": 1, "check_runs": [{"name": DEFAULT_CHECK, "app": {"slug": "github-actions"},
                    "head_sha": GREEN, "status": "completed", "conclusion": "success"}]
            }))
            .with(&format!("*/compare/{DEPLOYED}...{GREEN}?*"), json!({
                "base_commit": {"sha": DEPLOYED}, "merge_base_commit": {"sha": DEPLOYED}, "status": "ahead"
            }))
            .prevent_stray_requests();
        let settings = Settings::new("a/shop", DEFAULT_CHECK.into()).unwrap();
        let source = Source {
            settings: &settings,
            api: &api,
            token: "fixture".into(),
        };
        for (binary, failed) in [
            (Binary::Agent(Platform::LinuxX86_64), HashSet::new()),
            (Binary::Gateway, HashSet::from([HEAD.into()])),
        ] {
            let result = source
                .inspect(binary, Some(DEPLOYED), &failed)
                .await
                .unwrap();
            assert_eq!(result.head, HEAD);
            assert_eq!(result.green.as_deref(), Some(GREEN));
        }
        http.assert_sent_count(6); // One history, check and comparison request per binary.
    }

    #[laravel::test(app = crate::app::testing)]
    async fn selective_station_build_discovers_green_linux_station_on_main() {
        use axum::{Json, Router, extract::Query, routing::get};
        use laravel::http::client;
        use serde_json::json;

        // HEAD has a broken zero-byte station tarball; FAILED has a valid pair but failed check;
        // GREEN has a complete valid Linux Station pair spanning pages 1 & 2.
        let assets = async |Query(query): Query<HashMap<String, usize>>| {
            let head_station = format!("orbit-station-{HEAD}-linux-x86_64.tar.gz");
            let failed_station = format!("orbit-station-{FAILED}-linux-x86_64.tar.gz");
            let green_station = format!("orbit-station-{GREEN}-linux-x86_64.tar.gz");
            let entries: Vec<(String, u64)> = match query["page"] {
                1 => {
                    let mut list: Vec<(String, u64)> =
                        (0..95).map(|i| (format!("other-{i}"), 1)).collect();
                    list.extend([
                        (head_station.clone(), 0),
                        (format!("{head_station}.sha256"), 100),
                        (failed_station.clone(), 1024),
                        (format!("{failed_station}.sha256"), 100),
                        (green_station, 2048),
                    ]);
                    list
                }
                2 => vec![(format!("{green_station}.sha256"), 100)],
                _ => panic!("unexpected asset page"),
            };
            Json(
                entries
                    .into_iter()
                    .enumerate()
                    .map(|(i, (name, size))| {
                        json!({
                            "name": name,
                            "id": query["page"] * 100 + i,
                            "size": size,
                            "state": "uploaded"
                        })
                    })
                    .collect::<Vec<_>>(),
            )
        };
        let routes = Router::new()
            .route(
                "/repos/a/shop/releases/tags/builds-main",
                get(async || Json(json!({"id": 9}))),
            )
            .route("/repos/a/shop/releases/9/assets", get(assets));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });

        let history = vec![
            json!({"sha": HEAD, "parents": [{"sha": FAILED}]}),
            json!({"sha": FAILED, "parents": [{"sha": GREEN}]}),
            json!({"sha": GREEN, "parents": [{"sha": DEPLOYED}]}),
            json!({"sha": DEPLOYED, "parents": []}),
        ];
        let http = client::fake()
            .with("*/repos/a/shop/commits?*", json!(history))
            .with(
                &format!("*/commits/{FAILED}/check-runs?*"),
                json!({
                    "total_count": 1,
                    "check_runs": [{
                        "name": DEFAULT_CHECK,
                        "app": {"slug": "github-actions"},
                        "head_sha": FAILED,
                        "status": "completed",
                        "conclusion": "failure"
                    }]
                }),
            )
            .with(
                &format!("*/commits/{GREEN}/check-runs?*"),
                json!({
                    "total_count": 1,
                    "check_runs": [{
                        "name": DEFAULT_CHECK,
                        "app": {"slug": "github-actions"},
                        "head_sha": GREEN,
                        "status": "completed",
                        "conclusion": "success"
                    }]
                }),
            )
            .with(
                &format!("*/compare/{DEPLOYED}...{GREEN}?*"),
                json!({
                    "base_commit": {"sha": DEPLOYED},
                    "merge_base_commit": {"sha": DEPLOYED},
                    "status": "ahead"
                }),
            )
            .prevent_stray_requests();

        let settings = Settings::new("a/shop", DEFAULT_CHECK.into()).unwrap();
        let source = Source {
            settings: &settings,
            api: &api,
            token: "fixture".into(),
        };

        // Without previous commit: skips HEAD (0-byte asset) and FAILED (red check), picks GREEN.
        let latest = source
            .inspect(
                Binary::Station(Platform::LinuxX86_64),
                None,
                &HashSet::new(),
            )
            .await
            .unwrap();
        assert_eq!(latest.head, HEAD);
        assert_eq!(latest.green.as_deref(), Some(GREEN));

        // With previous = DEPLOYED: verifies GREEN descends from DEPLOYED.
        let newer = source
            .inspect(
                Binary::Station(Platform::LinuxX86_64),
                Some(DEPLOYED),
                &HashSet::new(),
            )
            .await
            .unwrap();
        assert_eq!(newer.green.as_deref(), Some(GREEN));

        // With previous = GREEN: stops at GREEN and returns None (already up to date).
        let up_to_date = source
            .inspect(
                Binary::Station(Platform::LinuxX86_64),
                Some(GREEN),
                &HashSet::new(),
            )
            .await
            .unwrap();
        assert_eq!(up_to_date.green, None);
        http.assert_sent_count(9);
    }

    #[laravel::test(app = crate::app::testing)]
    async fn selective_dns_build_is_discovered_independently_of_the_agent() {
        use axum::{Json, Router, routing::get};
        use laravel::http::client;
        use serde_json::json;

        // HEAD changed only the agent, so CI published no `orbit-dns` there; GREEN published both.
        let assets = async || {
            let names = [
                format!("orbit-agent-{HEAD}-linux-x86_64.tar.gz"),
                format!("orbit-agent-{HEAD}-linux-x86_64.tar.gz.sha256"),
                format!("orbit-dns-{GREEN}-linux-x86_64"),
                format!("orbit-dns-{GREEN}-linux-x86_64.sha256"),
                format!("orbit-agent-{GREEN}-linux-x86_64.tar.gz"),
                format!("orbit-agent-{GREEN}-linux-x86_64.tar.gz.sha256"),
            ];
            Json(
                names
                    .into_iter()
                    .enumerate()
                    .map(|(i, name)| json!({"name": name, "id": i, "size": 1, "state": "uploaded"}))
                    .collect::<Vec<_>>(),
            )
        };
        let routes = Router::new()
            .route(
                "/repos/a/shop/releases/tags/builds-main",
                get(async || Json(json!({"id": 7}))),
            )
            .route("/repos/a/shop/releases/7/assets", get(assets));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });

        let passed = |sha: &str| {
            json!({
                "total_count": 1,
                "check_runs": [{
                    "name": DEFAULT_CHECK,
                    "app": {"slug": "github-actions"},
                    "head_sha": sha,
                    "status": "completed",
                    "conclusion": "success"
                }]
            })
        };
        let _http = client::fake()
            .with(
                "*/repos/a/shop/commits?*",
                json!([
                    {"sha": HEAD, "parents": [{"sha": GREEN}]},
                    {"sha": GREEN, "parents": []},
                ]),
            )
            .with(&format!("*/commits/{HEAD}/check-runs?*"), passed(HEAD))
            .with(&format!("*/commits/{GREEN}/check-runs?*"), passed(GREEN))
            .prevent_stray_requests();
        let settings = Settings::new("a/shop", DEFAULT_CHECK.into()).unwrap();
        let source = Source {
            settings: &settings,
            api: &api,
            token: "fixture".into(),
        };
        for (binary, green) in [
            (Binary::Dns, GREEN),
            (Binary::Agent(Platform::LinuxX86_64), HEAD),
        ] {
            let found = source.inspect(binary, None, &HashSet::new()).await.unwrap();
            assert_eq!(found.green.as_deref(), Some(green), "{binary:?}");
        }
        let gateway = source
            .inspect(Binary::Gateway, None, &HashSet::new())
            .await
            .unwrap();
        assert_eq!(gateway.green, None);
    }

    /// Serves `builds-main` (when `main` holds assets) beside a `builds-rehearsal` release that publishes every
    /// binary at HEAD, and counts each request that reaches the rehearsal release.
    async fn builds_beside_rehearsal(
        main: Option<Vec<String>>,
    ) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use axum::{Json, Router, routing::get};
        use serde_json::json;
        use std::sync::{Arc, atomic::AtomicUsize, atomic::Ordering};

        let listing = |names: Vec<String>| {
            Json(
                names
                    .into_iter()
                    .enumerate()
                    .map(|(i, name)| json!({"name": name, "id": i, "size": 1, "state": "uploaded"}))
                    .collect::<Vec<_>>(),
            )
        };
        let rehearsal: Vec<String> = [
            Binary::Gateway,
            Binary::Dns,
            Binary::Agent(Platform::LinuxX86_64),
            Binary::Station(Platform::LinuxX86_64),
        ]
        .into_iter()
        .flat_map(|binary| {
            let name = binary.asset(HEAD);
            [format!("{name}.sha256"), name]
        })
        .collect();
        let hits = Arc::new(AtomicUsize::new(0));
        let (tag_hits, asset_hits) = (hits.clone(), hits.clone());
        let mut routes = Router::new()
            .route(
                "/repos/a/shop/releases/tags/builds-rehearsal",
                get(async move || {
                    tag_hits.fetch_add(1, Ordering::SeqCst);
                    Json(json!({"id": 6}))
                }),
            )
            .route(
                "/repos/a/shop/releases/6/assets",
                get(async move || {
                    asset_hits.fetch_add(1, Ordering::SeqCst);
                    listing(rehearsal.clone())
                }),
            );
        if let Some(main) = main {
            routes = routes
                .route(
                    "/repos/a/shop/releases/tags/builds-main",
                    get(async || Json(json!({"id": 5}))),
                )
                .route(
                    "/repos/a/shop/releases/5/assets",
                    get(move || std::future::ready(listing(main.clone()))),
                );
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
        (api, hits)
    }

    fn passed_check(sha: &str) -> serde_json::Value {
        serde_json::json!({
            "total_count": 1,
            "check_runs": [{
                "name": DEFAULT_CHECK,
                "app": {"slug": "github-actions"},
                "head_sha": sha,
                "status": "completed",
                "conclusion": "success"
            }]
        })
    }

    const BINARIES: [Binary; 4] = [
        Binary::Gateway,
        Binary::Dns,
        Binary::Agent(Platform::LinuxX86_64),
        Binary::Station(Platform::LinuxX86_64),
    ];

    #[laravel::test(app = crate::app::testing)]
    async fn periodic_discovery_ignores_rehearsal_builds_at_a_green_head() {
        use laravel::http::client;
        use serde_json::json;
        use std::sync::atomic::Ordering;

        // HEAD is green on main and published only to the rehearsal release; GREEN is published to builds-main.
        let main = BINARIES
            .into_iter()
            .flat_map(|binary| {
                let name = binary.asset(GREEN);
                [format!("{name}.sha256"), name]
            })
            .collect();
        let (api, rehearsal) = builds_beside_rehearsal(Some(main)).await;
        let _http = client::fake()
            .with(
                "*/repos/a/shop/commits?*",
                json!([
                    {"sha": HEAD, "parents": [{"sha": GREEN}]},
                    {"sha": GREEN, "parents": []},
                ]),
            )
            .with(
                &format!("*/commits/{HEAD}/check-runs?*"),
                passed_check(HEAD),
            )
            .with(
                &format!("*/commits/{GREEN}/check-runs?*"),
                passed_check(GREEN),
            )
            .prevent_stray_requests();
        let settings = Settings::new("a/shop", DEFAULT_CHECK.into()).unwrap();
        let source = Source {
            settings: &settings,
            api: &api,
            token: "fixture".into(),
        };
        for binary in BINARIES {
            let found = source.inspect(binary, None, &HashSet::new()).await.unwrap();
            assert_eq!(found.head, HEAD, "{binary:?}");
            assert_eq!(found.green.as_deref(), Some(GREEN), "{binary:?}");
        }
        // Fleet pins resolve through the same production listing: the rehearsal HEAD build has no pair there.
        let builds = assets::Builds::open(&settings, &api, "fixture".into())
            .await
            .unwrap();
        for binary in BINARIES {
            assert!(builds.contains(binary, GREEN), "{binary:?}");
            assert!(!builds.contains(binary, HEAD), "{binary:?}");
        }
        assert_eq!(rehearsal.load(Ordering::SeqCst), 0);
    }

    #[laravel::test(app = crate::app::testing)]
    async fn periodic_discovery_finds_nothing_when_only_rehearsal_builds_exist() {
        use laravel::http::client;
        use serde_json::json;
        use std::sync::atomic::Ordering;

        let (api, rehearsal) = builds_beside_rehearsal(None).await;
        let _http = client::fake()
            .with(
                "*/repos/a/shop/commits?*",
                json!([{"sha": HEAD, "parents": []}]),
            )
            .with(
                &format!("*/commits/{HEAD}/check-runs?*"),
                passed_check(HEAD),
            )
            .prevent_stray_requests();
        let settings = Settings::new("a/shop", DEFAULT_CHECK.into()).unwrap();
        let source = Source {
            settings: &settings,
            api: &api,
            token: "fixture".into(),
        };
        for binary in BINARIES {
            let found = source.inspect(binary, None, &HashSet::new()).await.unwrap();
            assert_eq!(found.head, HEAD, "{binary:?}");
            assert_eq!(found.green, None, "{binary:?}");
        }
        let builds = assets::Builds::open(&settings, &api, "fixture".into())
            .await
            .unwrap();
        for binary in BINARIES {
            assert!(!builds.contains(binary, HEAD), "{binary:?}");
        }
        assert_eq!(rehearsal.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn agent_release_skips_side_commits_missing_builds_and_failed_checks() {
        let mut checked = Vec::new();
        let result = newest_green(
            async |start| match start.as_str() {
                "refs/heads/main" => Ok(vec![
                    commit(HEAD, &[FAILED, SIDE]),
                    commit(SIDE, &[GREEN]),
                    commit(GREEN, &[]),
                ]),
                FAILED => Ok(vec![commit(FAILED, &[GREEN]), commit(GREEN, &[])]),
                _ => panic!("unexpected page {start}"),
            },
            None,
            |sha| sha != HEAD,
            |sha| {
                let passed = sha != FAILED;
                checked.push(sha);
                std::future::ready(Ok(passed))
            },
            async |_, _| panic!("no previous agent"),
        )
        .await
        .unwrap();
        assert_eq!(result.head, HEAD);
        assert_eq!(result.green.as_deref(), Some(GREEN));
        assert_eq!(checked, [FAILED, GREEN]);
    }

    #[tokio::test]
    async fn selects_the_newest_green_first_parent_descendant() {
        for (ancestry, expected) in [(true, Some(GREEN)), (false, None)] {
            let mut checked = Vec::new();
            let green = newest_green(
                async |_| {
                    Ok(vec![
                        commit(HEAD, &[FAILED, SIDE]),
                        commit(SIDE, &[DEPLOYED]),
                        commit(GREEN, &[DEPLOYED]),
                        commit(FAILED, &[GREEN]),
                        commit(DEPLOYED, &[]),
                    ])
                },
                Some(DEPLOYED),
                |sha| sha != HEAD && sha != FAILED,
                |sha| {
                    checked.push(sha);
                    std::future::ready(Ok(true))
                },
                async |sha, base| {
                    assert_eq!(sha, GREEN);
                    assert_eq!(base, DEPLOYED);
                    Ok(ancestry)
                },
            )
            .await
            .unwrap();
            assert_eq!(green.head, HEAD);
            assert_eq!(green.green.as_deref(), expected);
            assert_eq!(checked, [GREEN]);
        }
    }

    #[tokio::test]
    async fn release_lookups_bound_pages_and_checks_independently() {
        for published in [true, false] {
            let mut pages = 0;
            let mut checked = 0;
            let selection = newest_green(
                |_| {
                    let start = pages * PAGE_SIZE;
                    pages += 1;
                    std::future::ready(Ok((start..start + PAGE_SIZE)
                        .map(|i| commit(&format!("{i:040x}"), &[&format!("{:040x}", i + 1)]))
                        .collect()))
                },
                None,
                |_| published,
                |_| {
                    checked += 1;
                    std::future::ready(Ok(false))
                },
                async |_, _| panic!("no green commit"),
            )
            .await
            .unwrap();
            assert!(selection.green.is_none());
            assert_eq!(pages, if published { 1 } else { PAGES });
            assert_eq!(checked, if published { CANDIDATES } else { 0 });
        }
    }

    #[tokio::test]
    async fn stops_at_the_serving_commit_even_when_an_older_commit_is_green() {
        let selection = newest_green(
            async |_| Ok(vec![commit(DEPLOYED, &[GREEN]), commit(GREEN, &[])]),
            Some(DEPLOYED),
            |_| panic!("no artifact should be checked"),
            async |_| panic!("no commit should be checked"),
            async |_, _| panic!("no commit should be compared"),
        )
        .await
        .unwrap();
        assert_eq!(selection.green, None);
    }

    #[tokio::test]
    async fn main_descendant_check_requires_main_reachability_and_fails_closed_on_missing_or_squashed_base()
     {
        const BASE: &str = "4397f0a3e78f52a436503c33f524f08c46c7cae3";

        // 1. Exact base commit present on main -> true without comparing against itself.
        let rows = vec![commit(HEAD, &[BASE]), commit(BASE, &[])];
        assert_eq!(
            is_same_or_descendant_on_main_with(
                &rows,
                BASE,
                BASE,
                async |_, _| panic!("base is already in main page"),
                async |_, _| panic!("exact match needs no compare"),
            )
            .await,
            Ok(true)
        );

        // 2. Normal merge descendant on main -> true.
        assert_eq!(
            is_same_or_descendant_on_main_with(
                &rows,
                HEAD,
                BASE,
                async |_, _| panic!("head is already in main page"),
                async |h, b| {
                    assert_eq!(h, HEAD);
                    assert_eq!(b, BASE);
                    Ok(true)
                },
            )
            .await,
            Ok(true)
        );

        // 3. Unmerged side-branch commit -> false without ever querying base.
        assert_eq!(
            is_same_or_descendant_on_main_with(
                &rows,
                SIDE,
                BASE,
                async |h, c| {
                    assert_eq!(h, HEAD);
                    assert_eq!(c, SIDE);
                    Ok(false)
                },
                async |_, _| panic!("side commit must not query base"),
            )
            .await,
            Ok(false)
        );

        // 4. Transient GitHub error propagates as Unavailable so callers defer with retry.
        assert_eq!(
            is_same_or_descendant_on_main_with(
                &rows,
                HEAD,
                BASE,
                async |_, _| panic!("head is already in main page"),
                async |_, _| Err(GitHubError::Unavailable),
            )
            .await,
            Err(GitHubError::Unavailable)
        );

        // 5. Compare response parser: 404 with UnknownBase::NotAncestor -> Ok(false) (branch not
        //    yet pushed or squashed), while 500 -> Err(Unavailable) and 200 ahead -> Ok(true).
        let make_answer = |status: StatusCode, body: serde_json::Value| super::super::Answer {
            status,
            headers: Default::default(),
            body: serde_json::to_vec(&body).unwrap(),
        };
        let not_found = make_answer(
            StatusCode::NOT_FOUND,
            serde_json::json!({"message": "Not Found"}),
        );
        assert_eq!(
            parse_compare_descends_from(&not_found, BASE, UnknownBase::NotAncestor),
            Ok(false)
        );
        assert_eq!(
            parse_compare_descends_from(&not_found, BASE, UnknownBase::Unavailable),
            Err(GitHubError::Unavailable)
        );
        let server_err = make_answer(StatusCode::INTERNAL_SERVER_ERROR, serde_json::json!({}));
        assert_eq!(
            parse_compare_descends_from(&server_err, BASE, UnknownBase::NotAncestor),
            Err(GitHubError::Unavailable)
        );
        let ahead = make_answer(
            StatusCode::OK,
            serde_json::json!({
                "status": "ahead",
                "base_commit": {"sha": BASE},
                "merge_base_commit": {"sha": BASE},
            }),
        );
        assert_eq!(
            parse_compare_descends_from(&ahead, BASE, UnknownBase::NotAncestor),
            Ok(true)
        );
        let diverged = make_answer(
            StatusCode::OK,
            serde_json::json!({
                "status": "diverged",
                "base_commit": {"sha": BASE},
                "merge_base_commit": {"sha": DEPLOYED},
            }),
        );
        assert_eq!(
            parse_compare_descends_from(&diverged, BASE, UnknownBase::NotAncestor),
            Ok(false)
        );
    }
}
