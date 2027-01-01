//! Typed GitHub REST and GraphQL calls made with a repository-scoped App installation token.

use std::{
    fmt,
    pin::Pin,
    sync::{Arc, RwLock},
    time::Duration,
};

use orbit_github_api::{ApiError, CachePolicy, GitHubApi, Priority, RequestSpec, Response};
use reqwest::{
    Method, StatusCode, Url,
    header::{HeaderMap, LINK},
};
use serde::{
    Deserialize, Serialize,
    de::{DeserializeOwned, IgnoredAny},
};

use orbit_proto::dependencies::{Lockfile, MAX_LOCKFILE_BYTES};

const PAGE_SIZE: usize = 100;
const MAX_PAGES: usize = 10;
const BODY_LIMIT: usize = 2 * 1024 * 1024;

/// The result of a GitHub call.
pub type Result<T> = std::result::Result<T, Error>;

/// A failed GitHub call. Errors carry no tokens, request bodies or provider messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// An API URL, repository, credential or request argument is invalid.
    Invalid(&'static str),
    /// The HTTP client could not be built or the request did not complete.
    Transport,
    /// GitHub refused the HTTP request.
    Http(StatusCode),
    /// GitHub returned a GraphQL error.
    GraphQl,
    /// A response was malformed, incomplete or exceeded the read limit.
    Response,
    /// A lockfile exceeded the bounded read size.
    LockfileTooLarge(Lockfile),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(field) => write!(f, "invalid GitHub {field}"),
            Self::Transport => f.write_str("GitHub request failed"),
            Self::Http(status) => write!(f, "GitHub returned HTTP {}", status.as_u16()),
            Self::GraphQl => f.write_str("GitHub refused the merge queue mutation"),
            Self::Response => f.write_str("GitHub did not return a usable response"),
            Self::LockfileTooLarge(file) => {
                write!(f, "{} exceeds the lockfile size limit", file.name())
            }
        }
    }
}

impl std::error::Error for Error {}

/// Fresh installation access once GitHub refused the client's token: the new token, or `None` when there is none.
#[derive(Clone)]
pub struct Refresh(Arc<dyn Fn() -> RefreshFuture + Send + Sync>);

/// What a [`Refresh`] call answers, once it resolves.
pub type RefreshFuture = Pin<Box<dyn Future<Output = Option<String>> + Send + 'static>>;

impl Refresh {
    /// Wraps the call that answers fresh access.
    pub fn new(refresh: impl Fn() -> RefreshFuture + Send + Sync + 'static) -> Self {
        Self(Arc::new(refresh))
    }
}

impl fmt::Debug for Refresh {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Refresh")
    }
}

/// The requested GitHub pull request state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum DraftState {
    /// Keep a revision out of review and merge admission.
    Draft,
    /// Mark a verified draft ready for review.
    Ready,
}

/// Who put a pull request into its current draft state, read from GitHub's timeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(
    clippy::exhaustive_enums,
    reason = "callers must decide every draft origin explicitly"
)]
pub enum DraftOrigin {
    /// The pull request is not a draft on GitHub.
    Ready,
    /// The latest draft transition on GitHub was `ConvertToDraftEvent` by a GitHub App bot with this account ID.
    ConvertedByBot(u64),
    /// The pull request is a draft with no `ConvertToDraftEvent` or `ReadyForReviewEvent` on its timeline
    /// (it has been a draft since it was opened).
    OpenedAsDraft,
    /// The latest draft transition was by a person, deleted account, or non-bot actor (or was unreadable).
    External,
}

/// A client for one repository. The caller supplies the installation token minted by the Hub's GitHub App. Clones
/// share the token, so a token replaced after GitHub refused it serves every later call.
#[derive(Clone)]
pub struct RepositoryClient {
    api_service: GitHubApi,
    caller: &'static str,
    priority: Priority,
    /// How reads use the cache of the whole process.
    reads: CachePolicy,
    api: Url,
    owner: String,
    name: String,
    repository: Url,
    graphql: Url,
    authorization: Arc<RwLock<String>>,
    refresh: Option<Refresh>,
    refresh_lock: Arc<tokio::sync::Mutex<()>>,
}

impl fmt::Debug for RepositoryClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RepositoryClient")
            .field("api_service", &self.api_service)
            .field("caller", &self.caller)
            .field("priority", &self.priority)
            .field("api", &self.api)
            .field("repository", &self.repository)
            .field("graphql", &self.graphql)
            .finish_non_exhaustive()
    }
}

impl RepositoryClient {
    /// Binds the client to an API base URL and a repository in `owner/name` form.
    ///
    /// The installation token must grant the permissions for the calls the caller will make.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid argument or a client initialization failure.
    pub fn new(api: &str, repository: &str, installation_token: &str) -> Result<Self> {
        let api = Url::parse(api).map_err(|_| Error::Invalid("API URL"))?;
        if !matches!(api.scheme(), "http" | "https")
            || !api.has_host()
            || !api.username().is_empty()
            || api.password().is_some()
            || api.query().is_some()
            || api.fragment().is_some()
        {
            return Err(Error::Invalid("API URL"));
        }
        let (owner, name) = repository
            .split_once('/')
            .filter(|(owner, name)| valid_repository_part(owner) && valid_repository_part(name))
            .ok_or(Error::Invalid("repository"))?;
        let authorization = validate_token(installation_token)?;
        let (owner, name) = (owner.to_owned(), name.to_owned());

        let repository = path(&api, &["repos", &owner, &name])?;
        let mut graphql = path(&api, &["graphql"])?;
        if let Some(prefix) = api.path().trim_end_matches('/').strip_suffix("/api/v3") {
            graphql.set_path(&format!("{prefix}/api/graphql"));
        }
        Ok(Self {
            api_service: GitHubApi::standalone(),
            caller: "github_repository",
            priority: Priority::Critical,
            reads: CachePolicy::Conditional,
            api,
            owner,
            name,
            repository,
            graphql,
            authorization: Arc::new(RwLock::new(authorization)),
            refresh: None,
            refresh_lock: Arc::new(tokio::sync::Mutex::new(())),
        })
    }

    /// Routes all requests through a shared [`GitHubApi`] service so quota tracking, priority
    /// shedding, and conditional `ETag` caching are shared across the entire process.
    #[must_use]
    pub fn with_github_api(mut self, api_service: GitHubApi) -> Self {
        self.api_service = api_service;
        self
    }

    /// Sets the static caller label recorded in [`GitHubApi`] accounting.
    #[must_use]
    pub fn with_caller(mut self, caller: &'static str) -> Self {
        self.caller = caller;
        self
    }

    /// Sets the priority tier used for read requests on this client (mutations stay [`Priority::Critical`]).
    #[must_use]
    pub fn with_priority(mut self, priority: Priority) -> Self {
        self.priority = priority;
        self
    }

    /// Sends every read as if it were the first. A conditional one carries the `ETag` of the last answer, and only where there was
    /// one: that says which files a repository has, and what is in them.
    #[must_use]
    pub fn without_conditional_reads(mut self) -> Self {
        self.reads = CachePolicy::Bypass;
        self
    }

    /// Replaces a token GitHub refuses (`401`) once per call through `refresh`, then sends the call again.
    /// A [squash merge](Self::squash_merge) is never replayed.
    #[must_use]
    pub fn with_refresh(mut self, refresh: Refresh) -> Self {
        self.refresh = Some(refresh);
        self
    }

