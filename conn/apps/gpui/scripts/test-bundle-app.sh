#!/usr/bin/env bash
# Offline fixture checks for bundle-app.sh (runs on Linux and macOS without a Rust build or
# signing identity):
# 1. Default signed mode (`debug` and `release`): builds `conn-browser-panel`, fails when missing,
#    signs with codesign, leaves an existing bundle untouched on a failed rebuild, never runs
#    Bun, and ships no packaged web panels (hosted panels load from Orbit, not the bundle): the
#    fixture panel source trees stay out of `Contents/Resources/panels`, and a panel tree left
#    in an earlier bundle is removed.
#    Default mode also builds `conn-cef-host` and nests it in
#    `Contents/Helpers/Conn CEF Host.app`, signed inside out before Commander.
# 2. Unsigned release assembly (`--unsigned-release` / `release --unsigned`): builds and requires
#    Commander's helpers (`conn-browser-panel`, `conn-database-helper`) and the nested
#    `Contents/Helpers/Conn CEF Host.app` (`conn-cef-host` plus the CEF helpers
#    `conn-cef-helper` + `conn-cef-renderer` staged byte-identically from
#    `-p conn-web --features cef --bin conn-cef-helper`, its own `dev.hardimpact.conn.cef-host`
#    plist with the same pins and `LSUIElement`), optionally records verified Chromium release pins
#    (`OrbitCefVersion`, `OrbitCefArchiveSha256`, `OrbitCefArchiveBytes`) when all three `--cef-*`
#    flags are passed, never runs `codesign` or `security`, omits `Contents/_CodeSignature`,
#    normalizes Unix modes, packages a clean resource-fork-free ZIP via
#    `ditto -c -k --keepParent --norsrc --noextattr --noacl`, verifies every `macos.app_sign`
#    archive/plist/executable/mode invariant, and fails closed on bad profiles, `--install`,
#    non-release bundle IDs, partial/invalid `--cef-*` flags, missing helpers, symlinks, or
#    `.dylib`s, and ships no `Contents/Resources/panels`.
set -euo pipefail
SCRIPTS="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

FAILURES=0
fail() {
  echo "FAIL: $*" >&2
  FAILURES=$((FAILURES + 1))
}

command -v python3 >/dev/null 2>&1 || { echo "test-bundle-app.sh needs python3" >&2; exit 1; }

# Writes a minimal valid 64-bit little-endian arm64 Mach-O header stub (matches app_sign.rs).
write_macho_stub() {
  python3 - "$1" <<'PY'
import pathlib, struct, sys
p = pathlib.Path(sys.argv[1])
p.parent.mkdir(parents=True, exist_ok=True)
# MH_MAGIC_64 (0xfeedfacf), CPU_TYPE_ARM64 (0x0100000c), CPU_SUBTYPE_ARM64_ALL, MH_EXECUTE
p.write_bytes(struct.pack("<IIIIIIII", 0xfeedfacf, 0x0100000c, 0, 2, 0, 0, 0, 0))
p.chmod(0o755)
PY
}

