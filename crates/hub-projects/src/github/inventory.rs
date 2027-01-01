//! Read-only self-hosted runner listings for `ci:inventory`: an organization's runners through an installation token
//! with only `organization_self_hosted_runners: read`, and one repository's runners through a token for that one
//! repository ID with only `administration: read`.
//!
//! Every token is minted for one listing, checked to grant exactly what was asked (plus GitHub's implicit
//! `metadata: read`) for at most an hour, held in [`Zeroizing`] memory and dropped when the listing ends: never
//! stored, logged or returned. A listing that fails says why in its [`ReadStatus`]; one organization or repository
//! never fails another. Listings are kept for [`TTL`] per GitHub API base, App, installation and target, so a client
//! that polls does not read GitHub on every request, and concurrent misses for one target share one read.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, Instant},
};

use chrono::{DateTime, Utc};
use futures::stream::{self, StreamExt};
use laravel::http::client::reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Mutex as AsyncMutex;
use zeroize::Zeroizing;

use super::actions::{Denial, ReadError, classify};
use super::{Answer, Credentials, PAGE_SIZE, Repository, request, send, token::checked};

/// How long a listing is reused.
pub const TTL: Duration = Duration::from_secs(20);

/// Pages of runners read per target; a target with more lists the first `PAGES * 100`.
pub const PAGES: usize = 5;

/// What one listing is of.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Target {
    /// An organization's runners, through its installation.
    Organization {
        installation_id: i64,
        account: String,
    },
    /// One repository's runners, by ID, through the installation that covers it. `repository` is `owner/name`.
    Repository {
        installation_id: i64,
        repository_id: i64,
        repository: String,
    },
}

/// How a listing ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadStatus {
    Ok,
    /// The installation lacks the grant, or does not cover the target (`403`, `404`, `422`).
    Forbidden,
    /// GitHub's primary or secondary rate limit.
    RateLimited,
    /// The stored installation is suspended; GitHub was not asked.
    Suspended,
    /// GitHub could not be reached, failed, or answered something the Hub does not accept.
    Unavailable,
}

impl ReadStatus {
    /// The error code a client reads, `None` when the listing is complete or the installation suspended.
    pub const fn error_code(self) -> Option<&'static str> {
        match self {
            Self::Ok | Self::Suspended => None,
            Self::Forbidden => Some("github.permission_missing"),
            Self::RateLimited => Some("github.rate_limited"),
            Self::Unavailable => Some("github.unavailable"),
        }
    }
}

/// One self-hosted runner as GitHub lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Runner {
    pub id: i64,
    pub name: String,
    pub os: String,
    pub status: String,
    pub busy: bool,
    pub ephemeral: bool,
    pub runner_group_id: Option<i64>,
    pub labels: Vec<String>,
}

/// A listing: its status and, when `Ok`, every runner it read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunnerRead {
    pub status: ReadStatus,
    pub runners: Vec<Runner>,
    /// Whether these are all there are. A target with more than [`PAGES`] pages has others.
    pub whole: bool,
    /// When GitHub answered.
    pub read_at: DateTime<Utc>,
}

impl RunnerRead {
    pub(crate) fn failed(status: ReadStatus) -> Self {
        Self {
            status,
            runners: Vec::new(),
            whole: false,
            read_at: Utc::now(),
        }
    }
}

/// Listings read at once by [`runners_all`].
pub const CONCURRENCY: usize = 4;