    /// Reads the repository's default branch. Requires Metadata read.
    ///
    /// # Errors
    ///
    /// Returns an error if the read cannot be completed.
    pub async fn default_branch(&self) -> Result<String> {
        #[derive(Deserialize)]
        struct Repository {
            default_branch: String,
        }

        let (_, repository): (_, Repository) = self
            .read(self.request(Method::GET, &self.repository))
            .await?;
        Ok(repository.default_branch)
    }

    /// Reads the full commit SHA at the tip of `branch`. Requires Contents read.
    ///
    /// # Errors
    ///
    /// Returns an error if the read cannot be completed or GitHub returns no full SHA.
    pub async fn branch_head(&self, branch: &str) -> Result<String> {
        #[derive(Deserialize)]
        struct Commit {
            sha: String,
        }

        let url = path(&self.repository, &["commits", branch])?;
        let (_, commit): (_, Commit) = self.read(self.request(Method::GET, &url)).await?;
        ensure_sha(&commit.sha)?;
        Ok(commit.sha)
    }

    /// Reads a lockfile at `commit`, `None` when the repository has none. Requires Contents read.
    ///
    /// # Errors
    ///
    /// Returns an error if the read cannot be completed or the file exceeds the bounded read size.
    pub async fn lockfile(&self, commit: &str, file: Lockfile) -> Result<Option<Vec<u8>>> {
        let url = path(&self.repository, &["contents", file.name()])?;
        let request = self
            .request_accept(Method::GET, &url, "application/vnd.github.raw+json")
            .query([("ref".to_owned(), commit.to_owned())])
            .body_limit(MAX_LOCKFILE_BYTES);
        let response = match self.send_raw(request).await {
            Ok(response) => response,
            Err(ApiError::BodyTooLarge { .. }) => return Err(Error::LockfileTooLarge(file)),
            Err(ApiError::RateLimited(_)) => {
                return Err(Error::Http(StatusCode::TOO_MANY_REQUESTS));
            }
            Err(ApiError::InvalidRequest(_)) => return Err(Error::Invalid("request")),
            Err(_) => return Err(Error::Transport),
        };
        match response.status() {
            StatusCode::NOT_FOUND => Ok(None),
            StatusCode::OK => Ok(Some(response.into_body())),
            status => Err(Error::Http(status)),
        }
    }

    /// Reads a pull request, including its author, node ID and current head. Requires Pull requests read.
    ///
    /// # Errors
    ///
    /// Returns an error if the number is invalid or GitHub cannot supply the PR.
    pub async fn pull_request(&self, number: u64) -> Result<PullRequest> {
        let number_arg = pull_number(number)?;
        let url = path(&self.repository, &["pulls", &number_arg])?;
        let (_, pull): (_, PullRequest) = self.read(self.request(Method::GET, &url)).await?;
        if pull.number != number || pull.node_id.is_empty() || !valid_sha(&pull.head.sha) {
            return Err(Error::Response);
        }
        Ok(pull)
    }

    /// Closes pull request `number` without merging it. Requires Pull requests write.
    ///
    /// # Errors
    ///
    /// Returns an error if the number is invalid or GitHub refuses the update, such as `422` for a pull request that
    /// merged meanwhile.
    pub async fn close_pull_request(&self, number: u64) -> Result<()> {
        let url = path(&self.repository, &["pulls", &pull_number(number)?])?;
        let request = self
            .request(Method::PATCH, &url)
            .json_body(&PullUpdate { state: "closed" })
            .map_err(|_| Error::Invalid("pull request update"))?;
        let response = self.send(request).await?;
        if !response.status().is_success() {
            return Err(Error::Http(response.status()));
        }
        Ok(())
    }

    /// Lists the repository's open pull requests, most recently updated first. Requires Pull requests read.
    ///
    /// # Errors
    ///
    /// Returns an error if the read cannot be completed.
    pub async fn list_open_pulls(&self) -> Result<Vec<PullRequest>> {
        let mut url = path(&self.repository, &["pulls"])?;
        url.query_pairs_mut()
            .append_pair("state", "open")
            .append_pair("sort", "updated")
            .append_pair("direction", "desc");
        let pulls = self
            .pages(url, |page: Vec<PullRequest>| Ok((page, None)))
            .await?;
        if pulls
            .iter()
            .any(|pull| pull.number == 0 || !valid_sha(&pull.head.sha))
        {
            return Err(Error::Response);
        }
        Ok(pulls)
    }

    /// Lists a pull request's submitted reviews, oldest first. Requires Pull requests read.
    ///
    /// # Errors
    ///
    /// Returns an error if the number is invalid or the read cannot be completed.
    pub async fn pull_reviews(&self, number: u64) -> Result<Vec<Review>> {
        let url = path(
            &self.repository,
            &["pulls", &pull_number(number)?, "reviews"],
        )?;
        self.pages(url, |page: Vec<Review>| Ok((page, None))).await
    }

    /// Lists every file a pull request changes. Requires Pull requests read.
    ///
    /// # Errors
    ///
    /// Returns an error if the number is invalid or the read cannot be completed. GitHub lists at most 3,000 files, so
    /// compare the count with [`PullRequest::changed_files`].
    pub async fn pull_files(&self, number: u64) -> Result<Vec<PullFile>> {
        let url = path(&self.repository, &["pulls", &pull_number(number)?, "files"])?;
        self.pages(url, |page: Vec<PullFile>| Ok((page, None)))
            .await
    }

    /// Reads a commit's tree and parents. Requires Contents read.
    ///
    /// # Errors
    ///
    /// Returns an error if the SHA is invalid or GitHub answers for another commit.
    pub async fn commit_object(&self, sha: &str) -> Result<CommitObject> {
        if !valid_sha(sha) {
            return Err(Error::Invalid("commit SHA"));
        }
        let url = path(&self.repository, &["git", "commits", sha])?;
        let (_, commit): (_, CommitObject) = self.read(self.request(Method::GET, &url)).await?;
        if commit.sha != sha {
            return Err(Error::Response);
        }
        Ok(commit)
    }

    /// Reads the bot account of the GitHub App with `slug`.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid slug, a failed read or an account that is not the App's bot.
    pub async fn app_bot(&self, slug: &str) -> Result<Actor> {
        if !valid_repository_part(slug) {
            return Err(Error::Invalid("App slug"));
        }
        let login = format!("{slug}[bot]");
        let url = path(&self.api, &["users", &login])?;
        let (_, bot): (_, Actor) = self.read(self.request(Method::GET, &url)).await?;
        if bot.id == 0 || bot.kind != "Bot" || !bot.login.eq_ignore_ascii_case(&login) {
            return Err(Error::Response);
        }
        Ok(bot)
    }

