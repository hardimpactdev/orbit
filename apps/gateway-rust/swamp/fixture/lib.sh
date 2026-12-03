# Mechanics of one disposable firewall.allow fixture, sourced as root inside its private namespaces by holder.sh and
# ctl.sh. It starts, stops and reports processes. It decides no verdicts.
# Needs: E (the fixture folder) with env.sh written by `fx up`.
set -uo pipefail
umask 022
. "$E/env.sh"
mkdir -p "$E/pid"
as_agent() { setpriv --reuid="$AGENT_UID" --regid="$AGENT_GID" --init-groups "$@"; }

# Starts a Gateway process detached from the caller (all of its descriptors go to the fixture's own files). The process
# outlives a short-lived ctl.sh and ends with the fixture's PID namespace.
launch() { # pidfile log env... -- argv...
    local pidfile=$1 log=$2; shift 2
    setsid setpriv --reuid="$AGENT_UID" --regid="$AGENT_GID" --init-groups env "$@" </dev/null >>"$log" 2>&1 &
    echo $! >"$E/pid/$pidfile"
}

start_engine() { # pidfile log [fault] [stall]
    local before; before=$(grep -c "engine:consume ready" "$2" 2>/dev/null); before=${before:-0}
    launch "$1" "$2" RUST_LOG=info SPIKE_FAULT="${3:-}" SPIKE_STALL_MS="${4:-3000}" "$B" engine:consume
    for _ in $(seq 1 100); do [[ $(grep -c "engine:consume ready" "$2" 2>/dev/null) -gt $before ]] && return 0; sleep 0.1; done
    return 1
}

start_serve() { # [fault]
    launch serve "$E/serve.log" RUST_LOG=info SPIKE_FAULT="${1:-}" "$B" serve
    for _ in $(seq 1 100); do (exec 3<>/dev/tcp/127.0.0.1/18431) 2>/dev/null && return 0; sleep 0.1; done
    return 1
}

# Stops a recorded Gateway process, only when it still is this fixture's Gateway binary.
stop_pid() { # pidfile
    local pid; pid=$(cat "$E/pid/$1" 2>/dev/null) || return 0
    [[ $(tr '\0' ' ' </proc/"$pid"/cmdline 2>/dev/null) == "$B "* ]] || return 0
    kill -TERM "$pid"
    for _ in $(seq 1 50); do kill -0 "$pid" 2>/dev/null || return 0; sleep 0.1; done
    kill -KILL "$pid"
}

alive_pid() { local pid; pid=$(cat "$1" 2>/dev/null) && kill -0 "$pid" 2>/dev/null && echo running || echo dead; }

target_root() { cat "$E/target/root"; }
in_target() { nsenter --target "$(cat "$E/target/pid")" --net --mount "$@"; }
