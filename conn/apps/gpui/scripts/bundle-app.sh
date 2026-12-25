#!/usr/bin/env bash
# Wraps a built conn-app binary in a macOS .app bundle so it launches like a normal app (Dock
# icon, activation, keyboard focus, `orbit://` and `conn://` URLs) and, in default signed mode,
# signs it locally with team `9SVJ4SYB9B` and no Hardened Runtime, in both `debug` and `release`.
# Vault's Connected Apps XPC service checks that signature: only a Debug Vault answers such a
# development-signed bundle, and Conn trusts a Debug Vault because it is not itself a Hardened
# Runtime Developer ID build (`conn-vault-xpc` reads Conn's own signature, not the Cargo profile).
# A production Vault answers only the notarized release `dev.hardimpact.conn`, so these bundles show
# Vault as unavailable there.
#
#   scripts/bundle-app.sh [debug|release] [--install]
#   scripts/bundle-app.sh --unsigned-release --version <semver> --commit <40-hex-sha> [--cef-version <cef> --cef-archive-sha256 <64-hex> --cef-archive-bytes <int>] [--out <dir>] [--zip <archive.zip>]
#   scripts/bundle-app.sh release --unsigned --version <semver> --commit <40-hex-sha> [--cef-version <cef> --cef-archive-sha256 <64-hex> --cef-archive-bytes <int>] [--out <dir>] [--zip <archive.zip>]
#
# Default mode signs the assembled bundle locally (`--timestamp=none`, no hardened runtime), inside
# out: the nested `Contents/Helpers/Conn CEF Host.app` (a development `conn-cef-host`, which is
# its own CEF helper) before Commander's binaries and the outer bundle. It makes
# `Conn.app` for `release` and `Conn Dev.app` for `debug`, so release and dev bundles
# never share a path. Release bundles declare the `orbit` and `conn` URL schemes, debug bundles
# `orbit-dev` and `conn-dev`; `conn` stays declared so older links keep opening. With
# `--install` (or `CONN_INSTALL_APPLICATIONS=1`), it installs the signed
# bundle to `/Applications/<bundle>`, a regular, fully launched GUI app that Vault can verify on
# disk. It replaces only a real folder whose Info.plist states the same bundle id, and refuses
# anything else before it builds. `CONN_INSTALL_DIR` names another folder than `/Applications`.
# Override signing with `CONN_DEV_SIGNING_IDENTITY`
# (`-` forces ad-hoc signing).
#
# Unsigned release assembly (`--unsigned-release` or `release --unsigned`) builds a clean,
# unsigned `Conn.app` (`CFBundleIdentifier=dev.hardimpact.conn`, URL schemes `orbit` and
# `conn`) in a fresh staging tree for Orbit's `macos.app_sign` signing contract:
#   - requires the `release` profile, an approved semver `--version`, and an exact 40-character
#     lowercase hex `--commit`, and refuses `--install` or non-release `CONN_BUNDLE_ID`;
#   - sets `CFBundleShortVersionString` to `--version` and records `--commit` in `OrbitSourceCommit`
#     in `Contents/Info.plist` (default signed mode is unchanged);
#   - when all three verified Chromium release pin arguments are supplied (`--cef-version`,
#     `--cef-archive-sha256`, `--cef-archive-bytes`), records `OrbitCefVersion` (string),
#     `OrbitCefArchiveSha256` (string), and `OrbitCefArchiveBytes` (integer) in `Info.plist`
#     (never a user-supplied URL; partial pin arguments are refused; omitting all three produces
#     a bootstrap readiness-only bundle that is never signable for production distribution);
#   - builds and requires Commander's two helpers (`conn-browser-panel`, `conn-database-helper`)
#     and the persistent CEF host, assembled as the nested
#     `Contents/Helpers/Conn CEF Host.app` (`dev.hardimpact.conn.cef-host`, `LSUIElement`, the same
#     `OrbitSourceCommit` and `OrbitCef*` pins, no URL schemes) holding `conn-cef-host` and the
#     CEF helpers `conn-cef-helper` and `conn-cef-renderer`, staged byte-identically from
#     `-p conn-web --features cef --bin conn-cef-helper`; Commander's own `Contents/MacOS` holds
#     exactly `conn`, `conn-browser-panel`, `conn-database-helper` and the persistent
#     web-panel service `conn-panel-service` (built with `CONN_WEB_OFFICIAL_RELEASE=1`, signed
#     later as `dev.hardimpact.conn.panel-service` with no entitlements), and links no CEF;
#   - never runs `codesign` or `security` and guarantees no `Contents/_CodeSignature`;
#   - normalizes Unix modes (`0755` dirs and approved executables, `0644` all other files) and
#     rejects symlinks, AppleDouble/resource-fork entries, any nested bundle but the CEF host, and
#     dylibs;
#   - writes `<out>/Conn.app` (default `target/release/unsigned`) and/or packages a clean
#     resource-fork-free ZIP at `--zip <archive.zip>` via
#     `ditto -c -k --keepParent --norsrc --noextattr --noacl`.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
REPO_ROOT="$(cd "$ROOT/../.." && pwd)"