# Scratch layout: <repo>/apps/gpui/scripts/bundle-app.sh plus stubs on PATH.
setup() {
  local repo="$WORK/$1"
  mkdir -p "$repo/apps/gpui/scripts" "$repo/stubs"
  cp "$SCRIPTS/bundle-app.sh" "$repo/apps/gpui/scripts/"
  mkdir -p "$repo/apps/gpui/icons"
  printf 'icns\0\0\0\x08' > "$repo/apps/gpui/icons/Conn.icns"
  # Two hosted panel source trees, already built: Orbit serves them, so none may reach the bundle.
  for pair in one:panel-one two:panel-two; do
    mkdir -p "$repo/apps/gpui/panels/${pair%%:*}/dist"
    printf '{ "name": "%s", "packageManager": "bun@1.4.3" }\n' "${pair%%:*}" \
      > "$repo/apps/gpui/panels/${pair%%:*}/package.json"
    : > "$repo/apps/gpui/panels/${pair%%:*}/bun.lock"
    printf '{ "id": "%s", "entry": "dist/index.html" }\n' "${pair#*:}" \
      > "$repo/apps/gpui/panels/${pair%%:*}/conn-panel.json"
    printf '<!doctype html>' > "$repo/apps/gpui/panels/${pair%%:*}/dist/index.html"
  done
  for profile in debug release; do
    write_macho_stub "$repo/apps/gpui/target/$profile/conn"
  done

  # Stub cargo: records its args and cwd.
  # STUB_CARGO_CREATES=1 creates requested helper binaries (`conn-browser-panel`,
  # `conn-database-helper`, `conn-cef-helper`). Set STUB_CARGO_SKIP_BROWSER=1,
  # STUB_CARGO_SKIP_DB=1, or STUB_CARGO_SKIP_CEF=1 to test missing-helper failures.
  cat > "$repo/stubs/cargo" <<'STUB'
#!/usr/bin/env bash
echo "$PWD|$*" >> "$STUB_CARGO_LOG"
[[ -z "${STUB_CARGO_ENV_LOG:-}" ]] || echo "$*|CONN_WEB_OFFICIAL_RELEASE=${CONN_WEB_OFFICIAL_RELEASE-<unset>}" >> "$STUB_CARGO_ENV_LOG"
profile=debug
[[ " $* " == *" --release "* ]] && profile=release
target_base="${CARGO_TARGET_DIR:-$PWD/target}"
[[ "$target_base" == /* ]] || target_base="$PWD/$target_base"
write_macho() {
  python3 - "$1" "${2:-stub}" <<'PY'
import pathlib, struct, sys
p = pathlib.Path(sys.argv[1])
tag = sys.argv[2].encode("utf-8")
p.parent.mkdir(parents=True, exist_ok=True)
p.write_bytes(struct.pack("<IIIIIIII", 0xfeedfacf, 0x0100000c, 0, 2, 0, 0, 0, 0) + tag)
p.chmod(0o755)
PY
}
if [[ "${STUB_CARGO_CREATES:-0}" == "1" ]]; then
  if [[ " $* " == *" conn-browser-panel "* && "${STUB_CARGO_SKIP_BROWSER:-0}" != "1" ]]; then
    write_macho "$target_base/$profile/conn-browser-panel" "browser-panel"
  fi
  if [[ " $* " == *" conn-database-helper "* && "${STUB_CARGO_SKIP_DB:-0}" != "1" ]]; then
    write_macho "$target_base/$profile/conn-database-helper" "database-helper"
  fi
  if [[ " $* " == *" conn-cef-helper "* && "${STUB_CARGO_SKIP_CEF:-0}" != "1" ]]; then
    write_macho "$target_base/$profile/conn-cef-helper" "cef-helper"
  fi
  if [[ " $* " == *" conn-cef-host "* && "${STUB_CARGO_SKIP_HOST:-0}" != "1" ]]; then
    write_macho "$target_base/$profile/conn-cef-host" "cef-host"
  fi
  if [[ " $* " == *" conn-panel-service "* && "${STUB_CARGO_SKIP_PANEL_SERVICE:-0}" != "1" ]]; then
    write_macho "$target_base/$profile/conn-panel-service" "panel-service"
  fi
fi
STUB

  # Stub bun: records every call and fails, so a bundle that still builds panels fails loudly.
  cat > "$repo/stubs/bun" <<'STUB'
#!/usr/bin/env bash
echo "$PWD|$*" >> "$STUB_BUN_LOG"
exit 1
STUB

  # Stub codesign & security: log every call so unsigned release tests prove neither runs.
  cat > "$repo/stubs/codesign" <<'STUB'
#!/usr/bin/env bash
[[ -z "${STUB_CODESIGN_LOG:-}" ]] || echo "$*" >> "$STUB_CODESIGN_LOG"
exit 0
STUB
  cat > "$repo/stubs/security" <<'STUB'
#!/usr/bin/env bash
[[ -z "${STUB_SECURITY_LOG:-}" ]] || echo "$*" >> "$STUB_SECURITY_LOG"
exit 0
STUB

  # Stub plutil: verifies `-convert xml1 <plist>` and re-serializes via Python plistlib.
  # Optional STUB_PLIST_HOOK runs in the bundle's `Contents` folder afterwards, the last step
  # before bundle-app.sh audits the staged tree, to inject edge-case fixtures (stray +x modes,
  # symlinks, .dylib files).
  cat > "$repo/stubs/plutil" <<'STUB'
#!/usr/bin/env bash
[[ -z "${STUB_PLUTIL_LOG:-}" ]] || echo "$*" >> "$STUB_PLUTIL_LOG"
if [[ "${1:-}" == "-convert" && "${2:-}" == "xml1" && -n "${3:-}" ]]; then
  python3 - "$3" <<'PY'
import pathlib, plistlib, sys
p = pathlib.Path(sys.argv[1])
data = plistlib.loads(p.read_bytes())
p.write_bytes(plistlib.dumps(data, fmt=plistlib.FMT_XML, sort_keys=True))
PY
  if [[ -n "${STUB_PLIST_HOOK:-}" ]]; then
    (cd "$(dirname "$3")" && eval "$STUB_PLIST_HOOK")
  fi
  exit 0
fi
echo "stub plutil: unexpected args: $*" >&2
exit 2
STUB

  # Stub ditto: records every call and either creates a real Unix-mode ZIP (matching
  # `ditto -c -k --keepParent --norsrc --noextattr --noacl`) or copies a directory cleanly.
  cat > "$repo/stubs/ditto" <<'STUB'
#!/usr/bin/env bash
[[ -z "${STUB_DITTO_LOG:-}" ]] || echo "$*" >> "$STUB_DITTO_LOG"
if [[ "${1:-}" == "-c" ]]; then
  # Expect: -c -k --keepParent --norsrc --noextattr --noacl <src> <zip>
  src="${@: -2:1}"
  dst="${@: -1}"
  python3 - "$src" "$dst" <<'PY'
import os, pathlib, stat, sys, zipfile

src = pathlib.Path(sys.argv[1])
dst = pathlib.Path(sys.argv[2])
base = src.parent

def add_entry(zf, path):
    st = os.lstat(path)
    rel = path.relative_to(base).as_posix()
    if stat.S_ISDIR(st.st_mode):
        zi = zipfile.ZipInfo(rel + "/")
        zi.create_system = 3
        zi.external_attr = (st.st_mode & 0xFFFF) << 16
        zf.writestr(zi, b"")
    elif stat.S_ISREG(st.st_mode):
        zi = zipfile.ZipInfo(rel)
        zi.create_system = 3
        zi.compress_type = zipfile.ZIP_DEFLATED
        zi.external_attr = (st.st_mode & 0xFFFF) << 16
        zf.writestr(zi, path.read_bytes())
    else:
        raise RuntimeError(f"unsupported file type for {path}")

with zipfile.ZipFile(dst, "w", compression=zipfile.ZIP_DEFLATED) as zf:
    add_entry(zf, src)
    for root, dirs, files in os.walk(src, followlinks=False):
        dirs.sort()
        files.sort()
        root_p = pathlib.Path(root)
        for d in dirs:
            add_entry(zf, root_p / d)
        for f in files:
            add_entry(zf, root_p / f)
PY
  exit 0
fi
src="${@: -2:1}"
dst="${@: -1}"
cp -R "$src" "$dst"
STUB

  chmod +x "$repo/stubs/"*
  echo "$repo"
}

# Audits a produced unsigned ZIP against every macos.app_sign contract invariant from
# crates/proto/src/macos_signing.rs and crates/agent/src/macos/app_sign.rs, including
# CFBundleShortVersionString, OrbitSourceCommit, exact 5 executables (with byte-identical
# conn-cef-helper / conn-cef-renderer), and optional OrbitCef* release pins.
verify_unsigned_commander_zip() {
  python3 - "$1" "$2" "$3" "${4:-}" "${5:-}" "${6:-}" <<'PY'
import pathlib, plistlib, struct, sys, zipfile

zip_path = pathlib.Path(sys.argv[1])
want_version = sys.argv[2]
want_commit = sys.argv[3]
want_cef_version = sys.argv[4]
want_cef_sha = sys.argv[5]
want_cef_bytes = sys.argv[6]
raw = zip_path.read_bytes()
assert raw[:4] == b"PK\x03\x04", "missing ZIP local header magic"
assert 22 <= len(raw) <= 512 * 1024 * 1024, f"zip size out of bounds: {len(raw)}"

bundle_name = "Conn.app"
host_name = f"{bundle_name}/Contents/Helpers/Conn CEF Host.app"
allowed_execs = {
    f"{bundle_name}/Contents/MacOS/conn",
    f"{bundle_name}/Contents/MacOS/conn-browser-panel",
    f"{bundle_name}/Contents/MacOS/conn-database-helper",
    f"{bundle_name}/Contents/MacOS/conn-panel-service",
    f"{host_name}/Contents/MacOS/conn-cef-host",
    f"{host_name}/Contents/MacOS/conn-cef-helper",
    f"{host_name}/Contents/MacOS/conn-cef-renderer",
}

def is_macho(data: bytes) -> bool:
    if len(data) < 4:
        return False
    magic = struct.unpack(">I", data[:4])[0]
    if magic in (0xfeedface, 0xcefaedfe, 0xfeedfacf, 0xcffaedfe, 0xcafebabf, 0xbfbafeca):
        return True
    if magic in (0xcafebabe, 0xbebafeca) and len(data) >= 8:
        nfat = struct.unpack(">I" if magic == 0xcafebabe else "<I", data[4:8])[0]
        return 1 <= nfat <= 32
    return False

seen_lower = set()
files = {}
with zipfile.ZipFile(zip_path, "r") as zf:
    infos = zf.infolist()
    assert 1 <= len(infos) <= 32768, f"entry count out of bounds: {len(infos)}"
    total_uncompressed = 0
    for info in infos:
        name = info.filename
        assert (info.flag_bits & 0x1) == 0, f"{name}: encrypted"
        assert info.compress_type in (0, 8), f"{name}: unsupported method {info.compress_type}"
        assert info.create_system == 3, f"{name}: missing Unix create_system (got {info.create_system})"
        unix_mode = info.external_attr >> 16
        ftype = unix_mode & 0o170000
        perm = unix_mode & 0o7777
        assert ftype in (0o100000, 0o040000), f"{name}: disallowed file type 0o{ftype:o}"
        is_dir = ftype == 0o040000
        assert (perm & 0o7000) == 0, f"{name}: setuid/setgid/sticky mode 0o{perm:o}"
        assert (perm & 0o022) == 0, f"{name}: group/world-writable mode 0o{perm:o}"
        if is_dir:
            assert info.file_size == 0, f"{name}: non-empty dir"
            norm = name[:-1] if name.endswith("/") else name
            if norm.lower().endswith((".app", ".xpc", ".framework", ".appex", ".plugin")) and norm != bundle_name:
                assert norm == host_name, f"{norm}: the only nested bundle allowed is the CEF host"
        else:
            assert not name.endswith("/"), f"{name}: regular file ends with '/'"
            assert (perm & 0o444) == 0o444, f"{name}: file mode 0o{perm:o} not readable"
            norm = name
        assert norm == bundle_name or norm.startswith(f"{bundle_name}/"), f"{norm}: outside {bundle_name}/"
        parts = norm.split("/")
        assert all(p not in ("", ".", "..", "__MACOSX") and not p.startswith("._") for p in parts), f"{norm}: unsafe segment"
        assert norm.lower() not in seen_lower, f"{norm}: duplicate or case-colliding"
        seen_lower.add(norm.lower())
        assert not (norm == f"{bundle_name}/Contents/_CodeSignature" or norm.startswith(f"{bundle_name}/Contents/_CodeSignature/")), f"{norm}: _CodeSignature forbidden in unsigned input"

        # Verify local header matches central directory name.
        off = info.header_offset
        assert raw[off:off+4] == b"PK\x03\x04", f"{name}: bad local header magic"
        local_name_len = struct.unpack("<H", raw[off+26:off+28])[0]
        local_name = raw[off+30:off+30+local_name_len].decode("utf-8")
        assert local_name == name, f"{name}: local header disagrees ({local_name!r})"

        total_uncompressed += info.file_size
        if not is_dir:
            data = zf.read(info)
            files[norm] = (perm, data)
            lower = norm.lower()
            if norm in allowed_execs:
                assert is_macho(data), f"{norm}: approved executable is not Mach-O"
                assert (perm & 0o777) == 0o755, f"{norm}: mode 0o{perm:o}, expected 0o755"
            else:
                assert not is_macho(data), f"{norm}: unexpected Mach-O outside signing policy"
                assert (perm & 0o111) == 0, f"{norm}: unexpected execute bit 0o{perm:o} outside signing policy"
                assert not lower.endswith((".dylib", ".so")), f"{norm}: unexpected shared lib"
        else:
            assert (perm & 0o777) == 0o755, f"{norm}: dir mode 0o{perm:o}, expected 0o755"
    assert total_uncompressed <= 1024 * 1024 * 1024, f"total uncompressed too large: {total_uncompressed}"

for req in allowed_execs:
    assert req in files, f"{req}: required approved executable missing"
outer_macos = sorted(n.rsplit("/", 1)[1] for n in files if n.startswith(f"{bundle_name}/Contents/MacOS/"))
assert outer_macos == ["conn", "conn-browser-panel", "conn-database-helper", "conn-panel-service"], f"outer Contents/MacOS: {outer_macos}"
host_macos = sorted(n.rsplit("/", 1)[1] for n in files if n.startswith(f"{host_name}/Contents/MacOS/"))
assert host_macos == ["conn-cef-helper", "conn-cef-host", "conn-cef-renderer"], f"host Contents/MacOS: {host_macos}"
helpers = sorted({n.split("/")[3] for n in files if n.startswith(f"{bundle_name}/Contents/Helpers/")})
assert helpers == ["Conn CEF Host.app"], f"Contents/Helpers: {helpers}"
cef_helper_bytes = files[f"{host_name}/Contents/MacOS/conn-cef-helper"][1]
cef_renderer_bytes = files[f"{host_name}/Contents/MacOS/conn-cef-renderer"][1]
host_bytes = files[f"{host_name}/Contents/MacOS/conn-cef-host"][1]
assert host_bytes != cef_helper_bytes, "conn-cef-host must come from conn-cef-host, not the helper"
browser_panel_bytes = files[f"{bundle_name}/Contents/MacOS/conn-browser-panel"][1]
assert cef_helper_bytes == cef_renderer_bytes, "conn-cef-helper and conn-cef-renderer must be byte-identical pre-sign"
assert cef_helper_bytes != browser_panel_bytes, "conn-cef-helper must come from conn-web, not conn-browser-panel"
assert f"{bundle_name}/Contents/Resources/Conn.icns" in files, "missing Conn.icns"
packaged_panels = sorted(n for n in seen_lower if n == f"{bundle_name}/contents/resources/panels".lower()
                         or n.startswith(f"{bundle_name}/contents/resources/panels/".lower()))
assert not packaged_panels, f"packaged web panels must not ship: {packaged_panels}"

plist_entry = files.get(f"{bundle_name}/Contents/Info.plist")
assert plist_entry is not None, "missing Info.plist"
plist = plistlib.loads(plist_entry[1])
assert plist.get("CFBundleIdentifier") == "dev.hardimpact.conn", f"bad CFBundleIdentifier: {plist.get('CFBundleIdentifier')!r}"
assert plist.get("CFBundleExecutable") == "conn", f"bad CFBundleExecutable: {plist.get('CFBundleExecutable')!r}"
assert plist.get("CFBundlePackageType") == "APPL", f"bad CFBundlePackageType: {plist.get('CFBundlePackageType')!r}"
assert plist.get("CFBundleName") == "Conn", f"bad CFBundleName: {plist.get('CFBundleName')!r}"
assert plist.get("CFBundleDisplayName") == "Conn", f"bad CFBundleDisplayName: {plist.get('CFBundleDisplayName')!r}"
assert plist.get("CFBundleShortVersionString") == want_version, f"bad CFBundleShortVersionString: {plist.get('CFBundleShortVersionString')!r} != {want_version!r}"
assert plist.get("OrbitSourceCommit") == want_commit, f"bad OrbitSourceCommit: {plist.get('OrbitSourceCommit')!r} != {want_commit!r}"
cef_keys = ("OrbitCefVersion", "OrbitCefArchiveSha256", "OrbitCefArchiveBytes")
if want_cef_version:
    assert isinstance(plist.get("OrbitCefVersion"), str) and plist["OrbitCefVersion"] == want_cef_version, (
        f"bad OrbitCefVersion: {plist.get('OrbitCefVersion')!r} != {want_cef_version!r}"
    )
    assert isinstance(plist.get("OrbitCefArchiveSha256"), str) and plist["OrbitCefArchiveSha256"] == want_cef_sha, (
        f"bad OrbitCefArchiveSha256: {plist.get('OrbitCefArchiveSha256')!r} != {want_cef_sha!r}"
    )
    val_bytes = plist.get("OrbitCefArchiveBytes")
    assert isinstance(val_bytes, int) and not isinstance(val_bytes, bool) and val_bytes == int(want_cef_bytes), (
        f"bad OrbitCefArchiveBytes: {val_bytes!r} ({type(val_bytes).__name__}) != {int(want_cef_bytes)!r}"
    )
else:
    for key in cef_keys:
        assert key not in plist, f"unexpected {key} in unpinned Info.plist: {plist.get(key)!r}"
assert plist.get("LSMinimumSystemVersion") == "27.0", f"bad LSMinimumSystemVersion: {plist.get('LSMinimumSystemVersion')!r}"
url_types = plist.get("CFBundleURLTypes") or []
assert len(url_types) == 1 and url_types[0].get("CFBundleURLSchemes") == ["orbit", "conn"], f"bad URL schemes: {url_types!r}"

host_entry = files.get(f"{host_name}/Contents/Info.plist")
assert host_entry is not None, "missing the CEF host's Info.plist"
assert host_entry[1].startswith(b"<?xml"), "the CEF host's Info.plist must be canonical XML"
host = plistlib.loads(host_entry[1])
assert host.get("CFBundleIdentifier") == "dev.hardimpact.conn.cef-host", f"bad host id: {host.get('CFBundleIdentifier')!r}"
assert host.get("CFBundleExecutable") == "conn-cef-host", f"bad host executable: {host.get('CFBundleExecutable')!r}"
assert host.get("CFBundlePackageType") == "APPL", f"bad host package type: {host.get('CFBundlePackageType')!r}"
assert host.get("CFBundleName") == "Conn CEF Host", f"bad host name: {host.get('CFBundleName')!r}"
assert host.get("LSUIElement") is True, f"the host must be an agent app: {host.get('LSUIElement')!r}"
assert "CFBundleURLTypes" not in host, "the host declares no URL schemes"
assert host.get("OrbitSourceCommit") == plist.get("OrbitSourceCommit"), "host OrbitSourceCommit must match Commander's"
assert host.get("CFBundleShortVersionString") == plist.get("CFBundleShortVersionString"), "host version must match"
for key in cef_keys:
    assert host.get(key) == plist.get(key), f"host {key} must match Commander's: {host.get(key)!r} != {plist.get(key)!r}"
PY
}

verify_plist_keys() {
  python3 - "$1" "$2" "$3" "${4:-}" "${5:-}" "${6:-}" <<'PY'
import pathlib, plistlib, sys
plist = plistlib.loads(pathlib.Path(sys.argv[1]).read_bytes())
want_version = sys.argv[2]
want_commit = sys.argv[3]
want_cef_version = sys.argv[4]
want_cef_sha = sys.argv[5]
want_cef_bytes = sys.argv[6]
assert plist.get("CFBundleShortVersionString") == want_version, (
    f"CFBundleShortVersionString={plist.get('CFBundleShortVersionString')!r}, expected {want_version!r}"
)
if want_commit == "":
    assert "OrbitSourceCommit" not in plist, f"unexpected OrbitSourceCommit in default plist: {plist.get('OrbitSourceCommit')!r}"
else:
    assert plist.get("OrbitSourceCommit") == want_commit, (
        f"OrbitSourceCommit={plist.get('OrbitSourceCommit')!r}, expected {want_commit!r}"
    )
cef_keys = ("OrbitCefVersion", "OrbitCefArchiveSha256", "OrbitCefArchiveBytes")
if want_cef_version == "":
    for key in cef_keys:
        assert key not in plist, f"unexpected {key} in plist: {plist.get(key)!r}"
else:
    assert isinstance(plist.get("OrbitCefVersion"), str) and plist["OrbitCefVersion"] == want_cef_version, (
        f"OrbitCefVersion={plist.get('OrbitCefVersion')!r}, expected {want_cef_version!r}"
    )
    assert isinstance(plist.get("OrbitCefArchiveSha256"), str) and plist["OrbitCefArchiveSha256"] == want_cef_sha, (
        f"OrbitCefArchiveSha256={plist.get('OrbitCefArchiveSha256')!r}, expected {want_cef_sha!r}"
    )
    val_bytes = plist.get("OrbitCefArchiveBytes")
    assert isinstance(val_bytes, int) and not isinstance(val_bytes, bool) and val_bytes == int(want_cef_bytes), (
        f"OrbitCefArchiveBytes={val_bytes!r} ({type(val_bytes).__name__}), expected {int(want_cef_bytes)!r}"
    )
PY
}

SAMPLE_VERSION="0.4.2-rc.1"
SAMPLE_COMMIT="2a942188827d36092d3b2fb06679aab2a46d44fc"
SAMPLE_CEF_VERSION="156.0.26+g8ea0c73+chromium-156.0.8078.88"
SAMPLE_CEF_SHA256="aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
SAMPLE_CEF_BYTES="142345678"

run_bundle() {
  local repo="$1" profile="$2" creates="$3"
  env -u CARGO_TARGET_DIR -u CONN_BUN -u CONN_BUNDLE_ID -u CONN_INSTALL_APPLICATIONS \
    PATH="$repo/stubs:$PATH" STUB_CARGO_LOG="$repo/cargo.log" \
    STUB_CARGO_ENV_LOG="$repo/cargo-env.log" \
    STUB_BUN_LOG="$repo/bun.log" \
    STUB_CODESIGN_LOG="$repo/codesign.log" STUB_SECURITY_LOG="$repo/security.log" \
    STUB_PLUTIL_LOG="$repo/plutil.log" STUB_DITTO_LOG="$repo/ditto.log" \
    STUB_CARGO_CREATES="$creates" CONN_DEV_SIGNING_IDENTITY=- \
    CONN_WEB_OFFICIAL_RELEASE=1 CONN_INSTALL_DIR="$repo/Applications" \
    "$repo/apps/gpui/scripts/bundle-app.sh" "$profile" "${@:4}" > "$repo/out.log" 2>&1
}

run_unsigned() {
  local repo="$1"
  shift
  env -u CARGO_TARGET_DIR -u CONN_BUN -u CONN_BUNDLE_ID -u CONN_INSTALL_APPLICATIONS \
    -u CONN_WEB_OFFICIAL_RELEASE \
    PATH="$repo/stubs:$PATH" STUB_CARGO_LOG="$repo/cargo.log" \
    STUB_CARGO_ENV_LOG="$repo/cargo-env.log" \
    STUB_BUN_LOG="$repo/bun.log" \
    STUB_CODESIGN_LOG="$repo/codesign.log" STUB_SECURITY_LOG="$repo/security.log" \
    STUB_PLUTIL_LOG="$repo/plutil.log" STUB_DITTO_LOG="$repo/ditto.log" \
    STUB_CARGO_CREATES="${STUB_CARGO_CREATES:-1}" \
    "$repo/apps/gpui/scripts/bundle-app.sh" "$@" > "$repo/out.log" 2>&1
}

# ---- 1. Default signed mode (preserved behavior) ---------------------------------------------
for profile in debug release; do
  want_args="build -p conn-browser-panel"
  [[ "$profile" == "release" ]] && want_args+=" --release"
  # Release and dev bundles never share a path: `Conn.app` vs `Conn Dev.app`.
  bundle="Conn Dev.app"
  [[ "$profile" == "release" ]] && bundle="Conn.app"

  # Missing binary after the build step: bundle-app.sh must exit non-zero, never skip.
  repo="$(setup "missing-$profile")"
  if run_bundle "$repo" "$profile" 0; then
    fail "$profile: bundle-app.sh succeeded without conn-browser-panel"
  elif ! grep -q "missing conn-browser-panel ($profile)" "$repo/out.log"; then
    fail "$profile: no clear missing-binary message: $(cat "$repo/out.log")"
  fi
  if [[ "$(cat "$repo/cargo.log" 2>/dev/null)" != "$repo|$want_args" ]]; then
    fail "$profile: expected cargo '$want_args' from repo root, got: $(cat "$repo/cargo.log" 2>/dev/null)"
  fi

  # Build step produces the binary: it lands in the bundle, and default mode signs it.
  repo="$(setup "present-$profile")"
  if ! run_bundle "$repo" "$profile" 1; then
    fail "$profile: bundle-app.sh failed with conn-browser-panel built: $(cat "$repo/out.log")"
  elif [[ ! -x "$repo/apps/gpui/target/$profile/$bundle/Contents/MacOS/conn-browser-panel" ]]; then
    fail "$profile: conn-browser-panel not copied into the bundle"
  elif [[ ! -s "$repo/codesign.log" ]]; then
    fail "$profile: default mode did not invoke codesign"
  fi
  want_id="dev.hardimpact.conn.dev"
  [[ "$profile" == "release" ]] && want_id="dev.hardimpact.conn"
  if ! grep -q -- "--identifier $want_id " "$repo/codesign.log"; then
    fail "$profile: expected codesign identifier $want_id, got: $(cat "$repo/codesign.log")"
  fi
  # The persistent CEF host is built and nested, and signed inside out before Commander.
  host_app="$repo/apps/gpui/target/$profile/$bundle/Contents/Helpers/Conn CEF Host.app"
  [[ -x "$host_app/Contents/MacOS/conn-cef-host" ]] \
    || fail "$profile: conn-cef-host not nested in Conn CEF Host.app"
  [[ ! -e "$repo/apps/gpui/target/$profile/$bundle/Contents/MacOS/conn-cef-helper" ]] \
    || fail "$profile: flat CEF helper in Contents/MacOS"
  want_host_build="$repo/apps/gpui|build -p conn-cef-host --bin conn-cef-host"
  [[ "$profile" == "release" ]] && want_host_build+=" --release"
  grep -qxF "$want_host_build" "$repo/cargo.log" \
    || fail "$profile: expected '$want_host_build', got: $(cat "$repo/cargo.log")"
  host_id="$(python3 -c 'import pathlib, plistlib, sys; d = plistlib.loads(pathlib.Path(sys.argv[1]).read_bytes()); print(d.get("CFBundleIdentifier", ""), d.get("CFBundleExecutable", ""), d.get("LSUIElement"), "CFBundleURLTypes" in d)' \
    "$host_app/Contents/Info.plist" 2>/dev/null || true)"
  [[ "$host_id" == "$want_id.cef-host conn-cef-host True False" ]] \
    || fail "$profile: unexpected host plist: $host_id"
  first_sign="$(head -n 1 "$repo/codesign.log")"
  last_sign="$(tail -n 1 "$repo/codesign.log")"
  [[ "$first_sign" == *"--identifier $want_id.cef-host "*"/Contents/MacOS/conn-cef-host" ]] \
    || fail "$profile: the host's executable must be signed first, got: $first_sign"
  [[ "$last_sign" == *"--identifier $want_id "*"/$bundle" ]] \
    || fail "$profile: the outer bundle must be signed last, got: $last_sign"
  grep -q -- "--identifier $want_id.cef-host .*Conn CEF Host.app$" "$repo/codesign.log" \
    || fail "$profile: the nested host bundle must be signed: $(cat "$repo/codesign.log")"
  # The panel service is built, signed under its own identifier and renamed into place, never
  # rewritten in place: a running service keeps its old inode.
  service="$repo/apps/gpui/target/$profile/$bundle/Contents/MacOS/conn-panel-service"
  [[ -x "$service" ]] || fail "$profile: conn-panel-service not in Contents/MacOS"
  want_service_build="$repo/apps/gpui|build -p conn-panel-service --bin conn-panel-service"
  [[ "$profile" == "release" ]] && want_service_build+=" --release"
  grep -qxF "$want_service_build" "$repo/cargo.log" \
    || fail "$profile: expected '$want_service_build', got: $(cat "$repo/cargo.log")"
  grep -q -- "--identifier $want_id.panel-service .*/Contents/MacOS/.conn-panel-service\.[0-9]*$" "$repo/codesign.log" \
    || fail "$profile: the panel service must be signed before it is moved: $(cat "$repo/codesign.log")"
  old_inode="$(ls -i "$service" | awk '{print $1}')"
  if ! run_bundle "$repo" "$profile" 1; then
    fail "$profile: rebuilding over a bundle failed: $(cat "$repo/out.log")"
  fi
  new_inode="$(ls -i "$service" | awk '{print $1}')"
  [[ -n "$old_inode" && "$old_inode" != "$new_inode" ]] \
    || fail "$profile: conn-panel-service was rewritten in place (inode $old_inode -> $new_inode)"
  leftovers="$(find "$repo/apps/gpui/target/$profile/$bundle/Contents/MacOS" -name '.conn-panel-service.*' -print -quit)"
  [[ -z "$leftovers" ]] || fail "$profile: a temporary panel service was left behind: $leftovers"
  verify_plist_keys "$repo/apps/gpui/target/$profile/$bundle/Contents/Info.plist" "0.1.0" "" \
    || fail "$profile: default mode Info.plist version/OrbitSourceCommit changed"
  want_name="Conn Dev"
  [[ "$profile" == "release" ]] && want_name="Conn"
  for key in CFBundleName CFBundleDisplayName; do
    # plistlib rather than PlistBuddy so the check also runs on Linux CI.
    got_name="$(python3 -c 'import pathlib, plistlib, sys; print(plistlib.loads(pathlib.Path(sys.argv[1]).read_bytes()).get(sys.argv[2], ""))' \
      "$repo/apps/gpui/target/$profile/$bundle/Contents/Info.plist" "$key" 2>/dev/null || true)"
    [[ "$got_name" == "$want_name" ]] || fail "$profile: $key is '$got_name', expected '$want_name'"
  done
  # Release declares `orbit` and `conn`; dev declares only `orbit-dev` and `conn-dev`, never a
  # production scheme.
  want_schemes="orbit-dev conn-dev"
  [[ "$profile" == "release" ]] && want_schemes="orbit conn"
  got_schemes="$(python3 -c 'import pathlib, plistlib, sys; t = plistlib.loads(pathlib.Path(sys.argv[1]).read_bytes()).get("CFBundleURLTypes") or []; print("|".join(" ".join(d.get("CFBundleURLSchemes", [])) for d in t))' \
    "$repo/apps/gpui/target/$profile/$bundle/Contents/Info.plist" 2>/dev/null || true)"
  [[ "$got_schemes" == "$want_schemes" ]] || fail "$profile: URL schemes are '$got_schemes', expected '$want_schemes'"
  # Even if caller env had CONN_WEB_OFFICIAL_RELEASE=1, dev/default mode must explicitly unset it.
  if ! grep -qxF "${want_args}|CONN_WEB_OFFICIAL_RELEASE=<unset>" "$repo/cargo-env.log"; then
    fail "$profile: default mode leaked CONN_WEB_OFFICIAL_RELEASE: $(cat "$repo/cargo-env.log" 2>/dev/null)"
  fi

  # No packaged web panels: hosted panels load from Orbit, and the bundle never runs Bun.
  if [[ -e "$repo/apps/gpui/target/$profile/$bundle/Contents/Resources/panels" ]]; then
    fail "$profile: bundle ships packaged panels: $(find "$repo/apps/gpui/target/$profile/$bundle/Contents/Resources/panels")"
  fi
  if [[ -s "$repo/bun.log" ]]; then
    fail "$profile: bundle-app.sh ran bun: $(cat "$repo/bun.log")"
  fi

  # A panel tree left in an earlier bundle at the same path is removed, not signed into the app.
  repo="$(setup "stale-panels-$profile")"
  mkdir -p "$repo/apps/gpui/target/$profile/$bundle/Contents/Resources/panels/panel-one/dist"
  printf '<!doctype html>' > "$repo/apps/gpui/target/$profile/$bundle/Contents/Resources/panels/panel-one/dist/index.html"
  if ! run_bundle "$repo" "$profile" 1; then
    fail "$profile: bundle-app.sh failed over a bundle with stale panels: $(cat "$repo/out.log")"
  elif [[ -e "$repo/apps/gpui/target/$profile/$bundle/Contents/Resources/panels" ]]; then
    fail "$profile: stale packaged panels survived the rebuild"
  fi

  # Rebuilding over that working bundle with a failing browser-helper build changes nothing.
  app="$repo/apps/gpui/target/$profile/$bundle"
  rm -rf "$WORK/before-$profile"
  cp -R "$app" "$WORK/before-$profile"
  printf '#!/bin/sh\necho new\n' > "$repo/apps/gpui/target/$profile/conn"
  rm -f "$repo/target/$profile/conn-browser-panel"
  if run_bundle "$repo" "$profile" 0; then
    fail "$profile: rebuild succeeded without conn-browser-panel"
  elif ! diff -r "$WORK/before-$profile" "$app" > "$repo/diff.log" 2>&1 \
    || grep -q new "$app/Contents/MacOS/conn"; then
    fail "$profile: a failed rebuild changed the working bundle: $(cat "$repo/diff.log")"
  fi

  # `--install` replaces its own app and nothing else at that path.
  if [[ "$(uname -s)" == "Darwin" ]]; then
    repo="$(setup "install-$profile")"
    mkdir -p "$repo/Applications"
    dest="$repo/Applications/$bundle"
    for round in first again; do
      if ! run_bundle "$repo" "$profile" 1 --install; then
        fail "$profile: $round install failed: $(cat "$repo/out.log")"
      elif [[ "$(tail -n 1 "$repo/out.log")" != "$dest" || ! -x "$dest/Contents/MacOS/conn" ]]; then
        fail "$profile: $round install did not put the app at $dest"
      fi
    done
    for foreign in com.nckrtl.conn.dev com.example.other none file link; do
      rm -rf "$dest" "$repo/kept" "$repo/cargo.log"
      case "$foreign" in
        file) echo mine > "$dest" ;;
        link) mkdir "$repo/kept"; ln -s "$repo/kept" "$dest" ;;
        *)
          mkdir -p "$dest/Contents"
          echo mine > "$dest/Contents/keep"
          [[ "$foreign" == "none" ]] || /usr/libexec/PlistBuddy \
            -c "Add :CFBundleIdentifier string $foreign" "$dest/Contents/Info.plist" > /dev/null
          ;;
      esac
      if run_bundle "$repo" "$profile" 1 --install; then
        fail "$profile: --install replaced an unrelated destination ($foreign)"
      fi
      [[ ! -s "$repo/cargo.log" ]] || fail "$profile: built before refusing ($foreign)"
      case "$foreign" in
        file) [[ "$(cat "$dest")" == "mine" ]] ;;
        link) [[ -L "$dest" ]] ;;
        *) [[ "$(cat "$dest/Contents/keep")" == "mine" ]] ;;
      esac || fail "$profile: the unrelated destination changed ($foreign)"
      [[ -z "$(find "$repo/Applications" -name '*.installing.*')" ]] \
        || fail "$profile: staging left behind ($foreign)"
    done
    # It turns up while the build runs: found again right before anything is removed.
    rm -rf "$dest"
    printf '#!/bin/sh\nmkdir -p "%s/Contents" && echo mine > "%s/Contents/keep"\nexec "%s" "$@"\n' \
      "$dest" "$dest" "$repo/stubs/ditto.real" > "$repo/stubs/ditto.late"
    mv "$repo/stubs/ditto" "$repo/stubs/ditto.real"
    mv "$repo/stubs/ditto.late" "$repo/stubs/ditto"
    chmod 755 "$repo/stubs/ditto"
    if run_bundle "$repo" "$profile" 1 --install; then
      fail "$profile: --install replaced a folder that turned up during the build"
    fi
    [[ "$(cat "$dest/Contents/keep")" == "mine" ]] || fail "$profile: the late folder changed"
  fi

