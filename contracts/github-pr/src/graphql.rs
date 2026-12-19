//! Closed, reviewed sets of GitHub GraphQL operations strictly separated by token class.
//!
//! - [`installation`] contains **viewer-free** documents safe to execute with GitHub App
//!   installation tokens (`ghs_`). Unit tests enforce that no installation query references
//!   `viewer`, `viewer*`, or `@me`.
//! - [`user`] contains **viewer-aware** overlay documents intended strictly for user-to-server
//!   OAuth (`ghu_`) or personal tokens.

/// One reviewed GitHub GraphQL operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GraphQlOperation {
    /// Operation name sent in the GraphQL JSON payload.
    pub name: &'static str,
    /// Full GraphQL document text.
    pub query: &'static str,
}

/// Viewer-free GitHub GraphQL operations safe for GitHub App installation tokens (`ghs_`).
pub mod installation {
    use super::GraphQlOperation;

    /// Fetches a page of pull request summaries for one repository (for projection sync & reconciliation).
    pub const REPOSITORY_PULL_REQUESTS_PAGE: GraphQlOperation = GraphQlOperation {
        name: "OrbitInstallationPrListPage",
        query: r#"query OrbitInstallationPrListPage(
  $owner: String!
  $name: String!
  $states: [PullRequestState!]!
  $first: Int!
  $after: String
) {
  repository(owner: $owner, name: $name) {
    databaseId
    nameWithOwner
    pullRequests(
      states: $states
      first: $first
      after: $after
      orderBy: { field: UPDATED_AT, direction: DESC }
    ) {
      pageInfo {
        hasNextPage
        endCursor
      }
      nodes {
        id
        number
        title
        url
        state
        isDraft
        headRefName
        headRefOid
        baseRefName
        createdAt
        updatedAt
        closedAt
        mergedAt
        additions
        deletions
        changedFiles
        mergeable
        reviewDecision
        comments { totalCount }
        author {
          __typename
          login
          avatarUrl
          ... on User { name }
        }
        labels(first: 20) {
          nodes { name color description }
        }
        reviewRequests(first: 20) {
          nodes {
            requestedReviewer {
              __typename
              ... on User { login }
              ... on Team { slug combinedSlug }
            }
          }
        }
        latestReviews(first: 20) {
          nodes {
            state
            isMinimized
            author { __typename login }
          }
        }
        commits(last: 1) {
          nodes {
            commit {
              oid
              statusCheckRollup { state }
            }
          }
        }
      }
    }
  }
}"#,
    };

    /// Fetches one pull request's authoritative summary for webhook/observer reconciliation.
    pub const PULL_REQUEST_SUMMARY: GraphQlOperation = GraphQlOperation {
        name: "OrbitInstallationPrSummary",
        query: r#"query OrbitInstallationPrSummary(
  $owner: String!
  $name: String!
  $number: Int!
) {
  repository(owner: $owner, name: $name) {
    databaseId
    nameWithOwner
    pullRequest(number: $number) {
      id
      number
      title
      url
      state
      isDraft
      headRefName
      headRefOid
      baseRefName
      createdAt
      updatedAt
      closedAt
      mergedAt
      additions
      deletions
      changedFiles
      mergeable
      reviewDecision
      comments { totalCount }
      author {
        __typename
        login
        avatarUrl
        ... on User { name }
      }
      labels(first: 20) {
        nodes { name color description }
      }
      reviewRequests(first: 20) {
        nodes {
          requestedReviewer {
            __typename
            ... on User { login }
            ... on Team { slug combinedSlug }
          }
        }
      }
      latestReviews(first: 20) {
        nodes {
          state
          isMinimized
          author { __typename login }
        }
      }
      commits(last: 1) {
        nodes {
          commit {
            oid
            statusCheckRollup { state }
          }
        }
      }
    }
  }
}"#,
    };

    /// Fetches viewer-free pull request detail + check contexts + labels + requested reviewers.
    pub const PULL_REQUEST_DETAIL: GraphQlOperation = GraphQlOperation {
        name: "OrbitInstallationPrDetail",
        query: r#"query OrbitInstallationPrDetail(
  $owner: String!
  $name: String!
  $number: Int!
) {
  repository(owner: $owner, name: $name) {
    databaseId
    nameWithOwner
    mergeCommitAllowed
    squashMergeAllowed
    rebaseMergeAllowed
    autoMergeAllowed
    pullRequest(number: $number) {
      id
      number
      title
      body
      url
      state
      isDraft
      headRefName
      headRefOid
      baseRefName
      baseRefOid
      createdAt
      updatedAt
      closedAt
      mergedAt
      additions
      deletions
      changedFiles
      mergeable
      mergeStateStatus
      reviewDecision
      isCrossRepository
      autoMergeRequest { mergeMethod }
      author {
        __typename
        login
        avatarUrl
        ... on User { name }
      }
      labels(first: 50) {
        nodes { name color description }
      }
      reviewRequests(first: 50) {
        nodes {
          requestedReviewer {
            __typename
            ... on User { login name avatarUrl }
            ... on Team { slug combinedSlug name avatarUrl }
          }
        }
      }
      latestReviews(first: 50) {
        nodes {
          state
          isMinimized
          submittedAt
          author { __typename login name avatarUrl }
        }
      }
      commits(last: 1) {
        nodes {
          commit {
            oid
            statusCheckRollup {
              state
              contexts(first: 100) {
                pageInfo { hasNextPage endCursor }
                nodes {
                  __typename
                  ... on CheckRun {
                    name
                    status
                    conclusion
                    detailsUrl
                    startedAt
                    completedAt
                    isRequired(pullRequestNumber: $number)
                    checkSuite { workflowRun { workflow { name } } }
                  }
                  ... on StatusContext {
                    context
                    state
                    description
                    targetUrl
                    createdAt
                    isRequired(pullRequestNumber: $number)
                  }
                }
              }
            }
          }
        }
      }
    }
  }
}"#,
    };

    /// Fetches viewer-free pull request activity (comments, reviews, review threads, commits).
    pub const PULL_REQUEST_ACTIVITY: GraphQlOperation = GraphQlOperation {
        name: "OrbitInstallationPrActivity",
        query: r#"query OrbitInstallationPrActivity(
  $owner: String!
  $name: String!
  $number: Int!
) {
  repository(owner: $owner, name: $name) {
    pullRequest(number: $number) {
      author { __typename login name avatarUrl }
      comments(first: 100) {
        nodes {
          id
          body
          createdAt
          lastEditedAt
          url
          author { __typename login name avatarUrl }
          reactionGroups {
            content
            reactors(first: 10) { totalCount nodes { ... on User { login } } }
          }
        }
      }
      reviews(first: 100) {
        nodes {
          id
          state
          body
          submittedAt
          lastEditedAt
          url
          isMinimized
          author { __typename login name avatarUrl }
          reactionGroups {
            content
            reactors(first: 10) { totalCount nodes { ... on User { login } } }
          }
        }
      }
      reviewThreads(first: 100) {
        nodes {
          id
          path
          line
          diffSide
          isResolved
          isOutdated
          comments(first: 50) {
            totalCount
            nodes {
              id
              body
              createdAt
              lastEditedAt
              url
              author { __typename login name avatarUrl }
              pullRequestReview { url }
              reactionGroups {
                content
                reactors(first: 10) { totalCount nodes { ... on User { login } } }
              }
            }
          }
        }
      }
      commits(first: 100) {
        nodes {
          commit {
            oid
            messageHeadline
            committedDate
            authors(first: 5) {
              nodes {
                name
                user { __typename login name avatarUrl }
              }
            }
          }
        }
      }
    }
  }
}"#,
    };

    /// Every installation-safe operation in this module (used by unit tests to enforce viewer-free discipline).
    pub const ALL: &[GraphQlOperation] = &[
        REPOSITORY_PULL_REQUESTS_PAGE,
        PULL_REQUEST_SUMMARY,
        PULL_REQUEST_DETAIL,
        PULL_REQUEST_ACTIVITY,
    ];
}

