#!/usr/bin/env bash
# Builds and assembles a clean, unsigned release `Orbit.app` bundle (0 helpers, 0 entitlements)
# for Orbit's secretless CI (`apple-signing-inputs.yml`) and `mini`'s `macos.app_sign` signer.
#
#   Orbit.app/Contents/
#   ├── Info.plist            dev.hardimpact.orbit, OrbitAppCommit, LSUIElement, LSMultipleInstancesProhibited
#   ├── MacOS/OrbitApp        thin arm64 Swift release executable
#   └── Resources/Orbit.icns  macOS app icon
#
# Usage:
#   apps/macos/scripts/bundle-unsigned.sh \
#     --version <semver> \
#     --commit <40-hex-sha> \
#     [--build <n[.n[.n]]>] \
#     [--out <dir>] \
#     [--zip <archive.zip>]
#
# Never runs `codesign` or `security`, guarantees no `Contents/_CodeSignature`, normalizes Unix
# permissions (`0755` dirs + `Contents/MacOS/OrbitApp`, `0644` all other files), and packages
# resource-fork-free ZIPs via `ditto -c -k --keepParent --norsrc --noextattr --noacl`.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
APP_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
SWIFT_BIN="${ORBIT_SWIFT_BIN:-swift}"

BUNDLE_NAME="Orbit.app"
BUNDLE_ID="dev.hardimpact.orbit"
EXECUTABLE_NAME="OrbitApp"
ICON_NAME="Orbit"
ICON_SOURCE="$APP_DIR/Resources/Orbit.icns"

die() {
    echo "bundle-unsigned: $*" >&2
    exit 1
}

usage() {
    cat >&2 <<'USAGE'
usage:
  apps/macos/scripts/bundle-unsigned.sh \
    --version <semver> \
    --commit <40-hex-sha> \
    [--build <n[.n[.n]]>] \
    [--out <dir>] \
    [--zip <archive.zip>]
USAGE
}

RELEASE_VERSION=""
RELEASE_COMMIT=""
RELEASE_BUILD=""
OUT_DIR=""
ZIP_OUT=""

