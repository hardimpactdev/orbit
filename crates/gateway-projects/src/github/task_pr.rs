//! Ready pull requests on branches published through the Gateway's GitHub App.

use orbit_extension::{
    HostResult, PublishedPullRequest, Refusal, ReviewedPullRequest, TaskPullRequest,
};
use reqwest::{Client, Method, RequestBuilder};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use super::{Access, Repository, token};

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
                "tasks.pull_request_head_mismatch",
                "The pull request does not point to the reviewed commit.",
            ));
        }
        Ok(())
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
    let open: Vec<Pull> =
        send(call(Method::GET, &path).query(&[("state", "open"), ("head", source.as_str())]))
            .await?;
    let text = Text {
        title: &review.title,
        body: &review.body,
    };
    let commit = review.commit.as_str();
    let pull: Pull = match open.as_slice() {
        [] => {
            send(call(Method::POST, &path).json(&Open {
                text,
                head: branch.head,
                base: branch.base,
                draft: false,
            }))
            .await?
        }
        [pull] => {
            branch.verify(pull, commit)?;
            send(call(Method::PATCH, &format!("{path}/{}", pull.number)).json(&text)).await?
        }
        _ => {
            return Err(Refusal::conflict(
                "tasks.pull_request_ambiguous",
                "More than one open pull request uses the task branch.",
            ));
        }
    };
    branch.verify(&pull, commit)?;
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
