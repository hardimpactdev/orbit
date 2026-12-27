#!/usr/bin/env bash
# Checks the automation launchers in a scratch tree with the user's own Conn running beside them.
# None of run-app.sh, vm-run.sh, vm-parity.sh and dev-hot.sh --sandbox touches that app's browser
# host, which holds its open pages, or its control socket: both answer before, during and after.
# run-app.sh and vm-run.sh also only ever stop the app they started. A launch gets its own config directory and records its own
# process. One that yields to the running app publishes no port: the launch fails, records nothing,
# and a stop or a retry leaves the user's app alone, as does an app.pid that names another process.
# A small stand-in is the app; stub `cargo`, `open` and `dx` start it without LaunchServices.
# Needs macOS and a C compiler.
set -euo pipefail
SCRIPTS="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
[[ "$(uname -s)" == "Darwin" ]] || { echo "test-automation-app.sh needs macOS" >&2; exit 1; }
WORK="$(mktemp -d)"
STARTED="$WORK/started"
HOSTS="$WORK/hosts"
: > "$STARTED"
: > "$HOSTS"
# Every process the stubs started, by the ID they noted; nothing is looked up by name.
cleanup() {
  while read -r pid; do kill "$pid" 2>/dev/null || true; done < <(cat "$STARTED" "$HOSTS")
  rm -rf "$WORK"
}
trap cleanup EXIT

FAILURES=0
fail() {
  echo "FAIL: $*" >&2
  FAILURES=$((FAILURES + 1))
}

ROOT="$WORK/apps/gpui"
export HOME="$WORK/home" CONN_GPUI_DEV="$WORK/dev" CONN_DEV_CONNECT_WAIT=20 STARTED HOSTS
unset CONN_GPUI_CONFIG_DIR CONN_GPUI_CEF_DIR CONN_GPUI_CEF_PROFILE_DIR CONN_GPUI_CONTROL_STATE_DIR
unset CONN_GPUI_AUTOMATION CARGO_TARGET_DIR
DEV="$CONN_GPUI_DEV"
BUNDLE="$ROOT/target/debug/Conn Dev.app"
# vm-run.sh sets its own PATH, which begins with this folder.
STUBS="$HOME/.cargo/bin"
mkdir -p "$ROOT/scripts" "$STUBS" "$DEV" "$BUNDLE/Contents/MacOS"
cp "$SCRIPTS"/{run-app,vm-run,vm-parity,dev-hot,automation-app,connect-dev-server}.sh "$ROOT/scripts/"
echo token > "$DEV/bearer"

# The app: with the default config directory it yields, as Conn does beside a running app. Else it
# does what the real one does to what it shares with another build, publishes a port and runs on:
# - It ends the browser host that holds its profile (the process in conn-app.lock) and starts its own.
# - It renames its control socket over the one of the same state directory, and answers with its PID.
cat > "$WORK/app.c" <<'C'
#include <arpa/inet.h>
#include <stdio.h>
#include <signal.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <unistd.h>
static const char *or_home(const char *name, const char *under_home) {
  static char path[2][1024];
  static int used;
  if (getenv(name)) return getenv(name);
  snprintf(path[used], sizeof path[0], "%s/%s", getenv("HOME"), under_home);
  return path[used++];
}
static void start_browser_host(void) {
  char lock[1024], command[2048];
  int old = 0;
  snprintf(lock, sizeof lock, "%s/profile-dev",
           or_home("CONN_GPUI_CEF_DIR", "Library/Application Support/conn-gpui/cef"));
  snprintf(command, sizeof command, "mkdir -p '%s'", lock);
  if (system(command)) exit(1);
  strcat(lock, "/conn-app.lock");
  FILE *file = fopen(lock, "r");
  if (file && fscanf(file, "%d", &old) == 1 && old > 0) kill(old, SIGTERM);
  if (file) fclose(file);
  pid_t host = fork();
  if (!host) for (;;) pause();
  file = fopen(lock, "w");
  fprintf(file, "%d", host);
  fclose(file);
  file = fopen(getenv("HOSTS"), "a");
  fprintf(file, "%d\n", host);
  fclose(file);
}
static int control_socket(void) {
  struct sockaddr_un at = {.sun_family = AF_UNIX};
  char staged[sizeof at.sun_path];
  unsigned long hash = 5381;
  for (const char *c = or_home("CONN_GPUI_CONTROL_STATE_DIR", ".conn/userdata"); *c; c++)
    hash = hash * 33 + (unsigned char)*c;
  snprintf(staged, sizeof staged, "%s/ctl/%d.tmp", getenv("WORK"), getpid());
  strcpy(at.sun_path, staged);
  int fd = socket(AF_UNIX, SOCK_STREAM, 0);
  if (bind(fd, (struct sockaddr *)&at, sizeof at) || listen(fd, 4)) exit(1);
  snprintf(at.sun_path, sizeof at.sun_path, "%s/ctl/%lx", getenv("WORK"), hash);
  if (rename(staged, at.sun_path)) exit(1);
  return fd;
}
int main(void) {
  const char *port_file = getenv("CONN_GPUI_AUTOMATION"), *config = getenv("CONN_GPUI_CONFIG_DIR");
  if (port_file) {
    if (!config || !strcmp(config, "default")) return 0;
  }
  start_browser_host();
  int control = control_socket();
  if (port_file) {
    struct sockaddr_in at = {.sin_family = AF_INET, .sin_addr.s_addr = htonl(INADDR_LOOPBACK)};
    socklen_t size = sizeof at;
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    if (bind(fd, (struct sockaddr *)&at, size) || listen(fd, 1)) return 1;
    getsockname(fd, (struct sockaddr *)&at, &size);
    FILE *out = fopen(port_file, "w");
    fprintf(out, "%d", ntohs(at.sin_port));
    fclose(out);
  }
  for (;;) {
    int peer = accept(control, 0, 0);
    dprintf(peer, "%d", getpid());
    close(peer);
  }
}
C
mkdir "$WORK/ctl"
export WORK
cc -o "$BUNDLE/Contents/MacOS/conn" "$WORK/app.c"

