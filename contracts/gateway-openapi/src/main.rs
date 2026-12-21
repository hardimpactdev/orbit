//! Writes the Gateway's OpenAPI document: `docs/openapi.json` with every operation defined in
//! `orbit-gateway-operations` and `orbit-hub-operations` and every component schema their wire
//! types derive written into their slots. Offline; builds without the Gateway.
//!
//! ```text
//! orbit-gateway-openapi [--base <file>] [--fixtures <dir>] [--check | --write | --out <file>]
//! ```
//!
//! - `--base`: the document (default: the monorepo's `docs/openapi.json`).
//! - `--fixtures`: where the examples' fixture files are (default: `contracts/`).
//! - `--check`: write nothing; exit 1 and list each differing JSON pointer unless the assembled
//!   bytes are the base's bytes.
//! - `--write`: write the assembled document back to the base.
//! - `--out`: write it there instead (default: stdout).
//!
//! Exit 2 when the document cannot be assembled: a missing or duplicate route, an owned
//! `operationId` in another slot, a path nobody owns, a missing component or an unresolved `$ref`.

use std::{path::PathBuf, process::ExitCode};

use orbit_gateway_openapi::{Fixtures, assemble, operations};

const USAGE: &str = "usage: orbit-gateway-openapi [--base <file>] [--fixtures <dir>] [--check | --write | --out <file>]";

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(e) => {
            eprintln!("orbit-gateway-openapi: {e}");
            ExitCode::from(2)
        }
    }
}

enum Mode {
    Stdout,
    Check,
    Write,
    Out(PathBuf),
}

fn run() -> Result<ExitCode, String> {
    let contracts = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut base = contracts.join("../docs/openapi.json");
    let mut fixtures = contracts;
    let mut mode = Mode::Stdout;
    let mut args = std::env::args_os().skip(1);
    while let Some(arg) = args.next() {
        let mut value = || args.next().map(PathBuf::from).ok_or(USAGE);
        let next = match arg.to_str() {
            Some("--base") => {
                base = value()?;
                continue;
            }
            Some("--fixtures") => {
                fixtures = value()?;
                continue;
            }
            Some("--out") => Mode::Out(value()?),
            Some("--check") => Mode::Check,
            Some("--write") => Mode::Write,
            _ => return Err(USAGE.into()),
        };
        if !matches!(mode, Mode::Stdout) {
            return Err(USAGE.into());
        }
        mode = next;
    }

    let bytes = std::fs::read(&base).map_err(|e| format!("{}: {e}", base.display()))?;
    let operations = operations();
    let fixtures = Fixtures::load(&fixtures, &operations).map_err(|e| e.to_string())?;
    let assembly = assemble(&bytes, &operations, &fixtures).map_err(|e| e.to_string())?;
    let assembled = assembly.to_bytes();
    let write = |path: &PathBuf| {
        std::fs::write(path, &assembled).map_err(|e| format!("{}: {e}", path.display()))
    };
    match mode {
        Mode::Check if assembled == bytes => {
            eprintln!("{}: current", base.display());
        }
        Mode::Check => {
            eprintln!(
                "{}: not the exporter's output; run orbit-gateway-openapi --write",
                base.display()
            );
            for d in &assembly.drift {
                eprintln!("  {d}");
            }
            if assembly.drift.is_empty() {
                eprintln!("  (same JSON, other bytes: formatting)");
            }
            return Ok(ExitCode::FAILURE);
        }
        Mode::Write => write(&base)?,
        Mode::Out(path) => write(&path)?,
        Mode::Stdout => {
            use std::io::Write;
            std::io::stdout()
                .write_all(&assembled)
                .map_err(|e| format!("stdout: {e}"))?;
        }
    }
    Ok(ExitCode::SUCCESS)
}