/// The runners of every target, in order, read [`CONCURRENCY`] at a time. A listing still unfinished at `deadline`
/// is dropped (its read stops and caches nothing) and reported [`ReadStatus::Unavailable`]; every listing finished
/// by then keeps its result.
pub async fn runners_all(
    api: &str,
    credentials: &Credentials,
    targets: &[Target],
    deadline: tokio::time::Instant,
) -> Vec<RunnerRead> {
    let mut reads: Vec<Option<RunnerRead>> = vec![None; targets.len()];
    let listings: Vec<_> = targets
        .iter()
        .enumerate()
        .map(|(index, target)| async move { (index, runners(api, credentials, target).await) })
        .collect();
    let mut pending = stream::iter(listings).buffer_unordered(CONCURRENCY);
    while let Ok(Some((index, read))) = tokio::time::timeout_at(deadline, pending.next()).await {
        reads[index] = Some(read);
    }
    reads
        .into_iter()
        .map(|read| read.unwrap_or_else(|| RunnerRead::failed(ReadStatus::Unavailable)))
        .collect()
}

/// The runners of `target`, reused for [`TTL`] per GitHub API, App and target.
pub async fn runners(api: &str, credentials: &Credentials, target: &Target) -> RunnerRead {
    CACHE.read(api, credentials, target, Instant::now()).await
}

