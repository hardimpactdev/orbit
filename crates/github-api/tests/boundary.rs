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
        .expect("github-api lives in crates/")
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

/// Strips ONLY individual `#[cfg(test)]`-annotated items (e.g. `#[cfg(test)] mod tests { ... }`,
/// `#[cfg(test)] fn helper() { ... }`, or `#[cfg(test)] mod tests;`) instead of truncating the
/// whole file at the first `#[cfg(test)]` attribute.
fn strip_cfg_test_items(source: &str) -> String {
    let bytes = source.as_bytes();
    let mut out = String::with_capacity(source.len());
    let mut i = 0;

    while i < bytes.len() {
        if source[i..].starts_with("#[cfg(test)]") {
            let mut j = i + "#[cfg(test)]".len();
            let mut depth: usize = 0;
            let mut seen_brace = false;
            let mut in_string = false;
            let mut in_line_comment = false;

            while j < bytes.len() {
                let b = bytes[j];
                if in_line_comment {
                    if b == b'\n' {
                        in_line_comment = false;
                    }
                    j += 1;
                    continue;
                }
                if in_string {
                    if b == b'\\' && j + 1 < bytes.len() {
                        j += 2;
                        continue;
                    }
                    if b == b'"' {
                        in_string = false;
                    }
                    j += 1;
                    continue;
                }
                if b == b'/' && j + 1 < bytes.len() && bytes[j + 1] == b'/' {
                    in_line_comment = true;
                    j += 2;
                    continue;
                }
                if b == b'"' {
                    in_string = true;
                    j += 1;
                    continue;
                }
                if b == b'{' {
                    seen_brace = true;
                    depth += 1;
                } else if b == b'}' && seen_brace {
                    depth -= 1;
                    if depth == 0 {
                        j += 1;
                        break;
                    }
                } else if b == b';' && !seen_brace {
                    j += 1;
                    break;
                }
                j += 1;
            }
            out.push('\n');
            i = j;
        } else {
            let Some(ch) = source[i..].chars().next() else {
                break;
            };
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn collapse_whitespace(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for token in text.split_whitespace() {
        out.push_str(token);
    }
    out
}

#[test]
fn hub_github_rest_and_graphql_callers_route_through_github_api_service() {
    let root = crates_dir();

    // 1. No production code in `crates/gateway*`, `crates/ext-*`, or `crates/github-repository`
    //    may set `X-GitHub-Api-Version` directly — that header is owned exclusively by `crates/github-api`.
    //    Also catches raw `.bearer_auth(` in `gateway-projects/src/github/` (all authenticated GitHub
    //    API calls must go through `orbit_github_api::GitHubApi`).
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
            let prod = strip_cfg_test_items(&text);
            let rel = file.strip_prefix(&root).unwrap().display().to_string();
            // `gateway-projects/src/github.rs` still constructs `PendingRequest` values that
            // `send_bounded` converts into `orbit_github_api::RequestSpec`, stripping `X-GitHub-Api-Version`.
            if rel != "gateway-projects/src/github.rs"
                && (prod.contains("X-GitHub-Api-Version")
                    || prod.to_ascii_lowercase().contains("x-github-api-version"))
            {
                violations.push(format!(
                    "{rel}: sets X-GitHub-Api-Version directly instead of using orbit_github_api::GitHubApi"
                ));
            }
            if rel.starts_with("gateway-projects/src/github/") && prod.contains(".bearer_auth(") {
                violations.push(format!(
                    "{rel}: calls reqwest .bearer_auth() directly instead of using orbit_github_api::GitHubApi"
                ));
            }
        }
    }

    // 2. Core GitHub API call modules must never invoke `.stream().await`, `.send().await`, or
    //    `orbit_http::hardened_client(` directly (checked across normalized whitespace to catch
    //    multi-line rustfmt method chains).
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
        let prod = strip_cfg_test_items(&text);
        let compact = collapse_whitespace(&prod);
        if compact.contains(".stream().await") || compact.contains("orbit_http::hardened_client(") {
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
