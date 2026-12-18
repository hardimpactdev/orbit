use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use laravel::config::Env;
use orbit_extension::{
    HostResult,
    task_merge::{
        FeedbackAdmission, FeedbackSource, GitHubFeedback, TRUSTED_REVIEWERS_ENV,
        TaskPublicationMatch,
    },
};
use orbit_proto::instance_check::Commit;

use crate::{
    github::{CheckRun, CommitStatus, PullRequest},
    merge::{
        self, Repository, TASKS, connected_repository, github_error, queued, resolve_services,
    },
};

/// The only App whose check runs count for red CI, as for the Required check.
const CHECK_APP: &str = "github-actions";

/// The internal Operation that sends a recorded fix-up round's turn, waking the task instance first when it sleeps.
pub(super) const DISPATCH: &str = "tasks.feedback_dispatch";

/// Gateway-owned repository allowlist for GitHub feedback, keyed by stable account ID.
#[derive(Clone, Debug, Default)]
pub(super) struct TrustedReviewers(BTreeMap<String, Option<BTreeSet<u64>>>);

impl TrustedReviewers {
    /// Loads `owner/repo:id,id;owner/repo:id`. Invalid or duplicate entries disable their repository.
    pub(super) fn from_env(env: &Env) -> Self {
        let Some(value) = env.get::<String>(TRUSTED_REVIEWERS_ENV) else {
            return Self::default();
        };
        let mut repositories = BTreeMap::new();
        for entry in value
            .split(';')
            .map(str::trim)
            .filter(|entry| !entry.is_empty())
        {
            let (repository, ids) = entry.split_once(':').unwrap_or((entry, ""));
            let ids = ids
                .split(',')
                .map(str::trim)
                .map(|id| {
                    let id = id.parse::<u64>().ok()?;
                    (id != 0).then_some(id)
                })
                .collect::<Option<BTreeSet<_>>>();
            repositories
                .entry(repository.trim().to_ascii_lowercase())
                .and_modify(|previous| *previous = None)
                .or_insert(ids);
        }
        Self(repositories)
    }

    fn allows(&self, repository: &str, reviewer: u64) -> bool {
        self.0
            .get(&repository.to_ascii_lowercase())
            .and_then(Option::as_ref)
            .is_some_and(|ids| ids.contains(&reviewer))
    }
}

/// Red CI on task pull request `number`, published at `head`: once every GitHub Actions run and commit status on the
/// head settled and one failed, the failing checks start a fix-up round, as trusted feedback does. A head that is
/// still being checked, is green or already had its round starts nothing.
pub(super) async fn checks(project: i64, number: u64, head: &Commit) -> HostResult<bool> {
    let (host, _) = resolve_services().await?;
    let repository = connected_repository(&*host, project).await?;
    let (runs, statuses) = futures::try_join!(
        repository.github.check_runs(head.as_str()),
        repository.github.commit_statuses(head.as_str()),
    )
    .map_err(github_error)?;
    let Some(failing) = red(&runs, &statuses) else {
        return Ok(false);
    };
    let feedback = GitHubFeedback {
        url: format!(
            "https://github.com/{}/pull/{number}/checks",
            repository.name
        ),
        repository: repository.name,
        source: FeedbackSource::Checks(head.clone()),
        reviewer: 0,
        body: format!(
            "CI failed on the published head {}. Make these checks pass:\n{failing}",
            head.as_str()
        ),
        location: None,
        commit: Some(head.clone()),
    };
    handle(project, number, feedback).await
}

/// The failing checks, one per line, once every GitHub Actions run and commit status settled and one failed.
fn red(runs: &[CheckRun], statuses: &[CommitStatus]) -> Option<String> {
    let runs = runs
        .iter()
        .filter(|run| run.app.as_ref().and_then(|app| app.slug.as_deref()) == Some(CHECK_APP));
    let mut failing = String::new();
    for run in runs {
        match (run.status.as_str(), run.conclusion.as_deref()) {
            ("completed", Some("success" | "neutral" | "skipped")) => {}
            ("completed", conclusion) => {
                let _ = writeln!(
                    failing,
                    "- {} ({})",
                    run.name,
                    conclusion.unwrap_or("failure")
                );
            }
            _ => return None,
        }
    }
    for status in statuses {
        match status.state.as_str() {
            "success" => {}
            "failure" | "error" => {
                let _ = writeln!(failing, "- {} ({})", status.context, status.state);
            }
            _ => return None,
        }
    }
    (!failing.is_empty()).then_some(failing)
}

pub(super) async fn handle(
    project: i64,
    number: u64,
    feedback: GitHubFeedback,
) -> HostResult<bool> {
    // Red CI comes from the repository's own checks, not from an account.
    if !matches!(feedback.source, FeedbackSource::Checks(_))
        && !laravel::config()
            .get::<TrustedReviewers>()
            .is_some_and(|trusted| trusted.allows(&feedback.repository, feedback.reviewer))
    {
        return Ok(false);
    }
    match apply(project, number, feedback).await {
        Err(error)
            if matches!(
                error.code,
                "extension.disabled"
                    | "source.github_app_required"
                    | "tasks.pr_merge.outside_author"
                    | "tasks.pr_merge.outside_task"
            ) =>
        {
            Ok(false)
        }
        result => result,
    }
}

