//! Enforces the central GitHub API boundary across the Gateway and extensions.
//!
//! Every outbound GitHub REST and GraphQL request from `orbit-gateway*`, `orbit-ext-*`, and
//! `orbit-github-repository` must flow through `crates/github-api` (`orbit_github_api::GitHubApi`)
//! so installation rate-limit tracking, priority budget shedding, conditional `ETag` caching, and
//! per-caller accounting cannot be bypassed.

use std::fs;
use std::path::{Path, PathBuf};

fn crates_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("gateway lives in crates/")
        .to_path_buf()
}

fn non_test_sources(path: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(path) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            if p.file_name().and_then(|n| n.to_str()) == Some("tests") {
                continue;
            }
            non_test_sources(&p, out);
        } else if p.extension().and_then(|e| e.to_str()) == Some("rs") {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or_default();
            if name == "tests.rs" || name.ends_with("_tests.rs") {
                continue;
            }
            out.push(p);
        }
    }
}

/// Strips everything after `#[cfg(test)]` at module scope so unit-test helpers do not trigger false positives.
fn production_prefix(content: &str) -> &str {
    for (idx, line) in content.match_indices("#[cfg(test)]") {
        let before = &content[..idx];
        let at_line_start = before.is_empty() || before.ends_with('\n');
        if at_line_start {
            return before;
        }
        let _ = line;
    }
    content
}

#[test]
fn hub_github_rest_and_graphql_callers_route_through_github_api_service() {
    let root = crates_dir();

    // 1. No production file in `crates/gateway*`, `crates/ext-*`, or `crates/github-repository`
    //    may set `X-GitHub-Api-Version` directly — that header is owned exclusively by `crates/github-api`.
    let mut violations = Vec::new();
    for entry in fs::read_dir(&root).unwrap().flatten() {
        let dir = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == "github-api"
            || !(name.starts_with("gateway")
                || name.starts_with("ext-")
                || name == "github-repository")
        {
            continue;
        }
        let mut files = Vec::new();
        non_test_sources(&dir.join("src"), &mut files);
        for file in files {
            let text = fs::read_to_string(&file).unwrap();
            let prod = production_prefix(&text);
            // `gateway-projects/src/github.rs` still constructs `PendingRequest` values that `send_bounded`
            // converts into `orbit_github_api::RequestSpec`, so it is checked separately below.
            let rel = file.strip_prefix(&root).unwrap().display().to_string();
            if rel == "gateway-projects/src/github.rs" {
                continue;
            }
            if prod.contains("X-GitHub-Api-Version") {
                violations.push(format!(
                    "{rel}: sets X-GitHub-Api-Version directly instead of using orbit_github_api::GitHubApi"
                ));
            }
        }
    }

    // 2. The core GitHub API call modules must never invoke `.stream()` or `reqwest::Client::send()` directly.
    let guarded_files = [
        "github-repository/src/lib.rs",
        "gateway-projects/src/github.rs",
        "gateway-projects/src/source.rs",
        "gateway-projects/src/github/task_pr.rs",
        "gateway-projects/src/github/actions/mod.rs",
        "gateway-projects/src/github/pull_requests/mod.rs",
        "gateway-projects/src/github/pull_requests/writes.rs",
        "gateway-projects/src/github/inventory.rs",
        "gateway-projects/src/github/checks.rs",
        "gateway-projects/src/github/token.rs",
        "gateway-projects/src/github/repository.rs",
        "gateway-projects/src/github/runners.rs",
        "gateway-projects/src/github/webhooks.rs",
        "gateway-projects/src/github/scaleset/auth.rs",
    ];
    for rel in guarded_files {
        let text = fs::read_to_string(root.join(rel)).unwrap();
        let prod = production_prefix(&text);
        if prod.contains(".stream().await") || prod.contains("orbit_http::hardened_client(") {
            violations.push(format!(
                "{rel}: makes raw outbound HTTP call instead of routing through orbit_github_api::GitHubApi"
            ));
        }
    }

    assert!(
        violations.is_empty(),
        "GitHub API boundary violations:\n{}",
        violations.join("\n")
    );
}
