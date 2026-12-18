#!/usr/bin/env bash
# Audits the locked Rust dependencies against the RustSec advisory database (ci.yml's
# `Audit locked dependencies` step). Only the database's git fetch is retried: a transient
# GitHub IO error must not fail the job, but `cargo audit` exits non-zero for real advisories
# too, so it runs once, offline, against the fetched copy.
set -euo pipefail

repo=https://github.com/RustSec/advisory-db.git
db="${CARGO_HOME:-$HOME/.cargo}/advisory-db"

usable_copy() {
  [[ -d "$db/.git" ]] && git -C "$db" rev-parse --quiet --verify HEAD >/dev/null
}

fetch_advisory_db() {
  if usable_copy; then
    git -C "$db" fetch --quiet --depth 1 "$repo" HEAD &&
      git -C "$db" reset --quiet --hard FETCH_HEAD
  else
    rm -rf -- "$db"
    git clone --quiet --depth 1 "$repo" "$db"
  fi
}

attempts=3
backoff=(5 15)
for ((attempt = 1; ; attempt++)); do
  if fetch_advisory_db; then
    break
  fi
  if ((attempt >= attempts)); then
    echo "::error::Fetching $repo failed after $attempts attempts" >&2
    exit 1
  fi
  # A failed clone can leave a partial directory that the next attempt would mistake for a copy.
  usable_copy || rm -rf -- "$db"
  delay="${backoff[attempt - 1]}"
  echo "::warning::Fetching $repo failed (attempt $attempt of $attempts); retrying in ${delay}s" >&2
  sleep "$delay"
done

options=()
# The affected AVX-512 backend in dalek 4.1.3 builds only on nightly.
if [[ "$(rustc --version)" == "rustc 1.100.1 "* &&
      "$(cargo tree --workspace --locked --target all -i curve25519-dalek --depth 0 --prefix none)" == "curve25519-dalek v4.1.3" ]]; then
  options+=(--ignore RUSTSEC-2026-0620)
fi
cargo audit --no-fetch --db "$db" "${options[@]}"
