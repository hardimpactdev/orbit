//! Bounded `incus`, `git` and helper commands on the node. Errors name the program and its verb with the tail of its
//! standard error; other arguments, which may carry a step's command, stay out of them.

use std::io::Write as _;
use std::process::{Command, Stdio};

use serde_json::Value;

/// Runs `argv` under `timeout <secs>`, with `stdin` as its input, and returns its standard output.
pub fn run(secs: u64, argv: &[&str], stdin: Option<&[u8]>) -> Result<String, String> {
    run_bytes(secs, argv, stdin).map(|out| String::from_utf8_lossy(&out).into_owned())
}

/// [`run`], with the standard output's bytes as they came.
pub fn run_bytes(secs: u64, argv: &[&str], stdin: Option<&[u8]>) -> Result<Vec<u8>, String> {
    let label = match argv {
        [program, verb, ..] if !verb.starts_with('-') => format!("{program} {verb}"),
        [program, ..] => (*program).to_owned(),
        [] => return Err("no command".into()),
    };
    let mut child = Command::new("timeout")
        .arg("--kill-after=10")
        .arg(secs.to_string())
        .args(argv)
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("{label}: {e}"))?;
    // A failed write still waits for the child, so no process is left behind; its exit then reports the failure.
    let written = match (stdin, child.stdin.take()) {
        (Some(bytes), Some(mut pipe)) => pipe.write_all(bytes).map_err(|e| e.to_string()),
        _ => Ok(()),
    };
    let out = child
        .wait_with_output()
        .map_err(|e| format!("{label}: {e}"))?;
    if out.status.success() {
        written.map_err(|e| format!("{label}: write input: {e}"))?;
        return Ok(out.stdout);
    }
    if out.status.code() == Some(124) {
        return Err(format!("{label} did not finish within {secs}s"));
    }
    Err(format!(
        "{label} exited with {}: {}",
        out.status,
        tail(&String::from_utf8_lossy(&out.stderr), 5)
    ))
}

/// The last `lines` non-empty lines of `text`, joined with ` | `, at most 1,000 characters.
pub fn tail(text: &str, lines: usize) -> String {
    let mut last: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .rev()
        .take(lines)
        .collect();
    last.reverse();
    let joined = last.join(" | ");
    match joined.char_indices().nth(1000) {
        Some((i, _)) => format!("{}…", &joined[..i]),
        None => joined,
    }
}

/// `incus query <path>` as JSON, or `None` when Incus answers that it does not exist.
pub fn query(path: &str) -> Result<Option<Value>, String> {
    match run(30, &["incus", "query", "--", path], None) {
        Ok(text) => serde_json::from_str(&text)
            .map(Some)
            .map_err(|e| format!("incus query: invalid answer: {e}")),
        Err(e) if e.contains("not found") || e.contains("Not Found") => Ok(None),
        Err(e) => Err(e),
    }
}

/// The URL path of an instance in a project.
pub fn instance_path(project: &str, name: &str) -> String {
    format!("/1.0/instances/{name}?project={project}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_name_only_program_and_verb() {
        let err = run(5, &["sh", "-c", "echo secret-arg-free >&2; exit 3"], None).unwrap_err();
        assert!(err.starts_with("sh exited with"), "{err}");
        assert!(err.contains("secret-arg-free"));
        assert!(!err.contains("echo"), "{err}");
        let err = run(1, &["sleep", "5"], None).unwrap_err();
        assert_eq!(err, "sleep 5 did not finish within 1s");
    }

    #[test]
    fn passes_stdin() {
        assert_eq!(run(5, &["cat"], Some(b"hi")).unwrap(), "hi");
    }

    #[test]
    fn tail_keeps_the_last_lines() {
        assert_eq!(tail("a\n\nb\nc\n", 2), "b | c");
        assert_eq!(tail(&"x".repeat(2000), 1).chars().count(), 1001);
    }
}