    /// Whether the tree of `commit` holds a GitHub Actions workflow: a `.yml` or `.yaml` entry in `.github/workflows`.
    /// Requires Contents read.
    ///
    /// Each directory is read by itself, from the root tree of exactly this commit down. `false` is therefore proven: a
    /// repository or commit GitHub does not show fails the first read.
    ///
    /// # Errors
    ///
    /// Returns an error if the SHA is invalid, a tree cannot be read completely, or `.github` or `workflows` is
    /// something else than a directory.
    pub async fn has_workflows(&self, commit: &str) -> Result<bool> {
        if !valid_sha(commit) {
            return Err(Error::Invalid("commit SHA"));
        }
        let mut entries = self.tree(commit).await?;
        for name in [".github", "workflows"] {
            let Some(entry) = entries.into_iter().find(|entry| entry.path == name) else {
                return Ok(false);
            };
            let sha = entry
                .sha
                .filter(|sha| entry.kind == "tree" && valid_sha(sha))
                .ok_or(Error::Response)?;
            entries = self.tree(&sha).await?;
        }
        Ok(entries.iter().any(|entry| {
            let name = entry.path.to_ascii_lowercase();
            [".yml", ".yaml"].iter().any(|end| name.ends_with(end))
        }))
    }

    /// Reads the direct entries of one tree, named by its own SHA or its commit's. Only a complete answer counts.
    async fn tree(&self, sha: &str) -> Result<Vec<TreeEntry>> {
        let url = path(&self.repository, &["git", "trees", sha])?;
        let response = self.send(self.request(Method::GET, &url)).await?;
        if response.status() != StatusCode::OK {
            return Err(Error::Http(response.status()));
        }
        let (_, tree): (_, Tree) = decode(&response)?;
        if tree.truncated {
            return Err(Error::Response);
        }
        Ok(tree.tree)
    }