/// An organization login GitHub could have issued: letters, digits, `-` and `_`, so it is one path segment.
pub fn valid_account(account: &str) -> bool {
    (1..=100).contains(&account.len())
        && account
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Key {
    api: String,
    app_id: i64,
    target: Target,
}

type Slot = Arc<AsyncMutex<Option<(Instant, RunnerRead)>>>;

/// Listings by GitHub API, App and target. Every check of an entry's age is against the `now` its caller gives.
#[derive(Default)]
pub(crate) struct Cache(Mutex<HashMap<Key, Slot>>);

static CACHE: LazyLock<Cache> = LazyLock::new(Cache::default);

impl Cache {
    /// The listing of `target`, read at most [`TTL`] before `now`, or read now.
    pub(crate) async fn read(
        &self,
        api: &str,
        credentials: &Credentials,
        target: &Target,
        now: Instant,
    ) -> RunnerRead {
        let fresh = |read_at: &Instant| now.saturating_duration_since(*read_at) < TTL;
        let slot = self.slot(
            Key {
                api: api.trim_end_matches('/').to_owned(),
                app_id: credentials.app_id,
                target: target.clone(),
            },
            fresh,
        );
        let mut entry = slot.lock().await;
        if let Some((read_at, read)) = entry.as_ref()
            && fresh(read_at)
        {
            return read.clone();
        }
        let read = match list(api, credentials, target).await {
            Ok((runners, whole)) => RunnerRead {
                status: ReadStatus::Ok,
                runners,
                whole,
                read_at: Utc::now(),
            },
            Err(status) => RunnerRead::failed(status),
        };
        *entry = Some((now, read.clone()));
        read
    }

    fn slot(&self, key: Key, fresh: impl Fn(&Instant) -> bool) -> Slot {
        let mut entries = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Keep in-flight slots so concurrent misses for one target share a read.
        entries.retain(|_, slot| {
            Arc::strong_count(slot) > 1
                || slot
                    .try_lock()
                    .is_ok_and(|entry| entry.as_ref().is_some_and(|(read_at, _)| fresh(read_at)))
        });
        Arc::clone(entries.entry(key).or_default())
    }
}

/// The grant one listing asks for: read only, never write.
fn grant(target: &Target) -> BTreeMap<String, String> {
    let name = match target {
        Target::Organization { .. } => "organization_self_hosted_runners",
        Target::Repository { .. } => "administration",
    };
    BTreeMap::from([(name.to_owned(), "read".to_owned())])
}

/// The body of the token request for `target`: its grant, and for a repository its one repository ID.
pub(crate) fn mint_body(target: &Target) -> Value {
    match target {
        Target::Organization { .. } => json!({"permissions": grant(target)}),
        Target::Repository { repository_id, .. } => {
            json!({"repository_ids": [repository_id], "permissions": grant(target)})
        }
    }
}

async fn list(
    api: &str,
    credentials: &Credentials,
    target: &Target,
) -> Result<(Vec<Runner>, bool), ReadStatus> {
    let (installation_id, path) = match target {
        Target::Organization {
            installation_id,
            account,
        } => {
            if !valid_account(account) {
                return Err(ReadStatus::Unavailable);
            }
            (*installation_id, format!("/orgs/{account}/actions/runners"))
        }
        Target::Repository {
            installation_id,
            repository,
            ..
        } => {
            let repository = Repository::parse(repository).map_err(|_| ReadStatus::Unavailable)?;
            (
                *installation_id,
                format!("{}/actions/runners", repository.path()),
            )
        }
    };
    let token = mint(api, credentials, installation_id, target).await?;
    let mut runners = Vec::new();
    let mut seen = HashSet::new();
    let mut whole = false;
    for page in 1..=PAGES {
        let answer = send(
            request(Method::GET, api, &path)
                .token(token.as_str())
                .query([("per_page", PAGE_SIZE), ("page", page)]),
        )
        .await
        .map_err(|_| ReadStatus::Unavailable)?;
        refused(&answer)?;
        let rows = answer
            .json::<RunnerPage>()
            .map_err(|_| ReadStatus::Unavailable)?
            .runners;
        if rows.len() > PAGE_SIZE {
            return Err(ReadStatus::Unavailable);
        }
        let full = rows.len() == PAGE_SIZE;
        for row in rows {
            if row.id <= 0 {
                return Err(ReadStatus::Unavailable);
            }
            // A runner that moves between pages while they are read is listed once.
            if seen.insert(row.id) {
                runners.push(row.into());
            }
        }
        if !full {
            whole = true;
            break;
        }
    }
    Ok((runners, whole))
}

/// A token for one listing, accepted only when GitHub grants exactly the read asked for (and `metadata: read`) for
/// at most an hour, and for a repository on that repository alone.
async fn mint(
    api: &str,
    credentials: &Credentials,
    installation_id: i64,
    target: &Target,
) -> Result<Zeroizing<String>, ReadStatus> {
    let jwt = Zeroizing::new(
        credentials
            .jwt()
            .await
            .map_err(|_| ReadStatus::Unavailable)?,
    );
    let answer = send(
        request(
            Method::POST,
            api,
            &format!("/app/installations/{installation_id}/access_tokens"),
        )
        .token(jwt.as_str())
        .json(mint_body(target)),
    )
    .await
    .map_err(|_| ReadStatus::Unavailable)?;
    refused(&answer)?;
    let reply: Value = answer.json().map_err(|_| ReadStatus::Unavailable)?;
    let (token, _) = checked(&reply, &grant(target), Utc::now())
        .filter(|_| audience_ok(&reply, target))
        .ok_or(ReadStatus::Unavailable)?;
    orbit_github_api::GitHubApi::resolve_current()
        .await
        .bind_token_installation(&token, installation_id);
    Ok(Zeroizing::new(token))
}

/// Whether a mint answer covers only what `target` lists: any organization token, and for a repository a token whose
/// `repository_selection` is `selected` and whose `repositories` are exactly that one repository ID. A missing,
/// `null`, empty or wider list, or an all-repositories grant, fails closed.
pub(crate) fn audience_ok(reply: &Value, target: &Target) -> bool {
    match target {
        Target::Organization { .. } => true,
        Target::Repository { repository_id, .. } => {
            reply["repository_selection"].as_str() == Some("selected")
                && matches!(
                    reply["repositories"].as_array().map(Vec::as_slice),
                    Some([only]) if only["id"].as_i64() == Some(*repository_id)
                )
        }
    }
}

/// Why GitHub refused an answer, `Ok` for a success.
fn refused(answer: &Answer) -> Result<(), ReadStatus> {
    if answer.status().as_u16() == 422 {
        return Err(ReadStatus::Forbidden);
    }
    match classify::refusal(
        answer.status(),
        answer.headers(),
        &answer.json().unwrap_or(Value::Null),
        Utc::now(),
    ) {
        None => Ok(()),
        Some(ReadError::RateLimited(_)) => Err(ReadStatus::RateLimited),
        Some(ReadError::NotAuthorized(
            Denial::Forbidden | Denial::NotFound | Denial::NotGranted,
        )) => Err(ReadStatus::Forbidden),
        Some(_) => Err(ReadStatus::Unavailable),
    }
}

#[derive(Deserialize)]
struct RunnerPage {
    runners: Vec<RunnerRow>,
}

#[derive(Deserialize)]
struct RunnerRow {
    id: i64,
    name: String,
    os: String,
    status: String,
    busy: bool,
    #[serde(default)]
    ephemeral: Option<bool>,
    #[serde(default)]
    runner_group_id: Option<i64>,
    #[serde(default)]
    labels: Vec<Label>,
}

#[derive(Deserialize)]
struct Label {
    name: String,
}

impl From<RunnerRow> for Runner {
    fn from(row: RunnerRow) -> Self {
        Self {
            id: row.id,
            name: row.name,
            os: row.os,
            status: row.status,
            busy: row.busy,
            ephemeral: row.ephemeral.unwrap_or(false),
            runner_group_id: row.runner_group_id,
            labels: row.labels.into_iter().map(|label| label.name).collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_plain_login_is_an_account() {
        for good in ["hardimpactdev", "a", "a-b_c9"] {
            assert!(valid_account(good), "{good}");
        }
        for bad in [
            "",
            "a/b",
            "a?b",
            "a#b",
            "..",
            "a.b",
            "a b",
            &"x".repeat(101),
        ] {
            assert!(!valid_account(bad), "{bad}");
        }
    }

    #[test]
    fn every_grant_is_read_only() {
        let org = Target::Organization {
            installation_id: 1,
            account: "acme".into(),
        };
        let repo = Target::Repository {
            installation_id: 1,
            repository_id: 9,
            repository: "acme/shop".into(),
        };
        assert_eq!(
            mint_body(&org),
            json!({"permissions": {"organization_self_hosted_runners": "read"}})
        );
        assert_eq!(
            mint_body(&repo),
            json!({"repository_ids": [9], "permissions": {"administration": "read"}})
        );
    }

    #[test]
    fn a_repository_token_must_be_selected_for_exactly_that_repository() {
        let repo = Target::Repository {
            installation_id: 1,
            repository_id: 9,
            repository: "acme/shop".into(),
        };
        let org = Target::Organization {
            installation_id: 1,
            account: "acme".into(),
        };
        assert!(audience_ok(
            &json!({"repository_selection": "selected", "repositories": [{"id": 9}]}),
            &repo
        ));
        assert!(audience_ok(&json!({}), &org));
        for bad in [
            json!({"repository_selection": "selected"}),
            json!({"repository_selection": "selected", "repositories": null}),
            json!({"repository_selection": "all", "repositories": [{"id": 9}]}),
            json!({"repositories": [{"id": 9}]}),
            json!({"repository_selection": "selected", "repositories": []}),
            json!({"repository_selection": "selected", "repositories": [{"id": 9}, {"id": 10}]}),
            json!({"repository_selection": "selected", "repositories": [{"id": 10}]}),
            json!({"repository_selection": "selected", "repositories": [{"id": "9"}]}),
            json!({"repository_selection": "selected", "repositories": {"id": 9}}),
        ] {
            assert!(!audience_ok(&bad, &repo), "{bad}");
        }
    }

    #[test]
    fn error_codes_follow_the_status() {
        assert_eq!(ReadStatus::Ok.error_code(), None);
        assert_eq!(ReadStatus::Suspended.error_code(), None);
        assert_eq!(
            ReadStatus::Forbidden.error_code(),
            Some("github.permission_missing")
        );
        assert_eq!(
            ReadStatus::RateLimited.error_code(),
            Some("github.rate_limited")
        );
        assert_eq!(
            ReadStatus::Unavailable.error_code(),
            Some("github.unavailable")
        );
    }
}
