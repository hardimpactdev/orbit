#!/usr/bin/env bash
# Print the path to a fresh upstream checkout. Install its dependencies only for replay.
set -euo pipefail

rev=checkpoint
install=false
while (($#)); do
  case "$1" in
    --rev) rev="${2:?--rev requires checkpoint, tip or a full commit SHA}"; shift 2 ;;
    --install) install=true; shift ;;
    *) echo "usage: tools/t3-checkout.sh [--rev checkpoint|tip|<sha>] [--install]" >&2; exit 2 ;;
  esac
done

dir_writable_or_creatable() {
  local d="$1"
  while [ ! -e "$d" ]; do
    local parent
    parent="$(dirname "$d")"
    [ "$parent" = "$d" ] && return 1
    d="$parent"
  done
  [ -d "$d" ] && [ -w "$d" ]
}

here="$(cd "$(dirname "$0")" && pwd)"
url=https://github.com/pingdotgg/t3code.git
case "$rev" in
  checkpoint)
    sha="$(sed -n '/<!-- provider-audit-checkpoint:start -->/,/<!-- provider-audit-checkpoint:end -->/s/.*Upstream reviewed through:\*\* `\([0-9a-f]\{40\}\)`.*/\1/p' "$here/../docs/upkeep.md")"
    ;;
  tip) sha=tip ;;
  *) sha="$rev" ;;
esac
[[ "$sha" = tip || "$sha" =~ ^[0-9a-f]{40}$ ]] || { echo "Expected a full upstream commit SHA, got '$sha'." >&2; exit 2; }

checkout="$(mktemp -d "${TMPDIR:-/tmp}/conn-t3-audit.XXXXXX")"
fallback_dirs=()
trap 'rm -rf -- "$checkout" "${fallback_dirs[@]}"' EXIT
git -C "$checkout" init -q
git -C "$checkout" remote add origin "$url"
git -C "$checkout" fetch --quiet --filter=blob:none --no-tags origin refs/heads/main:refs/remotes/origin/main
if [[ "$sha" = tip ]]; then
  sha="$(git -C "$checkout" rev-parse refs/remotes/origin/main)"
fi
git -C "$checkout" merge-base --is-ancestor "$sha" refs/remotes/origin/main || {
  echo "Commit $sha is outside upstream main history." >&2
  exit 2
}
git -C "$checkout" checkout --quiet --detach "$sha"
if "$install"; then
  install_env=(CI=1 VP_NO_UPDATE_CHECK=1)
  if [ -n "${pnpm_config_store_dir:-}" ] && ! dir_writable_or_creatable "$pnpm_config_store_dir"; then
    fallback_store="$(mktemp -d "${TMPDIR:-/tmp}/conn-t3-pnpm-store.XXXXXXXX")"
    fallback_dirs+=("$fallback_store")
    echo "pnpm_config_store_dir ($pnpm_config_store_dir) is not writable; using $fallback_store" >&2
    install_env+=("pnpm_config_store_dir=$fallback_store")
  fi
  if [ -n "${VP_HOME:-}" ] && ! dir_writable_or_creatable "$VP_HOME"; then
    fallback_vp_home="$(mktemp -d "${TMPDIR:-/tmp}/conn-t3-vp-home.XXXXXXXX")"
    fallback_dirs+=("$fallback_vp_home")
    echo "VP_HOME ($VP_HOME) is not writable; using $fallback_vp_home" >&2
    install_env+=("VP_HOME=$fallback_vp_home")
  fi
  (cd "$checkout" && env "${install_env[@]}" vp i --frozen-lockfile) >&2
  rm -rf -- "${fallback_dirs[@]}"
fi
echo "Upstream T3 $sha" >&2
printf '%s\n' "$checkout"
trap - EXIT