done

# ---- 2. Unsigned release assembly (`--unsigned-release` / `release --unsigned`) --------------

# Happy path: clean unsigned bundle + macos.app_sign-compatible resource ZIP, ignoring any
# pre-existing signed target bundle and stripping stray +x modes on resources.
repo="$(setup "unsigned-happy")"
mkdir -p "$repo/apps/gpui/target/release/Conn.app/Contents/_CodeSignature"
echo "signed-local" > "$repo/apps/gpui/target/release/Conn.app/Contents/_CodeSignature/CodeResources"
mkdir -p "$repo/out/Conn.app/Contents/_CodeSignature"
echo "stale-out" > "$repo/out/Conn.app/Contents/_CodeSignature/CodeResources"
if ! STUB_PLIST_HOOK='chmod 755 Resources/Conn.icns' \
  run_unsigned "$repo" --unsigned-release --version "$SAMPLE_VERSION" --commit "$SAMPLE_COMMIT" \
    --out "$repo/out" --zip "$repo/out/conn-gpui-unsigned.zip"; then
  fail "unsigned-happy: bundle-app.sh --unsigned-release failed: $(cat "$repo/out.log")"
else
  [[ "$(tail -n 1 "$repo/out.log")" == "$repo/out/conn-gpui-unsigned.zip" ]] \
    || fail "unsigned-happy: expected zip path on stdout, got: $(cat "$repo/out.log")"
  want_cargo="$repo|build --locked --release -p conn-browser-panel -p conn-database --bin conn-browser-panel --bin conn-database-helper
