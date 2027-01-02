mod assets;
pub mod chromium;
mod plan;
pub mod signing;

pub use assets::{Binary, DOWNLOAD_REFUSED, Download, Platform, Server};
pub use chromium::{
    ChromiumDiscovery, ChromiumInspection, ChromiumPinFile, ChromiumPinPolicy,
    ChromiumPublishError, ChromiumVerificationError, DownloadedUpstreamTarball,
    ExistingChromiumRelease, PublishedChromiumAsset, UpstreamDownloadError,
    VerifiedChromiumRelease,
};
pub use plan::Needs;
pub use signing::{
    ArtifactDownloadError, CiPipelineContract, DownloadedArtifactZip, PipelineRevalidation,
    ProductContract, ProductDiscovery, SigningInspection, SigningProduct, SigningSettledWatermarks,
    SigningVerificationError, SigningWatermark, VerifiedCiSigningInput,
    evaluate_pipeline_revalidation,
};

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use laravel::http::{StatusCode, client::reqwest::Method};

use super::checks::{RequiredCheckState, check_runs, valid_check_name, valid_sha};
use super::read_cache::{self, Permission};
use super::repository::{CANDIDATES, Commit};
use super::{
    GitHubError, PAGE_SIZE, PAGES, Repository, Result, ok_json, request, request_with_accept, send,
};

pub const DEFAULT_REPOSITORY: &str = "hardimpactdev/orbit";
pub const DEFAULT_CHECK: &str = "Required checks";
/// CI's check that a main commit passed every test and that builds-main holds its Linux Hub and Agent. It also passes on
/// a commit that CI did not build because a newer one that passed it covers it: that one has no pair and is never selected. It decides
/// alone whether a commit releases its Linux builds: [`DEFAULT_CHECK`] waits for the Apple signing inputs and says
/// nothing about those pairs, so it only stands in on a commit whose workflow is from before this check. The run also
/// carries the push's release plan ([`plan`]).
pub const LINUX_CHECK: &str = "Linux deploy ready";
/// The workflow that reports both checks.
const WORKFLOW: &str = ".github/workflows/ci.yml";
pub const BRANCH: &str = "main";
pub const BUILDS_TAG: &str = "builds-main";
pub const CHECK_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Clone, Debug)]
pub struct Settings {
    repository: Repository,
    pub check: String,
    plans: plan::Cache,
}

impl Settings {
    pub fn new(repository: &str, check: String) -> Result<Self> {
        if !valid_check_name(&check) {
            return Err(GitHubError::Invalid("check name"));
        }
        Ok(Self {
            repository: Repository::parse(repository)?,
            check,
            plans: plan::Cache::default(),
        })
    }

    /// The repository as a Project's `repository_identity` names it.
    pub fn identity(&self) -> String {
        format!(
            "github.com/{}/{}",
            self.repository.owner, self.repository.name
        )
    }

    pub fn matches_repository(&self, repository: &str) -> bool {
        repository.split_once('/').is_some_and(|(owner, name)| {
            self.repository.owner.eq_ignore_ascii_case(owner)
                && self.repository.name.eq_ignore_ascii_case(name)
        })
    }

    /// Whether a check run named `name` can release a build: the configured check, or for the default one also
    /// [`LINUX_CHECK`].
    pub fn releases_on(&self, name: &str) -> bool {
        name == self.check || (self.check == DEFAULT_CHECK && name == LINUX_CHECK)
    }

    pub async fn inspect(
        &self,
        api: &str,
        deployed: &str,
        failed: &HashSet<String>,
    ) -> Result<Inspection> {
        Source::open(self, api)
            .await?
            .inspect(Binary::Hub, Some(deployed), failed)
            .await
    }

    /// The newest first-parent commit on main with a verified check result and a Linux `x86_64` agent build.
    pub async fn latest_green_agent(&self, api: &str) -> Result<Option<String>> {
        self.latest_green_agent_for(api, Platform::LinuxX86_64)
            .await
    }

    /// The newest first-parent commit on main with a verified check result and an agent build for `platform`.
    pub async fn latest_green_agent_for(
        &self,
        api: &str,
        platform: Platform,
    ) -> Result<Option<String>> {
        self.newer_green_agent_for(api, platform, None).await
    }

    /// Finds the newest green Linux `x86_64` agent build that advances the last rolled-out commit.
    pub async fn newer_green_agent(
        &self,
        api: &str,
        previous: Option<&str>,
    ) -> Result<Option<String>> {
        self.newer_green_agent_for(api, Platform::LinuxX86_64, previous)
            .await
    }

