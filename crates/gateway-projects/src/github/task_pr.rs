//! Ready pull requests on branches published through the Gateway's GitHub App.

use orbit_extension::{
    HostResult, PublishedPullRequest, Refusal, ReviewedPullRequest, TaskPullRequest,
};
use reqwest::{Client, Method, RequestBuilder};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::time::Duration;

use super::{Access, Repository, token};

const HEAD_MISMATCH: &str = "tasks.pull_request_head_mismatch";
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
    if let Ok(client) = client() {
        let revoke = request(&client, api, &token, Method::DELETE, "/installation/token");
        if !matches!(revoke.send().await, Ok(response) if response.status().is_success()) {
            tracing::warn!("Could not revoke the task publication token before expiry");
        }
    }
    result
}

fn client() -> HostResult<Client> {
    orbit_http::hardened_client(
        std::time::Duration::from_secs(5),
        std::time::Duration::from_secs(15),
    )
    .timeout(std::time::Duration::from_secs(15))
    .build()
    .map_err(|_| failed())
}

fn request(client: &Client, api: &str, token: &str, method: Method, path: &str) -> RequestBuilder {
    client
        .request(method, format!("{}{path}", api.trim_end_matches('/')))
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .header("User-Agent", "orbit-gateway")
        .bearer_auth(token)
}

async fn send<T: DeserializeOwned>(request: RequestBuilder) -> HostResult<T> {
    let response = request.send().await.map_err(|_| failed())?;
    if !response.status().is_success() {
        return Err(failed());
    }
    orbit_http::read_bounded_json(response, super::BODY_LIMIT)
        .await
        .map_err(|_| failed())
}

#[derive(Deserialize)]
struct Pull {
    number: u64,
    node_id: String,
    html_url: String,
    state: String,
    draft: bool,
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
struct Text<'a> {
    title: &'a str,
    body: &'a str,
}

#[derive(Serialize)]
struct Open<'a> {
    #[serde(flatten)]
    text: Text<'a>,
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
                "tasks.pull_request_unowned",
                "The pull request is outside the task's GitHub App publication.",
            ));
        }
        if pull.head.sha != commit {
            return Err(Refusal::conflict(
                HEAD_MISMATCH,
                "The pull request does not point to the reviewed commit.",
            ));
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
                return Err(Refusal::conflict(
                    "tasks.pull_request_ambiguous",
                    "More than one open pull request uses the task branch.",
                ));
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

pub async fn ready(
    api: &str,
    token: &str,
    branch: Branch<'_>,
    review: ReviewedPullRequest,
) -> HostResult<PublishedPullRequest> {
    let client = client()?;
    let path = format!("{}/pulls", branch.repository.path());
    let call = |method, path: &str| request(&client, api, token, method, path);
    let source = format!("{}:{}", branch.repository.owner, branch.head);
    let text = Text {
        title: &review.title,
        body: &review.body,
    };
    let commit = review.commit.as_str();
    let open = branch
        .open_pull(commit, &HEAD_LAG, || {
            send(call(Method::GET, &path).query(&[("state", "open"), ("head", source.as_str())]))
        })
        .await?;
    let pull: Pull = match target(open, review.pull_request)? {
        Target::Open => {
            send(call(Method::POST, &path).json(&Open {
                text,
                head: branch.head,
                base: branch.base,
                draft: false,
            }))
            .await?
        }
        Target::Update(number) => {
            send(call(Method::PATCH, &format!("{path}/{number}")).json(&text)).await?
        }
    };
    branch.verify(&pull, commit)?;
    if review
        .pull_request
        .is_some_and(|number| number != pull.number)
    {
        return Err(not_open());
    }
    if pull.draft {
        mark_ready(&client, api, token, &pull.node_id, commit).await?;
    }
    let repository_id = pull.base.repo.as_ref().and_then(|repo| repo.id);
    Ok(PublishedPullRequest {
        pull_request: TaskPullRequest {
            number: pull.number,
            url: pull.html_url,
            commit: review.commit,
        },
        repository_id,
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Ready {
    id: String,
    is_draft: bool,
    head_ref_oid: String,
    state: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GraphData {
    mark_pull_request_ready_for_review: Marked,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Marked {
    pull_request: Ready,
}

async fn mark_ready(
    client: &Client,
    api: &str,
    token: &str,
    id: &str,
    commit: &str,
) -> HostResult<()> {
    #[derive(Serialize)]
    struct Mutation<'a> {
        query: &'static str,
        variables: Variables<'a>,
    }

    #[derive(Serialize)]
    struct Variables<'a> {
        id: &'a str,
    }

    #[derive(Deserialize)]
    struct Response {
        data: GraphData,
    }

    let response: Response = send(request(client, api, token, Method::POST, "/graphql").json(&Mutation {
        query: "mutation($id: ID!) { markPullRequestReadyForReview(input: {pullRequestId: $id}) { pullRequest { id isDraft headRefOid state } } }",
        variables: Variables { id },
    })).await?;
    let pull = response
        .data
        .mark_pull_request_ready_for_review
        .pull_request;
    if pull.id == id && !pull.is_draft && pull.head_ref_oid == commit && pull.state == "OPEN" {
        Ok(())
    } else {
        Err(failed())
    }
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
