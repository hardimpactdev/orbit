#!/bin/bash
# Wraps a macOS release folder (conn-server + sdk-host/) in a signed app bundle:
#
#   Conn Server.app/Contents/
#   ├── Info.plist          com.nckrtl.conn-server, LSUIElement (no Dock icon)
#   ├── MacOS/conn-server
#   ├── Resources/          AppIcon.icns (Conn's macOS icon), sdk-host/
#   └── Helpers/Factory Portal.app  only with --with-screen: Factory Portal (the screen capture helper)
#
# Why: macOS privacy grants (Screen Recording, Files and Folders, ...) for a bare executable
# are keyed by its path, so each new install path asks again and shows no icon. The bundle
# gives the server a bundle id, a name and Conn's icon. Whether TCC then keys a launchd job's
# grants by bundle id, and keeps them across a rebuild, is not yet proven (DROP-IN.md).
# The server finds sdk-host/ in Contents/Resources (conn-provider-support, installed_helper).
# The launchd job that runs the bundle sets AssociatedBundleIdentifiers to the bundle id.
#
# Usage: tools/macos-app.sh --from <release folder> --out <dir> [--build <n[.n[.n]]>] [--commit <sha>] [--unsigned] [--with-screen]
#   --build   CFBundleVersion: one to three dot-separated integers (default: the server version)
#   --commit  the git commit the binary was built from, kept in ConnServerCommit
#   --unsigned  assemble the complete bundle without signing it. The release workflow builds this
#             on a GitHub-hosted Mac; the separate signer (tools/release/sign-macos.sh) signs it.
#   --with-screen  build macos/ConnScreen with swift and embed it as Contents/Helpers/Factory Portal.app
#             (com.nckrtl.conn-screen). In signed mode, the nested helper is signed before the outer
#             bundle; in --unsigned mode, the helper is staged unsigned for macos.app_sign or
#             tools/release/sign-macos.sh to sign inside-out.
#   CONN_SIGN_IDENTITY  codesign identity (default: the Developer ID Application identity)
# Prints the bundle path. Install it at ONE fixed path and replace it in place on updates.
set -euo pipefail

BUNDLE_ID="com.nckrtl.conn-server"
NAME="Conn Server"
SCREEN_BUNDLE_ID="com.nckrtl.conn-screen"
SCREEN_NAME="Factory Portal"
IDENTITY="${CONN_SIGN_IDENTITY:-Developer ID Application: Nick Retel (9SVJ4SYB9B)}"
here="$(cd "$(dirname "$0")/.." && pwd)"
# The Mac and iPhone apps share one icon (apps/gpui/scripts/make-icon.sh renders it).
icon_icns="$here/../gpui/icons/Conn.icns"
screen_pkg="$here/macos/ConnScreen"

fail() { echo "macos-app: $*" >&2; exit 1; }
from="" out="" build="" commit="" unsigned=0 with_screen=0
while (($#)); do
  case "$1" in
    --from) from="${2:?}"; shift 2 ;;
    --out) out="${2:?}"; shift 2 ;;
    --build) build="${2:?}"; shift 2 ;;
    --commit) commit="${2:?}"; shift 2 ;;
    --unsigned) unsigned=1; shift ;;
    --with-screen) with_screen=1; shift ;;
    *) fail "unknown argument $1" ;;
  esac
done
[[ -n "$from" && -n "$out" ]] || fail "usage: --from <release folder> --out <dir> [--build <n.n.n>] [--commit <sha>]"
[[ "$(uname -s)" == Darwin ]] || fail "builds on macOS only"
[[ -x "$from/conn-server" ]] || fail "no conn-server in $from"
[[ -f "$from/sdk-host/index.mjs" ]] || fail "no sdk-host/index.mjs in $from"
[[ -f "$icon_icns" ]] || fail "no icon at $icon_icns"
if ((with_screen)); then
  [[ -f "$screen_pkg/Package.swift" ]] || fail "no Factory Portal package at $screen_pkg"
  command -v swift >/dev/null || fail "--with-screen needs swift (Xcode or the Command Line Tools)"
fi