    /// Finds the newest green agent build for `platform` that advances the last rolled-out commit.
    pub async fn newer_green_agent_for(
        &self,
        api: &str,
        platform: Platform,
        previous: Option<&str>,
    ) -> Result<Option<String>> {
        Ok(Source::open(self, api)
            .await?
            .inspect(Binary::Agent(platform), previous, &HashSet::new())
            .await?
            .green)
    }

    /// The newest first-parent commit on main with a verified check result and a build of `server`. CI publishes one only
    /// when it changes, so its newest build is found on its own, never next to the agent's.
    pub async fn latest_green_server(&self, server: Server, api: &str) -> Result<Option<String>> {
        Ok(Source::open(self, api)
            .await?
            .inspect(Binary::Server(server), None, &HashSet::new())
            .await?
            .green)
    }

    /// The newest first-parent commit on main with a verified check result and a Linux Conn Server build.
    pub async fn latest_green_conn_server(&self, api: &str) -> Result<Option<String>> {
        self.newer_green_conn_server(api, None).await
    }

    /// Finds the newest green Linux Conn Server build that advances the last active commit.
    pub async fn newer_green_conn_server(
        &self,
        api: &str,
        previous: Option<&str>,
    ) -> Result<Option<String>> {
        self.newer_green_conn_server_for(api, Platform::LinuxX86_64, previous)
            .await
    }

    pub async fn newer_green_conn_server_for(
        &self,
        api: &str,
        platform: Platform,
        previous: Option<&str>,
    ) -> Result<Option<String>> {
        Ok(Source::open(self, api)
            .await?
            .inspect(Binary::ConnServer(platform), previous, &HashSet::new())
            .await?
            .green)
    }