    /// Reads the active rulesets applicable to the base branch, including inherited rules, or why GitHub does not show
    /// them (403 or 404). Classic branch protection is read separately.
    ///
    /// # Errors
    /// Returns an error for any other failure to read the complete rules.
    pub async fn ruleset(&self, branch: &str) -> Result<BranchRules> {
        #[derive(Deserialize)]
        #[serde(tag = "type", rename_all = "snake_case")]
        enum Rule {
            MergeQueue,
            RequiredStatusChecks {
                parameters: Parameters,
            },
            /// Rules about who may change the branch and how, which wait for no result.
            #[serde(
                rename = "deletion",
                alias = "creation",
                alias = "update",
                alias = "non_fast_forward",
                alias = "required_linear_history",
                alias = "required_signatures",
                alias = "pull_request",
                alias = "commit_message_pattern",
                alias = "commit_author_email_pattern",
                alias = "committer_email_pattern",
                alias = "branch_name_pattern",
                alias = "tag_name_pattern",
                alias = "file_path_restriction",
                alias = "file_extension_restriction",
                alias = "max_file_path_length",
                alias = "max_file_size"
            )]
            NoResult,
            #[serde(other)]
            Other,
        }
        #[derive(Deserialize)]
        struct Parameters {
            required_status_checks: Vec<RequiredCheck>,
        }

        let url = path(&self.repository, &["rules", "branches", branch])?;
        let rules = match self
            .pages_refused(url, |rules: Vec<Rule>| Ok((rules, None)))
            .await
        {
            Ok(rules) => rules,
            Err(Refused { by_plan: true, .. }) => return Ok(BranchRules::UnavailableByPlan),
            Err(Refused {
                error: Error::Http(StatusCode::FORBIDDEN | StatusCode::NOT_FOUND),
                ..
            }) => return Ok(BranchRules::Unread),
            Err(Refused { error, .. }) => return Err(error),
        };
        let mut ruleset = Ruleset::default();
        for rule in rules {
            match rule {
                Rule::MergeQueue => ruleset.merge_queue = true,
                Rule::RequiredStatusChecks { parameters } => {
                    ruleset.checks.extend(parameters.required_status_checks);
                }
                Rule::NoResult => {}
                Rule::Other => ruleset.other_results = true,
            }
        }
        Ok(BranchRules::Known(ruleset))
    }

    /// Reads classic branch protection with Contents access, without an Administration grant.
    ///
    /// # Errors
    /// Returns an error if the branch cannot be read.
    pub async fn protection_checks(&self, branch: &str) -> Result<Vec<RequiredCheck>> {
        #[derive(Deserialize)]
        struct Branch {
            protection: Protection,
        }
        #[derive(Deserialize)]
        struct Protection {
            required_status_checks: Option<Checks>,
        }
        #[derive(Deserialize)]
        struct Checks {
            #[serde(default)]
            checks: Vec<RequiredCheck>,
            #[serde(default)]
            contexts: Vec<String>,
        }

        let url = path(&self.repository, &["branches", branch])?;
        let (_, branch): (_, Branch) = self.read(self.request(Method::GET, &url)).await?;
        let Some(Checks {
            mut checks,
            contexts,
        }) = branch.protection.required_status_checks
        else {
            return Ok(Vec::new());
        };
        for context in contexts {
            if !checks.iter().any(|check| check.context == context) {
                checks.push(RequiredCheck {
                    context,
                    app_id: None,
                });
            }
        }
        Ok(checks)
    }

    /// Reads the latest check runs for a full head SHA. Requires Checks read.
    ///
    /// # Errors
    ///
    /// Returns an error if the SHA is invalid or the read cannot be completed.
    pub async fn check_runs(&self, head_sha: &str) -> Result<Vec<CheckRun>> {
        ensure_sha(head_sha)?;
        let url = path(&self.repository, &["commits", head_sha, "check-runs"])?;
        self.pages(url, |page: CheckRuns| {
            if page.check_runs.iter().any(|run| run.head_sha != head_sha) {
                return Err(Error::Response);
            }
            Ok((page.check_runs, Some(page.total_count)))
        })
        .await
    }

    /// Reads the latest commit status for each context on a full head SHA. Requires Commit statuses read.
    ///
    /// # Errors
    ///
    /// Returns an error if the SHA is invalid or the read cannot be completed.
    pub async fn commit_statuses(&self, head_sha: &str) -> Result<Vec<CommitStatus>> {
        ensure_sha(head_sha)?;
        let url = path(&self.repository, &["commits", head_sha, "status"])?;
        self.pages(url, |page: CommitStatuses| {
            if page.sha != head_sha {
                return Err(Error::Response);
            }
            Ok((page.statuses, Some(page.total_count)))
        })
        .await
    }

    /// Squashes the reviewed head using GitHub's default commit message. Requires Contents write.
    ///
    /// # Errors
    ///
    /// Preserves HTTP refusals, including 409 when the head changed.
    pub async fn squash_merge(&self, number: u64, sha: &str) -> Result<()> {
        ensure_sha(sha)?;
        let url = path(&self.repository, &["pulls", &pull_number(number)?, "merge"])?;
        // A refusal holds this head. Do not replay the merge even on a 401.
        let request = self
            .request(Method::PUT, &url)
            .json_body(&SquashMerge {
                sha,
                merge_method: "squash",
            })
            .map_err(|_| Error::Invalid("squash merge"))?
            .bearer_token(self.authorization());
        let response = self
            .api_service
            .send(request)
            .await
            .map_err(|err| map_api_error(&err))?;
        if !response.status().is_success() {
            return Err(Error::Http(response.status()));
        }
        Ok(())
    }

    /// Enqueues a PR using the head SHA that GitHub must still see when it applies the mutation.
    /// Requires Pull requests write. The caller checks the task's eligibility before calling.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid input, a refused mutation or a missing queue entry.
    pub async fn enqueue(
        &self,
        pull_request_id: &str,
        expected_head_sha: &str,
    ) -> Result<MergeQueueEntry> {
        self.enqueue_detailed(pull_request_id, expected_head_sha)
            .await
            .map_err(|failure| failure.error)
    }

    /// Like [`Self::enqueue`], retaining redacted diagnostics for the Operation record.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Self::enqueue`] with the first GraphQL error when supplied.
    pub async fn enqueue_detailed(
        &self,
        pull_request_id: &str,
        expected_head_sha: &str,
    ) -> std::result::Result<MergeQueueEntry, QueueError> {
        ensure_sha(expected_head_sha)?;
        if pull_request_id.trim().is_empty() {
            return Err(Error::Invalid("pull request node ID").into());
        }
        let body = EnqueueRequest {
            query: "mutation Enqueue($input: EnqueuePullRequestInput!) {
                enqueuePullRequest(input: $input) { mergeQueueEntry { id } }
            }",
            variables: EnqueueVariables {
                input: EnqueueInput {
                    pull_request_id,
                    expected_head_oid: expected_head_sha,
                },
            },
        };
        let request = self
            .request(Method::POST, &self.graphql)
            .json_body(&body)
            .map_err(|_| Error::Invalid("GraphQL request"))?;
        self.queue_data::<EnqueueData>(request)
            .await?
            .enqueue_pull_request
            .and_then(|enqueue| enqueue.merge_queue_entry)
            .filter(|entry| !entry.id.is_empty())
            .ok_or_else(|| Error::Response.into())
    }

    // A GraphQL error takes precedence over partial data, even when the data looks usable.
    async fn queue_data<T: DeserializeOwned>(
        &self,
        request: RequestSpec,
    ) -> std::result::Result<T, QueueError> {
        let (_, reply): (_, GraphQlReply<T, serde_json::Value>) = self.read(request).await?;
        if let Some(error) = reply.errors.first() {
            let token = self.authorization();
            let diagnostic = |field: &str, limit| {
                let text = error[field].as_str()?;
                // Redact before taking a prefix so a cut cannot hide a credential from the matcher.
                let safe =
                    orbit_redact::redact_credentials(text).replace(&token, orbit_redact::REDACTED);
                let line = safe
                    .split_whitespace()
                    .map(|word| {
                        if word.contains("://") {
                            orbit_redact::REDACTED
                        } else {
                            word
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(" ");
                Some(line.chars().take(limit).collect())
            };
            return Err(QueueError {
                error: Error::GraphQl,
                kind: diagnostic("type", 64),
                message: diagnostic("message", 256),
            });
        }
        reply.data.ok_or_else(|| Error::Response.into())
    }

    /// Reads the merge queue state of the pull request with node ID `id` at `head`. Requires Pull requests read.
    ///
    /// # Errors
    ///
    /// Returns an error if the read cannot be completed.
    pub async fn queue_state(&self, id: &str, head: &str) -> Result<QueueState> {
        self.queue_state_detailed(id, head)
            .await
            .map_err(|failure| failure.error)
    }

    /// Like [`Self::queue_state`], retaining redacted diagnostics.
    ///
    /// # Errors
    ///
    /// Returns the read error with the first GraphQL error when supplied.
    pub async fn queue_state_detailed(
        &self,
        id: &str,
        head: &str,
    ) -> std::result::Result<QueueState, QueueError> {
        let body = QueueRequest {
            query: "query QueueEntry($id: ID!) {
                node(id: $id) { ... on PullRequest { headRefOid mergeQueue { id } mergeQueueEntry { id } } }
            }",
            variables: QueueVariables { id },
        };
        let request = self
            .request(Method::POST, &self.graphql)
            .json_body(&body)
            .map_err(|_| Error::Invalid("GraphQL request"))?;
        let pull = self
            .queue_data::<QueueData>(request)
            .await?
            .node
            .ok_or(Error::Response)?;
        // A missing queue field or a changed head is not evidence that a direct merge is safe.
        if pull.head_ref_oid != head
            || pull
                .merge_queue
                .as_ref()
                .is_some_and(|queue| queue.id.is_empty())
            || pull
                .merge_queue_entry
                .as_ref()
                .is_some_and(|entry| entry.id.is_empty())
        {
            return Err(Error::Response.into());
        }
        Ok(if pull.merge_queue_entry.is_some() {
            QueueState::Queued
        } else if pull.merge_queue.is_some() {
            QueueState::Available
        } else {
            QueueState::Unavailable
        })
    }

    /// Reads the pull request with node ID `id`, its latest queue events and this repository's merge queue for `branch` in
    /// one request, so all answers are from the same moment. Requires Pull requests read.
    ///
    /// # Errors
    ///
    /// Returns the read error with the first GraphQL error when supplied. A missing field is an error, never an absent
    /// queue.
    pub async fn queue_target(
        &self,
        id: &str,
        branch: &str,
    ) -> std::result::Result<QueueTarget, QueueError> {
        #[derive(Serialize)]
        struct Request<'a> {
            query: &'static str,
            variables: Variables<'a>,
        }
        #[derive(Serialize)]
        struct Variables<'a> {
            id: &'a str,
            owner: &'a str,
            name: &'a str,
            branch: &'a str,
        }
        #[derive(Deserialize)]
        struct Data {
            repository: Option<Repository>,
            node: Option<Pull>,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Repository {
            name_with_owner: String,
            #[serde(deserialize_with = "Option::deserialize")]
            default_branch_ref: Option<Named>,
            #[serde(deserialize_with = "Option::deserialize")]
            merge_queue: Option<QueueNode>,
        }
        #[derive(Deserialize)]
        struct Named {
            name: String,
            #[serde(deserialize_with = "Option::deserialize")]
            target: Option<Object>,
        }
        #[derive(Deserialize)]
        struct Object {
            oid: String,
        }
        #[derive(Deserialize)]
        struct Timeline {
            nodes: Vec<Event>,
        }
        #[derive(Deserialize)]
        #[serde(tag = "__typename")]
        enum Event {
            #[serde(rename = "AddedToMergeQueueEvent")]
            Added { id: String },
            #[serde(rename = "RemovedFromMergeQueueEvent", rename_all = "camelCase")]
            Removed {
                id: String,
                reason: Option<String>,
                before_commit: Option<Object>,
            },
            #[serde(rename = "ReopenedEvent")]
            Reopened { id: String },
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Base {
            name_with_owner: String,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Pull {
            state: String,
            is_draft: bool,
            head_ref_oid: String,
            base_ref_name: String,
            #[serde(deserialize_with = "Option::deserialize")]
            base_repository: Option<Base>,
            #[serde(deserialize_with = "Option::deserialize")]
            merge_queue: Option<QueueNode>,
            #[serde(deserialize_with = "Option::deserialize")]
            merge_queue_entry: Option<QueueNode>,
            timeline_items: Timeline,
        }

        let body = Request {
            query:
                "query QueueTarget($id: ID!, $owner: String!, $name: String!, $branch: String!) {
                repository(owner: $owner, name: $name) {
                    nameWithOwner defaultBranchRef { name target { oid } } mergeQueue(branch: $branch) { id }
                }
                node(id: $id) { ... on PullRequest {
                    state isDraft headRefOid baseRefName baseRepository { nameWithOwner }
                    mergeQueue { id } mergeQueueEntry { id }
                    timelineItems(last: 20, itemTypes: [
                        ADDED_TO_MERGE_QUEUE_EVENT, REMOVED_FROM_MERGE_QUEUE_EVENT, REOPENED_EVENT
                    ]) { nodes {
                        __typename
                        ... on AddedToMergeQueueEvent { id }
                        ... on RemovedFromMergeQueueEvent { id reason beforeCommit { oid } }
                        ... on ReopenedEvent { id }
                    } }
                } }
            }",
            variables: Variables {
                id,
                owner: &self.owner,
                name: &self.name,
                branch,
            },
        };
        let request = self
            .request(Method::POST, &self.graphql)
            .json_body(&body)
            .map_err(|_| Error::Invalid("GraphQL request"))?;
        let data = self.queue_data::<Data>(request).await?;
        let (repository, pull) = data.repository.zip(data.node).ok_or(Error::Response)?;
        let node = |node: Option<QueueNode>| match node {
            Some(node) if node.id.is_empty() => Err(Error::Response),
            node => Ok(node.map(|node| node.id)),
        };
        let (default_branch, default_tip) = repository
            .default_branch_ref
            .map(|branch| (branch.name, branch.target.map(|target| target.oid)))
            .unzip();
        let events = pull
            .timeline_items
            .nodes
            .into_iter()
            .map(|event| match event {
                Event::Added { id } => QueueEvent {
                    id,
                    change: QueueChange::Added,
                },
                Event::Removed {
                    id,
                    reason,
                    before_commit,
                } => QueueEvent {
                    id,
                    change: QueueChange::Removed {
                        reason,
                        head: before_commit.map(|commit| commit.oid),
                    },
                },
                Event::Reopened { id } => QueueEvent {
                    id,
                    change: QueueChange::Reopened,
                },
            })
            .collect();
        Ok(QueueTarget {
            repository: repository.name_with_owner,
            default_branch,
            default_tip: default_tip.flatten(),
            branch_queue: node(repository.merge_queue)?,
            base_repository: pull.base_repository.map(|base| base.name_with_owner),
            base_branch: pull.base_ref_name,
            head: pull.head_ref_oid,
            open: pull.state == "OPEN",
            draft: pull.is_draft,
            pull_queue: node(pull.merge_queue)?,
            queued: node(pull.merge_queue_entry)?.is_some(),
            events,
        })
    }

    /// Change draft status. GitHub has no expected-head input for these mutations.
    /// The caller verifies ownership and reads the head before and after the write.
    ///
    /// # Errors
    /// Refuses a missing payload, different head or unexpected draft status.
    pub async fn set_draft(&self, pull: &PullRequest, target: DraftState) -> Result<()> {
        #[derive(Deserialize)]
        struct Data {
            change: Change,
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
        let draft = target == DraftState::Draft;
        if pull.draft == draft {
            return Ok(());
        }
        let query = if draft {
            "mutation Draft($id: ID!) { change: convertPullRequestToDraft(input:{pullRequestId:$id}) { pullRequest { headRefOid isDraft } } }"
        } else {
            "mutation Ready($id: ID!) { change: markPullRequestReadyForReview(input:{pullRequestId:$id}) { pullRequest { headRefOid isDraft } } }"
        };
        let body = QueueRequest {
            query,
            variables: QueueVariables { id: &pull.node_id },
        };
        let request = self
            .request(Method::POST, &self.graphql)
            .json_body(&body)
            .map_err(|_| Error::Invalid("GraphQL request"))?;
        let (_, reply): (_, GraphQlReply<Data>) = self.read(request).await?;
        if !reply.errors.is_empty() {
            return Err(Error::GraphQl);
        }
        let state = reply.data.ok_or(Error::Response)?.change.pull_request;
        if state.head_ref_oid != pull.head.sha || state.is_draft != draft {
            return Err(Error::Response);
        }
        Ok(())
    }

    /// Reads who put `pull` into its current draft state from GitHub's timeline.
    ///
    /// # Errors
    /// Returns an error if GitHub refuses the query or returns a missing/unusable payload.
    pub async fn draft_origin(&self, pull: &PullRequest) -> Result<DraftOrigin> {
        #[derive(Deserialize)]
        struct Data {
            node: Option<Node>,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Node {
            is_draft: bool,
            timeline_items: Timeline,
        }
        #[derive(Deserialize)]
        struct Timeline {
            nodes: Vec<Option<Event>>,
        }
        #[derive(Deserialize)]
        #[serde(tag = "__typename")]
        enum Event {
            #[serde(rename = "ConvertToDraftEvent")]
            ConvertToDraft { actor: Option<Actor> },
            #[serde(rename = "ReadyForReviewEvent")]
            ReadyForReview {},
            #[serde(other)]
            Other,
        }
        #[derive(Deserialize)]
        #[serde(tag = "__typename")]
        enum Actor {
            Bot {
                #[serde(rename = "databaseId")]
                database_id: Option<u64>,
            },
            #[serde(other)]
            Other,
        }
        let body = QueueRequest {
            query: "query DraftOrigin($id: ID!) {
                node(id: $id) { ... on PullRequest {
                    isDraft
                    timelineItems(last: 1, itemTypes: [CONVERT_TO_DRAFT_EVENT, READY_FOR_REVIEW_EVENT]) {
                        nodes {
                            __typename
                            ... on ConvertToDraftEvent {
                                actor { __typename ... on Bot { databaseId } }
                            }
                        }
                    }
                } }
            }",
            variables: QueueVariables { id: &pull.node_id },
        };
        let request = self
            .request(Method::POST, &self.graphql)
            .json_body(&body)
            .map_err(|_| Error::Invalid("GraphQL request"))?;
        let (_, reply): (_, GraphQlReply<Data>) = self.read(request).await?;
        if !reply.errors.is_empty() {
            return Err(Error::GraphQl);
        }
        let node = reply
            .data
            .and_then(|data| data.node)
            .ok_or(Error::Response)?;
        if !node.is_draft {
            return Ok(DraftOrigin::Ready);
        }
        match node.timeline_items.nodes.last() {
            None => Ok(DraftOrigin::OpenedAsDraft),
            Some(Some(Event::ConvertToDraft {
                actor:
                    Some(Actor::Bot {
                        database_id: Some(id),
                    }),
            })) => Ok(DraftOrigin::ConvertedByBot(*id)),
            Some(_) => Ok(DraftOrigin::External),
        }
    }

    /// Takes the pull request with node ID `id` out of the merge queue. Requires Pull requests write.
    ///
    /// # Errors
    ///
    /// Returns an error for a refused mutation or an unusable response.
    pub async fn dequeue(&self, id: &str) -> Result<()> {
        self.dequeue_detailed(id)
            .await
            .map_err(|failure| failure.error)
    }

    /// Like [`Self::dequeue`], retaining redacted diagnostics.
    ///
    /// # Errors
    ///
    /// Returns the mutation error with the first GraphQL error when supplied.
    pub async fn dequeue_detailed(&self, id: &str) -> std::result::Result<(), QueueError> {
        let body = QueueRequest {
            query: "mutation Dequeue($id: ID!) {
                dequeuePullRequest(input: { id: $id }) { mergeQueueEntry { id } }
            }",
            variables: QueueVariables { id },
        };
        let request = self
            .request(Method::POST, &self.graphql)
            .json_body(&body)
            .map_err(|_| Error::Invalid("GraphQL request"))?;
        self.queue_data::<DequeueData>(request)
            .await?
            .dequeue_pull_request
            .map(|_| ())
            .ok_or_else(|| Error::Response.into())
    }

    /// Lists the PR conversation's issue comments. Requires Pull requests read.
    ///
    /// # Errors
    ///
    /// Returns an error if the number is invalid or the read cannot be completed.
    pub async fn comments(&self, pull_request: u64) -> Result<Vec<Comment>> {
        self.pages(
            self.comments_url(pull_request)?,
            |comments: Vec<Comment>| Ok((comments, None)),
        )
        .await
    }

    /// Posts a comment in the PR conversation. Requires Pull requests write.
    ///
    /// # Errors
    ///
    /// Returns an error if the number is invalid or GitHub does not return the new comment.
    pub async fn create_comment(&self, pull_request: u64, body: &str) -> Result<Comment> {
        let url = self.comments_url(pull_request)?;
        let request = self
            .request(Method::POST, &url)
            .json_body(&NewComment { body })
            .map_err(|_| Error::Invalid("comment"))?;
        self.read(request).await.map(|(_, comment)| comment)
    }

    fn comments_url(&self, pull_request: u64) -> Result<Url> {
        path(
            &self.repository,
            &["issues", &pull_number(pull_request)?, "comments"],
        )
    }

    fn request(&self, method: Method, url: &Url) -> RequestSpec {
        self.request_accept(method, url, "application/vnd.github+json")
    }

    fn request_accept(&self, method: Method, url: &Url, accept: &'static str) -> RequestSpec {
        let is_read = method == Method::GET;
        let priority = if is_read {
            self.priority
        } else {
            Priority::Critical
        };
        let cache = if is_read {
            self.reads
        } else {
            CachePolicy::Bypass
        };
        RequestSpec::new(self.caller, method, url.as_str())
            .accept(accept)
            .priority(priority)
            .cache(cache)
            .body_limit(BODY_LIMIT)
            .timeout(Duration::from_secs(15))
    }

    fn authorization(&self) -> String {
        self.authorization
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    async fn send_raw(&self, request: RequestSpec) -> std::result::Result<Response, ApiError> {
        let retry = self.refresh.as_ref().map(|_| request.clone());
        let sent = self.authorization();
        let response = self
            .api_service
            .send(request.bearer_token(sent.clone()))
            .await?;
        let (Some(retry), Some(refresh)) = (retry, &self.refresh) else {
            return Ok(response);
        };
        if response.status() != StatusCode::UNAUTHORIZED {
            return Ok(response);
        }
        // Serialize concurrent 401 refreshes (e.g. parallel CI reads) so only one caller mints a
        // fresh token while peers reuse the refreshed token without stampeding GitHub.
        let guard = self.refresh_lock.lock().await;
        let current = self.authorization();
        let token = if current == sent {
            let Some(token) = (refresh.0)()
                .await
                .and_then(|token| validate_token(&token).ok())
            else {
                return Ok(response);
            };
            self.authorization
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone_from(&token);
            token
        } else {
            current
        };
        drop(guard);
        self.api_service.send(retry.bearer_token(token)).await
    }

    /// Sends `request` with the current token. A `401` replaces the token once, unless another call already did, and
    /// sends the request again; a second refusal is the answer, so a revoked App never loops.
    async fn send(&self, request: RequestSpec) -> Result<Response> {
        self.send_raw(request)
            .await
            .map_err(|err| map_api_error(&err))
    }

    async fn read<T: DeserializeOwned>(&self, request: RequestSpec) -> Result<(HeaderMap, T)> {
        decode(&self.send(request).await?)
    }

    async fn pages<Row, Page: DeserializeOwned>(
        &self,
        url: Url,
        unpack: impl Fn(Page) -> Result<(Vec<Row>, Option<usize>)>,
    ) -> Result<Vec<Row>> {
        self.pages_refused(url, unpack)
            .await
            .map_err(|refused| refused.error)
    }

    /// [`Self::pages`], which also says whether GitHub refused for the repository's plan.
    async fn pages_refused<Row, Page: DeserializeOwned>(
        &self,
        url: Url,
        unpack: impl Fn(Page) -> Result<(Vec<Row>, Option<usize>)>,
    ) -> std::result::Result<Vec<Row>, Refused> {
        let mut all = Vec::new();
        let mut total = None;
        for page in 1..=MAX_PAGES {
            let request = self.request(Method::GET, &url).query([
                ("per_page".to_owned(), PAGE_SIZE.to_string()),
                ("page".to_owned(), page.to_string()),
            ]);
            let response = self.send(request).await?;
            let (headers, body) = decode(&response).map_err(|error| Refused {
                error,
                by_plan: refused_by_plan(&response),
            })?;
            let (rows, count) = unpack(body)?;
            let empty = rows.is_empty();
            if rows.len() > PAGE_SIZE || total.is_some_and(|total| count != Some(total)) {
                return Err(Error::Response.into());
            }
            all.extend(rows);
            total = count;
            let next = has_next(&headers);
            if let Some(total) = total {
                if all.len() > total || (all.len() == total && next) {
                    return Err(Error::Response.into());
                }
                if all.len() == total {
                    return Ok(all);
                }
            } else if !next {
                return Ok(all);
            }
            if empty {
                return Err(Error::Response.into());
            }
        }
        Err(Error::Response.into())
    }
}

/// A pull request as read from GitHub.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[non_exhaustive]
pub struct PullRequest {
    /// REST pull request number.
    pub number: u64,
    /// GraphQL node ID.
    pub node_id: String,
    /// GitHub user or bot that opened the PR.
    pub user: Actor,
    /// The source branch and its exact head.
    pub head: Branch,
    /// The target branch and its head.
    pub base: Branch,
    /// The REST state, such as `open` or `closed`.
    pub state: String,
    /// Whether this PR is still a draft.
    pub draft: bool,
    /// Whether GitHub merged the PR. A list read omits it, and lists only open pull requests.
    #[serde(default)]
    pub merged: bool,
    /// Whether GitHub has found the PR mergeable, or absent while it calculates. A list read never carries it.
    #[serde(default)]
    pub mergeable: Option<bool>,
    /// When GitHub merged the PR.
    #[serde(default)]
    pub merged_at: Option<chrono::DateTime<chrono::Utc>>,
    /// The commit GitHub's merge created on the base branch, once merged.
    #[serde(default)]
    pub merge_commit_sha: Option<String>,
    /// How many files the PR changes. A list read omits it.
    #[serde(default)]
    pub changed_files: Option<usize>,
}

/// One file a pull request changes.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[non_exhaustive]
pub struct PullFile {
    /// The path at the head, or the deleted path.
    pub filename: String,
    /// The path a renamed file had before.
    #[serde(default)]
    pub previous_filename: Option<String>,
}

/// A commit's tree and parents.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[non_exhaustive]
pub struct CommitObject {
    /// The commit SHA.
    pub sha: String,
    /// The tree the commit records.
    pub tree: ObjectId,
    /// The parents in order.
    pub parents: Vec<ObjectId>,
}

/// A Git object ID.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[non_exhaustive]
pub struct ObjectId {
    /// The full SHA.
    pub sha: String,
}

/// A PR's branch and commit as reported by GitHub.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[non_exhaustive]
pub struct Branch {
    /// The branch name.
    #[serde(rename = "ref")]
    pub name: String,
    /// The branch head commit SHA.
    pub sha: String,
    /// The branch repository, absent when GitHub can no longer resolve it.
    pub repo: Option<BranchRepository>,
}

/// The repository a pull request branch belongs to.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[non_exhaustive]
pub struct BranchRepository {
    /// GitHub's numeric repository ID.
    pub id: u64,
    /// The repository in owner/name form.
    pub full_name: String,
}

/// A GitHub user or bot.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[non_exhaustive]
pub struct Actor {
    /// GitHub's numeric account ID.
    pub id: u64,
    /// The login, including the `[bot]` suffix for a GitHub App bot.
    pub login: String,
    /// GitHub's account type, such as `Bot` or `User`.
    #[serde(rename = "type")]
    pub kind: String,
}

/// What GitHub says about the active rules of one branch.
#[derive(Debug, Clone)]
#[expect(
    clippy::exhaustive_enums,
    reason = "admission must decide every answer explicitly"
)]
pub enum BranchRules {
    /// The complete rules, which may be none.
    Known(Ruleset),
    /// The plan of this private repository has no rulesets, so none applies.
    UnavailableByPlan,
    /// GitHub does not show the rules, which says nothing about them.
    Unread,
}

