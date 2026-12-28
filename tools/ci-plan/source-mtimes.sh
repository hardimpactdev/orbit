#!/usr/bin/env bash
# Carries the sources' modification times across the release runner's fresh checkouts, so a warm CARGO_TARGET_DIR is
# reused for more than the registry crates.
#
# Cargo rebuilds a workspace crate when one of its sources is newer than what the crate's last build wrote. The release
# job empties its workspace and checks out again every run, so every source is new each time and every workspace crate
# is rebuilt, whatever the cache holds. This script gives a source its earlier time back, by content:
#
#   source-mtimes.sh restore <cache>   after the checkout, before the build
#   source-mtimes.sh seal <cache>      after a build that succeeded
#
# `restore` lists every tracked file and folder of HEAD with its Git object ID. A path whose ID the last sealed build
# also had keeps the time that build knew it by; any other path, new or changed, gets this run's time, which is later
# than everything in the cache. So Cargo sees the tree an in-place `git checkout` would have left: what is unchanged
# is old, what changed is new. A folder counts by its tree ID, for the build scripts that watch a folder.
#
# Times are never Git's commit times: a commit is often older than the last build, and Cargo would then keep a crate
# whose source did change.
#
# The record (`<cache>/source-mtimes`) lives in the cache it describes and is removed with it: a clean build starts
# without one. `restore` takes the record away before the build and `seal` puts the new one in place only after the
# build succeeded with its sources untouched. A build that fails or is cut off therefore leaves no record, and the next
# run rebuilds every workspace crate.
#
# Needs Bash, Git, GNU coreutils, findutils and awk. Run it from inside the checkout.
set -euo pipefail
export LC_ALL=C

fail() {
  echo "::error::source-mtimes: $*" >&2
  exit 1
}

[[ $# -eq 2 && ( $1 == restore || $1 == seal ) ]] || fail "usage: source-mtimes.sh restore|seal <cache folder>"
cache=$2
[[ -n "$cache" && -d "$cache" ]] || fail "the cache folder is not there: $cache"
record="$cache/source-mtimes"
pending="$cache/source-mtimes.pending"

cd "$(git rev-parse --show-toplevel)"

# The record names content by Git object ID, so the files must be the commit's.
unchanged_sources() {
  git diff --quiet HEAD -- || fail "$1"
}

restore() {
  local now listing kept total stamp
  # This run's time, for what is new or changed: the next whole second, which the build waits for below. Every cached
  # output is older than it, and everything this build writes is newer.
  now=$(( $(date +%s) + 1 ))
  rm -f -- "$pending"
  unchanged_sources "the checkout differs from its commit before the build"
  [[ -z "$(find "$cache" -newermt "@$now" -print -quit)" ]] \
    || fail "the cache holds a file from after $(date -u -d "@$now" +%FT%TZ): the clock went back, so a changed source could not be told from a built one. Remove $cache."

  listing=$(mktemp)
  # shellcheck disable=SC2064 # the name is fixed now
  trap "rm -f -- '$listing'" EXIT
  # "<mode> <type> <object ID>\t<path>" for every tracked file and folder. A gitlink has no content here.
  git -c core.quotePath=false ls-tree -r -t --full-tree HEAD > "$listing"
  sed -i '/^160000 /d' "$listing"
  [[ -s "$listing" ]] || fail "the commit lists no tracked path"
  # Git quotes a path with a tab, a newline, a quote or a backslash. This record is one path a line.
  if grep -q $'\t"' "$listing"; then
    fail "a tracked path needs quoting, which this record cannot hold: $(grep -m1 $'\t"' "$listing" | cut -f2)"
  fi

  if [[ -e "$record" ]]; then
    [[ -f "$record" && ! -L "$record" ]] || fail "the record is not a plain file: $record"
  else
    : > "$record"
  fi
  # A path keeps its recorded time only under the same mode, type and object ID.
  awk -F'\t' -v now="$now" '
    pass == 1 {
      if (NF != 3 || $1 !~ /^[0-9]+$/ || $1 + 0 > now + 0) { bad = FNR; exit }
      seen[$2 FS $3] = $1
      next
    }
    { key = $1 FS $2; print ((key in seen) ? seen[key] : now) FS key }
    END { if (bad) { print "line " bad > "/dev/stderr"; exit 3 } }
  ' pass=1 "$record" pass=2 "$listing" > "$pending" \
    || { rm -f -- "$pending"; fail "the record is damaged ($record). Remove $cache."; }
  # From here on the cache has no record: only a build that succeeds seals one again.
  rm -f -- "$record"

  while IFS= read -r stamp; do
    awk -F'\t' -v stamp="$stamp" '$1 == stamp { print $3 }' "$pending" \
      | xargs -d '\n' -r touch -h -m -d "@$stamp" --
  done < <(cut -f1 "$pending" | sort -u)

  sleep 1 # until this run's time has come
  total=$(wc -l < "$pending")
  kept=$(awk -F'\t' -v now="$now" '$1 != now' "$pending" | wc -l)
  echo "source-mtimes: $kept of $total tracked paths keep their time from an earlier build; $((total - kept)) are new or changed"
}

seal() {
  [[ -f "$pending" && ! -L "$pending" ]] || fail "nothing to seal: restore did not run for this build"
  # A build that changed a tracked file may have compiled something other than the commit.
  unchanged_sources "the build changed a tracked file, so its outputs are not the commit's"
  mv -f -- "$pending" "$record"
  echo "source-mtimes: sealed $(wc -l < "$record") tracked paths"
}

"$1"