while (($#)); do
    case "$1" in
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
        --build)
            [[ $# -ge 2 && -n "${2:-}" ]] || die "--build requires a numeric CFBundleVersion"
            RELEASE_BUILD="$2"
            shift 2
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

[[ "$(uname -s)" == Darwin ]] || die "builds on macOS only"
[[ ! -L "$ICON_SOURCE" && -f "$ICON_SOURCE" && -s "$ICON_SOURCE" ]] || die "missing app icon at $ICON_SOURCE"

SEMVER_PATTERN='^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(-[0-9A-Za-z-]+(\.[0-9A-Za-z-]+)*)?$'
COMMIT_PATTERN='^[0-9a-f]{40}$'
BUILD_PATTERN='^[0-9]+(\.[0-9]+){0,2}$'

[[ -n "$RELEASE_VERSION" ]] || die "--version <semver> is required"
(( ${#RELEASE_VERSION} <= 64 )) && [[ "$RELEASE_VERSION" =~ $SEMVER_PATTERN ]] \
    || die "--version '$RELEASE_VERSION' must be a valid semantic version (1..64 chars, no +build metadata)"

[[ -n "$RELEASE_COMMIT" ]] || die "--commit <40-hex-sha> is required"
[[ "$RELEASE_COMMIT" =~ $COMMIT_PATTERN ]] \
    || die "--commit '$RELEASE_COMMIT' must be a full 40-character lowercase hexadecimal Git SHA"

RELEASE_BUILD="${RELEASE_BUILD:-${RELEASE_VERSION%%[-+]*}}"
[[ "$RELEASE_BUILD" =~ $BUILD_PATTERN ]] \
    || die "--build '$RELEASE_BUILD' must be one to three dot-separated integers"

if [[ -n "$OUT_DIR" ]]; then
    OUT_DIR="${OUT_DIR%/}"
    [[ -n "$OUT_DIR" ]] || die "--out cannot be '/'"
    [[ ! -f "$OUT_DIR" && ! -L "$OUT_DIR" ]] || die "--out '$OUT_DIR' must be a directory path"
fi
if [[ -n "$ZIP_OUT" ]]; then
    [[ "$ZIP_OUT" == *.zip ]] || die "--zip '$ZIP_OUT' must end with .zip"
    [[ ! -d "$ZIP_OUT" && ! -L "$ZIP_OUT" ]] || die "--zip '$ZIP_OUT' must be a regular file path"
fi
if [[ -z "$OUT_DIR" && -z "$ZIP_OUT" ]]; then
    OUT_DIR="$APP_DIR/dist/unsigned"
fi

umask 022

"$SWIFT_BIN" build --package-path "$APP_DIR" -c release >&2
BIN_DIR="$("$SWIFT_BIN" build --package-path "$APP_DIR" -c release --show-bin-path)"
BUILT_BIN="$BIN_DIR/$EXECUTABLE_NAME"
[[ ! -L "$BUILT_BIN" && -f "$BUILT_BIN" ]] || die "built executable missing at $BUILT_BIN"

STAGE_WORK="$(mktemp -d "${TMPDIR:-/tmp}/orbit-unsigned.XXXXXX")"
TMP_OUT_APP=""
TMP_ZIP=""
cleanup() {
    if [[ -n "$TMP_ZIP" && -e "$TMP_ZIP" ]]; then
        rm -f "$TMP_ZIP"
    fi
    if [[ -n "$TMP_OUT_APP" && -e "$TMP_OUT_APP" ]]; then
        chmod -R u+w "$TMP_OUT_APP" 2>/dev/null || true
        rm -rf "$TMP_OUT_APP"
    fi
    if [[ -n "$STAGE_WORK" && -e "$STAGE_WORK" ]]; then
        chmod -R u+w "$STAGE_WORK" 2>/dev/null || true
        rm -rf "$STAGE_WORK"
    fi
}
trap cleanup EXIT
trap 'exit 143' TERM
trap 'exit 130' INT
trap 'exit 129' HUP

STAGE_APP="$STAGE_WORK/$BUNDLE_NAME"
mkdir -p "$STAGE_APP/Contents/MacOS" "$STAGE_APP/Contents/Resources"
ditto --norsrc --noextattr --noacl "$BUILT_BIN" "$STAGE_APP/Contents/MacOS/$EXECUTABLE_NAME"
cp "$ICON_SOURCE" "$STAGE_APP/Contents/Resources/${ICON_NAME}.icns"

cat > "$STAGE_APP/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleDevelopmentRegion</key><string>en</string>
  <key>CFBundleDisplayName</key><string>Orbit</string>
  <key>CFBundleExecutable</key><string>${EXECUTABLE_NAME}</string>
  <key>CFBundleIconFile</key><string>${ICON_NAME}</string>
  <key>CFBundleIdentifier</key><string>${BUNDLE_ID}</string>
  <key>CFBundleInfoDictionaryVersion</key><string>6.0</string>
  <key>CFBundleName</key><string>Orbit</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>${RELEASE_VERSION}</string>
  <key>CFBundleVersion</key><string>${RELEASE_BUILD}</string>
  <key>OrbitAppCommit</key><string>${RELEASE_COMMIT}</string>
  <key>LSMinimumSystemVersion</key><string>27.0</string>
  <key>LSUIElement</key><true/>
  <key>LSMultipleInstancesProhibited</key><true/>
</dict>
</plist>
EOF
plutil -convert xml1 "$STAGE_APP/Contents/Info.plist"
plutil -lint "$STAGE_APP/Contents/Info.plist" >/dev/null

# Verify Core Foundation can pack CFBundleVersion (CFBundleGetVersionNumber returns 0 on overflow).
packed="$(/usr/bin/python3 -I - "$STAGE_APP" <<'PY'
import ctypes, sys
cf = ctypes.CDLL("/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation")
cf.CFURLCreateFromFileSystemRepresentation.restype = ctypes.c_void_p
cf.CFURLCreateFromFileSystemRepresentation.argtypes = [ctypes.c_void_p, ctypes.c_char_p, ctypes.c_long, ctypes.c_bool]
cf.CFBundleCreate.restype = ctypes.c_void_p
cf.CFBundleCreate.argtypes = [ctypes.c_void_p, ctypes.c_void_p]
cf.CFBundleGetVersionNumber.restype = ctypes.c_uint32
cf.CFBundleGetVersionNumber.argtypes = [ctypes.c_void_p]
path = sys.argv[1].encode()
url = cf.CFURLCreateFromFileSystemRepresentation(None, path, len(path), True)
bundle = cf.CFBundleCreate(None, url) if url else None
if not bundle:
    sys.exit("CFBundleCreate failed")
print(cf.CFBundleGetVersionNumber(bundle))
PY
)" || die "could not read bundle version with Core Foundation"
[[ "$packed" =~ ^[0-9]+$ && "$packed" != 0 ]] \
    || die "Core Foundation cannot parse CFBundleVersion $RELEASE_BUILD (CFBundleGetVersionNumber returned ${packed:-nothing})"

stage_check_unsigned() {
    /usr/bin/python3 -I - "$1" "$BUNDLE_ID" "$RELEASE_VERSION" "$RELEASE_BUILD" "$RELEASE_COMMIT" <<'PY'
import os, plistlib, stat, struct, sys

app_root = sys.argv[1]
want_bundle_id, want_version, want_build, want_commit = sys.argv[2:6]

FORBIDDEN_BUNDLE_SUFFIXES = (
    ".app", ".xpc", ".framework", ".appex", ".plugin", ".kext", ".qlgenerator", ".mdimporter",
)
FORBIDDEN_NATIVE_SUFFIXES = (".dylib", ".so", ".node", ".exe", ".dll")
FORBIDDEN_EXEC_SCRIPT_SUFFIXES = (
    ".sh", ".bash", ".zsh", ".csh", ".ksh", ".command", ".tool", ".py", ".rb", ".pl", ".bat", ".cmd",
)
REQUIRED_FILES = (
    "Contents/Info.plist",
    "Contents/MacOS/OrbitApp",
    "Contents/Resources/Orbit.icns",
)

def fail(msg):
    sys.stderr.write(f"bundle-unsigned: {msg}\n")
    sys.exit(1)

def is_arm64_macho(hdr):
    return len(hdr) >= 8 and struct.unpack_from("<II", hdr, 0) == (0xFEEDFACF, 0x0100000C)

def is_macho_header(hdr):
    if len(hdr) < 4:
        return False
    magic = struct.unpack_from(">I", hdr, 0)[0]
    if magic in (0xFEEDFACE, 0xCEFAEDFE, 0xFEEDFACF, 0xCFFAEDFE, 0xCAFEBABF, 0xBFBAFECA):
        return True
    if magic == 0xCAFEBABE and len(hdr) >= 8:
        return 1 <= struct.unpack_from(">I", hdr, 4)[0] <= 32
    if magic == 0xBEBAFECA and len(hdr) >= 8:
        return 1 <= struct.unpack_from("<I", hdr, 4)[0] <= 32
    return False

def is_disallowed_nested_bundle(rel):
    last = rel.rsplit("/", 1)[-1].lower()
    if any(last.endswith(ext) for ext in FORBIDDEN_BUNDLE_SUFFIXES):
        return True
    return last.endswith(".bundle") and not rel.startswith("Contents/Resources/")

root_st = os.lstat(app_root)
if not stat.S_ISDIR(root_st.st_mode):
    fail("staged bundle root is not a real directory")

seen_lower = set()
dirs = [app_root]
non_exec_files = []
files_seen = set()
macos_children = []

def walk(dir_bytes, rel_prefix):
    for name_bytes in sorted(os.listdir(dir_bytes)):
        try:
            name = name_bytes.decode("utf-8", "strict")
        except UnicodeDecodeError:
            fail(f"non-UTF-8 filename in unsigned bundle under {rel_prefix or '.'}")
        if name in ("__MACOSX", ".DS_Store") or name.startswith("._"):
            fail(f"disallowed metadata entry in unsigned bundle: {rel_prefix + '/' if rel_prefix else ''}{name}")
        if any(ord(ch) <= 0x1F or ord(ch) == 0x7F or ch in ("/", "\\") for ch in name):
            fail(f"unsafe filename in unsigned bundle: {name!r}")
        rel = f"{rel_prefix}/{name}" if rel_prefix else name
        lower = rel.lower()
        if lower in seen_lower:
            fail(f"case-colliding entry in unsigned bundle: {rel}")
        seen_lower.add(lower)
        if rel == "Contents/_CodeSignature" or rel.startswith("Contents/_CodeSignature/"):
            fail(f"unsigned bundle must not contain signature metadata: {rel}")

        full_bytes = os.path.join(dir_bytes, name_bytes)
        st = os.lstat(full_bytes)
        mode = stat.S_IMODE(st.st_mode)
        if stat.S_ISLNK(st.st_mode):
            fail(f"symlinks are not permitted in unsigned bundle: {rel}")
        if stat.S_ISDIR(st.st_mode):
            if is_disallowed_nested_bundle(rel):
                fail(f"disallowed nested bundle directory in unsigned bundle: {rel}")
            dirs.append(full_bytes)
            walk(full_bytes, rel)
        elif stat.S_ISREG(st.st_mode):
            files_seen.add(rel)
            if rel_prefix == "Contents/MacOS":
                macos_children.append(name)
            with open(full_bytes, "rb") as f:
                hdr = f.read(4096)
                if rel == "Contents/MacOS/OrbitApp":
                    if not is_arm64_macho(hdr):
                        fail("Contents/MacOS/OrbitApp is not a thin arm64 Mach-O binary")
                else:
                    if rel.startswith("Contents/MacOS/"):
                        fail(f"unexpected file in Contents/MacOS: {rel}")
                    if rel == "Contents/Resources/Orbit.icns" and hdr[:4] != b"icns":
                        fail("Contents/Resources/Orbit.icns does not have valid icns header")
                    if is_macho_header(hdr):
                        fail(f"unexpected Mach-O binary outside signing policy: {rel}")
                    if hdr[:4] == b"\x7fELF":
                        fail(f"unexpected ELF binary outside signing policy: {rel}")
                    if any(lower.endswith(ext) for ext in FORBIDDEN_NATIVE_SUFFIXES):
                        fail(f"unexpected native binary or shared library outside signing policy: {rel}")
                    if hdr[:2] == b"#!":
                        fail(f"unexpected executable script (#!) outside signing policy: {rel}")
                    if (mode & 0o111) and any(lower.endswith(ext) for ext in FORBIDDEN_EXEC_SCRIPT_SUFFIXES):
                        fail(f"unexpected executable script outside signing policy: {rel}")
                    non_exec_files.append(full_bytes)
        else:
            fail(f"unsupported special file in unsigned bundle: {rel}")

walk(os.fsencode(app_root), "")

for required in REQUIRED_FILES:
    if required not in files_seen:
        fail(f"required file missing from unsigned bundle: {required}")
if macos_children != ["OrbitApp"]:
    fail(f"unexpected Contents/MacOS entries (0-helper policy): {macos_children}")

plist_path = os.path.join(app_root, "Contents/Info.plist")
with open(plist_path, "rb") as f:
    info = plistlib.loads(f.read())

expect = {
    "CFBundleIdentifier": want_bundle_id,
    "CFBundleName": "Orbit",
    "CFBundleDisplayName": "Orbit",
    "CFBundleExecutable": "OrbitApp",
    "CFBundleIconFile": "Orbit",
    "CFBundlePackageType": "APPL",
    "CFBundleShortVersionString": want_version,
    "CFBundleVersion": want_build,
    "OrbitAppCommit": want_commit,
    "LSUIElement": True,
    "LSMultipleInstancesProhibited": True,
}
for key, want in expect.items():
    if info.get(key) != want:
        fail(f"Info.plist {key} is {info.get(key)!r}, expected {want!r}")

for key in info:
    lower = key.lower()
    if key != "OrbitAppCommit" and (
        lower.startswith("orbit") or "cef" in lower or "chromium" in lower or "bootstrap" in lower
    ):
        fail(f"Info.plist contains disallowed key {key!r}")

for d in dirs:
    os.chmod(d, 0o755)
os.chmod(os.path.join(app_root, "Contents/MacOS/OrbitApp"), 0o755)
for f in non_exec_files:
    os.chmod(f, 0o644)
PY
}

stage_check_unsigned "$STAGE_APP"

if [[ -n "$OUT_DIR" ]]; then
    mkdir -p "$OUT_DIR"
    TMP_OUT_APP="$OUT_DIR/.${BUNDLE_NAME}.tmp.$$"
    rm -rf "$TMP_OUT_APP"
    ditto --norsrc --noextattr --noacl "$STAGE_APP" "$TMP_OUT_APP"
    stage_check_unsigned "$TMP_OUT_APP"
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
    /usr/bin/python3 -I - "$TMP_ZIP" <<'PY'
import sys, zipfile

zip_path = sys.argv[1]
required = {
    "Orbit.app/Contents/Info.plist",
    "Orbit.app/Contents/MacOS/OrbitApp",
    "Orbit.app/Contents/Resources/Orbit.icns",
}
with zipfile.ZipFile(zip_path, "r") as zf:
    names = set(zf.namelist())
    for name in names:
        if name.startswith("__MACOSX/") or "/._" in name or name.startswith("._"):
            sys.exit(f"bundle-unsigned: zip contains AppleDouble/metadata entry: {name}")
        if name == "Orbit.app/Contents/_CodeSignature" or name.startswith("Orbit.app/Contents/_CodeSignature/"):
            sys.exit(f"bundle-unsigned: zip contains signature metadata: {name}")
        if not (name == "Orbit.app/" or name.startswith("Orbit.app/")):
            sys.exit(f"bundle-unsigned: zip contains unexpected root entry: {name}")
    missing = required - names
    if missing:
        sys.exit(f"bundle-unsigned: zip missing required entries: {sorted(missing)}")
PY
    mv -f "$TMP_ZIP" "$ZIP_OUT"
    TMP_ZIP=""
    echo "$ZIP_OUT"
else
    echo "$OUT_APP"
fi
