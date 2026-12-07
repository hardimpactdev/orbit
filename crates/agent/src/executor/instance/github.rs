//! The GitHub App token in a development Instance, so its workspace clones, pushes branches and opens pull requests as
//! Orbit's do. The Gateway mints the token and sends it at create and then about every 40 minutes
//! (`instance.github_token`), as Orbit's `orbit-github-token` timer refreshes its container's token.
//!
//! In the container:
//!
//! - `/var/lib/<prefix>/github/token`: the token, readable only by `agent`. It is never a command argument.
//! - `/usr/local/libexec/<prefix>-git-credential`: Git's credential helper for `https://github.com`, set in the system Git
//!   configuration. It answers `x-access-token` and the token, as GitHub takes App tokens.
//! - `/etc/profile.d/90-<prefix>-github.sh`: `GH_TOKEN` from the token file for `agent`'s shells, which `gh` reads.

use serde::Deserialize;
use serde_json::{Value, json};

use super::{AGENT_UID, container_name, exec, incus, parse, project, push_file};
use crate::executor::Context;
use crate::executor::roles::Settings;

/// The token file in the container.
pub(super) fn token_path(s: &Settings) -> String {
    format!("/var/lib/{}/github/token", s.prefix)
}

/// The credential helper in the container.
fn helper_path(s: &Settings) -> String {
    format!("/usr/local/libexec/{}-git-credential", s.prefix)
}

/// Git's credential helper: on `get`, the token as GitHub's App user. Other operations (`store`, `erase`) do nothing,
/// so Git never writes the token anywhere.
fn helper(s: &Settings) -> String {
    format!(
        "#!/bin/sh\n# Managed by Orbit. The GitHub App token for https://github.com.\n\
         [ \"$1\" = get ] || exit 0\n\
         t={token}\n\
         [ -r \"$t\" ] || exit 0\n\
         printf 'username=x-access-token\\npassword=%s\\n' \"$(cat \"$t\")\"\n",
        token = token_path(s)
    )
}

/// `GH_TOKEN` for `agent`'s shells, read from the token file when the shell starts.
fn profile(s: &Settings) -> String {
    format!(
        "# Managed by Orbit. The GitHub App token for gh.\n\
         if [ -r {token} ]; then GH_TOKEN=\"$(cat {token})\"; export GH_TOKEN; fi\n",
        token = token_path(s)
    )
}

/// A GitHub token: letters, digits, `_`, `-` and `.` only, so it is safe in a credential line, a file and a quoted shell
/// word. An installation token is `ghs_` and a signed body of about 400 characters with `-` and `.` in it.
pub(super) fn valid_token(t: &str) -> bool {
    (1..=1024).contains(&t.len())
        && t.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

/// Writes the token, the credential helper and the shell profile into the running container `name`.
pub(super) fn install(s: &Settings, project: &str, name: &str, token: &str) -> Result<(), String> {
    if !valid_token(token) {
        return Err("params.github_token is not a GitHub token".into());
    }
    push_file(
        project,
        name,
        &token_path(s),
        AGENT_UID,
        AGENT_UID,
        "0600",
        format!("{token}\n").as_bytes(),
    )?;
    push_file(
        project,
        name,
        &helper_path(s),
        0,
        0,
        "0755",
        helper(s).as_bytes(),
    )?;
    push_file(
        project,
        name,
        &format!("/etc/profile.d/90-{}-github.sh", s.prefix),
        0,
        0,
        "0644",
        profile(s).as_bytes(),
    )?;
    let helper = helper_path(s);
    exec(
        project,
        name,
        60,
        &[
            "git",
            "config",
            "--system",
            "--replace-all",
            "credential.https://github.com.helper",
            &helper,
        ],
    )?;
    Ok(())
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TokenParams {
    instance_id: u64,
    github_token: String,
}

/// `instance.github_token`: a new token in a running development Instance. A container that is not running (asleep,
/// stopped) is refused; the Gateway sends again at a later look.
pub fn github_token(ctx: &Context, params: &Value) -> Result<Value, String> {
    let p: TokenParams = parse(params)?;
    let project = project(&ctx.roles);
    let name = container_name(p.instance_id);
    let status = incus::instance(&project, &name)?
        .ok_or_else(|| format!("instance.not_found: container {name} not found"))?
        .status;
    if status != "Running" {
        return Err(format!(
            "instance.not_running: container {name} is {status}"
        ));
    }
    install(&ctx.roles, &project, &name, &p.github_token)?;
    Ok(json!({"installed": true}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> Settings {
        crate::executor::roles::tests::settings("orbit-omega")
    }

    #[test]
    fn only_github_token_characters_pass() {
        assert!(valid_token("ghs_16C7e42F292c6912E7710c838347Ae178B4a"));
        // The shape GitHub mints installation tokens in: 390 characters with `-` and `.`.
        let current = format!(
            "ghs_{}.{}-{}",
            "a1B2".repeat(48),
            "c3D4".repeat(40),
            "e5_F".repeat(8)
        );
        assert_eq!(current.len(), 390);
        assert!(valid_token(&current));
        for bad in [
            "",
            "a b",
            "x\ny",
            "t'oken",
            "$(id)",
            "a:b",
            "a@b",
            "a/b",
            "a%b",
            &"a".repeat(1025),
        ] {
            assert!(!valid_token(bad), "{bad:?}");
        }
    }

    /// The helper runs as Git runs it: `get` answers the token from the file, any other operation answers nothing.
    #[test]
    fn the_helper_answers_get_from_the_token_file_and_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let token = dir.path().join("token");
        std::fs::write(&token, "ghs_abc\n").unwrap();
        let script = helper(&settings()).replace(&token_path(&settings()), token.to_str().unwrap());
        let run = |op: &str| {
            let out = std::process::Command::new("sh")
                .args(["-c", &script, "helper", op])
                .output()
                .unwrap();
            String::from_utf8(out.stdout).unwrap()
        };
        assert_eq!(run("get"), "username=x-access-token\npassword=ghs_abc\n");
        assert_eq!(run("store"), "");
        assert_eq!(run("erase"), "");
        std::fs::remove_file(&token).unwrap();
        assert_eq!(run("get"), "");
    }

    #[test]
    fn the_files_live_under_the_prefix() {
        let s = settings();
        assert_eq!(token_path(&s), "/var/lib/orbit-omega/github/token");
        assert_eq!(
            helper_path(&s),
            "/usr/local/libexec/orbit-omega-git-credential"
        );
        assert!(profile(&s).contains("GH_TOKEN=\"$(cat /var/lib/orbit-omega/github/token)\""));
    }
}
