#!/usr/bin/env bash
# Checks that run-app.sh and vm-run.sh only ever stop the app they started, in a scratch tree with
# the user's own Conn running beside it. A launch gets its own config directory and records its own
# process. One that yields to the running app publishes no port: the launch fails, records nothing,
# and a stop or a retry leaves the user's app alone, as does an app.pid that names another process.
# A small stand-in is the app; stub `cargo` and `open` start it without LaunchServices.
# Needs macOS and a C compiler.
set -euo pipefail
SCRIPTS="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
[[ "$(uname -s)" == "Darwin" ]] || { echo "test-automation-app.sh needs macOS" >&2; exit 1; }
WORK="$(mktemp -d)"
STARTED="$WORK/started"
: > "$STARTED"
# Every process the stubs started, by the ID they noted; nothing is looked up by name.
cleanup() {
  while read -r pid; do kill "$pid" 2>/dev/null || true; done < "$STARTED"
  rm -rf "$WORK"
}
trap cleanup EXIT

FAILURES=0
fail() {
  echo "FAIL: $*" >&2
  FAILURES=$((FAILURES + 1))
}

ROOT="$WORK/apps/gpui"
export HOME="$WORK/home" CONN_GPUI_DEV="$WORK/dev" CONN_DEV_CONNECT_WAIT=20 STARTED
unset CONN_GPUI_CONFIG_DIR
DEV="$CONN_GPUI_DEV"
BUNDLE="$ROOT/target/debug/Conn Dev.app"
# vm-run.sh sets its own PATH, which begins with this folder.
STUBS="$HOME/.cargo/bin"
mkdir -p "$ROOT/scripts" "$STUBS" "$DEV" "$BUNDLE/Contents/MacOS"
cp "$SCRIPTS"/{run-app,vm-run,automation-app,connect-dev-server}.sh "$ROOT/scripts/"
echo token > "$DEV/bearer"

# The app: with the default config directory it yields, as Conn does beside a running app. Else it
# listens on a port, publishes it and runs on.
cat > "$WORK/app.c" <<'C'
#include <arpa/inet.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
int main(void) {
  const char *port_file = getenv("CONN_GPUI_AUTOMATION"), *config = getenv("CONN_GPUI_CONFIG_DIR");
  if (port_file) {
    if (!config || !strcmp(config, "default")) return 0;
    struct sockaddr_in at = {.sin_family = AF_INET, .sin_addr.s_addr = htonl(INADDR_LOOPBACK)};
    socklen_t size = sizeof at;
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    if (bind(fd, (struct sockaddr *)&at, size) || listen(fd, 1)) return 1;
    getsockname(fd, (struct sockaddr *)&at, &size);
    FILE *out = fopen(port_file, "w");
    fprintf(out, "%d", ntohs(at.sin_port));
    fclose(out);
  }
  for (;;) pause();
}
C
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
env "${vars[@]}" "$bundle/Contents/MacOS/conn" > /dev/null 2>&1 &
echo $! >> "$STARTED"
STUB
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
