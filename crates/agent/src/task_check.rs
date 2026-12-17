//! What `instance.check` shares between the Linux launcher (`executor/instance/check.rs`) and the macOS one
//! (`macos/vmpal/check.rs`): the checkout comparison both run before and after the Project command, the bytes that frame
//! the launcher's output, and how that output reads.
//!
//! A task instance's checkout must be at the delivery's commit, on its branch when the Gateway names one, with a clean
//! work tree, before the command runs and still after it. A checkout that differs is the task agent's to fix, so it is a
//! failed check (`exit_code: 1`) whose output says what differs. A launcher that could not get that far or finish (no
//! repository, Git unreadable before or after the command, an application folder that is missing or resolves outside
//! the workspace, an exec that never ran or was stopped) gives no verdict: the caller answers an error instead, so the
//! Gateway does not ask the task agent to repair the host.
//!
//! # Output framing
//!
//! - A refusal: [`REFUSED`], then what differs. Nothing of the Project's ran, so nothing can forge it.
//! - A run: [`VERIFIED`] and a fresh [`NONCE_LEN`]-digit hex nonce, then the command's output and any drift after it,
//!   then the footer `\n\x02<nonce>:ok:<status>\x03` or `\n\x02<nonce>:infra\x03` as the launcher's last write. The nonce lives
//!   only in an unexported launcher variable, so the command cannot print a footer that passes for the launcher's. A run
//!   without its footer was stopped before the launcher finished.

/// The launcher's first byte once the checkout matches: the nonce, then the Project command's output, follow.
pub const VERIFIED: u8 = 1;
/// The launcher's first byte when the checkout differs from the delivery: what differs follows, and nothing ran.
pub const REFUSED: u8 = 2;
/// The hex digits of the per-run nonce after [`VERIFIED`].
pub const NONCE_LEN: usize = 32;
/// The longest footer: `\n\x02`, the nonce, `:ok:255` and the closing `\x03`.
pub const FOOTER_MAX: usize = 2 + NONCE_LEN + 7 + 1;
/// The most output an answer carries, from the end.
pub const OUTPUT_BYTES: usize = 16 * 1024;

/// How many `git status --porcelain` lines a diagnostic lists.
pub const STATUS_PREVIEW_LINES: usize = 20;

/// The shell function `orbit_checkout_drift COMMIT BRANCH`, for a launcher that defines `orbit_git`
/// ([`orbit_git::HardenedGit::SHELL_PREAMBLE`]) and runs in the checkout. It prints one line for each way the checkout
/// differs from `COMMIT` and, when not empty, `BRANCH`, followed by a bounded preview of the changed files; it prints
/// nothing when the checkout matches. It returns 3, without printing, when Git cannot read the checkout: no repository,
/// a HEAD that names no commit, or a status that fails.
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
  head=$(orbit_git rev-parse --verify --quiet HEAD) || return 3
  if [[ "$head" != "$1" ]]; then
    printf 'expected HEAD %s, got %s\n' "$1" "$head"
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

