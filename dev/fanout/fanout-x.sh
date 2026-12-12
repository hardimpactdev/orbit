#!/usr/bin/env bash
# Run a command in an Orbit fan-out clone as `agent` (or root), from the Mac or on the clone's host.
#
#   dev/fanout/fanout-x.sh --host beast orbit-beast-1 -- git status --short
#   dev/fanout/fanout-x.sh --host shark orbit-shark-1 -- cargo test --locked -p orbit-gateway
#   dev/fanout/fanout-x.sh --host sabre --root orbit-sabre-1 -- incus list
#
# Adapted from the migration weekend's scripts/mig-x.sh and scripts/mig-common.sh (the migration weekend): the same argv
# quoting (printf %q, so a command survives the host's login shell and bash unchanged), runuser for agent with its groups, a
# login shell for the runtime's PATH (cargo, rustc 1.100.1). Dropped: the ORBIT_CHECK_* and Club key variables.
# Every argument after -- reaches the clone as it is. For pipes or redirects inside the clone, pass a shell:
# -- bash -c 'tail -5 /var/log/syslog'. Standard input goes through. The exit status is the command's.
# Heavy cargo work goes through fanout-build.sh (the host's 2 cargo slots and the guard), not through this.

set -euo pipefail
PROG=$(basename "$0")
HOST="${FANOUT_X_HOST:-beast}"
PROJECT="${FANOUT_PROJECT:-orbit-instances-nested}"
CWD=/srv/workspace
ROOT=0
DRY_RUN=0
CLONE=""

usage() { sed -n '2,16p' "$0" | sed 's/^# \{0,1\}//'; cat <<EOF

Options:
  --host <host>      beast, shark or sabre (default $HOST, or \$FANOUT_X_HOST); runs incus there over ssh unless this is it
  --cwd <dir>        working directory in the clone (default /srv/workspace)
  --root             run as root instead of agent
  --project <name>   incus project (default $PROJECT)
  --dry-run          print the command, run nothing
EOF
}
HERE=$(cd "$(dirname "$0")" && pwd)
# shellcheck source=dev/fanout/fanout-common.sh
FANOUT_HOSTS_ONLY=1 . "$HERE/fanout-common.sh"
die() { printf '%s: error: %s\n' "$PROG" "$*" >&2; exit 2; }

while [ $# -gt 0 ]; do
  case "$1" in
    -h | --help) usage; exit 0 ;;
    --host) HOST=$2; shift ;;
    --cwd) CWD=$2; shift ;;
    --root) ROOT=1 ;;
    --project) PROJECT=$2; shift ;;
    --dry-run) DRY_RUN=1 ;;
    --) shift; break ;;
    -*) die "unknown option $1 (see --help)" ;;
    *) [ -z "$CLONE" ] || die "unexpected '$1': the command goes after --"; CLONE=$1 ;;
  esac
  shift
done
[ -n "$CLONE" ] || { usage >&2; exit 2; }
[ $# -gt 0 ] || die "missing the command after --"
[[ "$CLONE" =~ ^[a-z][a-z0-9-]{1,40}[a-z0-9]$ ]] || die "bad clone name '$CLONE'"
fanout_lan "$HOST" >/dev/null

q() { local out; out=$(printf '%q ' "$@"); printf '%s' "${out% }"; }
# shellcheck disable=SC2016 # expanded by the clone's bash
if [ "$ROOT" = 1 ]; then
  argv=(incus exec --project "$PROJECT" "$CLONE" --cwd "$CWD" -- "$@")
else
  argv=(incus exec --project "$PROJECT" "$CLONE" -- runuser -u agent -- bash -lc 'cd "$1" || exit 1; shift; exec "$@"' fanout "$CWD" "$@")
fi
if ! fanout_is_here "$HOST"; then
  argv=(ssh -o BatchMode=yes -o ConnectTimeout=10 "$(fanout_lan_route "$HOST")" "$(q bash -c "$(q "${argv[@]}")")")
fi
if [ "$DRY_RUN" = 1 ]; then q "${argv[@]}"; echo; exit 0; fi
exec "${argv[@]}"
