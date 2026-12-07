//! Runs host commands for the route, database and websocket actions: arguments never hold a
//! secret; secrets go on stdin.

use std::io::Write;
use std::process::{Command, Stdio};

/// Runs `argv` with `stdin` and returns its stdout. A failure carries the command's name and
/// the `ERROR`/`FATAL` lines of its stderr (or its last stderr line), never its input.
pub fn run(argv: &[&str], stdin: &[u8], env: &[(&str, &str)]) -> Result<String, String> {
    let (program, args) = argv.split_first().ok_or("empty command")?;
    let mut child = Command::new(program)
        .args(args)
        .envs(env.iter().copied())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("{program}: {e}"))?;
    if let Some(mut input) = child.stdin.take() {
        // A command that exits early closes its stdin; its status tells what went wrong.
        let _ = input.write_all(stdin);
    }
    let out = child
        .wait_with_output()
        .map_err(|e| format!("{program}: {e}"))?;
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
    }
    Err(format!(
        "{program} failed: {}",
        error_lines(&String::from_utf8_lossy(&out.stderr))
    ))
}

/// The lines of `stderr` worth reporting: PostgreSQL's `ERROR:` and `FATAL:` lines, or else the
/// last non-empty line, redacted with [`orbit_redact::redact_credentials`] before cutting.
pub fn error_lines(stderr: &str) -> String {
    let redacted = orbit_redact::redact_credentials(stderr);
    let marked: Vec<&str> = redacted
        .lines()
        .filter_map(|l| {
            l.find("ERROR:")
                .or_else(|| l.find("FATAL:"))
                .map(|i| l[i..].trim())
        })
        .collect();
    if !marked.is_empty() {
        return marked.join("; ");
    }
    redacted
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("no output")
        .trim()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_keep_only_marked_lines() {
        let stderr = "psql:<stdin>:3: ERROR:  role \"x\" exists\nLINE 1: CREATE ROLE x PASSWORD 'SCRAM...'\n";
        assert_eq!(error_lines(stderr), "ERROR:  role \"x\" exists");
        assert_eq!(error_lines("a\nb\n\n"), "b");
        assert_eq!(error_lines(""), "no output");
        assert_eq!(
            error_lines(
                "MIIEvQIBADANBgkqhkiG9w0BAQEFAASC\n-----END PRIVATE KEY-----\n\x1b[31mghp_0123456789abcdefghijABCDEFGHIJ\x1b[0m denied"
            ),
            "[REDACTED] denied"
        );
    }

    #[test]
    fn run_passes_stdin_and_reports_failures() {
        assert_eq!(run(&["cat"], b"hi", &[]).unwrap(), "hi");
        assert_eq!(
            run(&["sh", "-c", "echo $X"], b"", &[("X", "1")]).unwrap(),
            "1\n"
        );
        let err = run(&["sh", "-c", "echo oops >&2; exit 3"], b"", &[]).unwrap_err();
        assert_eq!(err, "sh failed: oops");
    }
}