/// Viewer-aware GitHub GraphQL overlay operations intended strictly for user tokens (`ghu_` / personal).
pub mod user {
    use super::GraphQlOperation;

    /// Lightweight viewer overlay for a pull request (permissions + viewed files) layered on top of cached installation detail.
    pub const PULL_REQUEST_VIEWER_OVERLAY: GraphQlOperation = GraphQlOperation {
        name: "OrbitUserPrViewerOverlay",
        query: r#"query OrbitUserPrViewerOverlay(
  $owner: String!
  $name: String!
  $number: Int!
) {
  viewer { login }
  repository(owner: $owner, name: $name) {
    viewerPermission
    pullRequest(number: $number) {
      viewerDidAuthor
      viewerCanUpdate
      viewerCanUpdateBranch
      files(first: 100) {
        nodes {
          path
          viewerViewedState
        }
      }
    }
  }
}"#,
    };
}

#[cfg(test)]
mod tests {
    use super::installation;

    #[test]
    fn installation_queries_never_reference_viewer_fields() {
        for op in installation::ALL {
            assert!(
                !op.query.contains("@me"),
                "installation GraphQL op `{}` must not reference `@me`",
                op.name
            );
            for token in op
                .query
                .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .filter(|t| !t.is_empty())
            {
                assert!(
                    token != "viewer" && !token.starts_with("viewer"),
                    "installation GraphQL op `{}` must stay viewer-free, but contains identifier `{token}`",
                    op.name
                );
            }
        }
    }
}
