use orbit_gateway_core::state::{GitHubWebhookEvent as Event, GitHubWebhookSignal};
use serde_json::Value;

use crate::github::{Repository, checks::valid_sha};

pub(super) fn parse(event: &str, body: &[u8]) -> Option<GitHubWebhookSignal> {
    if !matches!(
        event,
        "push" | "check_suite" | "check_run" | "status" | "release"
    ) {
        return None;
    }
    let body: Value = serde_json::from_slice(body).ok()?;
    let repo = Repository::parse(body["repository"]["full_name"].as_str()?).ok()?;
    let string = |v: &Value| v.as_str().filter(|s| !s.is_empty()).map(str::to_owned);
    let sha = |v: &Value| string(v).filter(|s| valid_sha(s) && s.bytes().any(|b| b != b'0'));
    let action = body["action"].as_str();
    let event = match event {
        "push" if body["deleted"] != true => Event::Push {
            branch: body["ref"]
                .as_str()?
                .strip_prefix("refs/heads/")
                .filter(|branch| !branch.is_empty())?
                .to_owned(),
            sha: sha(&body["after"])?,
        },
        "check_suite" if action == Some("completed") => {
            let suite = &body["check_suite"];
            Event::CheckSuite {
                branch: string(&suite["head_branch"]),
                sha: sha(&suite["head_sha"])?,
                conclusion: string(&suite["conclusion"])?,
            }
        }
        "check_run" if action == Some("completed") => {
            let run = &body["check_run"];
            Event::CheckRun {
                name: string(&run["name"])?,
                branch: string(&run["check_suite"]["head_branch"]),
                sha: sha(&run["head_sha"])?,
                conclusion: string(&run["conclusion"])?,
            }
        }
        "status" => Event::Status {
            sha: sha(&body["sha"])?,
            state: string(&body["state"])?,
            context: string(&body["context"])?,
            branches: body["branches"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|branch| string(&branch["name"]))
                .collect(),
        },
        "release" if matches!(action, Some("published" | "released" | "edited")) => {
            Event::Release {
                tag: string(&body["release"]["tag_name"])?,
            }
        }
        _ => return None,
    };
    Some(GitHubWebhookSignal {
        repository: format!(
            "{}/{}",
            repo.owner.to_ascii_lowercase(),
            repo.name.to_ascii_lowercase()
        ),
        event,
    })
}
