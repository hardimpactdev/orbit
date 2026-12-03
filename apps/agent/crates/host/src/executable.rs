//! Fixed version and self-update help inspection under a non-root account.
use serde::{Deserialize, Serialize};

use crate::{absolute, invalid, parse, Failure, System, NAME};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    path: String,
    user: String,
    banner: String,
}

/// Sanitized evidence from the two fixed probes.
#[derive(Debug, Serialize)]
pub struct Inspection {
    version: Option<String>,
    exact: bool,
    self_update: bool,
}

/// Run only the two fixed probes. Raw executable output never reaches the receipt.
///
/// # Errors
///
/// Refuses invalid paths, banner labels and privileged or unknown accounts.
pub fn executable_inspect(
    system: &impl System,
    input: &serde_json::Value,
) -> Result<Inspection, Failure> {
    let Input { path, user, banner } = parse(input)?;
    if !absolute(&path)
        || user == "root"
        || !NAME.is_match(&user)
        || banner.is_empty()
        || banner.len() > 32
        || !banner.bytes().all(|byte| byte.is_ascii_alphanumeric())
        || !system.user(&user).is_ok_and(|uid| uid != 0)
    {
        return Err(invalid("executable inspection"));
    }
    let probe = |args: &[&str]| {
        let argv = [
            "/usr/sbin/runuser",
            "-u",
            &user,
            "--",
            "/usr/bin/setpriv",
            "--no-new-privs",
            "--",
            &path,
        ]
        .into_iter()
        .chain(args.iter().copied())
        .map(str::to_owned)
        .collect::<Vec<_>>();
        system
            .exec_bounded(1, &argv, 16 * 1024)
            .ok()
            .filter(|exit| exit.code == Some(0))
    };
    let version = probe(&["--version"]).and_then(|exit| String::from_utf8(exit.stdout).ok());
    let (version, exact) = version
        .as_deref()
        .map_or((None, false), |output| version_token(output, &banner));
    Ok(Inspection {
        version,
        exact,
        self_update: probe(&["self-update", "--help"]).is_some(),
    })
}

fn version_token(output: &str, banner: &str) -> (Option<String>, bool) {
    let output = output.trim();
    let line = output.split('\n').next().unwrap_or_default();
    let version = line
        .strip_prefix(banner)
        .and_then(|rest| rest.strip_prefix(' '))
        .filter(|value| {
            !value.is_empty()
                && value.len() <= 40
                && value
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f' | b'.'))
        });
    (
        version.map(str::to_owned),
        version.is_some() && line == output,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_bounded_token_reaches_the_receipt() {
        assert_eq!(
            version_token(" Tool 0.9.0\n", "Tool"),
            (Some("0.9.0".into()), true)
        );
        assert_eq!(
            version_token("Tool 0.9.0\nsecret", "Tool"),
            (Some("0.9.0".into()), false)
        );
        assert_eq!(version_token("Tool secret", "Tool"), (None, false));
    }
}
