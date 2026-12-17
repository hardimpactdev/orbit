//! What `instance.check` shares between the Linux launcher (`executor/instance/check.rs`) and the macOS one
//! (`macos/vmpal/check.rs`): the checkout comparison both run before and after the Project command, the bytes that open
//! the launcher's output, and how that output reads.
//!
//! A task instance's checkout must be at the delivery's commit, on its branch when the Gateway names one, with a clean
//! work tree, before the command runs and still after it. A checkout that differs is the task agent's to fix, so it is a
//! failed check (`exit_code: 1`) whose output says what differs. A launcher that could not get that far (no repository,
//! Git unreadable, an inaccessible application folder, an exec that never ran) gives no verdict: the caller answers an
//! error instead, so the Gateway does not ask the task agent to repair the host.

/// The launcher's first byte once the checkout matches: the Project command's output follows.
pub const VERIFIED: u8 = 1;
/// The launcher's first byte when the checkout differs from the delivery: what differs follows, and nothing ran.
pub const REFUSED: u8 = 2;

/// How many `git status --porcelain` lines a diagnostic lists.
pub const STATUS_PREVIEW_LINES: usize = 20;

/// The shell function `orbit_checkout_drift COMMIT BRANCH`, for a launcher that defines `orbit_git`
/// ([`orbit_git::HardenedGit::SHELL_PREAMBLE`]) and runs in the checkout. It prints one line for each way the checkout
/// differs from `COMMIT` and, when not empty, `BRANCH`, followed by a bounded preview of the changed files; it prints
/// nothing when the checkout matches. It returns 3, without printing, when Git cannot read the checkout.
///
/// It runs under the macOS guest's `/bin/bash` 3.2 too: no `mapfile`, no associative arrays, no pipelines.
pub const CHECKOUT_DRIFT: &str = r#"
orbit_checkout_drift() {
  local head ref status count
  orbit_git rev-parse --git-dir >/dev/null 2>&1 || return 3
  if [[ -n "$2" ]]; then
    if ref=$(orbit_git symbolic-ref --quiet HEAD 2>/dev/null); then
      if [[ "$ref" != "refs/heads/$2" ]]; then
        printf "expected branch '%s', got '%s'\n" "$2" "${ref#refs/heads/}"
      fi
    elif [[ $? == 1 ]]; then
      printf "expected branch '%s', but HEAD is detached\n" "$2"
    else
      return 3
    fi
  fi
  head=$(orbit_git rev-parse --verify --quiet HEAD) || head=
  if [[ "$head" != "$1" ]]; then
    printf 'expected HEAD %s, got %s\n' "$1" "${head:-no commit}"
  fi
  status=$(orbit_git -c core.excludesFile=/dev/null status --porcelain --untracked-files=normal --ignore-submodules=none) || return 3
  if [[ -n "$status" ]]; then
    count=$(/usr/bin/wc -l <<<"$status")
    count=$((count))
    printf 'the work tree has %d uncommitted or untracked paths (git status --porcelain):\n' "$count"
    /usr/bin/head -n 20 <<<"$status"
    if [[ "$count" -gt 20 ]]; then
      printf '... and %d more\n' "$((count - 20))"
    fi
  fi
  return 0
}
"#;

/// The heading of a refusal before the command ran.
pub const BEFORE_HEADING: &str =
    "The task checkout does not match the delivery, so the check command did not run:";
/// The heading when a passing command left the checkout changed, which fails the check.
pub const AFTER_PASS_HEADING: &str =
    "The check command exited 0 but left the task checkout changed, so the check fails:";
/// The heading when a failing command also left the checkout changed.
pub const AFTER_FAIL_HEADING: &str = "The check command also left the task checkout changed:";

/// The launcher lines that compare the checkout before the command: `$1` is the commit and `$branch` the branch or
/// empty. A differing checkout prints [`REFUSED`] and what differs, then exits 1; Git that cannot read it exits without
/// a byte.
pub fn before_command() -> String {
    format!(
        r#"
workspace=$PWD
drift=$(orbit_checkout_drift "$1" "$branch")
if [[ -n "$drift" ]]; then
  printf '\002%s\n%s\n' '{BEFORE_HEADING}' "$drift"
  exit 1
fi
"#
    )
}