/// The launcher lines before the command. `$1` is the commit, `$branch` the branch or empty and `$app` the application
/// folder. They resolve the workspace and the application folder physically and require the folder inside the
/// workspace, then compare the checkout: a differing one prints [`REFUSED`] and what differs, then exits 1. Only then
/// do they draw the nonce, print [`VERIFIED`] and the nonce, and enter the folder. Any failure before a verdict byte
/// (an unreadable workspace, a missing folder or one outside the workspace, Git that cannot read the checkout, no
/// random source) exits without a byte.
pub fn before_command() -> String {
    format!(
        r#"
workspace=$PWD
real_ws=$(cd -- "$workspace" && pwd -P)
real_app=$(cd -- "$app" && pwd -P)
case "$real_app" in
  "$real_ws" | "$real_ws"/*) ;;
  *) exit 1 ;;
esac
drift=$(orbit_checkout_drift "$1" "$branch")
if [[ -n "$drift" ]]; then
  printf '\002%s\n%s\n' '{BEFORE_HEADING}' "$drift"
  exit 1
fi
nonce=$(/usr/bin/od -An -N16 -tx1 /dev/urandom)
nonce=${{nonce//[!0-9a-f]/}}
if [[ ${{#nonce}} != {NONCE_LEN} ]]; then
  exit 1
fi
cd -- "$real_app"
printf '\001%s' "$nonce"
"#
    )
}

/// The launcher lines after the command, whose status is in `$code`. They compare the checkout again and print what
/// changed; a command that exited 0 but changed the checkout ends with status 1. They set `$outcome` to `ok:<status>`,
/// or to `infra` when the workspace or Git can no longer be read.
pub fn after_command() -> String {
    format!(
        r#"
if cd -- "$workspace" && drift=$(orbit_checkout_drift "$1" "$branch"); then
  if [[ -n "$drift" ]]; then
    if [[ "$code" == 0 ]]; then
      printf '\n%s\n%s\n' '{AFTER_PASS_HEADING}' "$drift"
      code=1
    else
      printf '\n%s\n%s\n' '{AFTER_FAIL_HEADING}' "$drift"
    fi
  fi
  outcome="ok:$code"
else
  outcome=infra
fi
"#
    )
}

/// The launcher's last write: the footer for `$outcome` ([`after_command`]).
pub const FOOTER: &str = r#"
printf '\n\002%s:%s\003' "$nonce" "$outcome"
"#;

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
    /// The checkout matched, the command ran and the launcher finished: the status it reported and the output without
    /// the frame, with any drift after the command at the end.
    Ran { exit_code: i64, output: &'a [u8] },
    /// The checkout differed from the delivery and nothing ran; what differs follows.
    Refused(&'a [u8]),
    /// The command ran, but the launcher could not read the checkout after it.
    Unreadable,
    /// The command started, but the launcher never wrote its footer: it was stopped (a timeout, a transport failure, a
    /// kill).
    Unfinished,
    /// The launcher stopped before any verdict.
    Unverified,
}

/// Reads the launcher's output by its first byte, which only the launcher writes, and a run by its footer.
pub fn verdict(stdout: &[u8]) -> Verdict<'_> {
    match stdout.split_first() {
        Some((&VERIFIED, rest)) => ran(rest),
        Some((&REFUSED, rest)) => Verdict::Refused(rest),
        _ => Verdict::Unverified,
    }
}

fn ran(rest: &[u8]) -> Verdict<'_> {
    let Some((nonce, body)) = rest.split_at_checked(NONCE_LEN) else {
        return Verdict::Unfinished;
    };
    if !nonce
        .iter()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
    {
        return Verdict::Unfinished;
    }
    let marker = [b"\n\x02", nonce, b":"].concat();
    let Some(at) = body
        .windows(marker.len())
        .rposition(|window| window == marker)
    else {
        return Verdict::Unfinished;
    };
    let (output, trailer) = (&body[..at], &body[at + marker.len()..]);
    // The footer ends the output exactly, closed by `\x03`: a cut-off footer (`ok:1` of `ok:124`) is no footer.
    let Some(trailer) = trailer.strip_suffix(b"\x03") else {
        return Verdict::Unfinished;
    };
    if trailer == b"infra" {
        return Verdict::Unreadable;
    }
    trailer
        .strip_prefix(b"ok:")
        .filter(|digits| (1..=3).contains(&digits.len()) && digits.iter().all(u8::is_ascii_digit))
        .and_then(|digits| std::str::from_utf8(digits).ok()?.parse::<u8>().ok())
        .map_or(Verdict::Unfinished, |status| Verdict::Ran {
            exit_code: i64::from(status),
            output,
        })
}

/// `bytes`' last [`OUTPUT_BYTES`] as text, still at most [`OUTPUT_BYTES`] once a character the cut split becomes
/// U+FFFD: the front gives way, to the next character boundary.
pub fn output_text(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(&bytes[bytes.len().saturating_sub(OUTPUT_BYTES)..]);
    let mut start = text.len().saturating_sub(OUTPUT_BYTES);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    text[start..].to_owned()
}

/// Whether the checkout's `$3` holds both the prior PR head (`$1`) and the pinned default-branch commit (`$2`), for a
/// script that defines `orbit_git` and runs in the checkout. It prints `merged` or `unmerged` and exits 0. A commit
/// the checkout does not hold (an ID of the other object format's length, or `cat-file -e` exiting 1 without a word,
/// which an all-zero ID does too) is not merged,
/// and neither is one `merge-base --is-ancestor` answers 1 for, both with empty output. Git exiting otherwise or writing
/// anything to standard error (no repository, an unavailable alternate object store, a deprecation warning) exits
/// non-zero instead, as Git or the host failing. Standard error goes to a private temporary file, as bash 3.2 cannot
/// capture both streams apart in variables.
///
/// It runs under the macOS guest's `/bin/bash` 3.2 too.
pub const MERGED_BODY: &str = r#"
errors=$(/usr/bin/mktemp "${TMPDIR:-/tmp}/orbit-merged.XXXXXX")
trap '/bin/rm -f -- "$errors"' EXIT
orbit_merge_git() {
  local rc=0
  out=$(orbit_git "$@" 2>"$errors") || rc=$?
  if [[ -s "$errors" ]]; then
    return 3
  fi
  return "$rc"
}
rc=0
orbit_merge_git rev-parse --show-object-format || rc=$?
if [[ "$rc" != 0 ]]; then
  exit 3
fi
case "$out" in
  sha1) digits=40 ;;
  sha256) digits=64 ;;
  *) exit 3 ;;
esac
for commit in "$1" "$2" "$3"; do
  if [[ "${#commit}" != "$digits" ]]; then
    echo unmerged
    exit 0
  fi
  rc=0
  orbit_merge_git cat-file -e "$commit" || rc=$?
  if [[ "$rc" == 1 && -z "$out" ]]; then
    echo unmerged
    exit 0
  fi
  if [[ "$rc" != 0 ]]; then
    exit 3
  fi
  rc=0
  orbit_merge_git cat-file -t "$commit" || rc=$?
  if [[ "$rc" != 0 ]]; then
    exit 3
  fi
  if [[ "$out" != commit ]]; then
    echo unmerged
    exit 0
  fi
done
for parent in "$1" "$2"; do
  rc=0
  orbit_merge_git merge-base --is-ancestor "$parent" "$3" || rc=$?
  if [[ "$rc" == 1 && -z "$out" ]]; then
    echo unmerged
    exit 0
  fi
  if [[ "$rc" != 0 ]]; then
    exit 3
  fi
done
echo merged
"#;

/// What [`MERGED_BODY`]'s run answers: `Some(merged)` for its exact word on a successful run, `None` otherwise.
pub fn merged_answer(success: bool, stdout: &[u8]) -> Option<bool> {
    match (success, stdout) {
        (true, b"merged\n") => Some(true),
        (true, b"unmerged\n") => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        InvalidBranch, NONCE_LEN, OUTPUT_BYTES, STATUS_PREVIEW_LINES, Verdict, branch_argument,
        merged_answer, output_text, verdict,
    };

    const NONCE: &str = "0123456789abcdef0123456789abcdef";

    fn framed(body: &str, footer: &str) -> Vec<u8> {
        format!("\x01{NONCE}{body}\n\x02{NONCE}:{footer}\x03").into_bytes()
    }

    fn unterminated(body: &str, footer: &str) -> Vec<u8> {
        format!("\x01{NONCE}{body}\n\x02{NONCE}:{footer}").into_bytes()
    }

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
    fn a_run_reads_its_status_from_the_footer_and_drops_the_frame() {
        assert_eq!(NONCE.len(), NONCE_LEN);
        assert_eq!(
            verdict(&framed("out", "ok:124")),
            Verdict::Ran {
                exit_code: 124,
                output: b"out"
            }
        );
        // The command's own trailing newline stays; the footer's leading one goes.
        assert_eq!(
            verdict(&framed("out\n", "ok:0")),
            Verdict::Ran {
                exit_code: 0,
                output: b"out\n"
            }
        );
        assert_eq!(verdict(&framed("out", "infra")), Verdict::Unreadable);
    }

    #[test]
    fn a_run_without_the_launchers_footer_is_unfinished() {
        let nonce_only = format!("\x01{NONCE}partial").into_bytes();
        assert_eq!(verdict(&nonce_only), Verdict::Unfinished);
        assert_eq!(verdict(b"\x01short"), Verdict::Unfinished);
        for footer in ["ok:", "ok:1000", "ok:-1", "ok:0 ", "fine"] {
            assert_eq!(
                verdict(&framed("out", footer)),
                Verdict::Unfinished,
                "{footer}"
            );
        }
        // A footer under another nonce is the command's own output, whatever it claims.
        let forged = format!("\x01{NONCE}\n\x02ffffffffffffffffffffffffffffffff:ok:0").into_bytes();
        assert_eq!(verdict(&forged), Verdict::Unfinished);
        let forged_then_real = framed("fail\n\x02ffffffffffffffffffffffffffffffff:ok:0", "ok:1");
        assert_eq!(
            verdict(&forged_then_real),
            Verdict::Ran {
                exit_code: 1,
                output: b"fail\n\x02ffffffffffffffffffffffffffffffff:ok:0"
            }
        );
    }

    #[test]
    fn the_footer_status_is_a_byte_and_the_footer_must_be_closed() {
        for (footer, status) in [("ok:0", 0), ("ok:124", 124), ("ok:255", 255)] {
            assert_eq!(
                verdict(&framed("out", footer)),
                Verdict::Ran {
                    exit_code: status,
                    output: b"out"
                },
                "{footer}"
            );
        }
        for footer in ["ok:256", "ok:999", "ok:+1", "ok:1a"] {
            assert_eq!(
                verdict(&framed("out", footer)),
                Verdict::Unfinished,
                "{footer}"
            );
        }
        // Cut off before the closing byte: `ok:1` of `ok:124`, or `infra`, is no footer.
        for footer in ["ok:1", "ok:124", "infra"] {
            assert_eq!(
                verdict(&unterminated("out", footer)),
                Verdict::Unfinished,
                "{footer}"
            );
        }
        // Anything after the closing byte means the footer was not the last write.
        let mut trailing = framed("out", "ok:0");
        trailing.push(b'x');
        assert_eq!(verdict(&trailing), Verdict::Unfinished);
    }

    #[test]
    fn output_text_stays_within_the_bound_after_a_split_character() {
        // The cut leaves the second byte of `é`, which becomes the three-byte U+FFFD.
        let mut bytes = vec![0xc3];
        bytes.push(0xa9);
        bytes.extend(std::iter::repeat_n(b'a', OUTPUT_BYTES - 1));
        let text = output_text(&bytes);
        assert!(text.len() <= OUTPUT_BYTES, "{}", text.len());
        assert_eq!(text, "a".repeat(OUTPUT_BYTES - 1));
        assert_eq!(output_text("é".as_bytes()), "é");
    }

    #[test]
    fn only_the_exact_merge_words_answer() {
        assert_eq!(merged_answer(true, b"merged\n"), Some(true));
        assert_eq!(merged_answer(true, b"unmerged\n"), Some(false));
        for (success, stdout) in [
            (false, &b"merged\n"[..]),
            (true, b"merged"),
            (true, b" merged\n"),
            (true, b"merged\nmerged\n"),
            (true, b""),
        ] {
            assert_eq!(merged_answer(success, stdout), None, "{stdout:?}");
        }
    }

    #[test]
    fn only_the_first_byte_decides_a_refusal() {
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
    fn the_shell_matches_the_documented_bounds() {
        let bound = STATUS_PREVIEW_LINES.to_string();
        assert!(super::CHECKOUT_DRIFT.contains(&format!("head -n {bound} ")));
        assert!(super::CHECKOUT_DRIFT.contains(&format!("-gt {bound} ]]")));
        assert!(super::CHECKOUT_DRIFT.contains(&format!("count - {bound}")));
        // od prints one hex pair per byte.
        assert!(super::before_command().contains(&format!("-N{} ", NONCE_LEN / 2)));
    }
}
