//! Contract shapes of GitHub's generated reads; delegates pure normalization to `orbit-github-pr`.

pub use orbit_github_pr::normalize::{
    actor, array, breakdown, checks, cursor, labels, mergeability, nodes, rollup, stack, state,
    summary, text, trimmed,
};