/// The active rules of one branch that decide what merges into it.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct Ruleset {
    /// Whether a rule makes every merge go through a merge queue.
    pub merge_queue: bool,
    /// The status checks the rules require.
    pub checks: Vec<RequiredCheck>,
    /// Whether a rule waits for a result other than those checks, such as required workflows, code scanning or a
    /// deployment. A rule type this client does not know counts too.
    pub other_results: bool,
}

/// A required context, optionally restricted to its reporting GitHub App.
#[derive(Debug, Clone, Deserialize)]
pub struct RequiredCheck {
    /// Check run name or commit status context.
    pub context: String,
    /// Rulesets call this `integration_id`. Classic protection uses `app_id` and -1 for any source.
    #[serde(alias = "integration_id")]
    pub app_id: Option<i64>,
}

impl RequiredCheck {
    /// A commit status carries no App identity, so it only matches an unrestricted check.
    pub fn matches(&self, context: &str, app: Option<u64>) -> bool {
        self.context == context
            && match self.app_id {
                None | Some(-1) => true,
                Some(id) => app.is_some_and(|app| u64::try_from(id) == Ok(app)),
            }
    }
}

/// A check run as reported by the Checks API.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct CheckRun {
    /// The name shown on the PR.
    pub name: String,
    /// The exact commit the run checked.
    pub head_sha: String,
    /// The run state, such as `in_progress` or `completed`.
    pub status: String,
    /// The result after completion, such as `success` or `failure`.
    pub conclusion: Option<String>,
    /// The GitHub App that reported this run, when GitHub includes it.
    pub app: Option<CheckApp>,
    /// GitHub's check run ID.
    #[serde(default)]
    pub id: Option<u64>,
    /// The page with the run's details: for GitHub Actions, `.../actions/runs/{run_id}/job/{job_id}`.
    #[serde(default)]
    pub details_url: Option<String>,
}

