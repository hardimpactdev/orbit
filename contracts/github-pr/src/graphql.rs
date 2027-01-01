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
    pushedAt
    defaultBranchRef { name target { oid } }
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
        isInMergeQueue
        mergeQueueEntry { position }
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
              ... on Bot { login }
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
              statusCheckRollup {
                state
                contexts {
                  checkRunCountsByState { state count }
                  statusContextCountsByState { state count }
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
      isInMergeQueue
      mergeQueueEntry { position }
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
            ... on Bot { login }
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
            statusCheckRollup {
              state
              contexts {
                checkRunCountsByState { state count }
                statusContextCountsByState { state count }
              }
            }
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
      isInMergeQueue
      mergeQueueEntry { position }
      isCrossRepository
      maintainerCanModify
      headRepository { nameWithOwner }
      mergeCommit { oid }
      mergedBy {
        __typename
        login
        avatarUrl
        ... on User { name }
      }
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
            ... on Bot { login avatarUrl }
            ... on Team { slug combinedSlug teamName: name teamAvatarUrl: avatarUrl }
          }
        }
      }
      latestReviews(first: 50) {
        nodes {
          state
          isMinimized
          submittedAt
          author {
            __typename
            login
            avatarUrl
            ... on User { name }
          }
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
      author {
        __typename
        login
        avatarUrl
        ... on User { name }
      }
      reactionGroups {
        content
        reactors(first: 10) {
          totalCount
          nodes {
            __typename
            ... on User { login }
            ... on Bot { login }
            ... on Organization { login }
            ... on Mannequin { login }
          }
        }
      }
      comments(first: 100) {
        pageInfo { hasNextPage endCursor }
        nodes {
          id
          body
          createdAt
          lastEditedAt
          url
          isMinimized
          author {
            __typename
            login
            avatarUrl
            ... on User { name }
          }
          reactionGroups {
            content
            reactors(first: 10) {
              totalCount
              nodes {
                __typename
                ... on User { login }
                ... on Bot { login }
                ... on Organization { login }
                ... on Mannequin { login }
              }
            }
          }
        }
      }
      reviews(first: 100) {
        pageInfo { hasNextPage endCursor }
        nodes {
          id
          state
          body
          submittedAt
          lastEditedAt
          url
          isMinimized
          author {
            __typename
            login
            avatarUrl
            ... on User { name }
          }
          reactionGroups {
            content
            reactors(first: 10) {
              totalCount
              nodes {
                __typename
                ... on User { login }
                ... on Bot { login }
                ... on Organization { login }
                ... on Mannequin { login }
              }
            }
          }
        }
      }
      reviewThreads(first: 100) {
        pageInfo { hasNextPage endCursor }
        nodes {
          id
          path
          line
          diffSide
          isResolved
          isOutdated
          comments(first: 50) {
            totalCount
            pageInfo { hasNextPage endCursor }
            nodes {
              id
              body
              createdAt
              lastEditedAt
              url
              isMinimized
              author {
                __typename
                login
                avatarUrl
                ... on User { name }
              }
              pullRequestReview { url }
              reactionGroups {
                content
                reactors(first: 10) {
                  totalCount
                  nodes {
                    __typename
                    ... on User { login }
                    ... on Bot { login }
                    ... on Organization { login }
                    ... on Mannequin { login }
                  }
                }
              }
            }
          }
        }
      }
      commits(last: 100) {
        nodes {
          commit {
            oid
            messageHeadline
            committedDate
            authors(first: 5) {
              nodes {
                name
                avatarUrl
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
    /// Lightweight viewer overlay for a pull request's reaction state layered onto cached activity.
    pub const PULL_REQUEST_ACTIVITY_VIEWER_OVERLAY: GraphQlOperation = GraphQlOperation {
        name: "OrbitUserPrActivityViewerOverlay",
        query: r#"query OrbitUserPrActivityViewerOverlay(
  $owner: String!
  $name: String!
  $number: Int!
) {
  viewer { login }
  repository(owner: $owner, name: $name) {
    pullRequest(number: $number) {
      reactionGroups {
        content
        viewerHasReacted
      }
      comments(first: 100) {
        nodes {
          id
          reactionGroups {
            content
            viewerHasReacted
          }
        }
      }
      reviews(first: 100) {
        nodes {
          id
          reactionGroups {
            content
            viewerHasReacted
          }
        }
      }
      reviewThreads(first: 100) {
        nodes {
          comments(first: 50) {
            nodes {
              id
              reactionGroups {
                content
                viewerHasReacted
              }
            }
          }
        }
      }
    }
  }
}"#,
    };

    /// Every viewer-aware operation in this module (used by unit tests to enforce GitHub schema compliance).
    pub const ALL: &[GraphQlOperation] = &[
        PULL_REQUEST_VIEWER_OVERLAY,
        PULL_REQUEST_ACTIVITY_VIEWER_OVERLAY,
    ];
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use super::{installation, user};

    #[derive(Clone, Debug, PartialEq, Eq)]
    enum Token<'a> {
        Name(&'a str),
        Int(&'a str),
        Punct(char),
        Spread,
    }

    fn tokenize(input: &str) -> Result<Vec<Token<'_>>, String> {
        let bytes = input.as_bytes();
        let mut i = 0;
        let mut out = Vec::new();
        while i < bytes.len() {
            let b = bytes[i];
            if b.is_ascii_whitespace() || b == b',' {
                i += 1;
            } else if b == b'#' {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            } else if input[i..].starts_with("...") {
                out.push(Token::Spread);
                i += 3;
            } else if matches!(
                b,
                b'{' | b'}' | b'(' | b')' | b'[' | b']' | b':' | b'$' | b'!'
            ) {
                out.push(Token::Punct(char::from(b)));
                i += 1;
            } else if b.is_ascii_alphabetic() || b == b'_' {
                let start = i;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                out.push(Token::Name(&input[start..i]));
            } else if b.is_ascii_digit() {
                let start = i;
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
                out.push(Token::Int(&input[start..i]));
            } else {
                return Err(format!(
                    "unexpected character `{}` at byte {i}",
                    char::from(b)
                ));
            }
        }
        Ok(out)
    }

    #[derive(Debug)]
    struct OperationDoc {
        kind: String,
        name: String,
        variables: BTreeMap<String, String>,
        selections: Vec<SelectionNode>,
    }

    #[derive(Debug)]
    enum SelectionNode {
        Field(FieldNode),
        InlineFragment {
            type_condition: String,
            selections: Vec<SelectionNode>,
        },
    }

    #[derive(Debug)]
    struct FieldNode {
        alias: Option<String>,
        name: String,
        args: BTreeMap<String, String>,
        selections: Vec<SelectionNode>,
    }

    struct Parser<'a> {
        tokens: &'a [Token<'a>],
        pos: usize,
        used_vars: BTreeSet<String>,
    }

    impl<'a> Parser<'a> {
        fn peek(&self) -> Option<&Token<'a>> {
            self.tokens.get(self.pos)
        }

        fn next(&mut self) -> Option<Token<'a>> {
            let tok = self.tokens.get(self.pos).cloned();
            if tok.is_some() {
                self.pos += 1;
            }
            tok
        }

        fn expect_punct(&mut self, expected: char) -> Result<(), String> {
            match self.next() {
                Some(Token::Punct(c)) if c == expected => Ok(()),
                other => Err(format!("expected `{expected}`, got {other:?}")),
            }
        }

        fn expect_name(&mut self) -> Result<String, String> {
            match self.next() {
                Some(Token::Name(n)) => Ok(n.to_owned()),
                other => Err(format!("expected identifier, got {other:?}")),
            }
        }

        fn parse_type(&mut self) -> Result<String, String> {
            let mut out = String::new();
            if matches!(self.peek(), Some(Token::Punct('['))) {
                self.next();
                out.push('[');
                out.push_str(&self.parse_type()?);
                self.expect_punct(']')?;
                out.push(']');
            } else {
                out.push_str(&self.expect_name()?);
            }
            if matches!(self.peek(), Some(Token::Punct('!'))) {
                self.next();
                out.push('!');
            }
            Ok(out)
        }

        fn parse_value(&mut self) -> Result<String, String> {
            match self.peek() {
                Some(Token::Punct('$')) => {
                    self.next();
                    let name = self.expect_name()?;
                    self.used_vars.insert(name.clone());
                    Ok(format!("${name}"))
                }
                Some(Token::Int(n)) => {
                    let s = (*n).to_owned();
                    self.next();
                    Ok(s)
                }
                Some(Token::Name(n)) => {
                    let s = (*n).to_owned();
                    self.next();
                    Ok(s)
                }
                Some(Token::Punct('{')) => {
                    self.next();
                    let mut entries = Vec::new();
                    while !matches!(self.peek(), Some(Token::Punct('}'))) {
                        let key = self.expect_name()?;
                        self.expect_punct(':')?;
                        let val = self.parse_value()?;
                        entries.push(format!("{key}:{val}"));
                    }
                    self.expect_punct('}')?;
                    Ok(format!("{{{}}}", entries.join(",")))
                }
                Some(Token::Punct('[')) => {
                    self.next();
                    let mut items = Vec::new();
                    while !matches!(self.peek(), Some(Token::Punct(']'))) {
                        items.push(self.parse_value()?);
                    }
                    self.expect_punct(']')?;
                    Ok(format!("[{}]", items.join(",")))
                }
                other => Err(format!("unexpected argument value token {other:?}")),
            }
        }

        fn parse_selection_set(&mut self) -> Result<Vec<SelectionNode>, String> {
            self.expect_punct('{')?;
            let mut nodes = Vec::new();
            while !matches!(self.peek(), Some(Token::Punct('}'))) {
                match self.peek() {
                    Some(Token::Spread) => {
                        self.next();
                        let kw = self.expect_name()?;
                        if kw != "on" {
                            return Err(format!("expected `on` after `...`, got `{kw}`"));
                        }
                        let type_condition = self.expect_name()?;
                        let selections = self.parse_selection_set()?;
                        nodes.push(SelectionNode::InlineFragment {
                            type_condition,
                            selections,
                        });
                    }
                    Some(Token::Name(_)) => {
                        let first = self.expect_name()?;
                        let (alias, name) = if matches!(self.peek(), Some(Token::Punct(':'))) {
                            self.next();
                            (Some(first), self.expect_name()?)
                        } else {
                            (None, first)
                        };
                        let mut args = BTreeMap::new();
                        if matches!(self.peek(), Some(Token::Punct('('))) {
                            self.next();
                            while !matches!(self.peek(), Some(Token::Punct(')'))) {
                                let arg_name = self.expect_name()?;
                                self.expect_punct(':')?;
                                let arg_val = self.parse_value()?;
                                args.insert(arg_name, arg_val);
                            }
                            self.expect_punct(')')?;
                        }
                        let selections = if matches!(self.peek(), Some(Token::Punct('{'))) {
                            self.parse_selection_set()?
                        } else {
                            Vec::new()
                        };
                        nodes.push(SelectionNode::Field(FieldNode {
                            alias,
                            name,
                            args,
                            selections,
                        }));
                    }
                    other => return Err(format!("unexpected selection token {other:?}")),
                }
            }
            self.expect_punct('}')?;
            Ok(nodes)
        }

        fn parse_operation(&mut self) -> Result<OperationDoc, String> {
            let kind = self.expect_name()?;
            if kind != "query" && kind != "mutation" {
                return Err(format!("expected `query` or `mutation`, got `{kind}`"));
            }
            let name = self.expect_name()?;
            let mut variables = BTreeMap::new();
            if matches!(self.peek(), Some(Token::Punct('('))) {
                self.next();
                while !matches!(self.peek(), Some(Token::Punct(')'))) {
                    self.expect_punct('$')?;
                    let var_name = self.expect_name()?;
                    self.expect_punct(':')?;
                    let var_type = self.parse_type()?;
                    variables.insert(var_name, var_type);
                }
                self.expect_punct(')')?;
            }
            let selections = self.parse_selection_set()?;
            if self.pos != self.tokens.len() {
                return Err(format!(
                    "unexpected trailing token {:?}",
                    self.tokens.get(self.pos)
                ));
            }
            Ok(OperationDoc {
                kind,
                name,
                variables,
                selections,
            })
        }
    }

    #[derive(Clone, Copy)]
    enum TypeKind {
        Scalar,
        Object(&'static [(&'static str, &'static str)]),
        Interface {
            fields: &'static [(&'static str, &'static str)],
            implementors: &'static [&'static str],
        },
        Union(&'static [&'static str]),
    }

    /// Authoritative subset of GitHub's public GraphQL schema for pull request reads.
    ///
    /// Nullability (`!`) and list wrappers (`[...]`) are preserved verbatim from GitHub's schema so
    /// GraphQL `FieldsInSetCanMerge` (`SameResponseShape`) conflicts—such as `User.name: String` vs
    /// `Team.name: String!` or `User.avatarUrl: URI!` vs `Team.avatarUrl: URI`—are caught at test time.
    fn github_schema() -> BTreeMap<&'static str, TypeKind> {
        let mut s = BTreeMap::new();
        for scalar in [
            "String",
            "Int",
            "Boolean",
            "ID",
            "URI",
            "DateTime",
            "GitObjectID",
            "PullRequestState",
            "MergeableState",
            "MergeStateStatus",
            "PullRequestReviewDecision",
            "PullRequestReviewState",
            "PullRequestMergeMethod",
            "StatusState",
            "CheckStatusState",
            "CheckConclusionState",
            "CheckRunState",
            "DiffSide",
            "ReactionContent",
            "RepositoryPermission",
            "FileViewedState",
        ] {
            s.insert(scalar, TypeKind::Scalar);
        }

        s.insert(
            "Query",
            TypeKind::Object(&[("repository", "Repository"), ("viewer", "User!")]),
        );
        s.insert(
            "Repository",
            TypeKind::Object(&[
                ("databaseId", "Int"),
                ("nameWithOwner", "String!"),
                ("pushedAt", "DateTime"),
                ("defaultBranchRef", "Ref"),
                ("mergeCommitAllowed", "Boolean!"),
                ("squashMergeAllowed", "Boolean!"),
                ("rebaseMergeAllowed", "Boolean!"),
                ("autoMergeAllowed", "Boolean!"),
                ("viewerPermission", "RepositoryPermission"),
                ("pullRequests", "PullRequestConnection!"),
                ("pullRequest", "PullRequest"),
            ]),
        );
        s.insert(
            "Ref",
            TypeKind::Object(&[("name", "String!"), ("target", "GitObject")]),
        );
        s.insert("GitObject", TypeKind::Object(&[("oid", "GitObjectID!")]));
        s.insert(
            "PageInfo",
            TypeKind::Object(&[("hasNextPage", "Boolean!"), ("endCursor", "String")]),
        );
        s.insert(
            "PullRequestConnection",
            TypeKind::Object(&[("pageInfo", "PageInfo!"), ("nodes", "[PullRequest]")]),
        );
        s.insert(
            "PullRequest",
            TypeKind::Object(&[
                ("id", "ID!"),
                ("number", "Int!"),
                ("title", "String!"),
                ("body", "String!"),
                ("url", "URI!"),
                ("state", "PullRequestState!"),
                ("isDraft", "Boolean!"),
                ("headRefName", "String!"),
                ("headRefOid", "GitObjectID!"),
                ("baseRefName", "String!"),
                ("baseRefOid", "GitObjectID!"),
                ("createdAt", "DateTime!"),
                ("updatedAt", "DateTime!"),
                ("closedAt", "DateTime"),
                ("mergedAt", "DateTime"),
                ("additions", "Int!"),
                ("deletions", "Int!"),
                ("changedFiles", "Int!"),
                ("mergeable", "MergeableState!"),
                ("mergeStateStatus", "MergeStateStatus!"),
                ("reviewDecision", "PullRequestReviewDecision"),
                ("isInMergeQueue", "Boolean!"),
                ("mergeQueueEntry", "MergeQueueEntry"),
                ("isCrossRepository", "Boolean!"),
                ("maintainerCanModify", "Boolean!"),
                ("headRepository", "Repository"),
                ("mergeCommit", "Commit"),
                ("mergedBy", "Actor"),
                ("autoMergeRequest", "AutoMergeRequest"),
                ("author", "Actor"),
                ("labels", "LabelConnection"),
                ("reviewRequests", "ReviewRequestConnection"),
                ("latestReviews", "PullRequestReviewConnection"),
                ("reviews", "PullRequestReviewConnection"),
                ("reviewThreads", "PullRequestReviewThreadConnection!"),
                ("comments", "IssueCommentConnection!"),
                ("commits", "PullRequestCommitConnection!"),
                ("reactionGroups", "[ReactionGroup!]"),
                ("files", "PullRequestChangedFileConnection"),
                ("viewerDidAuthor", "Boolean!"),
                ("viewerCanUpdate", "Boolean!"),
                ("viewerCanUpdateBranch", "Boolean!"),
            ]),
        );
        // Actor interface intentionally does NOT include `name`.
        s.insert(
            "Actor",
            TypeKind::Interface {
                fields: &[
                    ("login", "String!"),
                    ("avatarUrl", "URI!"),
                    ("resourcePath", "URI!"),
                    ("url", "URI!"),
                ],
                implementors: &[
                    "User",
                    "Bot",
                    "Organization",
                    "Mannequin",
                    "EnterpriseUserAccount",
                ],
            },
        );
        s.insert(
            "User",
            TypeKind::Object(&[
                ("id", "ID!"),
                ("login", "String!"),
                ("name", "String"),
                ("avatarUrl", "URI!"),
                ("resourcePath", "URI!"),
                ("url", "URI!"),
            ]),
        );
        s.insert(
            "Bot",
            TypeKind::Object(&[
                ("id", "ID!"),
                ("login", "String!"),
                ("avatarUrl", "URI!"),
                ("resourcePath", "URI!"),
                ("url", "URI!"),
            ]),
        );
        s.insert(
            "Organization",
            TypeKind::Object(&[
                ("id", "ID!"),
                ("login", "String!"),
                ("name", "String"),
                ("avatarUrl", "URI!"),
                ("resourcePath", "URI!"),
                ("url", "URI!"),
            ]),
        );
        s.insert(
            "Mannequin",
            TypeKind::Object(&[
                ("id", "ID!"),
                ("login", "String!"),
                ("avatarUrl", "URI!"),
                ("resourcePath", "URI!"),
                ("url", "URI!"),
            ]),
        );
        s.insert(
            "EnterpriseUserAccount",
            TypeKind::Object(&[
                ("id", "ID!"),
                ("login", "String!"),
                ("name", "String"),
                ("avatarUrl", "URI!"),
                ("resourcePath", "URI!"),
                ("url", "URI!"),
            ]),
        );
        // Team.name is String! (non-null) and Team.avatarUrl is URI (nullable) — opposite of User!
        s.insert(
            "Team",
            TypeKind::Object(&[
                ("slug", "String!"),
                ("combinedSlug", "String!"),
                ("name", "String!"),
                ("avatarUrl", "URI"),
            ]),
        );
        s.insert(
            "RequestedReviewer",
            TypeKind::Union(&["User", "Team", "Bot", "Mannequin"]),
        );
        s.insert(
            "ReviewRequestConnection",
            TypeKind::Object(&[("nodes", "[ReviewRequest]")]),
        );
        s.insert(
            "ReviewRequest",
            TypeKind::Object(&[("requestedReviewer", "RequestedReviewer")]),
        );
        s.insert("LabelConnection", TypeKind::Object(&[("nodes", "[Label]")]));
        s.insert(
            "Label",
            TypeKind::Object(&[
                ("name", "String!"),
                ("color", "String!"),
                ("description", "String"),
            ]),
        );
        s.insert(
            "AutoMergeRequest",
            TypeKind::Object(&[("mergeMethod", "PullRequestMergeMethod!")]),
        );
        s.insert("MergeQueueEntry", TypeKind::Object(&[("position", "Int!")]));
        s.insert(
            "PullRequestReviewConnection",
            TypeKind::Object(&[("pageInfo", "PageInfo!"), ("nodes", "[PullRequestReview]")]),
        );
        s.insert(
            "PullRequestReview",
            TypeKind::Object(&[
                ("id", "ID!"),
                ("state", "PullRequestReviewState!"),
                ("body", "String!"),
                ("submittedAt", "DateTime"),
                ("lastEditedAt", "DateTime"),
                ("url", "URI!"),
                ("isMinimized", "Boolean!"),
                ("author", "Actor"),
                ("reactionGroups", "[ReactionGroup!]"),
            ]),
        );
        s.insert(
            "IssueCommentConnection",
            TypeKind::Object(&[
                ("totalCount", "Int!"),
                ("pageInfo", "PageInfo!"),
                ("nodes", "[IssueComment]"),
            ]),
        );
        s.insert(
            "IssueComment",
            TypeKind::Object(&[
                ("id", "ID!"),
                ("body", "String!"),
                ("createdAt", "DateTime!"),
                ("lastEditedAt", "DateTime"),
                ("url", "URI!"),
                ("isMinimized", "Boolean!"),
                ("author", "Actor"),
                ("reactionGroups", "[ReactionGroup!]"),
            ]),
        );
        s.insert(
            "PullRequestReviewThreadConnection",
            TypeKind::Object(&[
                ("pageInfo", "PageInfo!"),
                ("nodes", "[PullRequestReviewThread]"),
            ]),
        );
        s.insert(
            "PullRequestReviewThread",
            TypeKind::Object(&[
                ("id", "ID!"),
                ("path", "String!"),
                ("line", "Int"),
                ("diffSide", "DiffSide!"),
                ("isResolved", "Boolean!"),
                ("isOutdated", "Boolean!"),
                ("comments", "PullRequestReviewCommentConnection!"),
            ]),
        );
        s.insert(
            "PullRequestReviewCommentConnection",
            TypeKind::Object(&[
                ("totalCount", "Int!"),
                ("pageInfo", "PageInfo!"),
                ("nodes", "[PullRequestReviewComment]"),
            ]),
        );
        s.insert(
            "PullRequestReviewComment",
            TypeKind::Object(&[
                ("id", "ID!"),
                ("body", "String!"),
                ("createdAt", "DateTime!"),
                ("lastEditedAt", "DateTime"),
                ("url", "URI!"),
                ("isMinimized", "Boolean!"),
                ("author", "Actor"),
                ("pullRequestReview", "PullRequestReview"),
                ("reactionGroups", "[ReactionGroup!]"),
            ]),
        );
        s.insert(
            "ReactionGroup",
            TypeKind::Object(&[
                ("content", "ReactionContent!"),
                ("viewerHasReacted", "Boolean!"),
                ("reactors", "ReactorConnection!"),
            ]),
        );
        s.insert(
            "ReactorConnection",
            TypeKind::Object(&[("totalCount", "Int!"), ("nodes", "[Reactor]")]),
        );
        s.insert(
            "Reactor",
            TypeKind::Union(&["User", "Bot", "Organization", "Mannequin"]),
        );
        s.insert(
            "PullRequestCommitConnection",
            TypeKind::Object(&[("nodes", "[PullRequestCommit]")]),
        );
        s.insert(
            "PullRequestCommit",
            TypeKind::Object(&[("commit", "Commit!")]),
        );
        s.insert(
            "Commit",
            TypeKind::Object(&[
                ("oid", "GitObjectID!"),
                ("messageHeadline", "String!"),
                ("committedDate", "DateTime!"),
                ("statusCheckRollup", "StatusCheckRollup"),
                ("authors", "GitActorConnection!"),
            ]),
        );
        s.insert(
            "GitActorConnection",
            TypeKind::Object(&[("nodes", "[GitActor]")]),
        );
        s.insert(
            "GitActor",
            TypeKind::Object(&[("name", "String"), ("avatarUrl", "URI!"), ("user", "User")]),
        );
        s.insert(
            "StatusCheckRollup",
            TypeKind::Object(&[
                ("state", "StatusState!"),
                ("contexts", "StatusCheckRollupContextConnection!"),
            ]),
        );
        s.insert(
            "StatusCheckRollupContextConnection",
            TypeKind::Object(&[
                ("pageInfo", "PageInfo!"),
                ("nodes", "[StatusCheckRollupContext]"),
                ("checkRunCountsByState", "[CheckRunStateCount!]"),
                ("statusContextCountsByState", "[StatusContextStateCount!]"),
            ]),
        );
        s.insert(
            "CheckRunStateCount",
            TypeKind::Object(&[("state", "CheckRunState!"), ("count", "Int!")]),
        );
        s.insert(
            "StatusContextStateCount",
            TypeKind::Object(&[("state", "StatusState!"), ("count", "Int!")]),
        );
        s.insert(
            "StatusCheckRollupContext",
            TypeKind::Union(&["CheckRun", "StatusContext"]),
        );
        s.insert(
            "CheckRun",
            TypeKind::Object(&[
                ("name", "String!"),
                ("status", "CheckStatusState!"),
                ("conclusion", "CheckConclusionState"),
                ("detailsUrl", "URI"),
                ("startedAt", "DateTime"),
                ("completedAt", "DateTime"),
                ("isRequired", "Boolean!"),
                ("checkSuite", "CheckSuite"),
            ]),
        );
        s.insert(
            "CheckSuite",
            TypeKind::Object(&[("workflowRun", "WorkflowRun")]),
        );
        s.insert(
            "WorkflowRun",
            TypeKind::Object(&[("workflow", "Workflow!")]),
        );
        s.insert("Workflow", TypeKind::Object(&[("name", "String!")]));
        s.insert(
            "StatusContext",
            TypeKind::Object(&[
                ("context", "String!"),
                ("state", "StatusState!"),
                ("description", "String"),
                ("targetUrl", "URI"),
                ("createdAt", "DateTime!"),
                ("isRequired", "Boolean!"),
            ]),
        );
        s.insert(
            "PullRequestChangedFileConnection",
            TypeKind::Object(&[("nodes", "[PullRequestChangedFile]")]),
        );
        s.insert(
            "PullRequestChangedFile",
            TypeKind::Object(&[
                ("path", "String!"),
                ("viewerViewedState", "FileViewedState!"),
            ]),
        );
        s
    }

    fn named_type(ty: &str) -> &str {
        ty.trim_matches(|c| matches!(c, '[' | ']' | '!'))
    }

    fn lookup_field(
        schema: &BTreeMap<&'static str, TypeKind>,
        parent_type: &str,
        field_name: &str,
    ) -> Result<&'static str, String> {
        if field_name == "__typename" {
            return Ok("String!");
        }
        let Some(kind) = schema.get(parent_type) else {
            return Err(format!("unknown GraphQL type `{parent_type}`"));
        };
        match kind {
            TypeKind::Object(fields) | TypeKind::Interface { fields, .. } => fields
                .iter()
                .find(|(name, _)| *name == field_name)
                .map(|(_, ty)| *ty)
                .ok_or_else(|| {
                    format!("field `{field_name}` does not exist on type `{parent_type}`")
                }),
            TypeKind::Union(_) => Err(format!(
                "cannot select field `{field_name}` directly on union type `{parent_type}`"
            )),
            TypeKind::Scalar => Err(format!(
                "cannot select field `{field_name}` on scalar type `{parent_type}`"
            )),
        }
    }

    fn validate_inline_target(
        schema: &BTreeMap<&'static str, TypeKind>,
        parent_type: &str,
        target_type: &str,
    ) -> Result<(), String> {
        if !schema.contains_key(target_type) {
            return Err(format!("unknown inline fragment type `{target_type}`"));
        }
        if parent_type == target_type {
            return Ok(());
        }
        match schema.get(parent_type) {
            Some(TypeKind::Union(members)) if members.contains(&target_type) => Ok(()),
            Some(TypeKind::Interface { implementors, .. })
                if implementors.contains(&target_type) =>
            {
                Ok(())
            }
            _ => Err(format!(
                "inline fragment `... on {target_type}` is not valid on `{parent_type}`"
            )),
        }
    }

    struct ObservedField<'a> {
        parent_type: String,
        field_name: &'a str,
        return_type: &'static str,
        args: &'a BTreeMap<String, String>,
    }

    fn validate_selection_set<'a>(
        schema: &BTreeMap<&'static str, TypeKind>,
        parent_type: &str,
        selections: &'a [SelectionNode],
        path: &str,
        observed_at_level: &mut BTreeMap<String, Vec<ObservedField<'a>>>,
    ) -> Result<(), String> {
        for node in selections {
            match node {
                SelectionNode::Field(field) => {
                    let return_type = lookup_field(schema, parent_type, &field.name)
                        .map_err(|e| format!("{path}: {e}"))?;
                    let response_key = field.alias.as_deref().unwrap_or(&field.name).to_owned();
                    let entries = observed_at_level.entry(response_key.clone()).or_default();
                    for prev in entries.iter() {
                        // GraphQL §5.3.2 SameResponseShape: response types (including nullability
                        // and list wrappers) must match across all merged selections.
                        if prev.return_type != return_type {
                            return Err(format!(
                                "{path}: FieldsInSetCanMerge conflict on response key `{response_key}`: `{}.{}` has type `{}` but `{}.{}` has type `{}`",
                                prev.parent_type,
                                prev.field_name,
                                prev.return_type,
                                parent_type,
                                field.name,
                                return_type
                            ));
                        }
                        if prev.parent_type == parent_type
                            && (prev.field_name != field.name || prev.args != &field.args)
                        {
                            return Err(format!(
                                "{path}: conflicting field definitions for `{response_key}` on `{parent_type}`"
                            ));
                        }
                    }
                    entries.push(ObservedField {
                        parent_type: parent_type.to_owned(),
                        field_name: &field.name,
                        return_type,
                        args: &field.args,
                    });

                    let base = named_type(return_type);
                    match schema.get(base) {
                        Some(TypeKind::Scalar) => {
                            if !field.selections.is_empty() {
                                return Err(format!(
                                    "{path}.{}: scalar `{base}` cannot have sub-selections",
                                    field.name
                                ));
                            }
                        }
                        Some(
                            TypeKind::Object(_) | TypeKind::Interface { .. } | TypeKind::Union(_),
                        ) => {
                            if field.selections.is_empty() {
                                return Err(format!(
                                    "{path}.{}: composite type `{base}` requires a selection set",
                                    field.name
                                ));
                            }
                            let mut child_observed = BTreeMap::new();
                            validate_selection_set(
                                schema,
                                base,
                                &field.selections,
                                &format!("{path}.{}", field.name),
                                &mut child_observed,
                            )?;
                        }
                        None => {
                            return Err(format!("{path}.{}: unknown type `{base}`", field.name));
                        }
                    }
                }
                SelectionNode::InlineFragment {
                    type_condition,
                    selections: frag_selections,
                } => {
                    validate_inline_target(schema, parent_type, type_condition)
                        .map_err(|e| format!("{path}: {e}"))?;
                    // Inline fragments merge into the enclosing response object, so they share
                    // `observed_at_level` for `FieldsInSetCanMerge` checking!
                    validate_selection_set(
                        schema,
                        type_condition,
                        frag_selections,
                        &format!("{path}...on {type_condition}"),
                        observed_at_level,
                    )?;
                }
            }
        }
        Ok(())
    }

    fn validate_document(expected_name: Option<&str>, document: &str) -> Result<(), String> {
        let tokens = tokenize(document)?;
        let mut parser = Parser {
            tokens: &tokens,
            pos: 0,
            used_vars: BTreeSet::new(),
        };
        let op = parser.parse_operation()?;
        if let Some(expected) = expected_name
            && op.name != expected
        {
            return Err(format!(
                "operation name `{}` does not match declared `{expected}`",
                op.name
            ));
        }
        for used in &parser.used_vars {
            if !op.variables.contains_key(used) {
                return Err(format!("variable `${used}` is used but never declared"));
            }
        }
        for declared in op.variables.keys() {
            if !parser.used_vars.contains(declared) {
                return Err(format!("variable `${declared}` is declared but never used"));
            }
        }
        let root_type = match op.kind.as_str() {
            "query" => "Query",
            other => return Err(format!("unsupported root operation kind `{other}`")),
        };
        let schema = github_schema();
        let mut root_observed = BTreeMap::new();
        validate_selection_set(
            &schema,
            root_type,
            &op.selections,
            &op.name,
            &mut root_observed,
        )
    }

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

    #[test]
    fn all_operations_validate_against_github_graphql_schema() {
        for op in installation::ALL.iter().chain(user::ALL.iter()) {
            if let Err(err) = validate_document(Some(op.name), op.query) {
                panic!(
                    "GraphQL op `{}` failed GitHub schema validation: {err}",
                    op.name
                );
            }
        }
    }

    #[test]
    fn schema_validator_rejects_actor_name_and_team_merge_conflicts() {
        let bad_actor_name = r#"query BadActor($owner: String!, $name: String!, $number: Int!) {
          repository(owner: $owner, name: $name) {
            pullRequest(number: $number) {
              author { __typename login name avatarUrl }
            }
          }
        }"#;
        let actor_err = validate_document(Some("BadActor"), bad_actor_name)
            .err()
            .unwrap_or_default();
        assert!(
            actor_err.contains("field `name` does not exist on type `Actor`"),
            "expected Actor.name rejection, got: {actor_err}"
        );

        let bad_team_name = r#"query BadTeamName($owner: String!, $name: String!, $number: Int!) {
          repository(owner: $owner, name: $name) {
            pullRequest(number: $number) {
              reviewRequests(first: 10) {
                nodes {
                  requestedReviewer {
                    __typename
                    ... on User { login name avatarUrl }
                    ... on Team { slug name }
                  }
                }
              }
            }
          }
        }"#;
        let name_err = validate_document(Some("BadTeamName"), bad_team_name)
            .err()
            .unwrap_or_default();
        assert!(
            name_err.contains("FieldsInSetCanMerge conflict on response key `name`"),
            "expected Team.name merge conflict, got: {name_err}"
        );

        let bad_team_avatar = r#"query BadTeamAvatar($owner: String!, $name: String!, $number: Int!) {
          repository(owner: $owner, name: $name) {
            pullRequest(number: $number) {
              reviewRequests(first: 10) {
                nodes {
                  requestedReviewer {
                    __typename
                    ... on User { login avatarUrl }
                    ... on Team { slug teamName: name avatarUrl }
                  }
                }
              }
            }
          }
        }"#;
        let avatar_err = validate_document(Some("BadTeamAvatar"), bad_team_avatar)
            .err()
            .unwrap_or_default();
        assert!(
            avatar_err.contains("FieldsInSetCanMerge conflict on response key `avatarUrl`"),
            "expected Team.avatarUrl merge conflict, got: {avatar_err}"
        );
    }
}