async fn apply(project: i64, number: u64, feedback: GitHubFeedback) -> HostResult<bool> {
    let (host, reviews) = resolve_services().await?;
    merge::enabled(&*host).await?;
    let matches = reviews
        .published_tasks(project, TaskPublicationMatch::Number(number))
        .await?;
    let [(task, _)] = matches.as_slice() else {
        return Ok(false);
    };
    let task = *task;
    let lock = host.lock(TASKS, &task.to_string()).await?;
    merge::enabled(&*host).await?;
    let Some(branch) = reviews
        .branch(&*host, task)
        .await?
        .filter(|branch| branch.project == project)
    else {
        return Ok(false);
    };
    let Some(publication) = reviews
        .merge_target(task)
        .await?
        .and_then(|target| target.pull_request)
        .filter(|pr| pr.number == number)
    else {
        return Ok(false);
    };
    if feedback
        .commit
        .as_ref()
        .is_some_and(|commit| *commit != publication.commit)
    {
        return Ok(false);
    }
    let repository = connected_repository(&*host, project).await?;
    if !repository.name.eq_ignore_ascii_case(&feedback.repository) {
        return Ok(false);
    }
    let pull = repository.pull(number).await?;
    let checks = matches!(feedback.source, FeedbackSource::Checks(_));
    // A conflicted head gets a conflict round, not a red CI round.
    if pull.state != "open"
        || (checks && pull.mergeable == Some(false))
        || pull.merged
        || pull.head.name != branch.name
        || pull.head.sha != publication.commit.as_str()
    {
        return Ok(false);
    }
    // Red CI leaves the queue before its round is recorded, so a GitHub failure records nothing and a later event
    // retries. Red CI the task ignores, such as on an interactive task still being edited, leaves the queue alone.
    // Trusted feedback keeps its local hold even if GitHub is unavailable; redelivery retries the withdrawal.
    if checks {
        if !reviews.admits_feedback(task, &feedback).await? {
            return Ok(false);
        }
        withdraw(&repository, &pull, &publication.commit).await?;
    }
    let admission = reviews.record_feedback(task, feedback).await?;
    // A red CI round already recorded for this head is not sent again.
    if admission == FeedbackAdmission::Ignored
        || (checks && admission == FeedbackAdmission::Pending)
    {
        return Ok(false);
    }
    if !checks {
        withdraw(&repository, &pull, &publication.commit).await?;
    }
    // The round's turn may first wake the task instance, which can outlast the webhook request: it runs as its own
    // Operation under the task lock, so GitHub closing the delivery never drops it.
    let worker = std::sync::Arc::clone(&host);
    host.start_internal_operation(
        DISPATCH,
        lock,
        Box::pin(async move { reviews.dispatch_feedback(&*worker, task).await }),
    )
    .await?;
    Ok(admission == FeedbackAdmission::Recorded)
}

/// Takes the pull request out of GitHub's merge queue, if it is queued on `head`.
async fn withdraw(repository: &Repository, pull: &PullRequest, head: &Commit) -> HostResult<()> {
    if queued(repository, pull, head).await? {
        repository
            .github
            .dequeue(&pull.node_id)
            .await
            .map_err(github_error)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::CheckApp;

    fn run(name: &str, status: &str, conclusion: Option<&str>, slug: Option<&str>) -> CheckRun {
        CheckRun {
            name: name.into(),
            head_sha: "a".repeat(40),
            status: status.into(),
            conclusion: conclusion.map(Into::into),
            app: slug.map(|slug| CheckApp {
                id: 1,
                slug: Some(slug.into()),
            }),
        }
    }

    fn status(context: &str, state: &str) -> CommitStatus {
        CommitStatus {
            context: context.into(),
            state: state.into(),
            target_url: None,
        }
    }

    #[test]
    fn red_ci_needs_every_actions_run_and_status_settled_and_one_failed() {
        let actions = Some(CHECK_APP);
        let lint = run("lint", "completed", Some("failure"), actions);
        let passed = run("test", "completed", Some("success"), actions);
        assert_eq!(
            red(std::slice::from_ref(&passed), &[status("build", "success")]),
            None
        );
        // Still working, as a run or a status: wait for it, whichever order the runs end in.
        let working = run("test", "in_progress", None, actions);
        assert_eq!(red(&[lint.clone(), working], &[]), None);
        assert_eq!(
            red(std::slice::from_ref(&lint), &[status("build", "pending")]),
            None
        );
        assert_eq!(
            red(&[lint.clone(), passed.clone()], &[]).as_deref(),
            Some("- lint (failure)\n")
        );
        // Only GitHub Actions runs count; a red status counts too.
        let other = run("deploy", "in_progress", None, Some("vercel"));
        assert_eq!(
            red(&[lint.clone(), other], &[]).as_deref(),
            Some("- lint (failure)\n")
        );
        assert_eq!(
            red(&[passed, lint], &[status("build", "error")]).as_deref(),
            Some("- lint (failure)\n- build (error)\n")
        );
    }
}
