//! Orbit Hub reviews for the native pull request Diff: the Diff panel's
//! [`PullRequestReviewHub`] on `conn-orbit`'s shared pull request client.
//!
//! The project slug comes from Hub's own lookup of the pull request (`GET
//! /api/v1/pull-requests/lookup`), never from the Station project ID the diff was read with, and
//! the review goes out through the shared, allowlisted write path
//! (`post_pull_request_write(.., "review", ..)`, `POST /api/v1/pull-requests/{project}/{number}/review`).

use std::future::Future;
#[cfg(test)]
use std::sync::Arc;

use conn_desktop::orbit::{OrbitPullRequestsClient, TasksError, TasksErrorReason};
use conn_panel_diff::{
    PullRequestReviewClient, PullRequestReviewHub, ReviewHubFuture, ReviewSubmitError,
};
use serde_json::Value;

/// Submits Diff panel reviews through Orbit Hub.
#[derive(Clone, Debug)]
pub(crate) struct HubReviews {
    client: OrbitPullRequestsClient,
    /// Live calls need Tokio, which GPUI's executor lacks; test transports answer at once.
    on_runtime: bool,
}

impl HubReviews {
    /// The live Gateway's client, or `None` when it cannot be built.
    #[cfg(not(test))]
    pub(crate) fn live() -> Option<PullRequestReviewClient> {
        OrbitPullRequestsClient::live().ok().map(|client| {
            PullRequestReviewClient::new(Self {
                client,
                on_runtime: true,
            })
        })
    }

    /// A client over `transport`, polled on the caller's executor, for tests.
    #[cfg(test)]
    pub(crate) fn over(
        transport: Arc<dyn conn_desktop::orbit::GatewayTransport>,
    ) -> PullRequestReviewClient {
        PullRequestReviewClient::new(Self {
            client: OrbitPullRequestsClient::new(transport),
            on_runtime: false,
        })
    }

    fn run<T: Send + 'static>(
        &self,
        call: impl Future<Output = Result<T, ReviewSubmitError>> + Send + 'static,
    ) -> ReviewHubFuture<T> {
        if !self.on_runtime {
            return Box::pin(call);
        }
        let handle = conn_ui::RT.spawn(call);
        Box::pin(async move {
            handle.await.unwrap_or_else(|error| {
                Err(ReviewSubmitError::Failed(format!(
                    "The review request stopped: {error}"
                )))
            })
        })
    }
}

fn map_error(
    error: TasksError,
    not_found: impl FnOnce(String) -> ReviewSubmitError,
) -> ReviewSubmitError {
    match error.reason {
        TasksErrorReason::NotANode | TasksErrorReason::AccessRequired => {
            ReviewSubmitError::AccessDenied(error.message)
        }
        TasksErrorReason::NotFound => not_found(error.message),
        TasksErrorReason::ExtensionDisabled
        | TasksErrorReason::Unreachable
        | TasksErrorReason::InvalidResponse => ReviewSubmitError::Failed(error.message),
    }
}

impl PullRequestReviewHub for HubReviews {
    fn resolve_project(
        &self,
        host: &str,
        repository: &str,
        number: i64,
    ) -> ReviewHubFuture<String> {
        let client = self.client.clone();
        let host = host.to_owned();
        let repository = repository.to_owned();
        self.run(async move {
            let found = client
                .lookup_pull_request(&repository, number, Some(&host))
                .await
                .map_err(|error| {
                    map_error(error, |_| {
                        ReviewSubmitError::ProjectNotFound(
                            "Orbit has no project for this pull request.".to_owned(),
                        )
                    })
                })?;
            let entry = found.entry;
            // Only the pull request the diff shows may name the project.
            let same = entry.number == number
                && entry.repository.eq_ignore_ascii_case(&repository)
                && entry.host.eq_ignore_ascii_case(&host);
            if !same || entry.project_slug.trim().is_empty() {
                return Err(ReviewSubmitError::ProjectNotFound(
                    "Orbit has no project for this pull request.".to_owned(),
                ));
            }
            Ok(entry.project_slug)
        })
    }

    fn submit_review(&self, project: &str, number: i64, payload: Value) -> ReviewHubFuture<()> {
        let client = self.client.clone();
        let project = project.to_owned();
        self.run(async move {
            client
                .post_pull_request_write(&project, number, "review", &payload)
                .await
                .map(|_| ())
                .map_err(|error| map_error(error, ReviewSubmitError::Failed))
        })
    }
}