    pub async fn manual_is_older(&self, api: &str, target: &str, current: &str) -> Result<bool> {
        let source = Source::open(self, api).await?;
        if source.descends_from(current, target).await? {
            return Ok(true);
        }
        Ok(source
            .inspect(Binary::Hub, Some(target), &HashSet::new())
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

async fn token(settings: &Settings, api: &str, permission: Permission) -> Result<String> {
    read_cache::resolve()
        .await?
        .token(api, &settings.repository, permission)
        .await
}

/// Whether GitHub turned the token itself down. It also says "too many requests" with 403.
fn token_rejected(status: StatusCode, rate_limited: bool) -> bool {
    matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) && !rate_limited
}

/// Evicts cached read credentials for `repository` when GitHub rejects a cached token
/// (non-rate-limited 401/403), while keeping rate-limited tokens and backoff state intact.
async fn evict_if_rejected(repository: &Repository, status: StatusCode, rate_limited: bool) {
    if token_rejected(status, rate_limited)
        && let Ok(cache) = read_cache::resolve().await
    {
        cache.forget(repository);
    }
}

async fn send_cached(
    repository: &Repository,
    request: laravel::http::client::PendingRequest,
) -> Result<super::Answer> {
    let reply = send(request).await?;
    evict_if_rejected(repository, reply.status(), reply.rate_limit().is_some()).await;
    Ok(reply)
}

impl<'a> Source<'a> {
    async fn open(settings: &'a Settings, api: &'a str) -> Result<Self> {
        Ok(Self {
            settings,
            api,
            token: token(settings, api, Permission::ReleaseRead).await?,
        })
    }

    async fn commits(&self, start: &str) -> Result<Vec<Commit>> {
        let path = format!("{}/commits", self.settings.repository.path());
        let reply = send_cached(
            &self.settings.repository,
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
        let builds = assets::Builds::open(self.settings, self.api, self.token.clone())
            .await
            .map_err(assets::Failure::lookup)?;
        newest_green(
            |start| async move { self.commits(&start).await },
            deployed,
            |sha| !failed.contains(sha) && builds.contains(binary, sha),
            |sha| async move { self.passed(binary, &sha).await },
            |sha, base| async move { self.descends_from(&sha, &base).await },
        )
        .await
    }

    /// Whether `sha` passed the check that releases its build of `binary`.
    ///
    /// By default that is [`LINUX_CHECK`], and [`DEFAULT_CHECK`] only on a commit whose own workflow proves that no such
    /// run will ever come ([`Self::predates_linux_check`]). A run that is only missing is pending. A check the operator
    /// chose stands alone, and so does [`DEFAULT_CHECK`] for the Conn Server, whose own publisher [`LINUX_CHECK`] says
    /// nothing about.
    async fn passed(&self, binary: Binary, sha: &str) -> Result<bool> {
        let check = self.check_passed(sha, &self.settings.check).await?;
        if matches!(binary, Binary::ConnServer(_)) || self.settings.check != DEFAULT_CHECK {
            return Ok(check);
        }
        Ok(match self.check_state(sha, LINUX_CHECK).await? {
            RequiredCheckState::Missing => check && self.predates_linux_check(sha).await?,
            state => state == RequiredCheckState::Passed,
        })
    }

    /// Whether the workflow that ran for `sha` has [`DEFAULT_CHECK`] and not yet [`LINUX_CHECK`]. A push runs the
    /// workflow file of its own commit, which never changes, so unlike a missing check run this is proof. A file that is
    /// not there, or that names neither check, proves nothing.
    async fn predates_linux_check(&self, sha: &str) -> Result<bool> {
        let path = format!("{}/contents/{WORKFLOW}", self.settings.repository.path());
        let raw = "application/vnd.github.raw+json";
        let reply = send_cached(
            &self.settings.repository,
            request_with_accept(Method::GET, self.api, &path, raw)
                .token(&self.token)
                .query([("ref", sha)]),
        )
        .await?;
        if reply.status() == StatusCode::NOT_FOUND {
            return Ok(false);
        }
        if reply.status() != StatusCode::OK {
            return Err(GitHubError::Unavailable);
        }
        let workflow = std::str::from_utf8(reply.body()).map_err(|_| GitHubError::Unavailable)?;
        Ok(workflow.contains(&format!("name: {DEFAULT_CHECK}\n"))
            && !workflow.contains(LINUX_CHECK))
    }

    async fn check_passed(&self, sha: &str, check: &str) -> Result<bool> {
        Ok(self.check_state(sha, check).await? == RequiredCheckState::Passed)
    }

    async fn check_state(&self, sha: &str, check: &str) -> Result<RequiredCheckState> {
        let runs = check_runs(self.api, &self.token, &self.settings.repository, sha, check).await?;
        Ok(RequiredCheckState::of(&runs, sha, check))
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
        let reply = send_cached(
            &self.settings.repository,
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

    #[laravel::test(app = crate::app::testing)]
    async fn release_and_asset_reads_share_one_lookup_and_mint_once_per_grant() {
        use laravel::http::client;
        use orbit_hub_test_support::github::{TEST_KEY, store_app};
        use serde_json::json;

        store_app(TEST_KEY).await;
        let settings = Settings::new("a/shop", DEFAULT_CHECK.into()).unwrap();
        let api = "https://api.github.com";
        let mint = |permissions| {
            json!({
                "token": "ghs_release",
                "expires_at": (chrono::Utc::now() + chrono::TimeDelta::minutes(55)).to_rfc3339(),
                "permissions": permissions,
            })
        };
        let http = client::fake()
            .with("*/installation", json!({"id": 5}))
            .with(
                "*/access_tokens",
                client::sequence()
                    .push(mint(json!({"contents": "read", "checks": "read"})))
                    .push(mint(json!({"contents": "read"}))),
            )
            .with("*/releases/tags/builds-main", 404)
            .prevent_stray_requests();
        for _ in 0..2 {
            Source::open(&settings, api).await.unwrap();
            assert!(!settings.hub_published(api, HEAD).await.unwrap());
            assert_eq!(
                settings.checksum(api, Binary::Hub, HEAD).await.unwrap(),
                None
            );
        }
        // One installation, two mints, four live release reads.
        http.assert_sent_count(7);
    }

    fn commit(sha: &str, parents: &[&str]) -> Commit {
        Commit {
            sha: sha.into(),
            parents: parents
                .iter()
                .map(|sha| Parent { sha: (*sha).into() })
                .collect(),
        }
    }

    /// `HEAD` published every build. `LINUX_CHECK` alone decides about its Linux Hub and Agent as soon as it exists.
    #[laravel::test(app = crate::app::testing)]
    async fn the_linux_check_decides_and_required_checks_only_stand_in_where_it_never_existed() {
        use laravel::http::client;
        use serde_json::json;

        const PASSED: (&str, Option<&str>) = ("completed", Some("success"));
        const FAILED: (&str, Option<&str>) = ("completed", Some("failure"));
        const PENDING: (&str, Option<&str>) = ("in_progress", None);
        let hub = Binary::Hub;
        let agent = Binary::Agent(Platform::LinuxX86_64);
        let conn_server = Binary::ConnServer(Platform::LinuxX86_64);
        let names = [hub, agent, conn_server].map(|binary| binary.asset(HEAD));
        let assets = json!(
            names
                .iter()
                .flat_map(|name| [name.clone(), format!("{name}.sha256")])
                .enumerate()
                .map(|(i, name)| json!({"name": name, "id": i, "size": 1, "state": "uploaded"}))
                .collect::<Vec<_>>()
        );
        // The workflow files of a commit from before the check, and of this one.
        let before = "jobs:\n  required:\n    name: Required checks\n    if: always()\n";
        let current = include_str!("../../../../.github/workflows/ci.yml");
        let (old, new) = (Some((200, before)), Some((200, current)));
        for (check, binary, required, linux, workflow, green) in [
            // It releases before the Apple signing inputs let Required checks finish.
            (DEFAULT_CHECK, hub, PENDING, Some(PASSED), None, true),
            (DEFAULT_CHECK, agent, PENDING, Some(PASSED), None, true),
            (DEFAULT_CHECK, hub, FAILED, Some(PASSED), None, true),
            // Required checks never override it.
            (DEFAULT_CHECK, hub, PASSED, Some(PENDING), None, false),
            (DEFAULT_CHECK, hub, PASSED, Some(FAILED), None, false),
            (DEFAULT_CHECK, agent, PASSED, Some(FAILED), None, false),
            // Proven to be from before the check.
            (DEFAULT_CHECK, hub, PASSED, None, old, true),
            (DEFAULT_CHECK, agent, PASSED, None, old, true),
            (DEFAULT_CHECK, hub, FAILED, None, None, false),
            // Its workflow has the check, so the run is still to come.
            (DEFAULT_CHECK, hub, PASSED, None, new, false),
            (DEFAULT_CHECK, agent, PASSED, None, new, false),
            // No proof either way.
            (DEFAULT_CHECK, hub, PASSED, None, Some((404, "{}")), false),
            (
                DEFAULT_CHECK,
                hub,
                PASSED,
                None,
                Some((200, "jobs: {}\n")),
                false,
            ),
            // The Conn Server's own publisher is not part of it.
            (DEFAULT_CHECK, conn_server, PASSED, Some(FAILED), None, true),
            (
                DEFAULT_CHECK,
                conn_server,
                PENDING,
                Some(PASSED),
                None,
                false,
            ),
            // A check the operator chose stands alone.
            ("Main deploy ready", hub, PASSED, Some(PASSED), None, false),
            (LINUX_CHECK, hub, FAILED, Some(PASSED), None, true),
        ] {
            let run = |name: &str, (status, conclusion): (&str, Option<&str>)| {
                json!({"name": name, "app": {"slug": "github-actions"}, "head_sha": HEAD, "status": status,
                       "conclusion": conclusion})
            };
            let runs: Vec<_> = [run(DEFAULT_CHECK, required)]
                .into_iter()
                .chain(linux.map(|linux| run(LINUX_CHECK, linux)))
                .collect();
            let mut http = client::fake();
            // Without one the case must not read it: a stray request fails the test.
            if let Some((status, body)) = workflow {
                http = http.with(
                    &format!("*/repos/a/shop/contents/.github/workflows/ci.yml?ref={HEAD}"),
                    client::response().status(status).body(body),
                );
            }
            let _http = http
                .with("*/repos/a/shop/releases/tags/builds-main", json!({"id": 7}))
                .with("*/repos/a/shop/releases/7/assets?*", assets.clone())
                .with(
                    "*/repos/a/shop/commits?*",
                    json!([{"sha": HEAD, "parents": []}]),
                )
                .with(
                    &format!("*/commits/{HEAD}/check-runs?*"),
                    json!({"total_count": runs.len(), "check_runs": runs}),
                )
                .prevent_stray_requests();
            let settings = Settings::new("a/shop", check.into()).unwrap();
            let source = Source {
                settings: &settings,
                api: "https://api.github.com",
                token: "fixture".into(),
            };
            let found = source.inspect(binary, None, &HashSet::new()).await.unwrap();
            assert_eq!(
                found.green.is_some(),
                green,
                "{check} {binary:?} {required:?} {linux:?} {:?}",
                workflow.map(|(status, _)| status)
            );
        }
    }

    /// `FAILED` changed the Hub and orbit-dns. It uploaded the Hub, orbit-dns broke off, and its check is red. `HEAD`
    /// changed only docs and built both again. Each is released from `HEAD` once that passed, and until then neither
    /// from `FAILED`, although its Hub pair is whole. The Agent, which nobody changed, stays at `GREEN`.
    #[laravel::test(app = crate::app::testing)]
    async fn what_a_red_publication_uploaded_is_released_only_from_the_commit_that_restored_it() {
        use laravel::http::client;
        use serde_json::json;

        let hub = Binary::Hub;
        let dns = Binary::Server(Server::Dns);
        let agent = Binary::Agent(Platform::LinuxX86_64);
        let names: Vec<String> = [
            (hub, GREEN),
            (dns, GREEN),
            (agent, GREEN),
            (hub, FAILED),
            (hub, HEAD),
            (dns, HEAD),
        ]
        .iter()
        .flat_map(|(binary, sha)| {
            let name = binary.asset(sha);
            [format!("{name}.sha256"), name]
        })
        .chain([dns.asset(FAILED)])
        .collect();
        let assets = json!(
            names
                .iter()
                .enumerate()
                .map(|(i, name)| json!({"name": name, "id": i, "size": 1, "state": "uploaded"}))
                .collect::<Vec<_>>()
        );
        for (head, hub_and_dns) in [("success", HEAD), ("failure", GREEN)] {
            let mut http = client::fake()
                .with("*/repos/a/shop/releases/tags/builds-main", json!({"id": 7}))
                .with("*/repos/a/shop/releases/7/assets?*", assets.clone())
                .with(
                    "*/repos/a/shop/commits?*",
                    json!([
                        {"sha": HEAD, "parents": [{"sha": FAILED}]},
                        {"sha": FAILED, "parents": [{"sha": GREEN}]},
                        {"sha": GREEN, "parents": []},
                    ]),
                );
            for (sha, conclusion) in [(HEAD, head), (FAILED, "failure"), (GREEN, "success")] {
                let run = |name: &str| {
                    json!({"name": name, "app": {"slug": "github-actions"}, "head_sha": sha,
                           "status": "completed", "conclusion": conclusion})
                };
                http = http.with(
                    &format!("*/commits/{sha}/check-runs?*"),
                    json!({"total_count": 2, "check_runs": [run(DEFAULT_CHECK), run(LINUX_CHECK)]}),
                );
            }
            let _http = http.prevent_stray_requests();
            let settings = Settings::new("a/shop", DEFAULT_CHECK.into()).unwrap();
            let source = Source {
                settings: &settings,
                api: "https://api.github.com",
                token: "fixture".into(),
            };
            for (binary, expected) in [(hub, hub_and_dns), (dns, hub_and_dns), (agent, GREEN)] {
                let found = source.inspect(binary, None, &HashSet::new()).await.unwrap();
                assert_eq!(found.green.as_deref(), Some(expected), "{binary:?} {head}");
            }
        }
    }

    #[laravel::test(app = crate::app::testing)]
    async fn selective_agent_build_survives_27_unbuilt_first_parents() {
        use laravel::http::client;
        use serde_json::json;

        // Both builds span asset pages. Only the Hub has another (excluded) build at HEAD.
        let agent = format!("orbit-agent-{GREEN}-linux-x86_64.tar.gz");
        let app_state = format!("orbit-hub-{GREEN}-linux-x86_64");
        let excluded = format!("orbit-hub-{HEAD}-linux-x86_64");
        let page1_names: Vec<_> = (0..96)
            .map(|i| format!("other-{i}"))
            .chain([
                agent.clone(),
                app_state.clone(),
                format!("{excluded}.sha256"),
                excluded,
            ])
            .collect();
        let page2_names = vec![format!("{agent}.sha256"), format!("{app_state}.sha256")];
        let to_assets = |page: usize, names: Vec<String>| {
            json!(
                names
                    .into_iter()
                    .enumerate()
                    .map(|(i, name)| json!({
                        "name": name, "id": page * 100 + i, "size": 1, "state": "uploaded"
                    }))
                    .collect::<Vec<_>>()
            )
        };
        let api = "https://api.github.com";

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
            .with("*/repos/a/shop/releases/tags/builds-main", json!({"id": 5}))
            .with("*/repos/a/shop/releases/5/assets?*page=1", to_assets(1, page1_names))
            .with("*/repos/a/shop/releases/5/assets?*page=2", to_assets(2, page2_names))
            .with("*/repos/a/shop/commits?*", json!(history))
            .with(&format!("*/commits/{GREEN}/check-runs?*"), json!({
                "total_count": 1, "check_runs": [{"name": DEFAULT_CHECK, "app": {"slug": "github-actions"},
                    "head_sha": GREEN, "status": "completed", "conclusion": "success"}]
            }))
            // A commit from before the Linux check.
            .with(
                &format!("*/contents/.github/workflows/ci.yml?ref={GREEN}"),
                client::response().body("    name: Required checks\n"),
            )
            .with(&format!("*/compare/{DEPLOYED}...{GREEN}?*"), json!({
                "base_commit": {"sha": DEPLOYED}, "merge_base_commit": {"sha": DEPLOYED}, "status": "ahead"
            }))
            .prevent_stray_requests();
        let settings = Settings::new("a/shop", DEFAULT_CHECK.into()).unwrap();
        let source = Source {
            settings: &settings,
            api,
            token: "fixture".into(),
        };
        for (binary, failed) in [
            (Binary::Agent(Platform::LinuxX86_64), HashSet::new()),
            (Binary::Hub, HashSet::from([HEAD.into()])),
        ] {
            let result = source
                .inspect(binary, Some(DEPLOYED), &failed)
                .await
                .unwrap();
            assert_eq!(result.head, HEAD);
            assert_eq!(result.green.as_deref(), Some(GREEN));
        }
        // Per binary: 1 release tag + 2 asset pages + 1 history + 2 checks + 1 workflow + 1 compare = 8 (16 total).
        http.assert_sent_count(16);
    }

    #[laravel::test(app = crate::app::testing)]
    async fn selective_conn_server_build_discovers_green_linux_conn_server_on_main() {
        use laravel::http::client;
        use serde_json::json;

        // HEAD has a broken zero-byte Conn Server tarball; FAILED has a valid pair but failed check;
        // GREEN has a complete valid Linux Conn Server pair spanning pages 1 & 2.
        let head_conn_server = format!("conn-server-{HEAD}-linux-x86_64.tar.gz");
        let failed_conn_server = format!("conn-server-{FAILED}-linux-x86_64.tar.gz");
        let green_conn_server = format!("conn-server-{GREEN}-linux-x86_64.tar.gz");
        let mut page1_entries: Vec<(String, u64)> =
            (0..95).map(|i| (format!("other-{i}"), 1)).collect();
        page1_entries.extend([
            (head_conn_server.clone(), 0),
            (format!("{head_conn_server}.sha256"), 100),
            (failed_conn_server.clone(), 1024),
            (format!("{failed_conn_server}.sha256"), 100),
            (green_conn_server.clone(), 2048),
        ]);
        let page2_entries = vec![(format!("{green_conn_server}.sha256"), 100)];
        let to_assets = |page: usize, entries: Vec<(String, u64)>| {
            json!(
                entries
                    .into_iter()
                    .enumerate()
                    .map(|(i, (name, size))| json!({
                        "name": name,
                        "id": page * 100 + i,
                        "size": size,
                        "state": "uploaded"
                    }))
                    .collect::<Vec<_>>()
            )
        };
        let api = "https://api.github.com";

        let history = vec![
            json!({"sha": HEAD, "parents": [{"sha": FAILED}]}),
            json!({"sha": FAILED, "parents": [{"sha": GREEN}]}),
            json!({"sha": GREEN, "parents": [{"sha": DEPLOYED}]}),
            json!({"sha": DEPLOYED, "parents": []}),
        ];
        let http = client::fake()
            .with("*/repos/a/shop/releases/tags/builds-main", json!({"id": 9}))
            .with(
                "*/repos/a/shop/releases/9/assets?*page=1",
                to_assets(1, page1_entries),
            )
            .with(
                "*/repos/a/shop/releases/9/assets?*page=2",
                to_assets(2, page2_entries),
            )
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
            api,
            token: "fixture".into(),
        };

        // Without previous commit: skips HEAD (0-byte asset) and FAILED (red check), picks GREEN.
        let latest = source
            .inspect(
                Binary::ConnServer(Platform::LinuxX86_64),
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
                Binary::ConnServer(Platform::LinuxX86_64),
                Some(DEPLOYED),
                &HashSet::new(),
            )
            .await
            .unwrap();
        assert_eq!(newer.green.as_deref(), Some(GREEN));

        // With previous = GREEN: stops at GREEN and returns None (already up to date).
        let up_to_date = source
            .inspect(
                Binary::ConnServer(Platform::LinuxX86_64),
                Some(GREEN),
                &HashSet::new(),
            )
            .await
            .unwrap();
        assert_eq!(up_to_date.green, None);
        // 3 inspect calls x 3 build listing requests + 9 history/check/compare requests = 18.
        http.assert_sent_count(18);
    }

    #[laravel::test(app = crate::app::testing)]
    async fn each_servers_build_is_discovered_independently_of_the_others() {
        use laravel::http::client;
        use serde_json::json;

        // HEAD changed the agent and the bus, so CI published no `orbit-dns` there.
        let names = [
            format!("orbit-agent-{HEAD}-linux-x86_64.tar.gz"),
            format!("orbit-agent-{HEAD}-linux-x86_64.tar.gz.sha256"),
            format!("orbit-bus-{HEAD}-linux-x86_64"),
            format!("orbit-bus-{HEAD}-linux-x86_64.sha256"),
            format!("orbit-dns-{GREEN}-linux-x86_64"),
            format!("orbit-dns-{GREEN}-linux-x86_64.sha256"),
            format!("orbit-agent-{GREEN}-linux-x86_64.tar.gz"),
            format!("orbit-agent-{GREEN}-linux-x86_64.tar.gz.sha256"),
        ];
        let assets = json!(
            names
                .into_iter()
                .enumerate()
                .map(|(i, name)| json!({"name": name, "id": i, "size": 1, "state": "uploaded"}))
                .collect::<Vec<_>>()
        );
        let api = "https://api.github.com";

        let passed = |sha: &str| {
            json!({
                "total_count": 1,
                "check_runs": [{
                    "name": LINUX_CHECK,
                    "app": {"slug": "github-actions"},
                    "head_sha": sha,
                    "status": "completed",
                    "conclusion": "success"
                }]
            })
        };
        let _http = client::fake()
            .with("*/repos/a/shop/releases/tags/builds-main", json!({"id": 7}))
            .with("*/repos/a/shop/releases/7/assets?*", assets)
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
            api,
            token: "fixture".into(),
        };
        for (binary, green) in [
            (Binary::Server(Server::Dns), GREEN),
            (Binary::Server(Server::Bus), HEAD),
            (Binary::Agent(Platform::LinuxX86_64), HEAD),
        ] {
            let found = source.inspect(binary, None, &HashSet::new()).await.unwrap();
            assert_eq!(found.green.as_deref(), Some(green), "{binary:?}");
        }
        let app_state = source
            .inspect(Binary::Hub, None, &HashSet::new())
            .await
            .unwrap();
        assert_eq!(app_state.green, None);
    }

    fn release_listing(names: Vec<String>) -> serde_json::Value {
        serde_json::json!(
            names
                .into_iter()
                .enumerate()
                .map(|(i, name)| serde_json::json!({"name": name, "id": i, "size": 1, "state": "uploaded"}))
                .collect::<Vec<_>>()
        )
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

    const BINARIES: [Binary; 5] = [
        Binary::Hub,
        Binary::Server(Server::Dns),
        Binary::Server(Server::Bus),
        Binary::Agent(Platform::LinuxX86_64),
        Binary::ConnServer(Platform::LinuxX86_64),
    ];

    #[laravel::test(app = crate::app::testing)]
    async fn periodic_discovery_ignores_rehearsal_builds_at_a_green_head() {
        use laravel::http::client;
        use serde_json::json;

        // HEAD is green on main and published only to the rehearsal release; GREEN is published to builds-main.
        let main = BINARIES
            .into_iter()
            .flat_map(|binary| {
                let name = binary.asset(GREEN);
                [format!("{name}.sha256"), name]
            })
            .collect();
        let api = "https://api.github.com";
        let http = client::fake()
            .with("*/repos/a/shop/releases/tags/builds-main", json!({"id": 5}))
            .with("*/repos/a/shop/releases/5/assets?*", release_listing(main))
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
            .with(
                "*/contents/.github/workflows/ci.yml?*",
                client::response().body("    name: Required checks\n"),
            )
            .prevent_stray_requests();
        let settings = Settings::new("a/shop", DEFAULT_CHECK.into()).unwrap();
        let source = Source {
            settings: &settings,
            api,
            token: "fixture".into(),
        };
        for binary in BINARIES {
            let found = source.inspect(binary, None, &HashSet::new()).await.unwrap();
            assert_eq!(found.head, HEAD, "{binary:?}");
            assert_eq!(found.green.as_deref(), Some(GREEN), "{binary:?}");
        }
        // Fleet pins resolve through the same production listing: the rehearsal HEAD build has no pair there.
        let builds = assets::Builds::open(&settings, api, "fixture".into())
            .await
            .unwrap();
        for binary in BINARIES {
            assert!(builds.contains(binary, GREEN), "{binary:?}");
            assert!(!builds.contains(binary, HEAD), "{binary:?}");
        }
        http.assert_not_sent(|r| r.url().contains("rehearsal"));
    }

    #[laravel::test(app = crate::app::testing)]
    async fn periodic_discovery_finds_nothing_when_only_rehearsal_builds_exist() {
        use laravel::http::client;
        use serde_json::json;

        let api = "https://api.github.com";
        let http = client::fake()
            .with(
                "*/repos/a/shop/releases/tags/builds-main",
                client::response().status(404),
            )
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
            api,
            token: "fixture".into(),
        };
        for binary in BINARIES {
            let found = source.inspect(binary, None, &HashSet::new()).await.unwrap();
            assert_eq!(found.head, HEAD, "{binary:?}");
            assert_eq!(found.green, None, "{binary:?}");
        }
        let builds = assets::Builds::open(&settings, api, "fixture".into())
            .await
            .unwrap();
        for binary in BINARIES {
            assert!(!builds.contains(binary, HEAD), "{binary:?}");
        }
        http.assert_not_sent(|r| r.url().contains("rehearsal"));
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

    /// CI gave `FAILED` no build of its own, because `HEAD` was newer and covers it, and its checks are green all the
    /// same. It is never selected and costs no check request. The release goes to `HEAD`, once that is green.
    #[tokio::test]
    async fn a_superseded_commit_is_released_only_through_the_newer_build_that_covers_it() {
        let superseded = FAILED;
        for (head_green, expected) in [(true, Some(HEAD)), (false, None)] {
            let mut checked = Vec::new();
            let selection = newest_green(
                async |_| {
                    Ok(vec![
                        commit(HEAD, &[superseded]),
                        commit(superseded, &[DEPLOYED]),
                        commit(DEPLOYED, &[]),
                    ])
                },
                Some(DEPLOYED),
                |sha| sha != superseded,
                |sha| {
                    let green = sha == superseded || head_green;
                    checked.push(sha);
                    std::future::ready(Ok(green))
                },
                async |sha, base| {
                    assert_eq!((sha.as_str(), base.as_str()), (HEAD, DEPLOYED));
                    Ok(true)
                },
            )
            .await
            .unwrap();
            assert_eq!(selection.green.as_deref(), expected);
            assert_eq!(checked, [HEAD]);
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
            rate_limit: None,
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

    #[test]
    fn linux_aarch64_agent_asset_name_stays_distinct_from_x86_64() {
        let sha = "a".repeat(40);
        assert_eq!(
            Binary::Agent(Platform::LinuxX86_64).asset(&sha),
            format!("orbit-agent-{sha}-linux-x86_64.tar.gz")
        );
        assert_eq!(
            Binary::Agent(Platform::LinuxAarch64).asset(&sha),
            format!("orbit-agent-{sha}-linux-aarch64.tar.gz")
        );
    }

    #[laravel::test(app = crate::app::testing)]
    async fn rejected_release_token_is_evicted_while_rate_limited_token_is_kept(
        _app: laravel::Application,
    ) {
        use laravel::http::client;
        use orbit_hub_test_support::github::{TEST_KEY, store_app};
        use serde_json::json;

        store_app(TEST_KEY).await;
        let api = "https://api.github.com";
        let settings = Settings::new("a/shop", DEFAULT_CHECK.into()).unwrap();
        let expires = (chrono::Utc::now() + chrono::TimeDelta::minutes(55)).to_rfc3339();
        let mint_reply = |tok: &str| {
            json!({
                "token": tok,
                "permissions": {"checks": "read", "contents": "read"},
                "expires_at": expires,
            })
        };
        let commits_reply = json!([{"sha": HEAD, "parents": []}]);

        // 1. Warm the read cache, then hit a rate-limited 403 -> cached token is preserved and
        //    the secondary backoff stays active in the GitHubApi ledger.
        let http = client::fake()
            .with("*/installation", json!({"id": 5}))
            .with("*/access_tokens", mint_reply("tok-1"))
            .with(
                "*/repos/a/shop/commits?*",
                client::sequence()
                    .push(commits_reply.clone())
                    .push(client::response().status(403).header("retry-after", "60")),
            )
            .prevent_stray_requests();
        assert!(
            settings
                .is_same_or_descendant_on_main(api, HEAD, HEAD)
                .await
                .unwrap()
        );
        assert_eq!(
            settings
                .is_same_or_descendant_on_main(api, HEAD, HEAD)
                .await,
            Err(GitHubError::Unavailable)
        );
        http.assert_sent_count(4);
        drop(http);

        // Cached token was NOT evicted by the rate-limited 403 (0 network calls).
        let no_net = client::fake().prevent_stray_requests();
        assert_eq!(
            read_cache::resolve()
                .await
                .unwrap()
                .token(api, &settings.repository, Permission::ReleaseRead)
                .await
                .unwrap(),
            "tok-1"
        );
        // Backoff is still active on installation:5 -> request is shed pre-flight without network.
        assert_eq!(
            settings
                .is_same_or_descendant_on_main(api, HEAD, HEAD)
                .await,
            Err(GitHubError::Unavailable)
        );
        no_net.assert_sent_count(0);
        drop(no_net);

        // 2. Clear rate-limit backoff, then hit non-rate-limited 401 and 403 -> each evicts the
        //    cached token so the following release call mints a fresh token and recovers.
        orbit_github_api::GitHubApi::resolve_current()
            .await
            .clear_quotas();
        for (status, next_tok) in [(401, "tok-2"), (403, "tok-3")] {
            let http = client::fake()
                .with("*/installation", json!({"id": 5}))
                .with("*/access_tokens", mint_reply(next_tok))
                .with(
                    "*/repos/a/shop/commits?*",
                    client::sequence()
                        .push(client::response().status(status).body("{}"))
                        .push(commits_reply.clone()),
                )
                .prevent_stray_requests();
            assert_eq!(
                settings
                    .is_same_or_descendant_on_main(api, HEAD, HEAD)
                    .await,
                Err(GitHubError::Unavailable),
                "HTTP {status}"
            );
            assert!(
                settings
                    .is_same_or_descendant_on_main(api, HEAD, HEAD)
                    .await
                    .unwrap(),
                "recovery after HTTP {status}"
            );
            // 1 rejected commit read + 1 installation + 1 fresh mint + 1 recovered commit read.
            http.assert_sent_count(4);
        }
    }
}