$repo/apps/gpui|build --locked --release -p conn-cef-host --bin conn-cef-host
$repo/apps/gpui|build --locked --release -p conn-web --features cef --bin conn-cef-helper
$repo/apps/gpui|build --locked --release -p conn-panel-service --bin conn-panel-service"
  [[ "$(cat "$repo/cargo.log" 2>/dev/null)" == "$want_cargo" ]] \
    || fail "unsigned-happy: unexpected cargo invocation: $(cat "$repo/cargo.log" 2>/dev/null)"
  grep -qxF "build --locked --release -p conn-panel-service --bin conn-panel-service|CONN_WEB_OFFICIAL_RELEASE=1" "$repo/cargo-env.log" \
    || fail "unsigned-happy: conn-panel-service must build with CONN_WEB_OFFICIAL_RELEASE=1, got: $(cat "$repo/cargo-env.log" 2>/dev/null)"
  grep -qxF "build --locked --release -p conn-web --features cef --bin conn-cef-helper|CONN_WEB_OFFICIAL_RELEASE=1" "$repo/cargo-env.log" \
    || fail "unsigned-happy: conn-cef-helper must build with CONN_WEB_OFFICIAL_RELEASE=1, got: $(cat "$repo/cargo-env.log" 2>/dev/null)"
  grep -qxF "build --locked --release -p conn-cef-host --bin conn-cef-host|CONN_WEB_OFFICIAL_RELEASE=1" "$repo/cargo-env.log" \
    || fail "unsigned-happy: conn-cef-host must build with CONN_WEB_OFFICIAL_RELEASE=1, got: $(cat "$repo/cargo-env.log" 2>/dev/null)"
  [[ "$(grep -c -- '-convert xml1' "$repo/plutil.log")" == "2" ]] \
    || fail "unsigned-happy: both plists must be sealed as canonical XML: $(cat "$repo/plutil.log")"
  [[ ! -s "$repo/codesign.log" ]] \
    || fail "unsigned-happy: codesign must never run in unsigned mode: $(cat "$repo/codesign.log")"
  [[ ! -s "$repo/security.log" ]] \
    || fail "unsigned-happy: security must never run in unsigned mode: $(cat "$repo/security.log")"
  grep -q -- "-c -k --keepParent --norsrc --noextattr --noacl " "$repo/ditto.log" \
    || fail "unsigned-happy: expected resource-fork-free ditto zip call, got: $(cat "$repo/ditto.log")"
  grep -q -- "--norsrc --noextattr --noacl " "$repo/ditto.log" \
    || fail "unsigned-happy: expected clean ditto bundle copy, got: $(cat "$repo/ditto.log")"
  [[ ! -e "$repo/out/Conn.app/Contents/_CodeSignature" ]] \
    || fail "unsigned-happy: --out bundle retained stale _CodeSignature"
  verify_plist_keys "$repo/out/Conn.app/Contents/Info.plist" "$SAMPLE_VERSION" "$SAMPLE_COMMIT" \
    || fail "unsigned-happy: --out Info.plist missing approved version or OrbitSourceCommit or has unexpected OrbitCef*"
  [[ "$(cat "$repo/apps/gpui/target/release/Conn.app/Contents/_CodeSignature/CodeResources")" == "signed-local" ]] \
    || fail "unsigned-happy: modified unrelated signed target/release/Conn.app"
  verify_unsigned_commander_zip "$repo/out/conn-gpui-unsigned.zip" "$SAMPLE_VERSION" "$SAMPLE_COMMIT" \
    || fail "unsigned-happy: ZIP failed macos.app_sign contract verification"
  [[ ! -e "$repo/out/Conn.app/Contents/Resources/panels" ]] \
    || fail "unsigned-happy: --out bundle ships packaged panels"
  [[ ! -s "$repo/bun.log" ]] \
    || fail "unsigned-happy: unsigned assembly ran bun: $(cat "$repo/bun.log")"
