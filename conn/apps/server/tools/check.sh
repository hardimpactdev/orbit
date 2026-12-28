#!/usr/bin/env bash
# Runs every check that needs no model and no TypeScript, in order, and prints a summary. CI
# runs the same checks (the root .github/workflows/conn-server-checks.yml): `--group rust` and
# `--group flows` in two jobs.
# Usage: tools/check.sh [--group rust|lint|test|flows|fast-lint]
# No check calls a model: the flows use `examples/replay_server` (the engine's fake provider)
# or recording stubs. Every server gets a temp state folder.
set -u
group=all
if [ "$#" -ne 0 ]; then
  if [ "$#" -ne 2 ] || [ "$1" != --group ]; then
    echo "Usage: tools/check.sh [--group rust|lint|test|flows|fast-lint]" >&2
    exit 2
  fi
  case "$2" in rust|lint|test|flows|fast-lint) group="$2" ;; *) echo "Unknown check group: $2" >&2; exit 2 ;; esac
fi
. "$(dirname "${BASH_SOURCE[0]}")/check-lib.sh"

# CI and the release build install the toolchain by name; it must be the one
# rust-toolchain.toml pins. The check and release workflows live in the repository root's
# .github (GitHub reads workflows only there).
toolchain_pin() {
  local pinned ci workflow root
  root="$(cd "$monorepo/.." && pwd)"
  pinned="$(sed -n 's/^channel = "\(.*\)"$/\1/p' rust-toolchain.toml)"
  for workflow in "$root"/.github/workflows/conn-server-{ci,checks,release}.yml; do
    ci="$(sed -n 's/^  RUST_TOOLCHAIN: "\(.*\)"$/\1/p' "$workflow")"
    if [ -z "$pinned" ] || [ "$pinned" != "$ci" ]; then
      printf 'rust-toolchain.toml pins %s; %s installs %s\n' "$pinned" "$workflow" "$ci"
      return 1
    fi
  done
}

decode_check() {
  CARGO_TARGET_DIR="$target_dir" cargo test --locked --manifest-path fixtures/decode-check/Cargo.toml
}

# Optional package scoping (space-separated crate names, or --workspace).
cargo_selection=()
if [ -z "${CONN_SERVER_PACKAGES:-}" ] || [ "${CONN_SERVER_PACKAGES}" = "--workspace" ]; then
  cargo_selection=(--workspace)
else
  read -ra _pkgs <<< "${CONN_SERVER_PACKAGES}"
  for _pkg in "${_pkgs[@]}"; do
    cargo_selection+=(-p "$_pkg")
  done
fi

check_tests() {
  local status=0 packages pkg
  local docs=()
  cargo test --locked "${cargo_selection[@]}" --lib --bins --tests --no-fail-fast || status=$?

  # Rustdoc expands even crates with no executable examples. Skip crates whose doc comments only
  # contain unambiguous non-Rust fences (text, sh, json, ignore, etc.) while keeping outer/inner
  # #[doc = ...] attributes, block doc comments, blockquoted/list-nested fences, and any ambiguous
  # fence conservatively so real doctests are never missed.
  packages=$(cargo metadata --locked --no-deps --format-version 1 | node -e '
    const fs = require("node:fs"), path = require("node:path");
    const selected = process.argv.slice(1);
    const docLine = /^\s*\/\/[\/!](.*)$/;
    const docAttr = /#!?\[doc\s*=\s*(?:include_str!|[^\]]*(?:```|~~~))/;
    const blockDoc = /\/\*[*!][\s\S]*?\*\//g;
    const mdPrefix = /^(?:\s*(?:>|[-*+]|\d+[.)]))*\s*/;
    const nonRust = new Set([
      "text", "txt", "plain", "sh", "bash", "shell", "zsh", "console",
      "json", "yaml", "yml", "toml", "sql", "html", "css", "js", "ts",
      "md", "markdown", "diff", "xml", "http", "ini", "csv", "mermaid",
      "ignore",
    ]);
    function hasRustFence(lines) {
      let open = null;
      let prevBlank = true;
      for (const raw of lines) {
        const body = raw.startsWith(" ") ? raw.slice(1) : raw;
        const s = raw.replace(mdPrefix, "").trim();
        if (open === null) {
          const m = s.match(/^(`{3,}|~{3,})(.*)$/);
          if (!m) {
            if (/(?:```|~~~)/.test(s)) return true;
            if (prevBlank && /^(?: {4}|\t)\S/.test(body)) return true;
            prevBlank = body.trim() === "";
            continue;
          }
          open = m[1][0].repeat(m[1].length);
          const tags = m[2].trim().split(/[\s,]+/).filter(Boolean).map(t => t.toLowerCase());
          if (tags.length === 0 || (!tags.includes("ignore") && !tags.every(t => nonRust.has(t)))) return true;
          prevBlank = false;
        } else if (s.startsWith(open) && s.slice(open.length).trim() === "") {
          open = null;
          prevBlank = false;
        }
      }
      return open !== null;
    }
    function fileHasRustDoctest(text) {
      if (docAttr.test(text)) return true;
      const lineDocs = [];
      for (const line of text.split(/\r?\n/)) {
        const m = line.match(docLine);
        if (m) lineDocs.push(m[1]);
        else if (lineDocs.length) {
          if (hasRustFence(lineDocs)) return true;
          lineDocs.length = 0;
        }
      }
      if (lineDocs.length && hasRustFence(lineDocs)) return true;
      for (const m of text.matchAll(blockDoc)) {
        const body = m[0].slice(3, -2).split(/\r?\n/).map(l => l.replace(/^\s*\*\s?/, ""));
        if (hasRustFence(body)) return true;
      }
      return false;
    }
    for (const {name, manifest_path, targets} of JSON.parse(fs.readFileSync(0)).packages) {
      if (!selected.includes("--workspace") && !selected.includes(name)) continue;
      if (!targets.some(t => t.doctest)) continue;
      const src = path.join(path.dirname(manifest_path), "src");
      if (fs.readdirSync(src, {recursive: true}).some(file =>
        file.endsWith(".rs") && fileHasRustDoctest(fs.readFileSync(path.join(src, file), "utf8"))
      )) console.log(name);
    }
  ' -- "${cargo_selection[@]}") || return 1
  for pkg in $packages; do docs+=(-p "$pkg"); done
  if [ "${#docs[@]}" -gt 0 ]; then
    cargo test --locked "${docs[@]}" --doc --no-fail-fast || status=$?
  fi
  return "$status"
}