die() {
  echo "bundle-app: $*" >&2
  exit 1
}

usage() {
  cat >&2 <<'USAGE'
usage:
  scripts/bundle-app.sh [debug|release] [--install]
  scripts/bundle-app.sh --unsigned-release --version <semver> --commit <40-hex-sha> [--cef-version <cef> --cef-archive-sha256 <64-hex> --cef-archive-bytes <int>] [--out <dir>] [--zip <archive.zip>]
  scripts/bundle-app.sh release --unsigned --version <semver> --commit <40-hex-sha> [--cef-version <cef> --cef-archive-sha256 <64-hex> --cef-archive-bytes <int>] [--out <dir>] [--zip <archive.zip>]
USAGE
}

PROFILE=""
INSTALL=0
UNSIGNED=0
UNSIGNED_IMPLIED_RELEASE=0
OUT_DIR=""
ZIP_OUT=""
RELEASE_VERSION=""
RELEASE_COMMIT=""
CEF_VERSION=""
CEF_ARCHIVE_SHA256=""
CEF_ARCHIVE_BYTES=""
CEF_PIN_PRESENT=0

while (($#)); do
  case "$1" in
    debug | release)
      [[ -z "$PROFILE" ]] || die "unexpected extra profile argument '$1' (already '$PROFILE')"
      PROFILE="$1"
      shift
      ;;
    --install)
      INSTALL=1
      shift
      ;;
    --unsigned)
      UNSIGNED=1
      shift
      ;;
    --unsigned-release)
      UNSIGNED=1
      UNSIGNED_IMPLIED_RELEASE=1
      shift
      ;;
    --out)
      [[ $# -ge 2 && -n "${2:-}" ]] || die "--out requires a directory path"
      OUT_DIR="$2"
      shift 2
      ;;
    --zip)
      [[ $# -ge 2 && -n "${2:-}" ]] || die "--zip requires a .zip file path"
      ZIP_OUT="$2"
      shift 2
      ;;
    --version)
      [[ $# -ge 2 && -n "${2:-}" ]] || die "--version requires a semantic version"
      RELEASE_VERSION="$2"
      shift 2
      ;;
    --commit)
      [[ $# -ge 2 && -n "${2:-}" ]] || die "--commit requires a 40-character lowercase hex commit SHA"
      RELEASE_COMMIT="$2"
      shift 2
      ;;
    --cef-version)
      [[ $# -ge 2 && -n "${2:-}" ]] || die "--cef-version requires a full pinned CEF version"
      CEF_VERSION="$2"
      shift 2
      ;;
    --cef-archive-sha256)
      [[ $# -ge 2 && -n "${2:-}" ]] || die "--cef-archive-sha256 requires a 64-character lowercase hex SHA-256"
      CEF_ARCHIVE_SHA256="$2"
      shift 2
      ;;
    --cef-archive-bytes)
      [[ $# -ge 2 && -n "${2:-}" ]] || die "--cef-archive-bytes requires a positive integer byte size"
      CEF_ARCHIVE_BYTES="$2"
      shift 2
      ;;
    -h | --help)
      usage
      exit 0
      ;;
    *)
      usage
      die "unknown argument '$1'"
      ;;
  esac
done

SEMVER_PATTERN='^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(-[0-9A-Za-z-]+(\.[0-9A-Za-z-]+)*)?$'
COMMIT_PATTERN='^[0-9a-f]{40}$'
CEF_VERSION_PATTERN='^[0-9]+\.[0-9]+\.[0-9]+\+g[0-9a-f]{7,}\+chromium-[0-9]+\.[0-9]+\.[0-9]+\.[0-9]+$'
SHA256_PATTERN='^[0-9a-f]{64}$'
POS_INT_PATTERN='^[1-9][0-9]*$'

if [[ "$UNSIGNED" == "1" ]]; then
  if [[ -z "$PROFILE" && "$UNSIGNED_IMPLIED_RELEASE" == "1" ]]; then
    PROFILE="release"
  fi
  [[ "$PROFILE" == "release" ]] || die "unsigned release assembly requires the release profile (got '${PROFILE:-debug}')"
  if [[ "$INSTALL" == "1" || "${CONN_INSTALL_APPLICATIONS:-0}" == "1" ]]; then
    die "unsigned release assembly cannot be combined with --install or CONN_INSTALL_APPLICATIONS=1"
  fi
  if [[ -n "${CONN_BUNDLE_ID:-}" && "$CONN_BUNDLE_ID" != "dev.hardimpact.conn" ]]; then
    die "unsigned release assembly requires bundle id dev.hardimpact.conn (got '$CONN_BUNDLE_ID')"
  fi
  if [[ -z "$RELEASE_VERSION" ]]; then
    die "unsigned release assembly requires --version <semver>"
  fi
  if (( ${#RELEASE_VERSION} > 64 )) || [[ ! "$RELEASE_VERSION" =~ $SEMVER_PATTERN ]]; then
    die "--version '$RELEASE_VERSION' must be a valid semantic version (1..64 chars, e.g. 0.1.0 or 0.1.0-rc.1)"
  fi
  if [[ -z "$RELEASE_COMMIT" ]]; then
    die "unsigned release assembly requires --commit <40-hex-sha>"
  fi
  if [[ ! "$RELEASE_COMMIT" =~ $COMMIT_PATTERN ]]; then
    die "--commit '$RELEASE_COMMIT' must be a full 40-character lowercase hexadecimal Git SHA"
  fi
  if [[ -n "$CEF_VERSION" || -n "$CEF_ARCHIVE_SHA256" || -n "$CEF_ARCHIVE_BYTES" ]]; then
    if [[ -z "$CEF_VERSION" || -z "$CEF_ARCHIVE_SHA256" || -z "$CEF_ARCHIVE_BYTES" ]]; then
      die "--cef-version, --cef-archive-sha256, and --cef-archive-bytes must all be provided together"
    fi
    if [[ ! "$CEF_VERSION" =~ $CEF_VERSION_PATTERN ]]; then
      die "--cef-version '$CEF_VERSION' must be a full pinned CEF version (e.g. 156.0.26+g8ea0c73+chromium-156.0.8078.88)"
    fi
    if [[ ! "$CEF_ARCHIVE_SHA256" =~ $SHA256_PATTERN ]]; then
      die "--cef-archive-sha256 '$CEF_ARCHIVE_SHA256' must be a 64-character lowercase hex SHA-256 digest"
    fi
    if [[ ! "$CEF_ARCHIVE_BYTES" =~ $POS_INT_PATTERN ]]; then
      die "--cef-archive-bytes '$CEF_ARCHIVE_BYTES' must be a positive integer byte size"
    fi
    if (( CEF_ARCHIVE_BYTES < 140000000 || CEF_ARCHIVE_BYTES > 268435456 )); then
      die "--cef-archive-bytes '$CEF_ARCHIVE_BYTES' must be between 140000000 and 268435456 bytes"
    fi
    CEF_PIN_PRESENT=1
  fi
  if [[ -n "$OUT_DIR" ]]; then
    OUT_DIR="${OUT_DIR%/}"
    [[ -n "$OUT_DIR" ]] || die "--out cannot be '/'"
    [[ ! -f "$OUT_DIR" && ! -L "$OUT_DIR" ]] || die "--out '$OUT_DIR' must be a directory path"
  fi
  if [[ -n "$ZIP_OUT" ]]; then
    [[ "$ZIP_OUT" == *.zip ]] || die "--zip '$ZIP_OUT' must end with .zip"
    [[ ! -d "$ZIP_OUT" && ! -L "$ZIP_OUT" ]] || die "--zip '$ZIP_OUT' must be a regular file path"
  fi
else
  PROFILE="${PROFILE:-debug}"
  if [[ "${CONN_INSTALL_APPLICATIONS:-0}" == "1" ]]; then
    INSTALL=1
  fi
  if [[ -n "$OUT_DIR" || -n "$ZIP_OUT" || -n "$RELEASE_VERSION" || -n "$RELEASE_COMMIT" || -n "$CEF_VERSION" || -n "$CEF_ARCHIVE_SHA256" || -n "$CEF_ARCHIVE_BYTES" ]]; then
    die "--out, --zip, --version, --commit, and --cef-* are only supported with --unsigned-release or 'release --unsigned'"
  fi
fi

# Anchor relative CARGO_TARGET_DIR at apps/gpui (matching dev-daily.sh) so lookups stay consistent
# across the apps/gpui and repo-root workspaces.
if [[ -n "${CARGO_TARGET_DIR:-}" && "$CARGO_TARGET_DIR" != /* ]]; then
  export CARGO_TARGET_DIR="$ROOT/$CARGO_TARGET_DIR"
fi
TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"

BIN="$TARGET_DIR/$PROFILE/conn"
if [[ ! -x "$BIN" && "$TARGET_DIR" != "$ROOT/target" && -x "$ROOT/target/$PROFILE/conn" ]]; then
  BIN="$ROOT/target/$PROFILE/conn"
fi
TEAM_ID="${CONN_APPLE_TEAM_ID:-9SVJ4SYB9B}"

if [[ "$PROFILE" == "release" ]]; then
  BUNDLE_ID="${CONN_BUNDLE_ID:-dev.hardimpact.conn}"
  DISPLAY_NAME="Conn"
  URL_SCHEMES=(orbit conn)
else
  BUNDLE_ID="${CONN_BUNDLE_ID:-dev.hardimpact.conn.dev}"
  DISPLAY_NAME="Conn Dev"
  URL_SCHEMES=(orbit-dev conn-dev)
fi
# The bundle directory follows the visible name: `Conn.app` (release, the name Orbit signs
# and installs) or `Conn Dev.app` (debug).
BUNDLE_NAME="${DISPLAY_NAME}.app"
APP="$ROOT/target/$PROFILE/$BUNDLE_NAME"

[[ -x "$BIN" ]] || { echo "missing $BIN; build conn-app first" >&2; exit 1; }

# Refuses to install over anything but this app: a link, a file, a folder with no bundle id or
# another app's (an older development bundle at `/Applications/Conn.app`, say) stays.
DEST="${CONN_INSTALL_DIR:-/Applications}/$BUNDLE_NAME"
check_install_dest() {
  local id=""
  if [[ -L "$DEST" ]]; then
    die "$DEST is a symlink; remove the link so a real bundle can take its place"
  elif [[ ! -e "$DEST" ]]; then
    return 0
  elif [[ ! -d "$DEST" ]]; then
    die "$DEST exists and is not a folder"
  fi
  # Only read the id of a plist that exists: PlistBuddy prints to stdout for a missing one.
  if [[ -f "$DEST/Contents/Info.plist" ]]; then
    id="$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' "$DEST/Contents/Info.plist" 2>/dev/null || true)"
  fi
  [[ "$id" == "$BUNDLE_ID" ]] \
    || die "$DEST is ${id:-a folder with no bundle id}, not $BUNDLE_ID; move it away first"
}
if [[ "$INSTALL" == "1" ]]; then
  check_install_dest
fi

find_helper_bin() {
  local name="$1"
  local workspace="${2:-$REPO_ROOT}"
  local candidates=()
  if [[ -n "${CARGO_TARGET_DIR:-}" ]]; then
    candidates+=("$CARGO_TARGET_DIR/$PROFILE/$name")
  fi
  candidates+=("$workspace/target/$PROFILE/$name")
  local candidate
  for candidate in "${candidates[@]}"; do
    if [[ -x "$candidate" ]]; then
      echo "$candidate"
      return 0
    fi
  done
  return 1
}

# The one minimum macOS entry both the app and its nested CEF host declare.
MIN_MACOS_ENTRY='  <key>LSMinimumSystemVersion</key><string>27.0</string>'

write_info_plist() {
  local app_dir="$1"
  local short_version="0.1.0"
  local commit_entry=""
  local cef_entries=""
  local scheme_lines=""
  local scheme
  for scheme in "${URL_SCHEMES[@]}"; do
    scheme_lines+="        <string>${scheme}</string>"$'\n'
  done
  scheme_lines="${scheme_lines%$'\n'}"
  if [[ "$UNSIGNED" == "1" ]]; then
    short_version="$RELEASE_VERSION"
    commit_entry="  <key>OrbitSourceCommit</key><string>${RELEASE_COMMIT}</string>"$'\n'
    if [[ "$CEF_PIN_PRESENT" == "1" ]]; then
      cef_entries="  <key>OrbitCefVersion</key><string>${CEF_VERSION}</string>"$'\n'
      cef_entries+="  <key>OrbitCefArchiveSha256</key><string>${CEF_ARCHIVE_SHA256}</string>"$'\n'
      cef_entries+="  <key>OrbitCefArchiveBytes</key><integer>${CEF_ARCHIVE_BYTES}</integer>"$'\n'
    fi
  fi
  cat > "$app_dir/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleExecutable</key><string>conn</string>
  <key>CFBundleIdentifier</key><string>${BUNDLE_ID}</string>
  <key>CFBundleDisplayName</key><string>${DISPLAY_NAME}</string>
  <key>CFBundleName</key><string>${DISPLAY_NAME}</string>
  <key>CFBundleIconFile</key><string>Conn</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>${short_version}</string>
${commit_entry}${cef_entries}${MIN_MACOS_ENTRY}
  <key>NSHighResolutionCapable</key><true/>
  <key>NSPrincipalClass</key><string>NSApplication</string>
  <key>CFBundleURLTypes</key>
  <array>
    <dict>
      <key>CFBundleURLName</key><string>${BUNDLE_ID}</string>
      <key>CFBundleURLSchemes</key>
      <array>
${scheme_lines}
      </array>
    </dict>
  </array>
</dict>
</plist>
PLIST
  # Seal the canonical XML that Chromium re-serializes from NSBundle; see dev-daily.sh.
  plutil -convert xml1 "$app_dir/Contents/Info.plist"
}

HOST_APP_NAME="Conn CEF Host.app"

# Writes the nested CEF host's Info.plist into <host_app>: an agent app (no Dock icon, no URL
# schemes) running `conn-cef-host`, carrying Commander's own version, `OrbitSourceCommit` and
# `OrbitCef*` pins in unsigned release mode.
write_host_info_plist() {
  local host_dir="$1"
  local host_id="$2"
  local short_version="0.1.0"
  local commit_entry=""
  local cef_entries=""
  if [[ "$UNSIGNED" == "1" ]]; then
    short_version="$RELEASE_VERSION"
    commit_entry="  <key>OrbitSourceCommit</key><string>${RELEASE_COMMIT}</string>"$'\n'
    if [[ "$CEF_PIN_PRESENT" == "1" ]]; then
      cef_entries="  <key>OrbitCefVersion</key><string>${CEF_VERSION}</string>"$'\n'
      cef_entries+="  <key>OrbitCefArchiveSha256</key><string>${CEF_ARCHIVE_SHA256}</string>"$'\n'
      cef_entries+="  <key>OrbitCefArchiveBytes</key><integer>${CEF_ARCHIVE_BYTES}</integer>"$'\n'
    fi
  fi
  cat > "$host_dir/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleExecutable</key><string>conn-cef-host</string>
  <key>CFBundleIdentifier</key><string>${host_id}</string>
  <key>CFBundleDisplayName</key><string>Conn CEF Host</string>
  <key>CFBundleName</key><string>Conn CEF Host</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>${short_version}</string>
${commit_entry}${cef_entries}${MIN_MACOS_ENTRY}
  <key>LSUIElement</key><true/>
  <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
PLIST
  plutil -convert xml1 "$host_dir/Contents/Info.plist"
}

if [[ "$UNSIGNED" == "1" ]]; then
  STAGE_WORK="$(mktemp -d)"
  TMP_ZIP=""
  TMP_OUT_APP=""
  cleanup_unsigned() {
    [[ -z "$TMP_ZIP" ]] || rm -f "$TMP_ZIP"
    [[ -z "$TMP_OUT_APP" ]] || rm -rf "$TMP_OUT_APP"
    rm -rf "$STAGE_WORK"
  }
  trap cleanup_unsigned EXIT
  trap 'exit 143' TERM
  trap 'exit 130' INT
  trap 'exit 129' HUP

  # Build every prerequisite before staging or touching any output path.
  HELPER_BUILD=(
    cargo build --locked --release
    -p conn-browser-panel -p conn-database
    --bin conn-browser-panel --bin conn-database-helper
  )
  (cd "$REPO_ROOT" && "${HELPER_BUILD[@]}") || {
    echo "failed to build release helpers (conn-browser-panel, conn-database-helper): ${HELPER_BUILD[*]}" >&2
    exit 1
  }

  # The persistent CEF host and its helper, both official builds. Commander links no CEF.
  CEF_HOST_BUILD=(
    cargo build --locked --release
    -p conn-cef-host --bin conn-cef-host
  )
  (cd "$ROOT" && CONN_WEB_OFFICIAL_RELEASE=1 "${CEF_HOST_BUILD[@]}") || {
    echo "failed to build release CEF host (conn-cef-host): ${CEF_HOST_BUILD[*]}" >&2
    exit 1
  }
  CEF_HELPER_BUILD=(
    cargo build --locked --release
    -p conn-web --features cef --bin conn-cef-helper
  )
  (cd "$ROOT" && CONN_WEB_OFFICIAL_RELEASE=1 "${CEF_HELPER_BUILD[@]}") || {
    echo "failed to build release CEF helper (conn-cef-helper): ${CEF_HELPER_BUILD[*]}" >&2
    exit 1
  }
  # The persistent web-panel service, an official build: it refuses development overrides.
  PANEL_SERVICE_BUILD=(
    cargo build --locked --release
    -p conn-panel-service --bin conn-panel-service
  )
  (cd "$ROOT" && CONN_WEB_OFFICIAL_RELEASE=1 "${PANEL_SERVICE_BUILD[@]}") || {
    echo "failed to build release panel service (conn-panel-service): ${PANEL_SERVICE_BUILD[*]}" >&2
    exit 1
  }

  BROWSER_PANEL_BIN="$(find_helper_bin conn-browser-panel "$REPO_ROOT")" || {
    echo "missing conn-browser-panel (release) after building it" >&2
    exit 1
  }
  DATABASE_HELPER_BIN="$(find_helper_bin conn-database-helper "$REPO_ROOT")" || {
    echo "missing conn-database-helper (release) after building it" >&2
    exit 1
  }
  CEF_HOST_BIN="$(find_helper_bin conn-cef-host "$ROOT")" || {
    echo "missing conn-cef-host (release) after building it" >&2
    exit 1
  }
  CEF_HELPER_BIN="$(find_helper_bin conn-cef-helper "$ROOT")" || {
    echo "missing conn-cef-helper (release) after building it" >&2
    exit 1
  }
  PANEL_SERVICE_BIN="$(find_helper_bin conn-panel-service "$ROOT")" || {
    echo "missing conn-panel-service (release) after building it" >&2
    exit 1
  }

  STAGE_APP="$STAGE_WORK/$BUNDLE_NAME"
  STAGE_HOST="$STAGE_APP/Contents/Helpers/$HOST_APP_NAME"
  mkdir -p "$STAGE_APP/Contents/MacOS" "$STAGE_APP/Contents/Resources" "$STAGE_HOST/Contents/MacOS"
  cp "$BIN" "$STAGE_APP/Contents/MacOS/conn"
  cp "$BROWSER_PANEL_BIN" "$STAGE_APP/Contents/MacOS/conn-browser-panel"
  cp "$DATABASE_HELPER_BIN" "$STAGE_APP/Contents/MacOS/conn-database-helper"
  cp "$PANEL_SERVICE_BIN" "$STAGE_APP/Contents/MacOS/conn-panel-service"
  cp "$CEF_HOST_BIN" "$STAGE_HOST/Contents/MacOS/conn-cef-host"
  cp "$CEF_HELPER_BIN" "$STAGE_HOST/Contents/MacOS/conn-cef-helper"
  cp "$CEF_HELPER_BIN" "$STAGE_HOST/Contents/MacOS/conn-cef-renderer"
  cmp -s "$STAGE_HOST/Contents/MacOS/conn-cef-helper" "$STAGE_HOST/Contents/MacOS/conn-cef-renderer" \
    || die "conn-cef-helper and conn-cef-renderer bytes must be identical pre-sign"
  cp "$ROOT/icons/Conn.icns" "$STAGE_APP/Contents/Resources/Conn.icns"
  # The host's plist first: Commander's is the last one written.
  write_host_info_plist "$STAGE_HOST" "dev.hardimpact.conn.cef-host"
  write_info_plist "$STAGE_APP"

  # Enforce macos.app_sign bundle containment and policy invariants before packaging.
  [[ ! -e "$STAGE_APP/Contents/_CodeSignature" ]] \
    || die "unsigned release bundle must not contain Contents/_CodeSignature"
  bad_links="$(find "$STAGE_APP" -type l -print -quit)"
  [[ -z "$bad_links" ]] || die "unsigned release bundle contains symlink: $bad_links"
  bad_special="$(find "$STAGE_APP" ! -type f ! -type d -print -quit)"
  [[ -z "$bad_special" ]] || die "unsigned release bundle contains non-regular entry: $bad_special"
  bad_appledouble="$(find "$STAGE_APP" \( -name '__MACOSX' -o -name '._*' -o -name '.DS_Store' \) -print -quit)"
  [[ -z "$bad_appledouble" ]] || die "unsigned release bundle contains disallowed metadata entry: $bad_appledouble"
  # The one nested bundle allowed is the CEF host, exactly at Contents/Helpers.
  bad_nested="$(find "$STAGE_APP/Contents" -type d \( \
    -iname '*.app' -o -iname '*.xpc' -o -iname '*.framework' -o -iname '*.appex' \
    -o -iname '*.plugin' -o -iname '*.kext' -o -iname '*.qlgenerator' -o -iname '*.mdimporter' \
    \) ! -path "$STAGE_HOST" -print -quit)"
  [[ -z "$bad_nested" ]] || die "unsigned release bundle contains disallowed nested bundle: $bad_nested"
  helpers_entries="$(find "$STAGE_APP/Contents/Helpers" -mindepth 1 -maxdepth 1 -exec basename {} \; | sort | tr '\n' '|')"
  [[ "$helpers_entries" == "$HOST_APP_NAME|" ]] \
    || die "unexpected Contents/Helpers entries: $helpers_entries"
  host_entries="$(find "$STAGE_HOST/Contents/MacOS" -mindepth 1 -maxdepth 1 -exec basename {} \; | sort | tr '\n' ' ')"
  [[ "$host_entries" == "conn-cef-helper conn-cef-host conn-cef-renderer " ]] \
    || die "unexpected $HOST_APP_NAME Contents/MacOS entries: $host_entries"
  bad_bundle_outside_res="$(find "$STAGE_APP/Contents" -type d -iname '*.bundle' ! -path "$STAGE_APP/Contents/Resources/*" -print -quit)"
  [[ -z "$bad_bundle_outside_res" ]] || die "unsigned release bundle contains .bundle outside Contents/Resources: $bad_bundle_outside_res"
  bad_shlib="$(find "$STAGE_APP" -type f \( -iname '*.dylib' -o -iname '*.so' \) -print -quit)"
  [[ -z "$bad_shlib" ]] || die "unsigned release bundle contains disallowed shared library: $bad_shlib"
  macos_entries="$(find "$STAGE_APP/Contents/MacOS" -mindepth 1 -maxdepth 1 -exec basename {} \; | sort | tr '\n' ' ')"
  [[ "$macos_entries" == "conn conn-browser-panel conn-database-helper conn-panel-service " ]] \
    || die "unexpected Contents/MacOS entries: $macos_entries"

  # Normalize Unix permissions for macos.app_sign: 0755 dirs and the 7 approved executables only;
  # every other regular file is 0644 (world-readable, non-writable by group/other, non-executable).
  find "$STAGE_APP" -type d -exec chmod 755 {} +
  find "$STAGE_APP" -type f -exec chmod 644 {} +
  chmod 755 \
    "$STAGE_APP/Contents/MacOS/conn" \
    "$STAGE_APP/Contents/MacOS/conn-browser-panel" \
    "$STAGE_APP/Contents/MacOS/conn-database-helper" \
    "$STAGE_APP/Contents/MacOS/conn-panel-service" \
    "$STAGE_HOST/Contents/MacOS/conn-cef-host" \
    "$STAGE_HOST/Contents/MacOS/conn-cef-helper" \
    "$STAGE_HOST/Contents/MacOS/conn-cef-renderer"

  if [[ -z "$OUT_DIR" && -z "$ZIP_OUT" ]]; then
    OUT_DIR="$TARGET_DIR/release/unsigned"
  fi

  if [[ -n "$OUT_DIR" ]]; then
    mkdir -p "$OUT_DIR"
    TMP_OUT_APP="$OUT_DIR/.${BUNDLE_NAME}.tmp.$$"
    rm -rf "$TMP_OUT_APP"
    ditto --norsrc --noextattr --noacl "$STAGE_APP" "$TMP_OUT_APP"
    OUT_APP="$OUT_DIR/$BUNDLE_NAME"
    rm -rf "$OUT_APP"
    mv "$TMP_OUT_APP" "$OUT_APP"
    TMP_OUT_APP=""
  fi

  if [[ -n "$ZIP_OUT" ]]; then
    mkdir -p "$(dirname "$ZIP_OUT")"
    TMP_ZIP="$ZIP_OUT.tmp.$$"
    rm -f "$TMP_ZIP"
    ditto -c -k --keepParent --norsrc --noextattr --noacl "$STAGE_APP" "$TMP_ZIP"
    mv -f "$TMP_ZIP" "$ZIP_OUT"
    TMP_ZIP=""
    echo "$ZIP_OUT"
  else
    echo "$OUT_APP"
  fi
  exit 0
fi

# Dev/local signed mode must never compile with the official release marker.
unset CONN_WEB_OFFICIAL_RELEASE

# Build every prerequisite before touching the bundle, so a failed build leaves a working app.
# The declarative browser is the default, so every bundle ships its out-of-process child.
# `conn-browser-panel` lives in the repo-root workspace and builds into its target dir.
BROWSER_PANEL_BUILD=(cargo build -p conn-browser-panel)
if [[ "$PROFILE" == "release" ]]; then
  BROWSER_PANEL_BUILD+=(--release)
fi
(cd "$REPO_ROOT" && "${BROWSER_PANEL_BUILD[@]}") || {
  echo "failed to build conn-browser-panel ($PROFILE): ${BROWSER_PANEL_BUILD[*]}" >&2
  exit 1
}
BROWSER_PANEL_CANDIDATES=()
if [[ -n "${CARGO_TARGET_DIR:-}" ]]; then
  BROWSER_PANEL_CANDIDATES+=("$CARGO_TARGET_DIR/$PROFILE/conn-browser-panel")
fi
BROWSER_PANEL_CANDIDATES+=(
  "$REPO_ROOT/target/$PROFILE/conn-browser-panel"
  "$ROOT/target/$PROFILE/conn-browser-panel"
)
BROWSER_PANEL_BIN=""
for candidate in "${BROWSER_PANEL_CANDIDATES[@]}"; do
  if [[ -x "$candidate" ]]; then
    BROWSER_PANEL_BIN="$candidate"
    break
  fi
done
if [[ -z "$BROWSER_PANEL_BIN" ]]; then
  echo "missing conn-browser-panel ($PROFILE) after building it; looked in:" >&2
  printf '  %s\n' "${BROWSER_PANEL_CANDIDATES[@]}" >&2
  exit 1
fi
# The persistent CEF host (a development build: it is its own CEF helper). Commander links no CEF.
CEF_HOST_BUILD=(cargo build -p conn-cef-host --bin conn-cef-host)
if [[ "$PROFILE" == "release" ]]; then
  CEF_HOST_BUILD+=(--release)
fi
(cd "$ROOT" && "${CEF_HOST_BUILD[@]}") || {
  echo "failed to build conn-cef-host ($PROFILE): ${CEF_HOST_BUILD[*]}" >&2
  exit 1
}
CEF_HOST_BIN="$(find_helper_bin conn-cef-host "$ROOT")" || {
  echo "missing conn-cef-host ($PROFILE) after building it" >&2
  exit 1
}
# The persistent web-panel service (a development build). Commander starts it on demand.
PANEL_SERVICE_BUILD=(cargo build -p conn-panel-service --bin conn-panel-service)
if [[ "$PROFILE" == "release" ]]; then
  PANEL_SERVICE_BUILD+=(--release)
fi
(cd "$ROOT" && "${PANEL_SERVICE_BUILD[@]}") || {
  echo "failed to build conn-panel-service ($PROFILE): ${PANEL_SERVICE_BUILD[*]}" >&2
  exit 1
}
PANEL_SERVICE_BIN="$(find_helper_bin conn-panel-service "$ROOT")" || {
  echo "missing conn-panel-service ($PROFILE) after building it" >&2
  exit 1
}
mkdir -p "$APP/Contents/MacOS"
cp "$BIN" "$APP/Contents/MacOS/conn"
# A running service keeps executing the file it started from: never rewrite it in place (that
# would invalidate its signed pages under it). Copy beside it and rename over it atomically; the
# old inode lives on until the old service exits.
PANEL_SERVICE_TMP="$APP/Contents/MacOS/.conn-panel-service.$$"
rm -f "$PANEL_SERVICE_TMP"
cp "$PANEL_SERVICE_BIN" "$PANEL_SERVICE_TMP"
chmod 755 "$PANEL_SERVICE_TMP"
HELPER_BIN=""
for candidate in \
  ${CARGO_TARGET_DIR:+"$CARGO_TARGET_DIR/$PROFILE/conn-database-helper"} \
  "$ROOT/target/$PROFILE/conn-database-helper" \
  "$ROOT/../../target/$PROFILE/conn-database-helper"; do
  if [[ -x "$candidate" ]]; then
    HELPER_BIN="$candidate"
    break
  fi
done
if [[ -n "$HELPER_BIN" ]]; then
  cp "$HELPER_BIN" "$APP/Contents/MacOS/conn-database-helper"
fi
cp "$BROWSER_PANEL_BIN" "$APP/Contents/MacOS/conn-browser-panel"
mkdir -p "$APP/Contents/Resources"
cp "$ROOT/icons/Conn.icns" "$APP/Contents/Resources/Conn.icns"
# Web panels load from Orbit, not the bundle: drop a panel tree an earlier build left here.
rm -rf "$APP/Contents/Resources/panels"
# Flat CEF helpers of an earlier, embedded-CEF build go: the host carries its own.
rm -f "$APP/Contents/MacOS/conn-cef-helper" "$APP/Contents/MacOS/conn-cef-renderer"
HOST_APP="$APP/Contents/Helpers/$HOST_APP_NAME"
rm -rf "$APP/Contents/Helpers"
mkdir -p "$HOST_APP/Contents/MacOS"
cp "$CEF_HOST_BIN" "$HOST_APP/Contents/MacOS/conn-cef-host"
write_host_info_plist "$HOST_APP" "${BUNDLE_ID}.cef-host"
write_info_plist "$APP"

pick_signing_identity() {
  if [[ -n "${CONN_DEV_SIGNING_IDENTITY:-}" ]]; then
    echo "$CONN_DEV_SIGNING_IDENTITY"
    return
  fi
  local hash
  hash="$(security find-identity -v -p codesigning 2>/dev/null \
    | awk -v team="(${TEAM_ID})" '/Developer ID Application:/ && index($0, team) { print $2; exit }')"
  if [[ -n "$hash" ]]; then
    echo "$hash"
  else
    echo "-"
  fi
}

IDENTITY="$(pick_signing_identity)"
# Sign without hardened runtime so the host's on-demand CEF framework dlopen works cleanly, while
# still satisfying Vault's team + bundle-identifier code requirement. Inside out: the nested CEF
# host first, then Commander's binaries, then the outer bundle.
codesign --force --sign "$IDENTITY" --identifier "${BUNDLE_ID}.cef-host" --timestamp=none "$HOST_APP/Contents/MacOS/conn-cef-host"
codesign --force --sign "$IDENTITY" --identifier "${BUNDLE_ID}.cef-host" --timestamp=none "$HOST_APP"
codesign --force --sign "$IDENTITY" --identifier "$BUNDLE_ID" --timestamp=none "$APP/Contents/MacOS/conn"
# The panel service is signed in its temporary file, then moved into place (unlink + rename).
codesign --force --sign "$IDENTITY" --identifier "${BUNDLE_ID}.panel-service" --timestamp=none "$PANEL_SERVICE_TMP"
mv -f "$PANEL_SERVICE_TMP" "$APP/Contents/MacOS/conn-panel-service"
if [[ -x "$APP/Contents/MacOS/conn-database-helper" ]]; then
  codesign --force --sign "$IDENTITY" --identifier "${BUNDLE_ID}.database-helper" --timestamp=none "$APP/Contents/MacOS/conn-database-helper"
fi
if [[ -x "$APP/Contents/MacOS/conn-browser-panel" ]]; then
  codesign --force --sign "$IDENTITY" --identifier "${BUNDLE_ID}.browser-panel" --timestamp=none "$APP/Contents/MacOS/conn-browser-panel"
fi
codesign --force --sign "$IDENTITY" --identifier "$BUNDLE_ID" --timestamp=none "$APP"

if [[ "$INSTALL" == "1" ]]; then
  # Copied beside the destination first, so a failed copy leaves what is installed. The build took
  # a while: look again at what would be removed.
  STAGED_INSTALL="$DEST.installing.$$"
  trap 'rm -rf "$STAGED_INSTALL"' EXIT
  ditto "$APP" "$STAGED_INSTALL"
  check_install_dest
  rm -rf "$DEST"
  mv "$STAGED_INSTALL" "$DEST"
  echo "$DEST"
else
  echo "$APP"
fi