fi

# Pinned official unsigned release: records verified Chromium release pins in Info.plist.
repo="$(setup "unsigned-pinned")"
if ! run_unsigned "$repo" --unsigned-release --version "$SAMPLE_VERSION" --commit "$SAMPLE_COMMIT" \
  --cef-version "$SAMPLE_CEF_VERSION" \
  --cef-archive-sha256 "$SAMPLE_CEF_SHA256" \
  --cef-archive-bytes "$SAMPLE_CEF_BYTES" \
  --out "$repo/out" --zip "$repo/out/conn-gpui-pinned.zip"; then
  fail "unsigned-pinned: bundle-app.sh --unsigned-release with --cef-* failed: $(cat "$repo/out.log")"
else
  verify_plist_keys "$repo/out/Conn.app/Contents/Info.plist" \
    "$SAMPLE_VERSION" "$SAMPLE_COMMIT" "$SAMPLE_CEF_VERSION" "$SAMPLE_CEF_SHA256" "$SAMPLE_CEF_BYTES" \
    || fail "unsigned-pinned: --out Info.plist missing expected OrbitCef* keys"
  verify_unsigned_commander_zip "$repo/out/conn-gpui-pinned.zip" \
    "$SAMPLE_VERSION" "$SAMPLE_COMMIT" "$SAMPLE_CEF_VERSION" "$SAMPLE_CEF_SHA256" "$SAMPLE_CEF_BYTES" \
    || fail "unsigned-pinned: ZIP failed macos.app_sign + OrbitCef* verification"
