#!/usr/bin/env bash
set -euo pipefail

# Assemble and package an unsigned macOS `Orbit Agent.app` bundle (and optional
# clean `.zip` archive) for Hub-authorized Developer ID signing on `mini` via
# `ApprovedBundle::OrbitAgent`.

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"

BINARY=""
COMMIT=""
VERSION=""
BUILD=""
ICON_PATH="$REPO_ROOT/apps/macos/Resources/Orbit.icns"
OUT_DIR=""
ZIP_PATH=""
MIN_MACOS="14.0"

usage() {
  cat <<'EOF' >&2
Usage: package-orbit-agent-app.sh --binary <path> --commit <40-hex> --version <semver> [options]

Required:
  --binary <path>       Path to compiled arm64 Mach-O `orbit-agent` executable
  --commit <40-hex>     40-character lowercase Git commit SHA (OrbitAgentCommit)
  --version <semver>    Release version string (CFBundleShortVersionString)

Output (at least one required):
  --out <dir>           Directory into which `Orbit Agent.app` is written
  --zip <archive.zip>   Output path for unsigned `Orbit Agent.app` ZIP archive

Optional:
  --build <ver>         CFBundleVersion (defaults to --version)
  --icon <path>         Path to Orbit.icns (defaults to apps/macos/Resources/Orbit.icns)
  --min-macos <ver>     LSMinimumSystemVersion (defaults to 14.0)
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --binary)
      [[ $# -ge 2 ]] || { usage; exit 2; }
      BINARY="$2"
      shift 2
      ;;
    --commit)
      [[ $# -ge 2 ]] || { usage; exit 2; }
      COMMIT="$2"
      shift 2
      ;;
    --version)
      [[ $# -ge 2 ]] || { usage; exit 2; }
      VERSION="$2"
      shift 2
      ;;
    --build)
      [[ $# -ge 2 ]] || { usage; exit 2; }
      BUILD="$2"
      shift 2
      ;;
    --icon)
      [[ $# -ge 2 ]] || { usage; exit 2; }
      ICON_PATH="$2"
      shift 2
      ;;
    --out)
      [[ $# -ge 2 ]] || { usage; exit 2; }
      OUT_DIR="$2"
      shift 2
      ;;
    --zip)
      [[ $# -ge 2 ]] || { usage; exit 2; }
      ZIP_PATH="$2"
      shift 2
      ;;
    --min-macos)
      [[ $# -ge 2 ]] || { usage; exit 2; }
      MIN_MACOS="$2"
      shift 2
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "ERROR: unknown argument: $1" >&2
      usage
      exit 2
      ;;
  esac
done

if [[ -z "$BINARY" || -z "$COMMIT" || -z "$VERSION" ]]; then
  echo "ERROR: --binary, --commit, and --version are required" >&2
  usage
  exit 2
fi

if [[ -z "$OUT_DIR" && -z "$ZIP_PATH" ]]; then
  echo "ERROR: at least one of --out or --zip must be provided" >&2
  usage
  exit 2
fi

if [[ -z "$BUILD" ]]; then
  BUILD="$VERSION"
fi

if [[ ! "$COMMIT" =~ ^[0-9a-f]{40}$ ]]; then
  echo "ERROR: --commit must be a 40-character lowercase hexadecimal Git SHA (got '$COMMIT')" >&2
  exit 1
fi

if [[ ! "$VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+([-.][A-Za-z0-9.]+)?$ ]] || [[ ${#VERSION} -gt 64 ]]; then
  echo "ERROR: --version must be a valid semantic version (got '$VERSION')" >&2
  exit 1
fi

if [[ ! "$BUILD" =~ ^[0-9A-Za-z._-]+$ ]] || [[ ${#BUILD} -gt 64 ]]; then
  echo "ERROR: --build contains invalid characters (got '$BUILD')" >&2
  exit 1
fi

if [[ ! "$MIN_MACOS" =~ ^[0-9]+(\.[0-9]+){0,2}$ ]]; then
  echo "ERROR: --min-macos must be a numeric macOS version (got '$MIN_MACOS')" >&2
  exit 1
fi

if [[ ! -f "$BINARY" || -L "$BINARY" || ! -s "$BINARY" ]]; then
  echo "ERROR: --binary must be a non-empty regular file (not a symlink): $BINARY" >&2
  exit 1
fi

if [[ ! -f "$ICON_PATH" || -L "$ICON_PATH" || ! -s "$ICON_PATH" ]]; then
  echo "ERROR: --icon must be a non-empty regular file (not a symlink): $ICON_PATH" >&2
  exit 1
fi

# On macOS, verify the input binary is specifically an arm64 Mach-O executable.
if [[ "$(uname -s)" == "Darwin" ]]; then
  if command -v lipo >/dev/null 2>&1; then
    archs="$(lipo -archs "$BINARY" 2>/dev/null || true)"
    if [[ "$archs" != "arm64" ]]; then
      echo "ERROR: expected arm64 Mach-O executable at $BINARY (lipo -archs: '${archs}')" >&2
      exit 1
    fi
  fi
fi

WORK_DIR="$(mktemp -d "${TMPDIR:-/tmp}/orbit-agent-app.XXXXXX")"
trap 'rm -rf "$WORK_DIR"' EXIT

APP_NAME="Orbit Agent.app"
STAGE_APP="$WORK_DIR/$APP_NAME"
mkdir -p "$STAGE_APP/Contents/MacOS" "$STAGE_APP/Contents/Resources"

cp "$BINARY" "$STAGE_APP/Contents/MacOS/orbit-agent"
chmod 0755 "$STAGE_APP/Contents/MacOS/orbit-agent"

cp "$ICON_PATH" "$STAGE_APP/Contents/Resources/Orbit.icns"
chmod 0644 "$STAGE_APP/Contents/Resources/Orbit.icns"

# Generate clean UTF-8 XML1 Info.plist.
python3 - "$STAGE_APP/Contents/Info.plist" "$VERSION" "$BUILD" "$COMMIT" "$MIN_MACOS" <<'PY'
import plistlib
import sys
from pathlib import Path

plist_path = Path(sys.argv[1])
version, build, commit, min_macos = sys.argv[2:6]

info = {
    "CFBundleDevelopmentRegion": "en",
    "CFBundleDisplayName": "Orbit Agent",
    "CFBundleExecutable": "orbit-agent",
    "CFBundleIconFile": "Orbit",
    "CFBundleIdentifier": "dev.hardimpact.orbit.agent",
    "CFBundleInfoDictionaryVersion": "6.0",
    "CFBundleName": "Orbit Agent",
    "CFBundlePackageType": "APPL",
    "CFBundleShortVersionString": version,
    "CFBundleVersion": build,
    "LSMinimumSystemVersion": min_macos,
    "LSUIElement": True,
    "OrbitAgentCommit": commit,
}

with plist_path.open("wb") as fh:
    plistlib.dump(info, fh, fmt=plistlib.FMT_XML, sort_keys=True)
PY
chmod 0644 "$STAGE_APP/Contents/Info.plist"

if command -v xattr >/dev/null 2>&1; then
  xattr -cr "$STAGE_APP"
fi
if command -v plutil >/dev/null 2>&1; then
  plutil -lint "$STAGE_APP/Contents/Info.plist" >/dev/null
fi

# Verify unsigned bundle directory invariants before packaging.
python3 - "$STAGE_APP" "$VERSION" "$BUILD" "$COMMIT" <<'PY'
import os
import plistlib
import stat
import sys
from pathlib import Path

app_dir = Path(sys.argv[1])
expected_version, expected_build, expected_commit = sys.argv[2:5]

if app_dir.name != "Orbit Agent.app":
    raise SystemExit(f"unexpected app directory name: {app_dir.name!r}")

seen_folded = set()
macos_files = set()

for root, dirs, files in os.walk(app_dir, followlinks=False):
    root_path = Path(root)
    for name in list(dirs) + list(files):
        full = root_path / name
        rel = full.relative_to(app_dir.parent).as_posix()
        st = os.lstat(full)
        if stat.S_ISLNK(st.st_mode):
            raise SystemExit(f"symlink refused inside unsigned bundle: {rel}")
        if not (stat.S_ISDIR(st.st_mode) or stat.S_ISREG(st.st_mode)):
            raise SystemExit(f"non-regular entry refused inside unsigned bundle: {rel}")
        if "_CodeSignature" in rel or name.startswith("._") or name == ".DS_Store":
            raise SystemExit(f"disallowed metadata/signature entry inside unsigned bundle: {rel}")
        folded = rel.lower()
        if folded in seen_folded:
            raise SystemExit(f"case-colliding entry inside unsigned bundle: {rel}")
        seen_folded.add(folded)
        if root_path == app_dir / "Contents" / "MacOS":
            if not stat.S_ISREG(st.st_mode):
                raise SystemExit(f"non-file entry under Contents/MacOS: {rel}")
            macos_files.add(name)

if macos_files != {"orbit-agent"}:
    raise SystemExit(f"Contents/MacOS entries {sorted(macos_files)!r} != ['orbit-agent']")

exe_path = app_dir / "Contents" / "MacOS" / "orbit-agent"
exe_st = os.lstat(exe_path)
if (exe_st.st_mode & 0o7777) != 0o755:
    raise SystemExit(f"orbit-agent mode must be 0755, got {exe_st.st_mode & 0o7777:04o}")
if exe_st.st_size == 0:
    raise SystemExit("orbit-agent executable is empty")
with exe_path.open("rb") as fh:
    magic = fh.read(4)
if magic not in (b"\xcf\xfa\xed\xfe", b"\xfe\xed\xfa\xcf", b"\xca\xfe\xba\xbe", b"\xbe\xba\xfe\xca"):
    raise SystemExit(f"orbit-agent executable does not have a Mach-O header (magic={magic!r})")

icon_path = app_dir / "Contents" / "Resources" / "Orbit.icns"
icon_bytes = icon_path.read_bytes()
if len(icon_bytes) < 8 or not icon_bytes.startswith(b"icns"):
    raise SystemExit("Contents/Resources/Orbit.icns is missing valid 'icns' header")

plist_path = app_dir / "Contents" / "Info.plist"
plist_raw = plist_path.read_bytes()
plist_raw.decode("utf-8")
plist = plistlib.loads(plist_raw)

expected_strings = {
    "CFBundleIdentifier": "dev.hardimpact.orbit.agent",
    "CFBundleName": "Orbit Agent",
    "CFBundleDisplayName": "Orbit Agent",
    "CFBundleExecutable": "orbit-agent",
    "CFBundleIconFile": "Orbit",
    "CFBundlePackageType": "APPL",
    "CFBundleShortVersionString": expected_version,
    "CFBundleVersion": expected_build,
    "OrbitAgentCommit": expected_commit,
}
for key, want in expected_strings.items():
    got = plist.get(key)
    if got != want:
        raise SystemExit(f"Info.plist {key}={got!r}, expected {want!r}")

if plist.get("LSUIElement") is not True:
    raise SystemExit(f"Info.plist LSUIElement={plist.get('LSUIElement')!r}, expected True")

for key in plist:
    low = key.lower()
    if key != "OrbitAgentCommit" and (
        low.startswith("orbit") or "cef" in low or "chromium" in low or "bootstrap" in low
    ):
        raise SystemExit(f"disallowed Info.plist key: {key!r}")
PY

if [[ -n "$ZIP_PATH" ]]; then
  ZIP_PARENT="$(dirname "$ZIP_PATH")"
  mkdir -p "$ZIP_PARENT"
  ZIP_TMP="$WORK_DIR/orbit-agent-unsigned.zip"

  if [[ "$(uname -s)" == "Darwin" ]] && command -v ditto >/dev/null 2>&1; then
    ditto -c -k --keepParent --norsrc --noextattr --noacl "$STAGE_APP" "$ZIP_TMP"
  else
    python3 - "$STAGE_APP" "$ZIP_TMP" <<'PY'
import os
import stat
import sys
import zipfile
from pathlib import Path

app_dir = Path(sys.argv[1])
zip_path = Path(sys.argv[2])
base_dir = app_dir.parent

entries = []
for root, dirs, files in os.walk(app_dir, followlinks=False):
    dirs.sort()
    files.sort()
    root_path = Path(root)
    entries.append((root_path, True))
    for name in files:
        entries.append((root_path / name, False))

with zipfile.ZipFile(zip_path, "w", compression=zipfile.ZIP_DEFLATED) as zf:
    for path, is_dir in entries:
        rel = path.relative_to(base_dir).as_posix()
        if is_dir:
            info = zipfile.ZipInfo(rel + "/", date_time=(2026, 1, 1, 0, 0, 0))
            info.create_system = 3
            info.external_attr = (stat.S_IFDIR | 0o755) << 16
            zf.writestr(info, b"")
        else:
            mode = 0o755 if rel == "Orbit Agent.app/Contents/MacOS/orbit-agent" else 0o644
            info = zipfile.ZipInfo(rel, date_time=(2026, 1, 1, 0, 0, 0))
            info.create_system = 3
            info.external_attr = (stat.S_IFREG | mode) << 16
            zf.writestr(info, path.read_bytes(), compress_type=zipfile.ZIP_DEFLATED)
PY
  fi

  # Verify the packaged ZIP archive invariants before moving into place.
  python3 - "$ZIP_TMP" "$VERSION" "$COMMIT" <<'PY'
import plistlib
import stat
import sys
import zipfile
from pathlib import Path

zip_path = Path(sys.argv[1])
expected_version, expected_commit = sys.argv[2:4]

raw_header = zip_path.read_bytes()[:4]
if raw_header != b"PK\x03\x04":
    raise SystemExit(f"packaged archive missing PK local header: {raw_header!r}")

with zipfile.ZipFile(zip_path, "r") as zf:
    infos = zf.infolist()
    if not infos:
        raise SystemExit("packaged ZIP archive is empty")
    seen_folded = set()
    macos_entries = set()
    info_plist_bytes = None
    icon_bytes = None

    for info in infos:
        name = info.filename
        if (
            not name
            or name.startswith("/")
            or "\\" in name
            or "\x00" in name
            or ".." in name.split("/")
        ):
            raise SystemExit(f"unsafe ZIP entry name: {name!r}")
        if name != "Orbit Agent.app" and not name.startswith("Orbit Agent.app/"):
            raise SystemExit(f"unexpected top-level ZIP entry: {name!r}")
        folded = name.rstrip("/").lower()
        if folded in seen_folded:
            raise SystemExit(f"duplicate or case-colliding ZIP entry: {name!r}")
        seen_folded.add(folded)
        mode = info.external_attr >> 16
        kind = stat.S_IFMT(mode)
        if kind == stat.S_IFLNK:
            raise SystemExit(f"symlink entry refused in ZIP: {name!r}")
        if kind not in (0, stat.S_IFREG, stat.S_IFDIR):
            raise SystemExit(f"non-regular entry refused in ZIP: {name!r} (mode={mode:#o})")
        if "_CodeSignature" in name:
            raise SystemExit(f"unsigned ZIP unexpectedly contains _CodeSignature: {name!r}")
        leaf = name.rstrip("/").rsplit("/", 1)[-1]
        if leaf.startswith("._") or leaf == ".DS_Store":
            raise SystemExit(f"disallowed metadata entry in ZIP: {name!r}")
        if info.is_dir():
            continue
        if name.startswith("Orbit Agent.app/Contents/MacOS/"):
            rel = name[len("Orbit Agent.app/Contents/MacOS/"):]
            if not rel or "/" in rel:
                raise SystemExit(f"unexpected nested path under Contents/MacOS/: {name!r}")
            macos_entries.add(rel)
        elif name == "Orbit Agent.app/Contents/Info.plist":
            info_plist_bytes = zf.read(info)
        elif name == "Orbit Agent.app/Contents/Resources/Orbit.icns":
            icon_bytes = zf.read(info)

    if macos_entries != {"orbit-agent"}:
        raise SystemExit(f"ZIP Contents/MacOS {sorted(macos_entries)!r} != ['orbit-agent']")
    if not icon_bytes or not icon_bytes.startswith(b"icns"):
        raise SystemExit("ZIP missing valid Orbit Agent.app/Contents/Resources/Orbit.icns")
    if not info_plist_bytes:
        raise SystemExit("ZIP missing Orbit Agent.app/Contents/Info.plist")

    plist = plistlib.loads(info_plist_bytes)
    if plist.get("CFBundleIdentifier") != "dev.hardimpact.orbit.agent":
        raise SystemExit(f"unexpected CFBundleIdentifier: {plist.get('CFBundleIdentifier')!r}")
    if plist.get("CFBundleName") != "Orbit Agent" or plist.get("CFBundleDisplayName") != "Orbit Agent":
        raise SystemExit("unexpected CFBundleName/CFBundleDisplayName in ZIP Info.plist")
    if plist.get("CFBundleIconFile") != "Orbit":
        raise SystemExit(f"unexpected CFBundleIconFile: {plist.get('CFBundleIconFile')!r}")
    if plist.get("CFBundleShortVersionString") != expected_version:
        raise SystemExit(f"unexpected CFBundleShortVersionString: {plist.get('CFBundleShortVersionString')!r}")
    if plist.get("OrbitAgentCommit") != expected_commit:
        raise SystemExit(f"unexpected OrbitAgentCommit: {plist.get('OrbitAgentCommit')!r}")
PY

  mv -f "$ZIP_TMP" "$ZIP_PATH"
fi

if [[ -n "$OUT_DIR" ]]; then
  mkdir -p "$OUT_DIR"
  rm -rf "$OUT_DIR/$APP_NAME"
  mv "$STAGE_APP" "$OUT_DIR/$APP_NAME"
fi
