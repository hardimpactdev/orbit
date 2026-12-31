//! Task pull requests on branches published through the Hub's GitHub App.

use orbit_extension::{
    HostResult, PublishedPullRequest, Refusal, ReviewedPullRequest, TaskPullRequest,
};
use orbit_github_api::{GitHubApi, Priority, RequestSpec};
use reqwest::Method;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::time::Duration;

use super::{Access, Repository, token};

const HEAD_MISMATCH: &str = "tasks.pull_request_head_mismatch";
/// The branch has an open pull request that the Hub's GitHub App did not open.
pub const UNOWNED: &str = "tasks.pull_request_unowned";
/// The branch has several open pull requests.
pub const AMBIGUOUS: &str = "tasks.pull_request_ambiguous";
/// GitHub can answer with an open pull request's previous head for a moment after a push.
const HEAD_LAG: [Duration; 3] = [
    Duration::from_millis(500),
    Duration::from_secs(1),
    Duration::from_secs(2),
];

fn failed() -> Refusal {
    Refusal::new(
        502,
        "tasks.github_failed",
        "GitHub did not accept the task publication or returned an invalid answer.",
    )
}

pub async fn with_token<T>(
    api: &str,
    repository: &Repository,
    use_token: impl AsyncFnOnce(&str) -> HostResult<T>,
) -> HostResult<T> {
    let token = token::repository_token(api, repository, Access::Write)
        .await
        .map_err(|error| Refusal::conflict("tasks.github_token_unavailable", error.to_string()))?;
    let token = zeroize::Zeroizing::new(token.token);
    if !orbit_proto::github_credentials::valid_token(&token) {
        return Err(failed());
    }
    let result = use_token(&token).await;
    let revoke = request(api, &token, Method::DELETE, "/installation/token");
    if !matches!(
        GitHubApi::resolve_current().await.send(revoke).await,
        Ok(response) if response.successful()
    ) {
        tracing::warn!("Could not revoke the task publication token before expiry");
    }
    result
}

fn request(api: &str, token: &str, method: Method, path: &str) -> RequestSpec {
    RequestSpec::path("task_pr", method, api, path)
        .bearer_token(token)
        .priority(Priority::Critical)
        .body_limit(super::BODY_LIMIT)
        .timeout(Duration::from_secs(15))
}

async fn send<T: DeserializeOwned>(spec: RequestSpec) -> HostResult<T> {
    let response = GitHubApi::resolve_current()
        .await
        .send(spec)
        .await
        .map_err(|_| failed())?;
    if !response.successful() {
        return Err(failed());
    }
    response.json().map_err(|_| failed())
}

#[derive(Deserialize)]
struct Pull {
    draft: bool,
    /// Its name in GraphQL.
    #[serde(default)]
    node_id: String,
    number: u64,
    html_url: String,
    state: String,
    head: Ref,
    base: Ref,
    user: Option<User>,
}

#[derive(Deserialize)]
struct User {
    login: String,
    #[serde(rename = "type")]
    kind: String,
}

#[derive(Deserialize)]
struct Ref {
    #[serde(rename = "ref")]
    name: String,
    sha: String,
    repo: Option<PullRepo>,
}

#[derive(Deserialize)]
struct PullRepo {
    full_name: String,
    #[serde(default)]
    id: Option<i64>,
}

#[derive(Serialize)]
struct Update<'a> {
    body: &'a str,
}

#[derive(Serialize)]
struct Open<'a> {
    title: &'a str,
    body: &'a str,
    head: &'a str,
    base: &'a str,
    draft: bool,
}

pub struct Branch<'a> {
    pub repository: &'a Repository,
    pub head: &'a str,
    pub base: &'a str,
    pub app_slug: &'a str,
}