fi

# `release --unsigned` with default output dir (no --out, no --zip): lands in target/release/unsigned.
repo="$(setup "unsigned-default-out")"
if ! run_unsigned "$repo" release --unsigned --version "$SAMPLE_VERSION" --commit "$SAMPLE_COMMIT"; then
  fail "unsigned-default-out: release --unsigned failed: $(cat "$repo/out.log")"
else
  expected_app="$repo/apps/gpui/target/release/unsigned/Conn.app"
  [[ "$(tail -n 1 "$repo/out.log")" == "$expected_app" ]] \
    || fail "unsigned-default-out: expected $expected_app on stdout, got: $(cat "$repo/out.log")"
  expected_host="$expected_app/Contents/Helpers/Conn CEF Host.app"
  [[ -x "$expected_app/Contents/MacOS/conn" \
    && -x "$expected_app/Contents/MacOS/conn-browser-panel" \
    && -x "$expected_app/Contents/MacOS/conn-database-helper" \
    && -x "$expected_host/Contents/MacOS/conn-cef-host" \
    && -x "$expected_host/Contents/MacOS/conn-cef-helper" \
    && -x "$expected_host/Contents/MacOS/conn-cef-renderer" ]] \
    || fail "unsigned-default-out: missing approved executables in $expected_app"
  [[ ! -e "$expected_app/Contents/MacOS/conn-cef-helper" && ! -e "$expected_app/Contents/MacOS/conn-cef-renderer" ]] \
    || fail "unsigned-default-out: flat CEF helpers beside the nested host"
  cmp -s "$expected_host/Contents/MacOS/conn-cef-helper" "$expected_host/Contents/MacOS/conn-cef-renderer" \
    || fail "unsigned-default-out: conn-cef-helper and conn-cef-renderer differ"
  [[ ! -e "$expected_app/Contents/_CodeSignature" ]] \
    || fail "unsigned-default-out: unexpected _CodeSignature"
  verify_plist_keys "$expected_app/Contents/Info.plist" "$SAMPLE_VERSION" "$SAMPLE_COMMIT" \
    || fail "unsigned-default-out: Info.plist missing approved version or OrbitSourceCommit"
  [[ ! -s "$repo/codesign.log" && ! -s "$repo/security.log" ]] \
    || fail "unsigned-default-out: codesign or security ran"
fi

# `--unsigned-release --zip <path>` without `--out`: writes only the ZIP, no default unsigned dir.
repo="$(setup "unsigned-zip-only")"
if ! run_unsigned "$repo" --unsigned-release --version "1.2.3" --commit "$SAMPLE_COMMIT" \
  --zip "$repo/artifacts/commander.zip"; then
  fail "unsigned-zip-only: failed: $(cat "$repo/out.log")"