linux_task=false
if [ "$group" = rust ] && [ "${CONN_SERVER_TASK_CHECK:-}" = 1 ] && [ "$(uname -s)" = Linux ]; then
  linux_task=true
fi

rust_checks() {
  # Avoid SQLite's process-wide allocation counter lock in parallel tests. Keep the
  # parent Cargo config's macOS flag and scope both checks together, away from releases.
  local -x LIBSQLITE3_FLAGS="${LIBSQLITE3_FLAGS:+$LIBSQLITE3_FLAGS }-DSQLITE_WITHOUT_ZONEMALLOC -DSQLITE_DEFAULT_MEMSTATUS=0"
  # Match the following test build locally. Hosted lint still checks every feature.
  local features=(--all-features)
  if $linux_task || [ "$group" = fast-lint ]; then features=(); fi
  run fast-lint 600 "cargo clippy" cargo clippy --locked "${cargo_selection[@]}" --all-targets "${features[@]}" -- -D warnings
  run test 900 "cargo test" check_tests
}

check_fmt() {
  if [ "$group" = fast-lint ] && [ -n "${CONN_SERVER_FMT_FILES:-}" ]; then
    local fmt_files=() line
    while IFS= read -r line; do
      [ -n "$line" ] && fmt_files+=("$line")
    done <<< "$CONN_SERVER_FMT_FILES"
    if [ "${#fmt_files[@]}" -gt 0 ]; then
      HOME="$canary_cargo_home" rustfmt --edition 2024 --check "${fmt_files[@]}"
      return
    fi
  fi
  cargo fmt --check
}

run lint 30 "timeout wrapper" bash tools/check-timeout.test.sh
run fast-lint 60 "toolchain pin" toolchain_pin
if [ "$group" != fast-lint ] || [ "${CONN_SERVER_FMT_FILES:-}" != "__NONE__" ]; then
  run fast-lint 120 "cargo fmt --check" check_fmt
fi
rust_checks
run lint 300 "decode check" decode_check
hub_api_check() {
  CARGO_TARGET_DIR="$target_dir" cargo run --locked -q --manifest-path crates/conn-hub-api/Cargo.toml --features gen -- --check
}

# The Hub client types and ops match the pinned openapi.json (crates/conn-hub-api).
run lint 300 "hub-api --check" hub_api_check
# Advisories, licences, bans and sources (deny.toml). Advisories need network access for the
# RustSec database; DENY_OFFLINE=1 (`cargo deny --offline`) uses the cached copy.
if [ "$group" = all ] || [ "$group" = rust ] || [ "$group" = lint ]; then
  if command -v cargo-deny >/dev/null 2>&1; then
    run lint 300 "cargo deny" cargo deny --locked ${DENY_OFFLINE:+--offline} check
  else
    skip "cargo deny" "cargo-deny is not installed (cargo install cargo-deny --locked)"
  fi
fi
# Hand runs are sealed: plain `cargo test` with a decoy outer environment, the way out, and
# the runner order (tools/sealed-run-check.mjs).
run lint 180 "sealed-run" node tools/sealed-run-check.mjs
# The release tools: gate, archive and bundle checks, the signer and its handoff, and the runner
# rules over the workflows above (tools/release/README.md, "Isolated rehearsal" step 1).
if ! $linux_task || [ "${CONN_SERVER_DEFER_RELEASE_TOOLS:-}" != 1 ]; then
  run lint 180 "release tools" node --test tools/release/*.test.mjs
fi

# Build the server and examples used by the flows.
run flows 1200 "release build" cargo build --locked --release --workspace --bins --examples --features fake-provider
# A capability is advertised if and only if what it promises is registered; every flag has a row.
run flows 120 "capabilities" node crates/conn-server/tools/capabilities-check.mjs "$release/conn-server"
run flows 120 "orbit-flow (fake provider)" \
  node crates/conn-server/tools/orbit-flow.mjs "$release/examples/replay_server"
# Claude and Codex instances from providerInstances, through the server, on recording stubs
# (no CLI, no model). Claude runs through the SDK host, so it needs `npm ci` in
# helpers/sdk-host.
if [ "$group" = all ] || [ "$group" = flows ]; then
  if has_sdk_host; then
    run flows 180 "instances-flow" node crates/conn-server/tools/instances-flow.mjs "$release/conn-server"
  else
    skip "instances-flow" "helpers/sdk-host has no node_modules (run npm ci in helpers/sdk-host)"
  fi
fi

finish