impl CheckRun {
    /// Whether the run finished red: anything but `success`, `neutral` or `skipped` once completed.
    pub fn failed(&self) -> bool {
        self.status == "completed"
            && !matches!(
                self.conclusion.as_deref(),
                Some("success" | "neutral" | "skipped")
            )
    }

    /// The GitHub Actions workflow run ID in the details URL, if it names one.
    pub fn workflow_run(&self) -> Option<u64> {
        workflow_run(self.details_url.as_deref()?)
    }

    /// The GitHub Actions job this run reports: its ID, when the details URL names that ID as the job, as in
    /// `.../actions/runs/{run_id}/job/{job_id}`.
    pub fn job(&self) -> Option<u64> {
        let id = self.id?;
        let (_, rest) = self.details_url.as_deref()?.split_once("/actions/runs/")?;
        let (_, job) = rest.split_once("/job/")?;
        let job: u64 = job.split(['/', '?', '#']).next()?.parse().ok()?;
        (job == id).then_some(id)
    }
}

/// The workflow run ID in a GitHub Actions URL such as `https://github.com/o/r/actions/runs/{run_id}/job/{job_id}`.
pub fn workflow_run(url: &str) -> Option<u64> {
    let (_, rest) = url.split_once("/actions/runs/")?;
    let id = rest.split(['/', '?', '#']).next()?;
    id.parse().ok().filter(|id| *id != 0)
}