else
  [[ ! -e "$repo/apps/gpui/target/release/unsigned" ]] \
    || fail "unsigned-zip-only: unexpectedly created default unsigned dir"
  verify_unsigned_commander_zip "$repo/artifacts/commander.zip" "1.2.3" "$SAMPLE_COMMIT" \
    || fail "unsigned-zip-only: ZIP failed macos.app_sign contract verification"
fi

# Relative CARGO_TARGET_DIR is anchored at apps/gpui and locates conn + helpers cleanly.
repo="$(setup "unsigned-custom-target")"
rm -rf "$repo/apps/gpui/target"
write_macho_stub "$repo/apps/gpui/custom-target/release/conn"
if ! env -u CONN_BUN -u CONN_BUNDLE_ID -u CONN_INSTALL_APPLICATIONS \
  CARGO_TARGET_DIR="custom-target" \
  PATH="$repo/stubs:$PATH" STUB_CARGO_LOG="$repo/cargo.log" \
  STUB_BUN_LOG="$repo/bun.log" \
  STUB_CODESIGN_LOG="$repo/codesign.log" STUB_SECURITY_LOG="$repo/security.log" \
  STUB_PLUTIL_LOG="$repo/plutil.log" STUB_DITTO_LOG="$repo/ditto.log" \
  STUB_CARGO_CREATES=1 \
  "$repo/apps/gpui/scripts/bundle-app.sh" --unsigned-release \
    --version "$SAMPLE_VERSION" --commit "$SAMPLE_COMMIT" --zip "$repo/out.zip" > "$repo/out.log" 2>&1; then
  fail "unsigned-custom-target: failed with relative CARGO_TARGET_DIR: $(cat "$repo/out.log")"
else
  verify_unsigned_commander_zip "$repo/out.zip" "$SAMPLE_VERSION" "$SAMPLE_COMMIT" \
    || fail "unsigned-custom-target: ZIP failed macos.app_sign contract verification"
fi

# ---- 3. Negative / fail-closed checks --------------------------------------------------------
expect_fail() {
  local name="$1" needle="$2"
  shift 2
  local repo
  repo="$(setup "$name")"
  if run_unsigned "$repo" "$@"; then
    fail "$name: unexpectedly succeeded"
  elif ! grep -qF -- "$needle" "$repo/out.log"; then
    fail "$name: expected '$needle', got: $(cat "$repo/out.log")"
  elif [[ -s "$repo/codesign.log" ]]; then
    fail "$name: codesign ran on a refused invocation"
  fi
}

expect_fail "refuse-debug-unsigned" "requires the release profile" debug --unsigned --version "$SAMPLE_VERSION" --commit "$SAMPLE_COMMIT"
expect_fail "refuse-debug-unsigned-release" "requires the release profile" debug --unsigned-release --version "$SAMPLE_VERSION" --commit "$SAMPLE_COMMIT"
expect_fail "refuse-bare-unsigned" "requires the release profile" --unsigned --version "$SAMPLE_VERSION" --commit "$SAMPLE_COMMIT"
expect_fail "refuse-unsigned-install" "cannot be combined with --install" --unsigned-release --version "$SAMPLE_VERSION" --commit "$SAMPLE_COMMIT" --install
expect_fail "refuse-out-without-unsigned" "only supported with --unsigned-release" release --out "$WORK/nope"
expect_fail "refuse-zip-without-unsigned" "only supported with --unsigned-release" release --zip "$WORK/nope.zip"
expect_fail "refuse-version-without-unsigned" "only supported with --unsigned-release" release --version "$SAMPLE_VERSION"
expect_fail "refuse-commit-without-unsigned" "only supported with --unsigned-release" debug --commit "$SAMPLE_COMMIT"
expect_fail "refuse-cef-version-without-unsigned" "only supported with --unsigned-release" release --cef-version "$SAMPLE_CEF_VERSION"
expect_fail "refuse-cef-sha-without-unsigned" "only supported with --unsigned-release" debug --cef-archive-sha256 "$SAMPLE_CEF_SHA256"
expect_fail "refuse-cef-bytes-without-unsigned" "only supported with --unsigned-release" release --cef-archive-bytes "$SAMPLE_CEF_BYTES"
expect_fail "refuse-partial-cef-version-only" "must all be provided together" --unsigned-release --version "$SAMPLE_VERSION" --commit "$SAMPLE_COMMIT" --cef-version "$SAMPLE_CEF_VERSION"
expect_fail "refuse-partial-cef-missing-bytes" "must all be provided together" --unsigned-release --version "$SAMPLE_VERSION" --commit "$SAMPLE_COMMIT" --cef-version "$SAMPLE_CEF_VERSION" --cef-archive-sha256 "$SAMPLE_CEF_SHA256"
expect_fail "refuse-partial-cef-missing-version" "must all be provided together" --unsigned-release --version "$SAMPLE_VERSION" --commit "$SAMPLE_COMMIT" --cef-archive-sha256 "$SAMPLE_CEF_SHA256" --cef-archive-bytes "$SAMPLE_CEF_BYTES"
expect_fail "refuse-bad-cef-version" "must be a full pinned CEF version" --unsigned-release --version "$SAMPLE_VERSION" --commit "$SAMPLE_COMMIT" --cef-version "156.0.26" --cef-archive-sha256 "$SAMPLE_CEF_SHA256" --cef-archive-bytes "$SAMPLE_CEF_BYTES"
expect_fail "refuse-bad-cef-sha-prefix" "64-character lowercase hex SHA-256" --unsigned-release --version "$SAMPLE_VERSION" --commit "$SAMPLE_COMMIT" --cef-version "$SAMPLE_CEF_VERSION" --cef-archive-sha256 "sha256:$SAMPLE_CEF_SHA256" --cef-archive-bytes "$SAMPLE_CEF_BYTES"
expect_fail "refuse-bad-cef-sha-upper" "64-character lowercase hex SHA-256" --unsigned-release --version "$SAMPLE_VERSION" --commit "$SAMPLE_COMMIT" --cef-version "$SAMPLE_CEF_VERSION" --cef-archive-sha256 "$(printf '%s' "$SAMPLE_CEF_SHA256" | tr '[:lower:]' '[:upper:]')" --cef-archive-bytes "$SAMPLE_CEF_BYTES"
expect_fail "refuse-bad-cef-bytes-zero" "positive integer byte size" --unsigned-release --version "$SAMPLE_VERSION" --commit "$SAMPLE_COMMIT" --cef-version "$SAMPLE_CEF_VERSION" --cef-archive-sha256 "$SAMPLE_CEF_SHA256" --cef-archive-bytes "0"
expect_fail "refuse-bad-cef-bytes-leading-zero" "positive integer byte size" --unsigned-release --version "$SAMPLE_VERSION" --commit "$SAMPLE_COMMIT" --cef-version "$SAMPLE_CEF_VERSION" --cef-archive-sha256 "$SAMPLE_CEF_SHA256" --cef-archive-bytes "0123"
expect_fail "refuse-bad-cef-bytes-alpha" "positive integer byte size" --unsigned-release --version "$SAMPLE_VERSION" --commit "$SAMPLE_COMMIT" --cef-version "$SAMPLE_CEF_VERSION" --cef-archive-sha256 "$SAMPLE_CEF_SHA256" --cef-archive-bytes "12mb"
expect_fail "refuse-bad-cef-bytes-below-min" "between 140000000 and 268435456" --unsigned-release --version "$SAMPLE_VERSION" --commit "$SAMPLE_COMMIT" --cef-version "$SAMPLE_CEF_VERSION" --cef-archive-sha256 "$SAMPLE_CEF_SHA256" --cef-archive-bytes "139999999"
expect_fail "refuse-bad-cef-bytes-above-max" "between 140000000 and 268435456" --unsigned-release --version "$SAMPLE_VERSION" --commit "$SAMPLE_COMMIT" --cef-version "$SAMPLE_CEF_VERSION" --cef-archive-sha256 "$SAMPLE_CEF_SHA256" --cef-archive-bytes "268435457"
expect_fail "refuse-missing-version" "requires --version" --unsigned-release --commit "$SAMPLE_COMMIT"
expect_fail "refuse-missing-commit" "requires --commit" --unsigned-release --version "$SAMPLE_VERSION"
expect_fail "refuse-bad-version-prefix" "must be a valid semantic version" --unsigned-release --version "v0.4.2" --commit "$SAMPLE_COMMIT"
expect_fail "refuse-bad-version-leading-zero" "must be a valid semantic version" --unsigned-release --version "01.2.3" --commit "$SAMPLE_COMMIT"
expect_fail "refuse-bad-version-build-meta" "must be a valid semantic version" --unsigned-release --version "0.4.2+build1" --commit "$SAMPLE_COMMIT"
expect_fail "refuse-short-commit" "full 40-character lowercase hexadecimal Git SHA" --unsigned-release --version "$SAMPLE_VERSION" --commit "2a942188"
expect_fail "refuse-uppercase-commit" "full 40-character lowercase hexadecimal Git SHA" --unsigned-release --version "$SAMPLE_VERSION" --commit "2A942188827D36092D3B2FB06679AAB2A46D44FC"
expect_fail "refuse-non-zip-extension" "must end with .zip" --unsigned-release --version "$SAMPLE_VERSION" --commit "$SAMPLE_COMMIT" --zip "$WORK/nope.tar.gz"