printf '#!/usr/bin/env bash\nexit 0\n' > "$STUBS/cargo"
# open -n <bundle> --env K=V ... --stdout <file> --stderr <file>
cat > "$STUBS/open" <<'STUB'
#!/usr/bin/env bash
bundle="$2"; shift 2
vars=()
while (( $# )); do
  [[ "$1" != "--env" ]] || vars+=("$2")
  shift 2
done
# As LaunchServices does: the app gets the variables named here and none of the caller's.
env -i HOME="$HOME" WORK="$WORK" HOSTS="$HOSTS" PATH="$PATH" "${vars[@]}" \
  "$bundle/Contents/MacOS/conn" > /dev/null 2>&1 &
echo $! >> "$STARTED"
STUB
# dx builds and starts the app with the environment it was given.
cat > "$STUBS/dx" <<STUB
#!/usr/bin/env bash
if [[ "\$1" == --version ]]; then echo "dioxus 0.7.10"; exit; fi
"$BUNDLE/Contents/MacOS/conn" > /dev/null 2>&1 &
echo \$! >> "\$STARTED"
STUB
cp "$BUNDLE/Contents/MacOS/conn" "$ROOT/target/debug/conn-cef-host"
cp "$BUNDLE/Contents/MacOS/conn" "$ROOT/target/debug/conn-panel-service"
printf '#!/usr/bin/env bash\necho "%s"\n' "$BUNDLE" > "$ROOT/scripts/bundle-app.sh"
printf '#!/usr/bin/env bash\n' > "$ROOT/scripts/dev-server.sh"
: > "$ROOT/scripts/automate.py"
chmod +x "$STUBS"/* "$ROOT/scripts"/*.sh
export PATH="$STUBS:$PATH"

# The user's app: another copy of the same binary, named and laid out as the installed one.
OWNER_APP="$WORK/Applications/Conn Dev.app"
mkdir -p "$(dirname "$OWNER_APP")"
cp -R "$BUNDLE" "$OWNER_APP"
"$OWNER_APP/Contents/MacOS/conn" &
OWNER=$!
echo "$OWNER" >> "$STARTED"

alive() { kill -0 "$1" 2>/dev/null; }
recorded() { cat "$DEV/app.pid" 2>/dev/null || true; }

for _ in $(seq 1 50); do [[ -z "$(ls "$WORK/ctl")" ]] || break; sleep 0.1; done
OWNER_LOCK="$HOME/Library/Application Support/conn-gpui/cef/profile-dev/conn-app.lock"
OWNER_HOST="$(cat "$OWNER_LOCK")"
OWNER_CONTROL="$WORK/ctl/$(ls "$WORK/ctl")"
# The user's app is as it was: running, its pages open, its control socket answered by itself.
owner_intact() {
  alive "$OWNER" || fail "$1: the user's app ended"
  alive "$OWNER_HOST" || fail "$1: the user's browser host ended, and its pages with it"
  [[ "$(cat "$OWNER_LOCK")" == "$OWNER_HOST" ]] || fail "$1: another host took the user's profile"
  [[ "$(nc -U "$OWNER_CONTROL" < /dev/null 2>/dev/null || true)" == "$OWNER" ]] \
    || fail "$1: the user's control socket no longer reaches the user's app"
}

owner_intact "before any launch"
for launcher in run-app.sh vm-run.sh "vm-parity.sh start-gpui" "dev-hot.sh --sandbox"; do
  before="$(wc -l < "$STARTED")"
  # shellcheck disable=SC2086 # the launcher and its argument
  CONN_DEV_SIGNING_IDENTITY=- "$ROOT/scripts/"$launcher < /dev/null > "$WORK/out.log" 2>&1 \
    || fail "$launcher: did not start: $(cat "$WORK/out.log")"
  for _ in $(seq 1 50); do [[ ! -s "$DEV/automation-port" ]] || break; sleep 0.1; done
  pid="$(tail -n 1 "$STARTED")"
  [[ "$(wc -l < "$STARTED")" -gt "$before" ]] && alive "$pid" || fail "$launcher: no app runs"
  owner_intact "$launcher, running"
  case "$launcher" in
    run-app.sh | vm-run.sh) "$ROOT/scripts/$launcher" stop > /dev/null ;;
    vm-parity.sh*) "$ROOT/scripts/vm-parity.sh" stop > /dev/null ;;
    *) kill "$pid" ;;
  esac
  for _ in $(seq 1 30); do alive "$pid" || break; sleep 0.1; done
  if alive "$pid"; then fail "$launcher: its app still runs after stop"; fi
  owner_intact "$launcher, stopped"
  rm -f "$DEV/automation-port"
done

for script in run-app.sh vm-run.sh; do
  launch() { "$ROOT/scripts/$script" > "$WORK/out.log" 2>&1; }
  stop() { "$ROOT/scripts/$script" stop > "$WORK/stop.log" 2>&1 || fail "$script: stop failed"; }

  # Beside the user's app: it starts, and stop ends it and nothing else.
  launch || fail "$script: did not start beside the user's app: $(cat "$WORK/out.log")"
  pid="$(recorded)"
  [[ -n "$pid" && "$pid" == "$(tail -n 1 "$STARTED")" ]] || fail "$script: recorded '$pid', not the process it started"
  stop
  if [[ -n "$pid" ]] && alive "$pid"; then fail "$script: stop left its app running"; fi
  [[ -z "$(recorded)" ]] || fail "$script: stop kept the record"
  alive "$OWNER" || fail "$script: stop ended the user's app"

  # It yields: no port. Then stop, and a retry that yields as well.
  export CONN_GPUI_CONFIG_DIR=default
  for attempt in first retry; do
    if launch; then fail "$script: a yielded $attempt launch succeeded"; fi
    grep -q "published no automation port" "$WORK/out.log" \
      || fail "$script: no clear message: $(cat "$WORK/out.log")"
    [[ -z "$(recorded)" ]] || fail "$script: a yielded launch recorded $(recorded)"
    alive "$OWNER" || fail "$script: a yielded $attempt launch ended the user's app"
    [[ "$attempt" == retry ]] || stop
  done
  stop
  alive "$OWNER" || fail "$script: stop after a yielded launch ended the user's app"
  unset CONN_GPUI_CONFIG_DIR

  # An app.pid from an older script, and one whose process ID was reused.
  echo "$OWNER" > "$DEV/app.pid"
  stop
  echo "$OWNER" > "$DEV/app.pid"
  echo "Thu Jan  1 00:00:00 2026 $BUNDLE/Contents/MacOS/conn" > "$DEV/app.process"
  launch || fail "$script: did not start over a stale record: $(cat "$WORK/out.log")"
  stop
  alive "$OWNER" || fail "$script: a stale record ended the user's app"
done

(( FAILURES == 0 )) || exit 1
echo "automation launcher checks passed"