/// A submitted pull request review.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[non_exhaustive]
pub struct Review {
    /// The reviewer, absent for a deleted account.
    pub user: Option<Actor>,
    /// The review state, such as `APPROVED`, `CHANGES_REQUESTED`, `COMMENTED` or `DISMISSED`.
    pub state: String,
    /// The commit the review was submitted on.
    pub commit_id: Option<String>,
}

/// The GitHub App that reported a check run.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct CheckApp {
    /// GitHub's numeric App ID.
    pub id: u64,
    /// The GitHub App's slug, if available.
    pub slug: Option<String>,
}

/// A status in one context on the requested commit.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct CommitStatus {
    /// The status context shown on GitHub.
    pub context: String,
    /// The status state, such as `pending`, `success` or `failure`.
    pub state: String,
    /// The status details page, if provided.
    pub target_url: Option<String>,
}

/// A PR conversation comment.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[non_exhaustive]
pub struct Comment {
    /// The REST comment ID.
    pub id: u64,
    /// The comment's author, if GitHub identifies it.
    pub user: Option<Actor>,
    /// The comment text.
    pub body: String,
    /// The URL that opens the comment on GitHub.
    pub html_url: String,
}

/// Merge queue state of a pull request at a checked head commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(
    clippy::exhaustive_enums,
    reason = "admission must decide every queue state explicitly"
)]
pub enum QueueState {
    /// The pull request is already in the merge queue on the checked head.
    Queued,
    /// The pull request's base branch has a merge queue, and this head is not in it.
    Available,
    /// The pull request's base branch has no GitHub merge queue enabled.
    Unavailable,
}

/// A pull request and one branch's merge queue, as GitHub shows both at the same moment.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct QueueTarget {
    /// The queried repository in GitHub's own owner/name form.
    pub repository: String,
    /// The repository's default branch, if it has one.
    pub default_branch: Option<String>,
    /// The commit SHA that branch points to.
    pub default_tip: Option<String>,
    /// The ID of the queried branch's merge queue, if it has one.
    pub branch_queue: Option<String>,
    /// The repository the pull request merges into, absent when GitHub can no longer resolve it.
    pub base_repository: Option<String>,
    /// The branch the pull request merges into.
    pub base_branch: String,
    /// The pull request's head commit SHA.
    pub head: String,
    /// Whether the pull request is open.
    pub open: bool,
    /// Whether the pull request is a draft.
    pub draft: bool,
    /// The ID of the merge queue the pull request would enter, if its base branch has one.
    pub pull_queue: Option<String>,
    /// Whether the pull request is in that merge queue.
    pub queued: bool,
    /// The pull request's last [`QUEUE_EVENTS`] queue and reopen events, oldest first.
    pub events: Vec<QueueEvent>,
}