repo="$(setup "refuse-dev-bundle-id")"
if env -u CARGO_TARGET_DIR -u CONN_BUN -u CONN_INSTALL_APPLICATIONS \
  CONN_BUNDLE_ID="dev.hardimpact.conn.dev" PATH="$repo/stubs:$PATH" \
  STUB_CODESIGN_LOG="$repo/codesign.log" \
  "$repo/apps/gpui/scripts/bundle-app.sh" --unsigned-release --version "$SAMPLE_VERSION" --commit "$SAMPLE_COMMIT" > "$repo/out.log" 2>&1; then
  fail "refuse-dev-bundle-id: accepted non-release CONN_BUNDLE_ID"
elif ! grep -qF "requires bundle id dev.hardimpact.conn" "$repo/out.log"; then
  fail "refuse-dev-bundle-id: unclear error: $(cat "$repo/out.log")"
fi

repo="$(setup "refuse-install-env")"
if env -u CARGO_TARGET_DIR -u CONN_BUN -u CONN_BUNDLE_ID \
  CONN_INSTALL_APPLICATIONS=1 PATH="$repo/stubs:$PATH" \
  STUB_CODESIGN_LOG="$repo/codesign.log" \
  "$repo/apps/gpui/scripts/bundle-app.sh" --unsigned-release --version "$SAMPLE_VERSION" --commit "$SAMPLE_COMMIT" > "$repo/out.log" 2>&1; then
  fail "refuse-install-env: accepted CONN_INSTALL_APPLICATIONS=1"
elif ! grep -qF "cannot be combined with --install" "$repo/out.log"; then
  fail "refuse-install-env: unclear error: $(cat "$repo/out.log")"
fi

repo="$(setup "refuse-missing-db-helper")"
if STUB_CARGO_SKIP_DB=1 run_unsigned "$repo" --unsigned-release --version "$SAMPLE_VERSION" --commit "$SAMPLE_COMMIT" --zip "$repo/out.zip"; then
  fail "refuse-missing-db-helper: succeeded without conn-database-helper"
elif ! grep -qF "missing conn-database-helper (release)" "$repo/out.log"; then
  fail "refuse-missing-db-helper: unclear error: $(cat "$repo/out.log")"
elif [[ -e "$repo/out.zip" ]]; then
  fail "refuse-missing-db-helper: wrote output zip despite missing helper"
fi

repo="$(setup "refuse-missing-browser-helper")"
if STUB_CARGO_SKIP_BROWSER=1 run_unsigned "$repo" --unsigned-release --version "$SAMPLE_VERSION" --commit "$SAMPLE_COMMIT" --zip "$repo/out.zip"; then
  fail "refuse-missing-browser-helper: succeeded without conn-browser-panel"
elif ! grep -qF "missing conn-browser-panel (release)" "$repo/out.log"; then
  fail "refuse-missing-browser-helper: unclear error: $(cat "$repo/out.log")"
elif [[ -e "$repo/out.zip" ]]; then
  fail "refuse-missing-browser-helper: wrote output zip despite missing helper"
fi

repo="$(setup "refuse-missing-cef-helper")"
if STUB_CARGO_SKIP_CEF=1 run_unsigned "$repo" --unsigned-release --version "$SAMPLE_VERSION" --commit "$SAMPLE_COMMIT" --zip "$repo/out.zip"; then
  fail "refuse-missing-cef-helper: succeeded without conn-cef-helper"
elif ! grep -qF "missing conn-cef-helper (release)" "$repo/out.log"; then
  fail "refuse-missing-cef-helper: unclear error: $(cat "$repo/out.log")"
elif [[ -e "$repo/out.zip" ]]; then
  fail "refuse-missing-cef-helper: wrote output zip despite missing CEF helper"
fi

repo="$(setup "refuse-missing-cef-host")"
if STUB_CARGO_SKIP_HOST=1 run_unsigned "$repo" --unsigned-release --version "$SAMPLE_VERSION" --commit "$SAMPLE_COMMIT" --zip "$repo/out.zip"; then
  fail "refuse-missing-cef-host: succeeded without conn-cef-host"
elif ! grep -qF "missing conn-cef-host (release)" "$repo/out.log"; then
  fail "refuse-missing-cef-host: unclear error: $(cat "$repo/out.log")"
elif [[ -e "$repo/out.zip" ]]; then
  fail "refuse-missing-cef-host: wrote output zip despite missing CEF host"
fi

repo="$(setup "refuse-missing-panel-service")"
if STUB_CARGO_SKIP_PANEL_SERVICE=1 run_unsigned "$repo" --unsigned-release --version "$SAMPLE_VERSION" --commit "$SAMPLE_COMMIT" --zip "$repo/out.zip"; then
  fail "refuse-missing-panel-service: succeeded without conn-panel-service"
elif ! grep -qF "missing conn-panel-service (release)" "$repo/out.log"; then
  fail "refuse-missing-panel-service: unclear error: $(cat "$repo/out.log")"
elif [[ -e "$repo/out.zip" ]]; then
  fail "refuse-missing-panel-service: wrote output zip despite missing panel service"
fi

repo="$(setup "refuse-extra-nested-app")"
if STUB_PLIST_HOOK='mkdir -p "Helpers/Other.app/Contents"' \
  run_unsigned "$repo" --unsigned-release --version "$SAMPLE_VERSION" --commit "$SAMPLE_COMMIT" --zip "$repo/out.zip"; then
  fail "refuse-extra-nested-app: succeeded with a second nested app"
elif ! grep -qF "disallowed nested bundle" "$repo/out.log"; then
  fail "refuse-extra-nested-app: unclear error: $(cat "$repo/out.log")"
elif [[ -e "$repo/out.zip" ]]; then
  fail "refuse-extra-nested-app: wrote output zip despite a second nested app"
fi

repo="$(setup "refuse-symlink")"
if STUB_PLIST_HOOK='ln -s Conn.icns Resources/alias.icns' \
  run_unsigned "$repo" --unsigned-release --version "$SAMPLE_VERSION" --commit "$SAMPLE_COMMIT" --zip "$repo/out.zip"; then
  fail "refuse-symlink: succeeded with a symlink in the bundle"
elif ! grep -qF "contains symlink" "$repo/out.log"; then
  fail "refuse-symlink: unclear error: $(cat "$repo/out.log")"
elif [[ -e "$repo/out.zip" ]]; then
  fail "refuse-symlink: wrote output zip despite symlink"
fi

repo="$(setup "refuse-dylib")"
if STUB_PLIST_HOOK='printf x > Resources/rogue.dylib' \
  run_unsigned "$repo" --unsigned-release --version "$SAMPLE_VERSION" --commit "$SAMPLE_COMMIT" --zip "$repo/out.zip"; then
  fail "refuse-dylib: succeeded with a .dylib in the bundle"
elif ! grep -qF "disallowed shared library" "$repo/out.log"; then
  fail "refuse-dylib: unclear error: $(cat "$repo/out.log")"
elif [[ -e "$repo/out.zip" ]]; then
  fail "refuse-dylib: wrote output zip despite .dylib"
fi

if [[ "$FAILURES" -gt 0 ]]; then
  echo "$FAILURES bundle-app.sh check(s) failed" >&2
  exit 1
fi
echo "bundle-app.sh checks passed"