version="$("$from/conn-server" --version | awk 'NR == 1 {print $2}')"
if ((unsigned)); then
  semver_re='^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(-[0-9A-Za-z-]+(\.[0-9A-Za-z-]+)*)?$'
  (( ${#version} <= 64 )) && [[ "$version" =~ $semver_re ]] \
    || fail "--unsigned requires a valid semantic version (1..64 chars, no +build metadata), not $version"
  [[ "$commit" =~ ^[0-9a-f]{40}$ ]] \
    || fail "--unsigned requires --commit with a full 40-character lowercase hex git SHA"
  umask 022
else
  [[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+ ]] || fail "unexpected --version output: $version"
  [[ -z "$commit" || "$commit" =~ ^[0-9a-f]{7,40}$ ]] || fail "--commit must be a hex git SHA, not $commit"
fi
build="${build:-${version%%[-+]*}}"
# CFBundleVersion must parse as a build number (CFBundleGetVersionNumber), so no SHA in it.
[[ "$build" =~ ^[0-9]+(\.[0-9]+){0,2}$ ]] || fail "--build must be one to three dot-separated integers, not $build"

work="$(mktemp -d)"
tmp_out=""
cleanup() {
  if [[ -n "$tmp_out" && -e "$tmp_out" ]]; then
    chmod -R u+w "$tmp_out" 2>/dev/null || true
    rm -rf "$tmp_out"
  fi
  if [[ -n "$work" && -e "$work" ]]; then
    chmod -R u+w "$work" 2>/dev/null || true
    rm -rf "$work"
  fi
}
trap cleanup EXIT
app="$work/$NAME.app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
if ((unsigned)); then
  ditto --norsrc --noextattr --noacl "$from/conn-server" "$app/Contents/MacOS/conn-server"
  ditto --norsrc --noextattr --noacl "$from/sdk-host" "$app/Contents/Resources/sdk-host"
else
  ditto "$from/conn-server" "$app/Contents/MacOS/conn-server"
  ditto "$from/sdk-host" "$app/Contents/Resources/sdk-host"
fi

cp "$icon_icns" "$app/Contents/Resources/AppIcon.icns"

# The screen helper: its own bundle, so macOS keys its Screen Recording and Accessibility grants
# to com.nckrtl.conn-screen. Built outside the source tree, in the work folder.
helper="$app/Contents/Helpers/$SCREEN_NAME.app"
if ((with_screen)); then
  screen_build=(swift build -c release --arch arm64 --package-path "$screen_pkg" --scratch-path "$work/screen-build")
  "${screen_build[@]}" >&2 || fail "swift build of Factory Portal failed"
  screen_bin="$("${screen_build[@]}" --show-bin-path)/ConnScreen"
  [[ -x "$screen_bin" ]] || fail "swift build made no ConnScreen binary at $screen_bin"
  mkdir -p "$helper/Contents/MacOS" "$helper/Contents/Resources"
  if ((unsigned)); then
    ditto --norsrc --noextattr --noacl "$screen_bin" "$helper/Contents/MacOS/ConnScreen"
  else
    ditto "$screen_bin" "$helper/Contents/MacOS/ConnScreen"
  fi
  sed -e "s|__VERSION__|$version|g" -e "s|__BUILD__|$build|g" \
    "$screen_pkg/Resources/Info.plist" > "$helper/Contents/Info.plist"
  plutil -lint "$helper/Contents/Info.plist" >/dev/null
  if ((unsigned)); then
    ditto --norsrc --noextattr --noacl "$screen_pkg/Resources/$SCREEN_BUNDLE_ID.plist" "$helper/Contents/Resources/$SCREEN_BUNDLE_ID.plist"
  else
    ditto "$screen_pkg/Resources/$SCREEN_BUNDLE_ID.plist" "$helper/Contents/Resources/$SCREEN_BUNDLE_ID.plist"
  fi
fi

cat > "$app/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleDevelopmentRegion</key><string>en</string>
  <key>CFBundleDisplayName</key><string>$NAME</string>
  <key>CFBundleExecutable</key><string>conn-server</string>
  <key>CFBundleIconFile</key><string>AppIcon</string>
  <key>CFBundleIdentifier</key><string>$BUNDLE_ID</string>
  <key>CFBundleInfoDictionaryVersion</key><string>6.0</string>
  <key>CFBundleName</key><string>$NAME</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$version</string>
  <key>CFBundleVersion</key><string>$build</string>
  <key>ConnServerCommit</key><string>$commit</string>
  <key>LSMinimumSystemVersion</key><string>27.0</string>
  <key>LSUIElement</key><true/>
</dict>
</plist>
EOF
plutil -lint "$app/Contents/Info.plist" >/dev/null
[[ -n "$commit" ]] || plutil -remove ConnServerCommit "$app/Contents/Info.plist"

# The regex above is only a first filter: Core Foundation decides. CFBundleGetVersionNumber
# returns 0 for a CFBundleVersion it cannot pack (e.g. 123456789.1.1 or 1.100.1).
packed="$(/usr/bin/python3 -I - "$app" <<'PY'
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
)" || fail "could not read the bundle version with Core Foundation"
[[ "$packed" =~ ^[0-9]+$ && "$packed" != 0 ]] \
  || fail "Core Foundation cannot parse CFBundleVersion $build (CFBundleGetVersionNumber returned ${packed:-nothing})"

# Signing the bundle signs its main executable with the bundle id and seals Resources.
if ((unsigned)); then
  # Enforce macos.app_sign bundle containment, metadata, resource-type, and executable policy
  # before normalizing safe Unix modes on verified non-executable resources. Never strips +x
  # from real executable content (native binaries, shared libraries, or scripts) to conceal it.
  stage_check_unsigned() {
    /usr/bin/python3 -I - "$1" "$BUNDLE_ID" "$version" "$build" "$commit" "$with_screen" <<'PY'
import os, plistlib, stat, struct, sys

app_root = sys.argv[1]
want_bundle_id, want_version, want_build, want_commit = sys.argv[2], sys.argv[3], sys.argv[4], sys.argv[5]
with_screen = sys.argv[6] == "1"

HELPER_BUNDLE = "Contents/Helpers/Factory Portal.app"
HELPER_EXE = f"{HELPER_BUNDLE}/Contents/MacOS/ConnScreen"
HELPER_PLIST = f"{HELPER_BUNDLE}/Contents/Info.plist"
HELPER_AGENT_PLIST = f"{HELPER_BUNDLE}/Contents/Resources/com.nckrtl.conn-screen.plist"

FORBIDDEN_BUNDLE_SUFFIXES = (
    ".app", ".xpc", ".framework", ".appex", ".plugin", ".kext", ".qlgenerator", ".mdimporter",
)
FORBIDDEN_NATIVE_SUFFIXES = (".dylib", ".so", ".node", ".exe", ".dll")
FORBIDDEN_EXEC_SCRIPT_SUFFIXES = (
    ".sh", ".bash", ".zsh", ".csh", ".ksh", ".command", ".tool", ".py", ".rb", ".pl", ".bat", ".cmd",
)
# Lockfile-verified @anthropic-ai/claude-agent-sdk ships sdk.mjs at mode 0644 with a
# `#!/usr/bin/env node` header as an imported ES module (no npm bin). Permit only that
# exact non-executable path with that exact header, preserving its bytes verbatim.
ALLOWED_NON_EXEC_SHEBANG_MODULES = {
    "Contents/Resources/sdk-host/node_modules/@anthropic-ai/claude-agent-sdk/sdk.mjs": b"#!/usr/bin/env node\n",
}
REQUIRED_FILES = [
    "Contents/Info.plist",
    "Contents/MacOS/conn-server",
    "Contents/Resources/AppIcon.icns",
    "Contents/Resources/sdk-host/index.mjs",
]
ALLOWED_EXECUTABLES = {"Contents/MacOS/conn-server"}
ALLOWED_NESTED_BUNDLES = set()
if with_screen:
    REQUIRED_FILES.extend([HELPER_PLIST, HELPER_EXE, HELPER_AGENT_PLIST])
    ALLOWED_EXECUTABLES.add(HELPER_EXE)
    ALLOWED_NESTED_BUNDLES.add(HELPER_BUNDLE)

def fail(msg):
    sys.stderr.write(f"macos-app: {msg}\n")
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

def is_pe_executable(f, hdr):
    if len(hdr) < 64 or hdr[:2] != b"MZ":
        return False
    pe_offset = struct.unpack_from("<I", hdr, 60)[0]
    if pe_offset + 4 <= len(hdr):
        return hdr[pe_offset : pe_offset + 4] == b"PE\x00\x00"
    f.seek(pe_offset)
    return f.read(4) == b"PE\x00\x00"

def is_disallowed_nested_bundle(rel):
    if rel in ALLOWED_NESTED_BUNDLES:
        return False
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
helper_macos_children = []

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
        if name == "_CodeSignature" or "/_CodeSignature/" in f"/{rel}/":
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
            elif with_screen and rel_prefix == f"{HELPER_BUNDLE}/Contents/MacOS":
                helper_macos_children.append(name)
            try:
                f = open(full_bytes, "rb")
            except OSError as err:
                fail(f"cannot read {rel}: {err}")
            with f:
                hdr = f.read(4096)
                if rel in ALLOWED_EXECUTABLES:
                    if not is_arm64_macho(hdr):
                        fail(f"{rel} is not a thin arm64 Mach-O binary")
                else:
                    if rel.startswith("Contents/MacOS/"):
                        fail(f"unexpected file in Contents/MacOS: {rel}")
                    if with_screen and rel.startswith(f"{HELPER_BUNDLE}/Contents/MacOS/"):
                        fail(f"unexpected file in {HELPER_BUNDLE}/Contents/MacOS: {rel}")
                    if is_macho_header(hdr):
                        fail(f"unexpected Mach-O binary outside signing policy: {rel}")
                    if hdr[:4] == b"\x7fELF":
                        fail(f"unexpected ELF binary outside signing policy: {rel}")
                    if is_pe_executable(f, hdr):
                        fail(f"unexpected PE binary outside signing policy: {rel}")
                    if any(lower.endswith(ext) for ext in FORBIDDEN_NATIVE_SUFFIXES):
                        fail(f"unexpected native binary or shared library outside signing policy: {rel}")
                    if hdr[:2] == b"#!":
                        allowed_hdr = ALLOWED_NON_EXEC_SHEBANG_MODULES.get(rel)
                        if allowed_hdr is None:
                            fail(f"unexpected executable script (#!) outside signing policy: {rel}")
                        if mode & 0o111:
                            fail(f"unexpected executable script (#! with mode {mode:o}) outside signing policy: {rel}")
                        if not hdr.startswith(allowed_hdr):
                            fail(f"unexpected executable script (#! header) outside signing policy: {rel}")
                    if (mode & 0o111) and any(lower.endswith(ext) for ext in FORBIDDEN_EXEC_SCRIPT_SUFFIXES):
                        fail(f"unexpected executable script outside signing policy: {rel}")
                    non_exec_files.append(full_bytes)
        else:
            fail(f"unsupported special file in unsigned bundle: {rel}")

walk(os.fsencode(app_root), "")

for required in REQUIRED_FILES:
    if required not in files_seen:
        fail(f"required file missing from unsigned bundle: {required}")
if macos_children != ["conn-server"]:
    fail(f"unexpected Contents/MacOS entries: {macos_children}")
if with_screen and helper_macos_children != ["ConnScreen"]:
    fail(f"unexpected {HELPER_BUNDLE}/Contents/MacOS entries: {helper_macos_children}")

plist_path = os.path.join(app_root, "Contents/Info.plist")
try:
    with open(plist_path, "rb") as f:
        info = plistlib.loads(f.read())
except Exception as err:
    fail(f"invalid Contents/Info.plist: {err}")

expect = {
    "CFBundleIdentifier": want_bundle_id,
    "CFBundleExecutable": "conn-server",
    "CFBundlePackageType": "APPL",
    "CFBundleShortVersionString": want_version,
    "ConnServerCommit": want_commit,
    "LSUIElement": True,
}
for key, want in expect.items():
    if info.get(key) != want:
        fail(f"Info.plist {key} is {info.get(key)!r}, expected {want!r}")

if with_screen:
    helper_plist_path = os.path.join(app_root, HELPER_PLIST)
    try:
        with open(helper_plist_path, "rb") as f:
            helper_info = plistlib.loads(f.read())
    except Exception as err:
        fail(f"invalid {HELPER_PLIST}: {err}")
    helper_expect = {
        "CFBundleIdentifier": "com.nckrtl.conn-screen",
        "CFBundleDisplayName": "Factory Portal",
        "CFBundleName": "Factory Portal",
        "CFBundleExecutable": "ConnScreen",
        "CFBundlePackageType": "APPL",
        "CFBundleShortVersionString": want_version,
        "CFBundleVersion": want_build,
        "LSUIElement": True,
    }
    for key, want in helper_expect.items():
        if helper_info.get(key) != want:
            fail(f"{HELPER_PLIST} {key} is {helper_info.get(key)!r}, expected {want!r}")

# Normalize Unix modes only after every content and policy check passed.
for d in dirs:
    os.chmod(d, 0o755)
for exe in ALLOWED_EXECUTABLES:
    os.chmod(os.path.join(app_root, exe), 0o755)
for f in non_exec_files:
    os.chmod(f, 0o644)
PY
  }

  stage_check_unsigned "$app"
  mkdir -p "$out"
  tmp_out="$out/.$NAME.app.tmp.$$"
  rm -rf "$tmp_out"
  ditto --norsrc --noextattr --noacl "$app" "$tmp_out"
  # Re-verify and clear any special mode bits (such as setgid) inherited from $out.
  stage_check_unsigned "$tmp_out"
  rm -rf "${out:?}/$NAME.app"
  mv "$tmp_out" "$out/$NAME.app"
  tmp_out=""
  echo "$out/$NAME.app"
  exit 0
fi
# Inside out: the nested helper first, so the outer signature seals its signed bundle.
if ((with_screen)); then
  codesign --force --sign "$IDENTITY" --options runtime --timestamp "$helper"
  helper_id="$(codesign -dv "$helper" 2>&1 | sed -n 's/^Identifier=//p')"
  [[ "$helper_id" == "$SCREEN_BUNDLE_ID" ]] || fail "signed helper identifier is $helper_id, not $SCREEN_BUNDLE_ID"
fi
codesign --force --sign "$IDENTITY" --options runtime --timestamp "$app"
codesign --verify --deep --strict "$app"
id="$(codesign -dv "$app" 2>&1 | sed -n 's/^Identifier=//p')"
[[ "$id" == "$BUNDLE_ID" ]] || fail "signed identifier is $id, not $BUNDLE_ID"

mkdir -p "$out"
rm -rf "${out:?}/$NAME.app"
ditto "$app" "$out/$NAME.app"
echo "$out/$NAME.app"