/// How many of a pull request's latest queue and reopen events [`RepositoryClient::queue_target`] reads.
pub const QUEUE_EVENTS: usize = 20;

/// One event on a pull request that says how it entered or left a merge queue.
#[derive(Debug, Clone, PartialEq, Eq)]
#[expect(
    clippy::exhaustive_structs,
    reason = "callers build events to test their decisions"
)]
pub struct QueueEvent {
    /// The GraphQL ID of the event.
    pub id: String,
    /// What happened.
    pub change: QueueChange,
}

/// What a [`QueueEvent`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
#[expect(
    clippy::exhaustive_enums,
    reason = "admission must decide every queue event explicitly"
)]
pub enum QueueChange {
    /// The pull request entered a merge queue.
    Added,
    /// The pull request left a merge queue.
    Removed {
        /// GitHub's own word for why, if it gives one.
        reason: Option<String>,
        /// The commit GitHub names for the removal, if any.
        head: Option<String>,
    },
    /// The pull request was closed, which takes it out of any queue, and opened again.
    Reopened,
}

/// A merge queue request failure with bounded, redacted diagnostics from GitHub.
#[derive(Debug, PartialEq, Eq)]
pub struct QueueError {
    /// The underlying GitHub error.
    pub error: Error,
    /// The first GraphQL error's type.
    pub kind: Option<String>,
    /// The first GraphQL error's message.
    pub message: Option<String>,
}

impl From<Error> for QueueError {
    fn from(error: Error) -> Self {
        Self {
            error,
            kind: None,
            message: None,
        }
    }
}

/// The GitHub merge queue entry created by an enqueue mutation.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[non_exhaustive]
pub struct MergeQueueEntry {
    /// The GraphQL ID of the entry.
    pub id: String,
}

#[derive(Deserialize)]
struct Tree {
    tree: Vec<TreeEntry>,
    truncated: bool,
}

#[derive(Deserialize)]
struct TreeEntry {
    path: String,
    #[serde(rename = "type")]
    kind: String,
    sha: Option<String>,
}

/// A failed read of a list.
struct Refused {
    error: Error,
    by_plan: bool,
}

impl From<Error> for Refused {
    fn from(error: Error) -> Self {
        Self {
            error,
            by_plan: false,
        }
    }
}

#[derive(Deserialize)]
struct CheckRuns {
    total_count: usize,
    check_runs: Vec<CheckRun>,
}

#[derive(Deserialize)]
struct CommitStatuses {
    sha: String,
    total_count: usize,
    statuses: Vec<CommitStatus>,
}

#[derive(Serialize)]
struct EnqueueRequest<'a> {
    query: &'static str,
    variables: EnqueueVariables<'a>,
}

#[derive(Serialize)]
struct EnqueueVariables<'a> {
    input: EnqueueInput<'a>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct EnqueueInput<'a> {
    pull_request_id: &'a str,
    expected_head_oid: &'a str,
}

#[derive(Deserialize)]
struct GraphQlReply<T, E = IgnoredAny> {
    data: Option<T>,
    #[serde(default)]
    errors: Vec<E>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct EnqueueData {
    enqueue_pull_request: Option<EnqueuePayload>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct EnqueuePayload {
    merge_queue_entry: Option<MergeQueueEntry>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DequeueData {
    dequeue_pull_request: Option<EnqueuePayload>,
}

#[derive(Serialize)]
struct QueueRequest<'a> {
    query: &'static str,
    variables: QueueVariables<'a>,
}

#[derive(Serialize)]
struct QueueVariables<'a> {
    id: &'a str,
}

#[derive(Deserialize)]
struct QueueData {
    node: Option<QueuePull>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct QueuePull {
    head_ref_oid: String,
    // GraphQL returns explicit nulls when the branch has no queue or the PR has no entry.
    #[serde(deserialize_with = "Option::deserialize")]
    merge_queue: Option<QueueNode>,
    #[serde(deserialize_with = "Option::deserialize")]
    merge_queue_entry: Option<MergeQueueEntry>,
}

#[derive(Deserialize)]
struct QueueNode {
    id: String,
}

#[derive(Serialize)]
struct SquashMerge<'a> {
    sha: &'a str,
    merge_method: &'static str,
}

#[derive(Serialize)]
struct PullUpdate {
    state: &'static str,
}

#[derive(Serialize)]
struct NewComment<'a> {
    body: &'a str,
}

fn path(base: &Url, segments: &[&str]) -> Result<Url> {
    let mut url = base.clone();
    url.path_segments_mut()
        .map_err(|()| Error::Invalid("API URL"))?
        .pop_if_empty()
        .extend(segments);
    Ok(url)
}

fn valid_repository_part(value: &str) -> bool {
    (1..=100).contains(&value.len())
        && !matches!(value, "." | "..")
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn valid_sha(sha: &str) -> bool {
    sha.len() == 40 && sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn ensure_sha(sha: &str) -> Result<()> {
    valid_sha(sha)
        .then_some(())
        .ok_or(Error::Invalid("head SHA"))
}

fn pull_number(number: u64) -> Result<String> {
    if number == 0 {
        return Err(Error::Invalid("pull request number"));
    }
    Ok(number.to_string())
}

fn has_next(headers: &HeaderMap) -> bool {
    // Use GitHub's relation only. The next request always goes to the same API URL.
    headers.get_all(LINK).iter().any(|value| {
        value.to_str().is_ok_and(|links| {
            links.split(',').any(|link| {
                link.rsplit_once('>').is_some_and(|(_, attrs)| {
                    attrs.split(';').any(|attr| attr.trim() == "rel=\"next\"")
                })
            })
        })
    })
}

fn validate_token(token: &str) -> Result<String> {
    if token.is_empty() || token.bytes().any(|b| b.is_ascii_whitespace()) {
        return Err(Error::Invalid("installation token"));
    }
    Ok(token.to_owned())
}

fn map_api_error(error: &ApiError) -> Error {
    match error {
        ApiError::RateLimited(_) => Error::Http(StatusCode::TOO_MANY_REQUESTS),
        ApiError::BodyTooLarge { .. } => Error::Response,
        ApiError::InvalidRequest(_) => Error::Invalid("request"),
        _ => Error::Transport,
    }
}

fn decode<T: DeserializeOwned>(response: &Response) -> Result<(HeaderMap, T)> {
    if !response.status().is_success() {
        return Err(Error::Http(response.status()));
    }
    let decoded = response.json().map_err(|_| Error::Response)?;
    Ok((response.headers().clone(), decoded))
}

/// Whether GitHub refused a feature that the plan of this private repository does not have: `403` with "Upgrade to GitHub
/// Pro or make this repository public to enable this feature." A missing permission says something else.
fn refused_by_plan(response: &Response) -> bool {
    #[derive(Deserialize)]
    struct Refusal {
        message: String,
    }
    response.status() == StatusCode::FORBIDDEN
        && response.json::<Refusal>().is_ok_and(|refusal| {
            let message = refusal.message.trim().trim_end_matches('.');
            message.starts_with("Upgrade to GitHub ")
                && message.ends_with(" to enable this feature")
        })
}

#[cfg(test)]
mod tests;
