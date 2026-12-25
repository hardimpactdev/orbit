#!/usr/bin/env bash
# Checks dev-daily.sh in a scratch tree: it installs a real, verifiable bundle at CONN_APP_DEST,
# replaces an installed one, and leaves the destination as it was when a build fails, when
# `__eh_frame` is too large, when the destination is a symlink, another app or a folder without
# a bundle id, or when the install itself fails. What appears at the destination during the
# build, or replaces the bundle that was checked, is never replaced or deleted. A relative
# CARGO_TARGET_DIR is read against apps/gpui wherever the script is called from. The bundle
# ships no packaged web panels (they load from Orbit) and Bun builds nothing. The bundle
# declares the schemes in CONN_URL_SCHEMES, is registered with LaunchServices, and claims its
# schemes only when asked. Stub `cargo`, `size`, `security` and `bun` stand in for the builds (the
# stub bun's `-e` scripts run on the real pinned Bun); stub `lsregister` and `swift` keep scratch
# bundles out of LaunchServices; codesign is the real one, signing ad hoc.
# Needs macOS and Bun 1.4.3 (set CONN_BUN).
set -euo pipefail
SCRIPTS="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
[[ "$(uname -s)" == "Darwin" ]] || { echo "test-dev-daily.sh needs macOS" >&2; exit 1; }
PINNED_BUN=1.4.3
REAL_BUN="${CONN_BUN:-$(command -v bun || true)}"
if [[ -z "$REAL_BUN" || "$("$REAL_BUN" --version 2>/dev/null || true)" != "$PINNED_BUN" ]]; then
  echo "test-dev-daily.sh needs bun $PINNED_BUN; set CONN_BUN" >&2
  exit 1
fi
export REAL_BUN
WORK="$(mktemp -d)"
# One case makes part of its fixture read-only.
trap 'chmod -R u+w "$WORK" 2> /dev/null; rm -rf "$WORK"' EXIT

FAILURES=0
fail() {
  echo "FAIL: $*" >&2
  FAILURES=$((FAILURES + 1))
}