impl Branch<'_> {
    fn verify(&self, pull: &Pull, commit: &str) -> HostResult<()> {
        let identity = format!("{}/{}", self.repository.owner, self.repository.name);
        let same_repo = |r: &Ref| {
            r.repo
                .as_ref()
                .is_some_and(|repo| repo.full_name.eq_ignore_ascii_case(&identity))
        };
        let bot = format!("{}[bot]", self.app_slug);
        if pull.state != "open"
            || pull.head.name != self.head
            || pull.base.name != self.base
            || !same_repo(&pull.head)
            || !same_repo(&pull.base)
            || !pull
                .user
                .as_ref()
                .is_some_and(|user| user.kind == "Bot" && user.login.eq_ignore_ascii_case(&bot))
        {
            return Err(Refusal::conflict(
                UNOWNED,
                "The pull request is outside the task's GitHub App publication.",
            ));
        }
        if pull.head.sha != commit {
            return Err(head_mismatch());
        }
        Ok(())
    }

    /// The task branch's one open pull request, verified, or `None`. Only a lagging head is read again, after each delay.
    async fn open_pull<F: Future<Output = HostResult<Vec<Pull>>>>(
        &self,
        commit: &str,
        delays: &[Duration],
        mut list: impl FnMut() -> F,
    ) -> HostResult<Option<Pull>> {
        let mut delays = delays.iter();
        loop {
            let mut open = list().await?;
            if open.len() > 1 {
                return Err(ambiguous());
            }
            let Some(pull) = open.pop() else {
                return Ok(None);
            };
            match (self.verify(&pull, commit), delays.next()) {
                (Err(refusal), Some(delay)) if refusal.code == HEAD_MISMATCH => {
                    tokio::time::sleep(*delay).await;
                }
                (result, _) => return result.map(|()| Some(pull)),
            }
        }
    }
}

fn head_mismatch() -> Refusal {
    Refusal::conflict(
        HEAD_MISMATCH,
        "The pull request does not point to the reviewed commit.",
    )
}

fn ambiguous() -> Refusal {
    Refusal::conflict(
        AMBIGUOUS,
        "More than one open pull request uses the task branch.",
    )
}

fn not_open() -> Refusal {
    Refusal::conflict(
        "tasks.pull_request_not_open",
        "The task's pull request closed or was replaced during the revision. No other pull request is opened in its place.",
    )
}

/// What a publication does on GitHub.
#[derive(Debug, PartialEq, Eq)]
enum Target {
    /// Open the task's first pull request.
    Open,
    /// Update the task's open pull request with this number.
    Update(u64),
}

/// A task with a recorded pull request only ever updates that one, still open on its branch; only a task with none
/// opens one.
fn target(open: Option<Pull>, recorded: Option<u64>) -> HostResult<Target> {
    match (open, recorded) {
        (None, None) => Ok(Target::Open),
        (Some(pull), None) => Ok(Target::Update(pull.number)),
        (Some(pull), Some(number)) if pull.number == number => Ok(Target::Update(number)),
        (_, Some(_)) => Err(not_open()),
    }
}

/// Reads the open pull requests of `branch`.
async fn list(api: &str, token: &str, branch: &Branch<'_>) -> HostResult<Vec<Pull>> {
    let path = format!("{}/pulls", branch.repository.path());
    let source = format!("{}:{}", branch.repository.owner, branch.head);
    send(
        request(api, token, Method::GET, &path)
            .cache(orbit_github_api::CachePolicy::Conditional)
            .query([
                ("state".to_owned(), "open".to_owned()),
                ("head".to_owned(), source),
            ]),
    )
    .await
}

/// The number of the branch's open pull request, if any. Refuses one that the Hub's GitHub App did not open, and several.
/// Its commit is not judged: GitHub can answer with an earlier one for a moment.
pub async fn owned(api: &str, token: &str, branch: &Branch<'_>) -> HostResult<Option<u64>> {
    let mut open = list(api, token, branch).await?;
    if open.len() > 1 {
        return Err(ambiguous());
    }
    let Some(pull) = open.pop() else {
        return Ok(None);
    };
    branch.verify(&pull, &pull.head.sha)?;
    Ok(Some(pull.number))
}

pub async fn ready(
    api: &str,
    token: &str,
    branch: Branch<'_>,
    review: ReviewedPullRequest,
) -> HostResult<PublishedPullRequest> {
    let commit = review.commit.clone();
    let pull = publish(api, token, &branch, review).await?;
    Ok(published(pull, commit))
}

/// [`ready`] for a pull request that is nobody's draft: one that somebody made a draft is marked ready for review, and
/// only GitHub's word that it is ready at the reviewed commit counts.
pub async fn ready_for_review(
    api: &str,
    token: &str,
    branch: Branch<'_>,
    review: ReviewedPullRequest,
) -> HostResult<PublishedPullRequest> {
    let commit = review.commit.clone();
    let pull = publish(api, token, &branch, review).await?;
    if pull.draft {
        mark_ready(api, token, &pull.node_id, commit.as_str()).await?;
    }
    Ok(published(pull, commit))
}

