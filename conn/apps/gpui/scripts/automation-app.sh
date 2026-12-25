# Sourced by run-app.sh and vm-run.sh: which app process a launch started, and stopping only that.
#
# The user's own Conn.app or Conn Dev.app may run beside the automation build. A launch gets its own
# config directory, so it does not yield to that app, and it is known by the automation port it
# publishes: without one nothing is recorded, and no other process is ever taken for it.
#
# $DEV/app.pid holds the process ID, $DEV/app.process what that process was: a later process that
# reuses the ID, or an ID recorded without it, is left alone.

# When process <pid> started and its command line; nothing once it ended.
app_process() {
  LC_ALL=C ps -ww -o lstart= -o command= -p "$1" 2>/dev/null || true
}

# stop_app: stops the app the last launch recorded, and waits up to 3 s for it to end.
stop_app() {
  local pid recorded
  pid="$(cat "$DEV/app.pid" 2>/dev/null || true)"
  recorded="$(cat "$DEV/app.process" 2>/dev/null || true)"
  rm -f "$DEV/app.pid" "$DEV/app.process"
  [[ "$pid" =~ ^[0-9]+$ && -n "$recorded" && "$(app_process "$pid")" == "$recorded" ]] || return 0
  kill "$pid" 2>/dev/null || return 0
  for _ in $(seq 1 30); do
    [[ "$(app_process "$pid")" == "$recorded" ]] || break
    sleep 0.1
  done
  echo "stopped app $pid"
}

# record_app <bundle>: waits for the port the launched <bundle> publishes in $DEV/automation-port
# (CONN_DEV_CONNECT_WAIT tenths of a second, default 300) and records the process that listens on it,
# which must run <bundle>'s own binary. Fails, with nothing recorded, when there is none.
record_app() {
  local port pid
  for _ in $(seq 1 "${CONN_DEV_CONNECT_WAIT:-300}"); do
    [[ -s "$DEV/automation-port" ]] && break
    sleep 0.1
  done
  port="$(cat "$DEV/automation-port" 2>/dev/null || true)"
  if [[ -z "$port" ]]; then
    echo "error: $1 published no automation port; see $DEV/app.log" >&2
    return 1
  fi
  pid="$(lsof -nP -ti "TCP@127.0.0.1:$port" -sTCP:LISTEN 2>/dev/null | head -1 || true)"
  if [[ -z "$pid" || ! "$(ps -ww -o comm= -p "$pid" 2>/dev/null || true)" -ef "$1/Contents/MacOS/conn" ]]; then
    echo "error: the process on automation port $port is not $1" >&2
    return 1
  fi
  app_process "$pid" > "$DEV/app.process"
  echo "$pid" > "$DEV/app.pid"
}