# Scratch layout: <repo>/apps/gpui/scripts/dev-daily.sh, one hosted panel source tree that must
# stay out of the bundle, stubs on PATH.
setup() {
  local repo="$WORK/$1"
  mkdir -p "$repo/apps/gpui/scripts" "$repo/apps/gpui/icons" "$repo/apps/gpui/panels/one" \
    "$repo/stubs" "$repo/out"
  cp "$SCRIPTS/dev-daily.sh" "$repo/apps/gpui/scripts/"
  : > "$repo/apps/gpui/icons/Conn.icns"
  printf '{ "name": "one", "packageManager": "bun@%s" }\n' "$PINNED_BUN" \
    > "$repo/apps/gpui/panels/one/package.json"
  : > "$repo/apps/gpui/panels/one/bun.lock"
  printf '{ "id": "panel-one", "entry": "dist/index.html" }\n' \
    > "$repo/apps/gpui/panels/one/conn-panel.json"
  mkdir -p "$repo/apps/gpui/panels/one/dist"
  printf '<!doctype html>' > "$repo/apps/gpui/panels/one/dist/index.html"
  # Stub cargo: records its args and cwd and writes a real Mach-O where the build would, so the
  # real codesign can sign it. STUB_CARGO_FAIL names the package whose build fails. The conn-app
  # build first runs $STUB_DURING_BUILD, which stands in for whatever changes the destination
  # while the real build runs.
  cat > "$repo/stubs/cargo" <<'STUB'
#!/usr/bin/env bash
echo "$PWD|${CONN_GIT_SHA-unset}|${CARGO_TARGET_DIR-unset}|$*" >> "$STUB_CARGO_LOG"
# As cargo does: a relative CARGO_TARGET_DIR is read against the folder cargo runs in.
target="${CARGO_TARGET_DIR:-$PWD/target}"
[[ "$target" == /* ]] || target="$PWD/$target"
case " $* " in
  *" -p conn-app "*) package=conn-app; outs=(conn) ;;
  *" -p conn-browser-panel -p conn-database "*) package=helpers; outs=(conn-browser-panel conn-database-helper) ;;
  *" -p conn-cef-host "*) package=conn-cef-host; outs=(conn-cef-host) ;;
  *" -p conn-panel-service "*) package=conn-panel-service; outs=(conn-panel-service) ;;
  *) exit 2 ;;
esac
[[ "${STUB_CARGO_FAIL:-}" != "$package" ]] || exit 101
if [[ "$package" == conn-app && -n "${STUB_DURING_BUILD:-}" ]]; then
  eval "$STUB_DURING_BUILD"
fi
mkdir -p "$target/dev-daily"
for out in "${outs[@]}"; do
  cp /usr/bin/true "$target/dev-daily/$out"
done
STUB
  cat > "$repo/stubs/size" <<'STUB'
#!/usr/bin/env bash
printf 'Segment __TEXT: 4096\n\tSection __text: 100\n\tSection __eh_frame: %s\n\ttotal 4096\n' "$STUB_EH_FRAME"
STUB
  # Stub bun: only the install's atomic rename may run, on the real Bun. Anything else, such as a
  # panel build, is recorded and fails.
  cat > "$repo/stubs/bun" <<'STUB'
#!/usr/bin/env bash
if [[ "$1" == "-e" ]]; then
  if [[ "$2" == *renameatx_np* && "$*" == *"$STUB_DEST" ]]; then
    [[ "${STUB_SWAP_FAILS:-0}" != "1" ]] || exit 1
    # Once, just before the rename and after the script's last check: another folder takes the
    # destination's place.
    if [[ "${STUB_SWAP_RACE:-0}" != "0" && ! -e "$STUB_DEST.raced-away" ]]; then
      mv "$STUB_DEST" "$STUB_DEST.raced-away"
      mkdir "$STUB_DEST"
      : > "$STUB_DEST/keep"
    elif [[ "${STUB_SWAP_RACE:-0}" == "2" && ! -e "$STUB_DEST.raced-again" ]]; then
      # And once more, just before the exchange that puts that folder back.
      mv "$STUB_DEST" "$STUB_DEST.raced-again"
      mkdir "$STUB_DEST"
      : > "$STUB_DEST/keep2"
    fi
    # The exchange happens, then the script is told to stop before it has looked at the result.
    if [[ "${STUB_SWAP_INTERRUPT:-0}" == "1" ]]; then
      "$REAL_BUN" "$@" || exit 1
      kill -TERM "$PPID"
      exit 0
    fi
  fi
  exec "$REAL_BUN" "$@"
fi
echo "$PWD|$*" >> "$STUB_BUN_LOG"
exit 1
STUB
  printf '#!/bin/sh\nexit 0\n' > "$repo/stubs/security"
  # Stub lsregister and swift: record what LaunchServices would be told. STUB_LS_FAIL and
  # STUB_SWIFT_FAIL make them fail.
  cat > "$repo/stubs/lsregister" <<'STUB'
#!/usr/bin/env bash
echo "lsregister $*" >> "$STUB_LS_LOG"
[[ "${STUB_LS_FAIL:-0}" != "1" ]]
STUB
  cat > "$repo/stubs/swift" <<'STUB'
#!/usr/bin/env bash
[[ -f "$1" ]] && grep -q LSSetDefaultHandlerForURLScheme "$1" || exit 3
shift
echo "claim $*" >> "$STUB_LS_LOG"
[[ "${STUB_SWIFT_FAIL:-0}" != "1" ]]
STUB
  chmod +x "$repo/stubs/"*
  echo "$repo"
}

# run_daily <repo> <dest> [VAR=value ...] [-- script args]: output lands in <repo>/out.log.
# Runs from $RUN_CWD when set.
RUN_CWD=""
run_daily() {
  local repo="$1" dest="$2"
  shift 2
  local extra=()
  while [[ $# -gt 0 && "$1" != "--" ]]; do
    extra+=("$1")
    shift
  done
  [[ $# -eq 0 ]] || shift
  (
  cd "${RUN_CWD:-$PWD}"
  env -u CARGO_TARGET_DIR -u CONN_BUN -u CONN_BUNDLE_ID -u CONN_DEV_ENTITLEMENTS \
    -u CONN_GPUI_EXTRA_FEATURES -u CONN_URL_SCHEMES -u CONN_CLAIM_URL_SCHEMES \
    CONN_LSREGISTER="$repo/stubs/lsregister" STUB_LS_LOG="$repo/ls.log" \
    PATH="$repo/stubs:$PATH" STUB_CARGO_LOG="$repo/cargo.log" \
    STUB_BUN_LOG="$repo/bun.log" STUB_EH_FRAME=1000 STUB_DEST="$dest" \
    CONN_DEV_SIGNING_IDENTITY=- CONN_APP_DEST="$dest" ${extra[@]+"${extra[@]}"} \
    "$repo/apps/gpui/scripts/dev-daily.sh" "$@" > "$repo/out.log" 2>&1
  )
}

leftovers() {
  find "$1" -maxdepth 1 -name '.conn-dev-daily.*' | head -1
}

# Without CONN_APP_DEST the script installs beside the release app, never at its path.
grep -qF 'DEST="${CONN_APP_DEST:-/Applications/Conn Dev.app}"' "$SCRIPTS/dev-daily.sh" \
  || fail "default destination: dev-daily.sh does not default to /Applications/Conn Dev.app"

# A first install: a real folder, the expected bundle, a signature that verifies.
repo="$(setup install)"
dest="$repo/out/Conn Dev.app"
if ! run_daily "$repo" "$dest"; then
  fail "install: dev-daily.sh failed: $(cat "$repo/out.log")"
else
  [[ -d "$dest" && ! -L "$dest" ]] || fail "install: $dest is not a real folder"
  [[ "$(tail -n 1 "$repo/out.log")" == "$dest" ]] || fail "install: last line is not the bundle path"
  for file in MacOS/conn MacOS/conn-browser-panel MacOS/conn-database-helper \
    MacOS/conn-panel-service Resources/icon.icns Info.plist; do
    [[ -f "$dest/Contents/$file" ]] || fail "install: missing Contents/$file"
  done
  [[ ! -e "$dest/Contents/Resources/panels" ]] \
    || fail "install: the bundle ships packaged panels: $(find "$dest/Contents/Resources/panels")"
  [[ ! -s "$repo/bun.log" ]] || fail "install: dev-daily.sh ran bun beyond the rename: $(cat "$repo/bun.log")"
  plist() { /usr/libexec/PlistBuddy -c "Print :$1" "$dest/Contents/Info.plist" 2>/dev/null; }
  [[ "$(plist CFBundleIdentifier)" == "dev.hardimpact.conn.dev" ]] || fail "install: wrong bundle id"
  [[ "$(plist CFBundleExecutable)" == "conn" ]] || fail "install: wrong executable"
  [[ "$(plist CFBundleName)" == "Conn Dev" ]] || fail "install: wrong bundle name"
  [[ "$(plist CFBundleDisplayName)" == "Conn Dev" ]] || fail "install: wrong display name"
  [[ "$(plist CFBundleIconFile)" == "icon.icns" ]] || fail "install: wrong icon file"
  # macOS hands `orbit-dev://` and `conn-dev://` links to the app that declares the schemes.
  [[ "$(plist CFBundleURLTypes:0:CFBundleURLSchemes:0)" == "orbit-dev" ]] \
    || fail "install: Info.plist does not declare the orbit-dev URL scheme first"
  [[ "$(plist CFBundleURLTypes:0:CFBundleURLSchemes:1)" == "conn-dev" ]] \
    || fail "install: Info.plist does not declare the conn-dev URL scheme"
  [[ "$(plist CFBundleURLTypes:0:CFBundleURLName)" == "dev.hardimpact.conn.dev" ]] \
    || fail "install: wrong URL type name"
  [[ -z "$(plist CFBundleURLTypes:0:CFBundleURLSchemes:2)" ]] \
    || fail "install: Info.plist declares more than orbit-dev and conn-dev by default"
  # An ordinary dev install never declares the production schemes.
  if /usr/libexec/PlistBuddy -c "Print :CFBundleURLTypes" "$dest/Contents/Info.plist" 2>/dev/null \
    | grep -Eqx '[[:space:]]*(orbit|conn)'; then
    fail "install: Info.plist declares a production URL scheme by default"
  fi
  # The bundle is registered again, and claims no scheme unless asked.
  [[ "$(cat "$repo/ls.log")" == "lsregister -f $dest" ]] \
    || fail "install: unexpected LaunchServices calls: $(cat "$repo/ls.log")"
  # Chromium's self-check hashes the canonical XML of the info dictionary (-67030 otherwise).
  plutil -convert xml1 -o - "$dest/Contents/Info.plist" | cmp -s - "$dest/Contents/Info.plist" \
    || fail "install: Info.plist is not in canonical XML form"
  codesign --verify --deep --strict "$dest" 2> "$repo/verify.log" \
    || fail "install: the bundle does not verify: $(cat "$repo/verify.log")"
  signed_id="$(codesign -dv "$dest" 2>&1 | sed -n 's/^Identifier=//p' || true)"
  [[ "$signed_id" == "dev.hardimpact.conn.dev" ]] || fail "install: signed as '$signed_id'"
  for pair in conn-browser-panel:browser-panel conn-database-helper:database-helper \
    conn-panel-service:panel-service; do
    signed_id="$(codesign -dv "$dest/Contents/MacOS/${pair%%:*}" 2>&1 | sed -n 's/^Identifier=//p' || true)"
    [[ "$signed_id" == "dev.hardimpact.conn.dev.${pair#*:}" ]] \
      || fail "install: ${pair%%:*} signed as '$signed_id'"
  done
  [[ -z "$(leftovers "$repo/out")" ]] || fail "install: staging folder left behind"
  # The scratch tree is no git checkout, so there is no commit to pass to the build.
  want="$repo/apps/gpui|unset|unset|build --profile dev-daily -p conn-app
$repo|unset|unset|build --profile dev-daily -p conn-browser-panel -p conn-database --bin conn-browser-panel --bin conn-database-helper
$repo/apps/gpui|unset|unset|build --profile dev-daily -p conn-cef-host --bin conn-cef-host
$repo/apps/gpui|unset|unset|build --profile dev-daily -p conn-panel-service --bin conn-panel-service"
  [[ "$(cat "$repo/cargo.log")" == "$want" ]] || fail "install: unexpected cargo calls: $(cat "$repo/cargo.log")"
  # The panel service carries no entitlements.
  [[ -z "$(codesign -d --entitlements - "$dest/Contents/MacOS/conn-panel-service" 2>/dev/null)" ]] \
    || fail "install: conn-panel-service carries entitlements"
  # The persistent CEF host is nested, an agent app of its own, and signed before Commander.
  host="$dest/Contents/Helpers/Conn CEF Host.app"
  [[ -x "$host/Contents/MacOS/conn-cef-host" ]] || fail "install: conn-cef-host is not nested"
  [[ ! -e "$dest/Contents/MacOS/conn-cef-helper" ]] || fail "install: a flat CEF helper ships"
  hplist() { /usr/libexec/PlistBuddy -c "Print :$1" "$host/Contents/Info.plist" 2>/dev/null; }
  [[ "$(hplist CFBundleIdentifier)" == "dev.hardimpact.conn.dev.cef-host" ]] || fail "install: wrong host bundle id"
  [[ "$(hplist CFBundleExecutable)" == "conn-cef-host" ]] || fail "install: wrong host executable"
  [[ "$(hplist LSUIElement)" == "true" ]] || fail "install: the host is not an agent app"
  [[ -z "$(hplist CFBundleURLTypes)" ]] || fail "install: the host declares URL schemes"
  plutil -convert xml1 -o - "$host/Contents/Info.plist" | cmp -s - "$host/Contents/Info.plist" \
    || fail "install: the host's Info.plist is not in canonical XML form"
  codesign --verify --strict "$host" 2> /dev/null || fail "install: the nested host does not verify"
  signed_id="$(codesign -dv "$host" 2>&1 | sed -n 's/^Identifier=//p' || true)"
  [[ "$signed_id" == "dev.hardimpact.conn.dev.cef-host" ]] || fail "install: host signed as '$signed_id'"

  # A second install replaces the bundle whole: nothing of the old one stays.
  : > "$dest/Contents/Resources/stale"
  if ! run_daily "$repo" "$dest"; then
    fail "reinstall: dev-daily.sh failed: $(cat "$repo/out.log")"
  fi
  [[ ! -e "$dest/Contents/Resources/stale" ]] || fail "reinstall: the old bundle's files remain"
  codesign --verify --deep --strict "$dest" 2> /dev/null || fail "reinstall: the bundle does not verify"
  [[ -z "$(leftovers "$repo/out")" ]] || fail "reinstall: staging folder left behind"

  # `--run` ends as the installed binary (here a copy of /usr/bin/true).
  run_daily "$repo" "$dest" -- --run || fail "--run: the installed binary did not run: $(cat "$repo/out.log")"
  [[ "$(tail -n 1 "$repo/out.log")" != "$dest" ]] || fail "--run: printed the path instead of running the app"

  # The daily app from before the rename beside it is named, and stays as it is.
  ! grep -q "old daily app" "$repo/out.log" || fail "old daily app: a warning without one"
  mkdir -p "$repo/out/Conn.app/Contents"
  printf '<?xml version="1.0" encoding="UTF-8"?>\n<plist version="1.0"><dict><key>CFBundleIdentifier</key><string>com.nckrtl.conn.dev</string></dict></plist>\n' \
    > "$repo/out/Conn.app/Contents/Info.plist"
  cp -R "$repo/out/Conn.app" "$repo/old-daily.app"
  run_daily "$repo" "$dest" || fail "old daily app: dev-daily.sh failed: $(cat "$repo/out.log")"
  grep -q "warning: $repo/out/Conn.app is the old daily app" "$repo/out.log" \
    || fail "old daily app: no warning: $(cat "$repo/out.log")"
  diff -r "$repo/old-daily.app" "$repo/out/Conn.app" > /dev/null || fail "old daily app: it changed"
  rm -r "$repo/out/Conn.app"

  # CONN_URL_SCHEMES names the schemes: the bundle declares each, in order, and claims them.
  schemes="$repo/out/Schemes.app"
  schemes_plist() { /usr/libexec/PlistBuddy -c "Print :CFBundleURLTypes:0:CFBundleURLSchemes:$1" "$schemes/Contents/Info.plist" 2>/dev/null; }
  : > "$repo/ls.log"
  if ! run_daily "$repo" "$schemes" "CONN_URL_SCHEMES=conn  conn-dev"; then
    fail "schemes: dev-daily.sh failed: $(cat "$repo/out.log")"
  else
    [[ "$(schemes_plist 0)|$(schemes_plist 1)|$(schemes_plist 2)" == "conn|conn-dev|" ]] \
      || fail "schemes: Info.plist declares '$(schemes_plist 0)|$(schemes_plist 1)|$(schemes_plist 2)'"
    plutil -lint "$schemes/Contents/Info.plist" > /dev/null || fail "schemes: Info.plist is not valid"
    codesign --verify --deep --strict "$schemes" 2> /dev/null || fail "schemes: the bundle does not verify"
    [[ "$(cat "$repo/ls.log")" == "lsregister -f $schemes
claim dev.hardimpact.conn.dev conn conn-dev" ]] || fail "schemes: unexpected LaunchServices calls: $(cat "$repo/ls.log")"
  fi
  # CONN_CLAIM_URL_SCHEMES=0 only declares them.
  : > "$repo/ls.log"
  run_daily "$repo" "$schemes" "CONN_URL_SCHEMES=conn" CONN_CLAIM_URL_SCHEMES=0 \
    || fail "schemes without claim: dev-daily.sh failed: $(cat "$repo/out.log")"
  [[ "$(schemes_plist 0)|$(schemes_plist 1)" == "conn|" ]] || fail "schemes without claim: wrong schemes"
  [[ "$(cat "$repo/ls.log")" == "lsregister -f $schemes" ]] \
    || fail "schemes without claim: unexpected LaunchServices calls: $(cat "$repo/ls.log")"
  # CONN_CLAIM_URL_SCHEMES=1 claims the default schemes, and only the dev ones.
  : > "$repo/ls.log"
  run_daily "$repo" "$schemes" CONN_CLAIM_URL_SCHEMES=1 \
    || fail "claim default: dev-daily.sh failed: $(cat "$repo/out.log")"
  grep -qx "claim dev.hardimpact.conn.dev orbit-dev conn-dev" "$repo/ls.log" \
    || fail "claim default: orbit-dev and conn-dev were not claimed: $(cat "$repo/ls.log")"
  # Naming the production schemes claims them, so only an explicit opt-in takes `orbit://`.
  : > "$repo/ls.log"
  run_daily "$repo" "$schemes" "CONN_URL_SCHEMES=orbit conn orbit-dev conn-dev" \
    || fail "claim production: dev-daily.sh failed: $(cat "$repo/out.log")"
  [[ "$(schemes_plist 0)|$(schemes_plist 1)|$(schemes_plist 2)|$(schemes_plist 3)|$(schemes_plist 4)" \
    == "orbit|conn|orbit-dev|conn-dev|" ]] || fail "claim production: wrong schemes"
  grep -qx "claim dev.hardimpact.conn.dev orbit conn orbit-dev conn-dev" "$repo/ls.log" \
    || fail "claim production: the named schemes were not claimed: $(cat "$repo/ls.log")"
  # LaunchServices failing never undoes the install; the script warns.
  run_daily "$repo" "$schemes" "CONN_URL_SCHEMES=conn" STUB_LS_FAIL=1 STUB_SWIFT_FAIL=1 \
    || fail "LaunchServices failures: dev-daily.sh failed: $(cat "$repo/out.log")"
  grep -q "warning: lsregister could not register" "$repo/out.log" \
    || fail "LaunchServices failures: no lsregister warning: $(cat "$repo/out.log")"
  grep -q "warning: not every URL scheme was claimed" "$repo/out.log" \
    || fail "LaunchServices failures: no claim warning: $(cat "$repo/out.log")"
  [[ "$(tail -n 1 "$repo/out.log")" == "$schemes" ]] || fail "LaunchServices failures: last line is not the bundle path"
  # A bad scheme list or claim flag is refused before anything builds.
  cp -R "$schemes" "$repo/schemes-before.app"
  for bad in "CONN_URL_SCHEMES=" "CONN_URL_SCHEMES=Conn" "CONN_URL_SCHEMES=conn://" \
    "CONN_URL_SCHEMES=conn https" "CONN_URL_SCHEMES=1conn" "CONN_URL_SCHEMES=conn</string>" \
    $'CONN_URL_SCHEMES=conn\nconn-dev' $'CONN_URL_SCHEMES=conn\nhttp' $'CONN_URL_SCHEMES=conn\r' \
    "CONN_CLAIM_URL_SCHEMES=yes"; do
    calls="$(wc -l < "$repo/cargo.log")"
    if run_daily "$repo" "$schemes" "$bad"; then
      fail "$bad: dev-daily.sh succeeded"
    elif ! grep -q "CONN_URL_SCHEMES\|CONN_CLAIM_URL_SCHEMES" "$repo/out.log"; then
      fail "$bad: no clear message: $(cat "$repo/out.log")"
    fi
    [[ "$(wc -l < "$repo/cargo.log")" == "$calls" ]] || fail "$bad: built before refusing"
    diff -r "$repo/schemes-before.app" "$schemes" > "$repo/diff.log" 2>&1 \
      || fail "$bad: the installed bundle changed: $(cat "$repo/diff.log")"
  done

  # Each failure below must leave this installed bundle exactly as it is.
  cp -R "$dest" "$repo/before.app"
  unchanged() {
    diff -r "$repo/before.app" "$dest" > "$repo/diff.log" 2>&1 \
      || fail "$1: the installed bundle changed: $(cat "$repo/diff.log")"
    [[ -z "$(leftovers "$repo/out")" ]] || fail "$1: staging folder left behind"
  }
  for package in conn-app helpers; do
    if run_daily "$repo" "$dest" "STUB_CARGO_FAIL=$package"; then
      fail "failed $package build: dev-daily.sh succeeded"
    fi
    unchanged "failed $package build"
  done
  if run_daily "$repo" "$dest" STUB_EH_FRAME=16777216; then
    fail "large __eh_frame: dev-daily.sh succeeded"
  elif ! grep -q "__eh_frame is 16777216 bytes" "$repo/out.log"; then
    fail "large __eh_frame: no clear message: $(cat "$repo/out.log")"
  fi
  unchanged "large __eh_frame"
  if run_daily "$repo" "$dest" STUB_SWAP_FAILS=1; then
    fail "failed install: dev-daily.sh succeeded"
  elif ! grep -q "could not install $dest; it is unchanged" "$repo/out.log"; then
    fail "failed install: no clear message: $(cat "$repo/out.log")"
  fi
  unchanged "failed install"
  if run_daily "$repo" "$dest" CONN_BUNDLE_ID=com.example.other; then
    fail "other app: dev-daily.sh replaced an app with another bundle id"
  elif ! grep -q "is dev.hardimpact.conn.dev, not com.example.other" "$repo/out.log"; then
    fail "other app: no clear message: $(cat "$repo/out.log")"
  fi
  unchanged "other app"
  # The release app Orbit installs, or a development bundle from before the rename, at the
  # destination: neither is ever replaced.
  for id in dev.hardimpact.conn com.nckrtl.conn.dev; do
    other="$repo/out/$id.app"
    cp -R "$dest" "$other"
    /usr/libexec/PlistBuddy -c "Set :CFBundleIdentifier $id" "$other/Contents/Info.plist"
    if run_daily "$repo" "$other"; then
      fail "$id: dev-daily.sh replaced an unrelated app"
    elif ! grep -q "is $id, not dev.hardimpact.conn.dev" "$repo/out.log"; then
      fail "$id: no clear message: $(cat "$repo/out.log")"
    fi
    [[ "$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' "$other/Contents/Info.plist")" == "$id" ]] \
      || fail "$id: the app changed"
  done

  # A symlink at the destination is refused before anything builds, and the link stays.
  ln -s "$dest" "$repo/out/Link.app"
  calls="$(wc -l < "$repo/cargo.log")"
  if run_daily "$repo" "$repo/out/Link.app"; then
    fail "symlink: dev-daily.sh installed through a symlink"
  elif ! grep -q "is a symlink" "$repo/out.log"; then
    fail "symlink: no clear message: $(cat "$repo/out.log")"
  fi
  [[ -L "$repo/out/Link.app" ]] || fail "symlink: the link was replaced"
  [[ "$(wc -l < "$repo/cargo.log")" == "$calls" ]] || fail "symlink: built before refusing"
  unchanged "symlink"

  # Only a bundle that states this exact id is replaced. A folder without Info.plist, a bundle
  # whose Info.plist has no id and one with an empty id are all refused before anything builds.
  mkdir -p "$repo/out/Data.app" "$repo/out/NoId.app/Contents" "$repo/out/EmptyId.app/Contents" \
    "$repo/out/Empty.app"
  : > "$repo/out/Data.app/keep"
  printf '<?xml version="1.0" encoding="UTF-8"?>\n<plist version="1.0"><dict><key>CFBundleName</key><string>Mine</string></dict></plist>\n' \
    > "$repo/out/NoId.app/Contents/Info.plist"
  printf '<?xml version="1.0" encoding="UTF-8"?>\n<plist version="1.0"><dict><key>CFBundleIdentifier</key><string></string></dict></plist>\n' \
    > "$repo/out/EmptyId.app/Contents/Info.plist"
  for name in Data NoId EmptyId Empty; do
    other="$repo/out/$name.app"
    rm -rf "$repo/other-before.app"
    cp -R "$other" "$repo/other-before.app"
    calls="$(wc -l < "$repo/cargo.log")"
    if run_daily "$repo" "$other"; then
      fail "$name.app: dev-daily.sh replaced a folder that does not state the bundle id"
    elif ! grep -q "has no bundle id" "$repo/out.log"; then
      fail "$name.app: no clear message: $(cat "$repo/out.log")"
    fi
    diff -r "$repo/other-before.app" "$other" > "$repo/diff.log" 2>&1 \
      || fail "$name.app: the folder changed: $(cat "$repo/diff.log")"
    [[ "$(wc -l < "$repo/cargo.log")" == "$calls" ]] || fail "$name.app: built before refusing"
  done
  unchanged "no bundle id"

  # The build takes minutes. Whatever is at the destination after it is replaced only when it is
  # the very folder that was checked before it.
  # Nothing was there, and a folder appears during the build: it stays, with its contents.
  appeared="$repo/out/Appeared.app"
  if run_daily "$repo" "$appeared" "STUB_DURING_BUILD=mkdir '$appeared' && : > '$appeared/keep'"; then
    fail "appeared during build: dev-daily.sh installed over a folder it never checked"
  elif ! grep -q "something is there that was not before the build" "$repo/out.log"; then
    fail "appeared during build: no clear message: $(cat "$repo/out.log")"
  fi
  [[ "$(ls -A "$appeared")" == "keep" ]] || fail "appeared during build: the folder changed: $(ls -A "$appeared")"
  [[ -z "$(leftovers "$repo/out")" ]] || fail "appeared during build: staging folder left behind"
  # The same with an empty folder, which a plain rename would silently replace.
  appeared="$repo/out/AppearedEmpty.app"
  if run_daily "$repo" "$appeared" "STUB_DURING_BUILD=mkdir '$appeared'"; then
    fail "empty folder appeared during build: dev-daily.sh replaced it"
  fi
  [[ -d "$appeared" && -z "$(ls -A "$appeared")" ]] || fail "empty folder appeared during build: it changed"

  # An installed bundle is replaced during the build: by a folder without the bundle id, by a
  # symlink, and by another copy of the same app (same id, another folder). None is touched.
  for case in unowned symlink copy; do
    raced="$repo/out/Raced-$case.app"
    cp -R "$dest" "$raced"
    case "$case" in
      unowned) during="mv '$raced' '$raced.first' && mkdir '$raced' && : > '$raced/keep'" ;;
      symlink) during="mv '$raced' '$raced.first' && ln -s '$raced.first' '$raced'" ;;
      copy) during="mv '$raced' '$raced.first' && cp -R '$raced.first' '$raced' && : > '$raced/Contents/Resources/keep'" ;;
    esac
    if run_daily "$repo" "$raced" "STUB_DURING_BUILD=$during"; then
      fail "replaced during build ($case): dev-daily.sh installed over a folder it never checked"
    elif ! grep -Eq "changed during the build|was replaced by another folder during the build" "$repo/out.log"; then
      fail "replaced during build ($case): no clear message: $(cat "$repo/out.log")"
    fi
    case "$case" in
      unowned) [[ "$(ls -A "$raced")" == "keep" ]] || fail "replaced during build ($case): the folder changed" ;;
      symlink) [[ -L "$raced" ]] || fail "replaced during build ($case): the link is gone" ;;
      copy) [[ -f "$raced/Contents/Resources/keep" ]] || fail "replaced during build ($case): the other copy was replaced" ;;
    esac
    diff -r "$repo/before.app" "$raced.first" > "$repo/diff.log" 2>&1 \
      || fail "replaced during build ($case): the first bundle changed: $(cat "$repo/diff.log")"
    [[ -z "$(leftovers "$repo/out")" ]] || fail "replaced during build ($case): staging folder left behind"
  done

  # The destination is replaced after the last check, in the instant before the exchange. The
  # exchange then moves a folder nobody checked into staging; it must go back, not be deleted.
  raced="$repo/out/Raced-late.app"
  cp -R "$dest" "$raced"
  if run_daily "$repo" "$raced" STUB_SWAP_RACE=1; then
    fail "replaced during install: dev-daily.sh deleted a folder it never checked"
  elif ! grep -q "was replaced by another folder during the install; it is unchanged" "$repo/out.log"; then
    fail "replaced during install: no clear message: $(cat "$repo/out.log")"
  fi
  [[ "$(ls -A "$raced")" == "keep" ]] || fail "replaced during install: the folder was not put back: $(ls -A "$raced" 2>&1)"
  [[ -z "$(leftovers "$repo/out")" ]] || fail "replaced during install: staging folder left behind"
  unchanged "replaced during install"

  # A second folder takes the destination just before the first one is put back. The exchange
  # then displaces that second folder into staging: staging is kept, never deleted.
  raced="$repo/out/Raced-twice.app"
  cp -R "$dest" "$raced"
  if run_daily "$repo" "$raced" STUB_SWAP_RACE=2; then
    fail "replaced twice: dev-daily.sh succeeded"
  fi
  kept="$(leftovers "$repo/out")"
  if [[ -z "$kept" || ! -f "$kept/Raced-twice.app/keep2" ]]; then
    fail "replaced twice: the displaced folder was deleted: $(cat "$repo/out.log")"
  elif ! grep -q "replaced twice during the install; what the last exchange displaced is kept at $kept/Raced-twice.app" "$repo/out.log"; then
    fail "replaced twice: the message does not name the kept folder: $(cat "$repo/out.log")"
  fi
  [[ "$(ls -A "$raced")" == "keep" ]] || fail "replaced twice: the first folder was not put back: $(ls -A "$raced" 2>&1)"
  [[ -z "$kept" ]] || rm -rf "$kept"

  # The script is interrupted right after the exchange, before it has identified what it
  # displaced: staging, here holding the previous bundle, is kept.
  raced="$repo/out/Interrupted.app"
  cp -R "$dest" "$raced"
  status=0
  run_daily "$repo" "$raced" STUB_SWAP_INTERRUPT=1 || status=$?
  [[ "$status" == "143" ]] || fail "interrupted: exit status $status, not 143: $(cat "$repo/out.log")"
  kept="$(leftovers "$repo/out")"
  if [[ -z "$kept" ]]; then
    fail "interrupted: staging was deleted before its content was identified"
  else
    diff -r "$repo/before.app" "$kept/Interrupted.app" > "$repo/diff.log" 2>&1 \
      || fail "interrupted: the displaced bundle changed: $(cat "$repo/diff.log")"
    grep -q "dev-daily: $kept is kept" "$repo/out.log" \
      || fail "interrupted: the message does not name the kept folder: $(cat "$repo/out.log")"
    rm -rf "$kept"
  fi
  codesign --verify --deep --strict "$raced" 2> /dev/null \
    || fail "interrupted: the destination is not a complete bundle"

  # The previous bundle cannot be deleted whole (a read-only folder inside it). The install is
  # done all the same: the new bundle stays, and the half-deleted old one is never put back.
  locked="$repo/out/Locked.app"
  cp -R "$dest" "$locked"
  mkdir "$locked/Contents/Resources/locked"
  : > "$locked/Contents/Resources/locked/file"
  chmod 555 "$locked/Contents/Resources/locked"
  if run_daily "$repo" "$locked"; then
    fail "undeletable previous bundle: dev-daily.sh reported success with staging left behind"
  fi
  kept="$(leftovers "$repo/out")"
  if [[ -e "$locked/Contents/Resources/locked" ]]; then
    fail "undeletable previous bundle: the half-deleted old bundle was put back over the new one"
  fi
  codesign --verify --deep --strict "$locked" 2> /dev/null \
    || fail "undeletable previous bundle: the destination is not the complete new bundle"
  if [[ -z "$kept" || ! -f "$kept/Locked.app/Contents/Resources/locked/file" ]]; then
    fail "undeletable previous bundle: what could not be deleted is not in staging"
  elif ! grep -q "installed $locked, but could not remove the previous bundle at $kept" "$repo/out.log"; then
    fail "undeletable previous bundle: the message does not name the staging folder: $(cat "$repo/out.log")"
  fi
  if [[ -n "$kept" ]]; then
    chmod -R u+w "$kept"
    rm -rf "$kept"
  fi

  # A relative CARGO_TARGET_DIR means apps/gpui/<dir>, also when the script is called from
  # another folder that holds an older build under the same relative path.
  mkdir -p "$repo/elsewhere/rel-target/dev-daily"
  for binary in conn conn-database-helper conn-browser-panel; do
    cp /bin/echo "$repo/elsewhere/rel-target/dev-daily/$binary"
  done
  : > "$repo/cargo.log"
  RUN_CWD="$repo/elsewhere"
  if ! run_daily "$repo" "$repo/out/Rel.app" CARGO_TARGET_DIR=rel-target; then
    fail "relative target dir: dev-daily.sh failed: $(cat "$repo/out.log")"
  else
    for binary in conn conn-database-helper conn-browser-panel; do
      # The stale binaries are copies of /bin/echo; the built ones print nothing.
      [[ -z "$("$repo/out/Rel.app/Contents/MacOS/$binary" stale)" ]] \
        || fail "relative target dir: installed the stale $binary from the caller's folder"
    done
    [[ -x "$repo/apps/gpui/rel-target/dev-daily/conn" ]] \
      || fail "relative target dir: conn was not built under apps/gpui/rel-target"
    [[ ! -e "$repo/apps/gpui/rel-target/dev-daily/bundled-panels" ]] \
      || fail "relative target dir: panels were staged under apps/gpui/rel-target"
    [[ ! -e "$repo/out/Rel.app/Contents/Resources/panels" ]] \
      || fail "relative target dir: the bundle ships packaged panels"
    [[ "$(cut -d'|' -f3 "$repo/cargo.log" | sort -u)" == "$repo/apps/gpui/rel-target" ]] \
      || fail "relative target dir: cargo did not get one absolute target dir: $(cat "$repo/cargo.log")"
  fi
  RUN_CWD=""
fi

if [[ "$FAILURES" -gt 0 ]]; then
  echo "$FAILURES dev-daily.sh check(s) failed" >&2
  exit 1
fi
echo "dev-daily.sh checks passed"