/// Marks the pull request with GraphQL ID `id` ready for review. REST cannot.
async fn mark_ready(api: &str, token: &str, id: &str, commit: &str) -> HostResult<()> {
    #[derive(Deserialize)]
    struct Reply {
        data: Option<Data>,
    }
    #[derive(Deserialize)]
    struct Data {
        change: Option<Change>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Change {
        pull_request: State,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct State {
        head_ref_oid: String,
        is_draft: bool,
    }
    let query = "mutation Ready($id: ID!) { change: markPullRequestReadyForReview(input:{pullRequestId:$id}) { pullRequest { headRefOid isDraft } } }";
    let body = serde_json::json!({"query": query, "variables": {"id": id}});
    let request = request(api, token, Method::POST, "/graphql")
        .json_body(&body)
        .map_err(|_| failed())?;
    let state = send::<Reply>(request)
        .await?
        .data
        .and_then(|data| data.change)
        .ok_or_else(failed)?
        .pull_request;
    if state.is_draft {
        return Err(failed());
    }
    if state.head_ref_oid != commit {
        return Err(head_mismatch());
    }
    Ok(())
}

fn published(pull: Pull, commit: orbit_proto::instance_check::Commit) -> PublishedPullRequest {
    PublishedPullRequest {
        repository_id: pull.base.repo.as_ref().and_then(|repo| repo.id),
        pull_request: TaskPullRequest {
            number: pull.number,
            url: pull.html_url,
            commit,
        },
    }
}

/// Opens or updates the pull request of `branch`, and answers it as GitHub then has it.
async fn publish(
    api: &str,
    token: &str,
    branch: &Branch<'_>,
    review: ReviewedPullRequest,
) -> HostResult<Pull> {
    let path = format!("{}/pulls", branch.repository.path());
    let call = |method, path: &str| request(api, token, method, path);
    let commit = review.commit.as_str();
    let open = branch
        .open_pull(commit, &HEAD_LAG, || list(api, token, branch))
        .await?;
    let pull: Pull = match target(open, review.pull_request)? {
        Target::Open => {
            send(
                call(Method::POST, &path)
                    .json_body(&Open {
                        title: &review.title,
                        body: &review.body,
                        head: branch.head,
                        base: branch.base,
                        draft: review.draft,
                    })
                    .map_err(|_| failed())?,
            )
            .await?
        }
        // Preserve the existing title and draft status, including edits made on GitHub.
        Target::Update(number) => {
            send(
                call(Method::PATCH, &format!("{path}/{number}"))
                    .json_body(&Update { body: &review.body })
                    .map_err(|_| failed())?,
            )
            .await?
        }
    };
    branch.verify(&pull, commit)?;
    if review.draft && !pull.draft {
        return Err(failed());
    }
    if review
        .pull_request
        .is_some_and(|number| number != pull.number)
    {
        return Err(not_open());
    }
    Ok(pull)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    const REVIEWED: &str = "13228f8f";
    const STALE: (&str, &str) = ("0ld", "orbit[bot]");
    const FRESH: (&str, &str) = (REVIEWED, "orbit[bot]");

    fn pull((sha, login): (&str, &str)) -> Pull {
        serde_json::from_value(serde_json::json!({
            "number": 458, "node_id": "PR_1", "html_url": "https://github.com/acme/shop/pull/458",
            "state": "open", "draft": false, "user": {"login": login, "type": "Bot"},
            "head": {"ref": "task-1", "sha": sha, "repo": {"full_name": "acme/shop"}},
            "base": {"ref": "main", "sha": "base", "repo": {"full_name": "acme/shop", "id": 1}}
        }))
        .unwrap()
    }

    /// Reads the task branch's open pull request through `read`, which gets the read's index. Answers the reads made.
    async fn open_pull(
        delays: &[Duration],
        read: impl Fn(usize) -> HostResult<Vec<Pull>>,
    ) -> (HostResult<Option<Pull>>, usize) {
        let repository = Repository {
            owner: "acme".into(),
            name: "shop".into(),
        };
        let branch = Branch {
            repository: &repository,
            head: "task-1",
            base: "main",
            app_slug: "orbit",
        };
        let reads = std::cell::Cell::new(0);
        let result = branch
            .open_pull(REVIEWED, delays, || {
                let n = reads.replace(reads.get() + 1);
                std::future::ready(read(n))
            })
            .await;
        (result, reads.get())
    }

    #[test]
    fn only_opening_a_pull_request_sets_its_title() {
        let payload = serde_json::to_value(Open {
            title: "Checked branch",
            body: "Review pending",
            head: "task-1",
            base: "main",
            draft: true,
        })
        .unwrap();
        assert_eq!(
            payload,
            serde_json::json!({
                "title": "Checked branch", "body": "Review pending",
                "head": "task-1", "base": "main", "draft": true
            })
        );
        let update = serde_json::to_value(Update { body: "Reviewed" }).unwrap();
        assert_eq!(update, serde_json::json!({"body": "Reviewed"}));
    }

    #[tokio::test]
    async fn draft_publication_requires_the_task_repository_and_base() {
        for alter in [
            (|p: &mut Pull| p.base.name = "release".into()) as fn(&mut Pull),
            |p| p.head.repo.as_mut().unwrap().full_name = "fork/shop".into(),
            |p| p.base.repo = None,
            |p| p.head.name = "another-task".into(),
        ] {
            let (answer, reads) = open_pull(&HEAD_LAG, |_| {
                let mut candidate = pull(FRESH);
                candidate.draft = true;
                alter(&mut candidate);
                Ok(vec![candidate])
            })
            .await;
            assert_eq!(answer.err().unwrap().code, "tasks.pull_request_unowned");
            assert_eq!(reads, 1);
        }
    }

    #[tokio::test]
    async fn a_lagging_head_is_read_again_until_it_is_the_reviewed_commit() {
        let heads = [STALE, STALE, FRESH];
        let (result, reads) = open_pull(&[Duration::ZERO; 3], |n| Ok(vec![pull(heads[n])])).await;
        assert_eq!(result.unwrap().unwrap().head.sha, REVIEWED);
        assert_eq!(reads, 3);

        let (result, reads) = open_pull(&[Duration::ZERO; 3], |_| Ok(vec![pull(STALE)])).await;
        assert_eq!(result.err().unwrap().code, HEAD_MISMATCH);
        assert_eq!(reads, 4);
    }

    /// A revision updates only the task's recorded pull request: one that closed or was replaced fails closed instead
    /// of opening another.
    #[test]
    fn a_recorded_pull_request_is_updated_and_never_replaced() {
        assert_eq!(target(None, None).unwrap(), Target::Open);
        assert_eq!(
            target(Some(pull(FRESH)), None).unwrap(),
            Target::Update(458)
        );
        assert_eq!(
            target(Some(pull(FRESH)), Some(458)).unwrap(),
            Target::Update(458)
        );
        for refused in [
            target(None, Some(458)),
            target(Some(pull(FRESH)), Some(457)),
        ] {
            assert_eq!(refused.unwrap_err().code, "tasks.pull_request_not_open");
        }
    }

    #[tokio::test]
    async fn a_current_head_or_any_other_refusal_answers_without_waiting() {
        let started = Instant::now();
        let (result, reads) = open_pull(&HEAD_LAG, |_| Ok(vec![pull(FRESH)])).await;
        assert!(result.unwrap().is_some());
        assert_eq!(reads, 1);

        let (result, reads) =
            open_pull(&HEAD_LAG, |_| Ok(vec![pull(("0ld", "someone-else[bot]"))])).await;
        assert_eq!(result.err().unwrap().code, "tasks.pull_request_unowned");
        assert_eq!(reads, 1);

        let (result, reads) = open_pull(&HEAD_LAG, |_| Err(failed())).await;
        assert_eq!(result.err().unwrap().code, "tasks.github_failed");
        assert_eq!(reads, 1);

        let (result, reads) = open_pull(&HEAD_LAG, |_| Ok(vec![pull(STALE), pull(STALE)])).await;
        assert_eq!(result.err().unwrap().code, "tasks.pull_request_ambiguous");
        assert_eq!(reads, 1);
        assert!(started.elapsed() < HEAD_LAG[0]);
    }
}