/// The launcher lines that compare the checkout after the command, whose status is in `$code`. They append what changed
/// to the output; a command that exited 0 but changed the checkout ends with status 1.
pub fn after_command() -> String {
    format!(
        r#"
cd -- "$workspace"
drift=$(orbit_checkout_drift "$1" "$branch") || drift='Git could not read the checkout after the check command.'
if [[ -n "$drift" ]]; then
  if [[ "$code" == 0 ]]; then
    printf '\n%s\n%s\n' '{AFTER_PASS_HEADING}' "$drift"
    code=1
  else
    printf '\n%s\n%s\n' '{AFTER_FAIL_HEADING}' "$drift"
  fi
fi
"#
    )
}

/// The order's branch for the launcher: empty when the order names none.
///
/// # Errors
/// When the order names a branch that is not a valid Git branch name ([`orbit_proto::is_valid_branch`]).
pub fn branch_argument(branch: Option<&str>) -> Result<&str, InvalidBranch> {
    match branch {
        None => Ok(""),
        Some(b) if orbit_proto::is_valid_branch(b) => Ok(b),
        Some(_) => Err(InvalidBranch),
    }
}

/// The order names a branch Git would refuse.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidBranch;

/// What the launcher's output says.
#[derive(Debug, PartialEq, Eq)]
pub enum Verdict<'a> {
    /// The checkout matched and the command ran; its output follows, with any post-command drift at the end.
    Ran(&'a [u8]),
    /// The checkout differed from the delivery and nothing ran; what differs follows.
    Refused(&'a [u8]),
    /// The launcher stopped before any verdict.
    Unverified,
}

/// Reads the launcher's output by its first byte, which only the launcher writes.
pub fn verdict(stdout: &[u8]) -> Verdict<'_> {
    match stdout.split_first() {
        Some((&VERIFIED, rest)) => Verdict::Ran(rest),
        Some((&REFUSED, rest)) => Verdict::Refused(rest),
        _ => Verdict::Unverified,
    }
}

#[cfg(test)]
mod tests {
    use super::{InvalidBranch, STATUS_PREVIEW_LINES, Verdict, branch_argument, verdict};

    #[test]
    fn a_branch_is_optional_and_must_be_a_git_branch_name() {
        assert_eq!(branch_argument(None), Ok(""));
        assert_eq!(branch_argument(Some("task/7-fix")), Ok("task/7-fix"));
        for bad in [
            "", "../foo", "-bad", "a\nb", "a b", "HEAD", "a..b", "x.lock", "a~1", "a:b", "/a",
        ] {
            assert_eq!(branch_argument(Some(bad)), Err(InvalidBranch), "{bad:?}");
        }
    }

    #[test]
    fn only_the_first_byte_decides_the_verdict() {
        assert_eq!(verdict(b"\x01out\x02"), Verdict::Ran(b"out\x02"));
        assert_eq!(verdict(b"\x02drift"), Verdict::Refused(b"drift"));
        assert_eq!(verdict(b""), Verdict::Unverified);
        assert_eq!(verdict(b"out"), Verdict::Unverified);
    }

    #[test]
    fn the_headings_fit_in_single_quotes() {
        for heading in [
            super::BEFORE_HEADING,
            super::AFTER_PASS_HEADING,
            super::AFTER_FAIL_HEADING,
        ] {
            assert!(!heading.contains(['\'', '\\']), "{heading}");
        }
    }

    #[test]
    fn the_shell_preview_matches_the_documented_bound() {
        let bound = STATUS_PREVIEW_LINES.to_string();
        assert!(super::CHECKOUT_DRIFT.contains(&format!("head -n {bound} ")));
        assert!(super::CHECKOUT_DRIFT.contains(&format!("-gt {bound} ]]")));
        assert!(super::CHECKOUT_DRIFT.contains(&format!("count - {bound}")));
    }
}
