// Offline tests of tools/macos-app.sh unsigned release staging and normal signed mode:
//   node --test tools/release/macos-app.test.mjs
// Runs on Linux with stand-in macOS tools (uname, ditto, plutil, codesign, security) and a
// temporary copy of macos-app.sh that replaces only the macOS-only CoreFoundation ctypes call.
// All validation, mode normalization, real-executable rejection, and manifest/zip consistency
// checks execute the real script code verbatim.
import * as NodeAssert from "node:assert/strict";
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import * as R from "./release-lib.mjs";

const here = NodePath.dirname(fileURLToPath(import.meta.url));
const MACOS_APP = NodePath.resolve(here, "../macos-app.sh");
const RELEASE_CLI = NodePath.join(here, "release.mjs");
const V = "0.7.7";
const SHA = "a".repeat(40);
const REPO = "hardimpactdev/orbit";
const N = R.names(V);
const SDK_MJS_REL = "Contents/Resources/sdk-host/node_modules/@anthropic-ai/claude-agent-sdk/sdk.mjs";
const SDK_MJS_BYTES = Buffer.from(
  "#!/usr/bin/env node\n// (c) Anthropic PBC.\nexport function query() { return null; }\n",
  "utf8",
);

// Minimal thin arm64 Mach-O header (MH_MAGIC_64 + CPU_TYPE_ARM64), matching app_sign.rs.
const ARM64_MACHO = Buffer.concat([Buffer.from([0xcf, 0xfa, 0xed, 0xfe, 0x0c, 0x00, 0x00, 0x01]), Buffer.alloc(56)]);
const X64_MACHO = Buffer.concat([Buffer.from([0xcf, 0xfa, 0xed, 0xfe, 0x07, 0x00, 0x00, 0x01]), Buffer.alloc(56)]);
const FAT_MACHO = Buffer.concat([Buffer.from([0xca, 0xfe, 0xba, 0xbe, 0x00, 0x00, 0x00, 0x02]), Buffer.alloc(56)]);
const ELF_BIN = Buffer.concat([Buffer.from([0x7f, 0x45, 0x4c, 0x46, 0x02, 0x01, 0x01, 0x00]), Buffer.alloc(56)]);
const PE_BIN = (() => {
  const buf = Buffer.alloc(128);
  buf.write("MZ", 0, "ascii");
  buf.writeUInt32LE(64, 60);
  buf.write("PE\0\0", 64, "ascii");
  return buf;
})();

const CF_LINE = 'cf = ctypes.CDLL("/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation")';

function writeFile(file, body, mode = 0o644) {
  NodeFS.mkdirSync(NodePath.dirname(file), { recursive: true });
  NodeFS.writeFileSync(file, body);
  NodeFS.chmodSync(file, mode);
}

/**
 * Creates an isolated fixture workspace containing:
 * - `<root>/conn/apps/server/tools/macos-app.sh` (only the macOS CoreFoundation CDLL block replaced)
 * - `<root>/conn/apps/gpui/icons/Conn.icns`
 * - `<root>/from` (a realistic `release-tarball.mjs --platform macos-arm64` output folder)
 * - `<root>/stubs` (stand-in uname, ditto, plutil, codesign, security)
 */
function setupFixture(t, {
  versionLine = `conn-server ${V} (T3 server 0.0.1 contract, contract digest 0123456789ab)`,
  exeBytes = ARM64_MACHO,
  exeMode = 0o755,
  iconMode = 0o644,
  sdkMutate,
} = {}) {
  const root = NodeFS.mkdtempSync(NodePath.join(NodeOS.tmpdir(), "conn-macos-app-test-"));
  t.after(() => NodeFS.rmSync(root, { recursive: true, force: true }));

  const toolsDir = NodePath.join(root, "conn/apps/server/tools");
  const iconFile = NodePath.join(root, "conn/apps/gpui/icons/Conn.icns");
  const fromDir = NodePath.join(root, "from");
  const stubsDir = NodePath.join(root, "stubs");
  const outDir = NodePath.join(root, "out");
  const homeDir = NodePath.join(root, "home");
  const logFile = NodePath.join(root, "tool.log");
  const exePayload = NodePath.join(root, "exe-payload.bin");
  const helperExePayload = NodePath.join(root, "helper-exe-payload.bin");
  for (const d of [toolsDir, NodePath.dirname(iconFile), fromDir, stubsDir, homeDir]) {
    NodeFS.mkdirSync(d, { recursive: true });
  }
  writeFile(iconFile, "icns\x00\x00\x00\x08", iconMode);
  writeFile(exePayload, exeBytes, 0o644);
  writeFile(helperExePayload, ARM64_MACHO, 0o644);
  writeFile(logFile, "", 0o644);

  // Stand-in Factory Portal (ConnScreen) Swift package + stub swift compiler so --with-screen works offline.
  const screenPkg = NodePath.join(root, "conn/apps/server/macos/ConnScreen");
  writeFile(NodePath.join(screenPkg, "Package.swift"), "// swift-tools-version:6.0\n");
  writeFile(
    NodePath.join(screenPkg, "Resources/Info.plist"),
    '<?xml version="1.0" encoding="UTF-8"?>\n<plist version="1.0"><dict>' +
      "<key>CFBundleDisplayName</key><string>Factory Portal</string>" +
      "<key>CFBundleExecutable</key><string>ConnScreen</string>" +
      "<key>CFBundleIdentifier</key><string>com.nckrtl.conn-screen</string>" +
      "<key>CFBundleName</key><string>Factory Portal</string>" +
      "<key>CFBundlePackageType</key><string>APPL</string>" +
      "<key>CFBundleShortVersionString</key><string>__VERSION__</string>" +
      "<key>CFBundleVersion</key><string>__BUILD__</string>" +
      "<key>LSUIElement</key><true/></dict></plist>\n",
  );
  writeFile(NodePath.join(screenPkg, "Resources/com.nckrtl.conn-screen.plist"), "<plist/>\n");
  writeFile(
    NodePath.join(stubsDir, "swift"),
    `#!/bin/bash
echo "swift $*" >> ${JSON.stringify(logFile)}
while (($#)); do case "$1" in --scratch-path) scratch="$2"; shift 2 ;; --show-bin-path) show=1; shift ;; *) shift ;; esac; done
bin="$scratch/release"
if [[ -n "\${show:-}" ]]; then echo "$bin"; exit 0; fi
mkdir -p "$bin" && cp ${JSON.stringify(helperExePayload)} "$bin/ConnScreen" && chmod 755 "$bin/ConnScreen"
`,
    0o755,
  );

  // Replace only the CoreFoundation CDLL probe with a pure-Python plist version check.
  const original = NodeFS.readFileSync(MACOS_APP, "utf8");
  NodeAssert.ok(original.includes(CF_LINE), "macos-app.sh must keep its CoreFoundation check");
  const patched = original.replace(
    /packed="\$\(\/usr\/bin\/python3 -I - "\$app" <<'PY'[\s\S]*?\nPY\n\)"/,
    `packed="$(/usr/bin/python3 -I - "$app" <<'PY'\nimport os, plistlib, sys\nwith open(os.path.join(sys.argv[1], "Contents/Info.plist"), "rb") as f:\n    v = plistlib.loads(f.read()).get("CFBundleVersion", "")\nparts = [int(p) for p in v.split(".")]\nif not (1 <= len(parts) <= 3) or parts[0] > 9999 or any(p > 99 for p in parts[1:]):\n    print(0)\nelse:\n    print(1)\nPY\n)"`,
  );
  NodeAssert.notEqual(patched, original, "CoreFoundation stub replacement must match");
  const scriptPath = NodePath.join(toolsDir, "macos-app.sh");
  writeFile(scriptPath, patched, 0o755);

  // Realistic release folder (`conn-server` executable script for --version + realistic `sdk-host/`).
  writeFile(
    NodePath.join(fromDir, "conn-server"),
    `#!/bin/bash\nif [ "$1" = "--version" ]; then printf '%s\\n' ${JSON.stringify(versionLine)}; exit 0; fi\nexit 1\n`,
    exeMode,
  );
  const sdk = NodePath.join(fromDir, "sdk-host");
  writeFile(NodePath.join(sdk, "index.mjs"), "// sdk host entry\n", 0o644);
  writeFile(NodePath.join(sdk, "drivers/claude.mjs"), "// claude driver\n", 0o644);
  writeFile(NodePath.join(sdk, "package.json"), '{"name":"conn-sdk-host","type":"module"}\n', 0o644);
  writeFile(NodePath.join(sdk, "package-lock.json"), '{"lockfileVersion":3}\n', 0o644);
  writeFile(NodePath.join(sdk, ".npmrc"), "omit=optional\n", 0o644);
  const pkg = NodePath.join(sdk, "node_modules/@anthropic-ai/claude-agent-sdk");
  writeFile(
    NodePath.join(pkg, "package.json"),
    '{"name":"@anthropic-ai/claude-agent-sdk","version":"0.3.321","type":"module","main":"sdk.mjs"}\n',
    0o644,
  );
  writeFile(NodePath.join(pkg, "sdk.mjs"), SDK_MJS_BYTES, 0o644);
  writeFile(NodePath.join(pkg, "bridge.mjs"), "// (c) Anthropic PBC.\nexport function bridge() {}\n", 0o644);
  writeFile(NodePath.join(pkg, "sdk-tools.d.ts"), "export type Tool = unknown;\n", 0o644);
  sdkMutate?.({ fromDir, sdk, pkg, iconFile, outDir });

  // Stand-in macOS tools.
  writeFile(NodePath.join(stubsDir, "uname"), "#!/bin/bash\necho Darwin\n", 0o755);
  writeFile(NodePath.join(stubsDir, "security"), `#!/bin/bash\necho "security $*" >> ${JSON.stringify(logFile)}\nexit 0\n`, 0o755);
  writeFile(
    NodePath.join(stubsDir, "codesign"),
    `#!/bin/bash
echo "codesign $*" >> ${JSON.stringify(logFile)}
case "$1" in
  -dv)
    case "$2" in
      *"/Factory Portal.app") echo "Identifier=com.nckrtl.conn-screen" >&2 ;;
      *) echo "Identifier=com.nckrtl.conn-server" >&2 ;;
    esac
    exit 0
    ;;
  --force|--verify)
    exit 0
    ;;
  *)
    echo "unexpected codesign $*" >&2
    exit 98
    ;;
esac
`,
    0o755,
  );
  writeFile(
    NodePath.join(stubsDir, "plutil"),
    `#!/bin/bash
echo "plutil $*" >> ${JSON.stringify(logFile)}
/usr/bin/python3 -I - "$@" <<'PY'
import pathlib, plistlib, sys
args = sys.argv[1:]
if args[0] == "-lint":
    plistlib.loads(pathlib.Path(args[1]).read_bytes())
elif args[0] == "-remove":
    key, path = args[1], pathlib.Path(args[2])
    data = plistlib.loads(path.read_bytes())
    data.pop(key, None)
    path.write_bytes(plistlib.dumps(data, fmt=plistlib.FMT_XML))
else:
    sys.stderr.write(f"unexpected plutil args: {args}\\n")
    sys.exit(98)
PY
`,
    0o755,
  );
  // Faithful ditto stand-in:
  // - copy mode preserves exact lstat types (including symlinks) and modes, substituting the
  //   Mach-O payload bytes when copying `$from/conn-server` to `Contents/MacOS/conn-server`.
  // - zip mode (`-c -k --keepParent ...`) produces a real Unix-mode PKZIP matching macOS ditto.
  writeFile(
    NodePath.join(stubsDir, "ditto"),
    `#!/bin/bash
echo "ditto $*" >> ${JSON.stringify(logFile)}
/usr/bin/python3 -I - ${JSON.stringify(exePayload)} ${JSON.stringify(NodePath.join(fromDir, "conn-server"))} "$@" <<'PY'
import os, pathlib, shutil, stat, sys, zipfile

exe_payload = pathlib.Path(sys.argv[1])
from_exe = os.path.realpath(sys.argv[2])
args = sys.argv[3:]
src = args[-2]
dst = args[-1]

if "-c" in args:
    src_path = pathlib.Path(src)
    base = src_path.parent
    with zipfile.ZipFile(dst, "w", compression=zipfile.ZIP_DEFLATED) as zf:
        def add(p):
            st = os.lstat(p)
            rel = p.relative_to(base).as_posix()
            if stat.S_ISDIR(st.st_mode):
                info = zipfile.ZipInfo(rel + "/")
                info.create_system = 3
                info.external_attr = (stat.S_IFDIR | stat.S_IMODE(st.st_mode)) << 16
                zf.writestr(info, b"")
                for child in sorted(p.iterdir()):
                    add(child)
            elif stat.S_ISLNK(st.st_mode):
                info = zipfile.ZipInfo(rel)
                info.create_system = 3
                info.external_attr = (stat.S_IFLNK | stat.S_IMODE(st.st_mode)) << 16
                zf.writestr(info, os.readlink(p).encode("utf-8"))
            else:
                info = zipfile.ZipInfo(rel)
                info.create_system = 3
                info.external_attr = (stat.S_IFREG | stat.S_IMODE(st.st_mode)) << 16
                zf.writestr(info, p.read_bytes())
        add(src_path)
    sys.exit(0)

def copy_node(s, d):
    st = os.lstat(s)
    mode = stat.S_IMODE(st.st_mode)
    if stat.S_ISLNK(st.st_mode):
        os.symlink(os.readlink(s), d)
        return
    if stat.S_ISDIR(st.st_mode):
        os.makedirs(d, exist_ok=True)
        for name in sorted(os.listdir(s)):
            copy_node(os.path.join(s, name), os.path.join(d, name))
        # Preserve source mode (including setgid/writable bits) unless target inherited setgid.
        cur = stat.S_IMODE(os.lstat(d).st_mode)
        os.chmod(d, (cur & stat.S_ISGID) | mode)
        return
    if stat.S_ISREG(st.st_mode):
        os.makedirs(os.path.dirname(d), exist_ok=True)
        if os.path.realpath(s) == from_exe and d.endswith("/Contents/MacOS/conn-server"):
            shutil.copyfile(exe_payload, d)
        else:
            shutil.copyfile(s, d)
        os.chmod(d, mode)
        return
    raise SystemExit(f"stub ditto: unsupported file type for {s}")

copy_node(src, dst)
PY
`,
    0o755,
  );

  function run(extraArgs, { umaskCmd } = {}) {
    const args = ["--from", fromDir, "--out", outDir, ...extraArgs];
    const env = {
      PATH: `${stubsDir}:${NodePath.dirname(process.execPath)}:/usr/bin:/bin`,
      HOME: homeDir,
      TMPDIR: root,
    };
    const result = umaskCmd
      ? NodeChildProcess.spawnSync("bash", ["-c", `umask ${umaskCmd} && exec "$@"`, "bash", scriptPath, ...args], { encoding: "utf8", env })
      : NodeChildProcess.spawnSync(scriptPath, args, { encoding: "utf8", env });
    return { ...result, log: NodeFS.readFileSync(logFile, "utf8") };
  }

  function zipBundle(appDir, zipFile) {
    const res = NodeChildProcess.spawnSync(
      NodePath.join(stubsDir, "ditto"),
      ["-c", "-k", "--keepParent", "--norsrc", "--noextattr", "--noacl", appDir, zipFile],
      { encoding: "utf8", env: { PATH: `${stubsDir}:/usr/bin:/bin`, HOME: homeDir, TMPDIR: root } },
    );
    NodeAssert.equal(res.status, 0, res.stderr);
    return zipFile;
  }

  return { root, fromDir, outDir, stubsDir, homeDir, logFile, helperExePayload, run, zipBundle };
}

/**
 * Mirrors crates/agent/src/macos/app_sign.rs checks (`inspect_zip_containment`,
 * `scan_extracted_bundle`, and `validate_bundle_policy`) for ApprovedBundle::Station.
 */
function assertAppSignCompliant(zipPath, { version = V, commit = SHA } = {}) {
  const bytes = NodeFS.readFileSync(zipPath);
  const members = R.zipMembers(bytes);
  NodeAssert.ok(members.length > 0 && members.length <= 32768);
  NodeAssert.deepEqual(R.archiveProblems(members, R.layout("macos-unsigned", version)), []);
  NodeAssert.deepEqual(R.bundleProblems(members, { version, commit }), []);
  const seenLower = new Set();
  for (const m of members) {
    NodeAssert.ok(m.path === R.BUNDLE_NAME || m.path.startsWith(`${R.BUNDLE_NAME}/`), m.path);
    NodeAssert.ok(!seenLower.has(m.path.toLowerCase()), `case collision: ${m.path}`);
    seenLower.add(m.path.toLowerCase());
    NodeAssert.equal(m.mode & 0o7000, 0, `${m.path} has special bits ${m.mode.toString(8)}`);
    NodeAssert.equal(m.mode & 0o022, 0, `${m.path} is writable ${m.mode.toString(8)}`);
    if (m.type === "dir") {
      NodeAssert.equal(m.mode, 0o755, `${m.path} dir mode ${m.mode.toString(8)}`);
    } else {
      NodeAssert.equal(m.type, "file", `${m.path} type ${m.type}`);
      if (m.path === R.APP_EXECUTABLE || m.path === R.HELPER_EXECUTABLE) {
        NodeAssert.equal(m.mode, 0o755, `${m.path} exe mode ${m.mode.toString(8)}`);
        NodeAssert.ok(R.isArm64MachO(m.data), `${m.path} must be arm64 Mach-O`);
      } else {
        NodeAssert.equal(m.mode, 0o644, `${m.path} resource mode ${m.mode.toString(8)}`);
        NodeAssert.equal(m.mode & 0o111, 0, `${m.path} must not be executable`);
        NodeAssert.ok(!R.isMachO(m.data), `${m.path} must not be Mach-O`);
        NodeAssert.ok(!/\.(dylib|so)$/i.test(m.path), `${m.path} must not be shared lib`);
      }
    }
  }
  return { bytes, members };
}

test("macos-app.sh --unsigned: normalizes spurious +x on SDK resources, writable/setgid/umask modes, and matches manifest payload", (t) => {
  if (!NodeFS.existsSync(MACOS_APP)) return t.skip("macos-app.sh is outside this sparse checkout");
  for (const umaskCmd of ["0002", "0077", "0022"]) {
    const fx = setupFixture(t, {
      exeMode: 0o775,
      iconMode: 0o660,
      sdkMutate: ({ sdk, pkg, outDir }) => {
        // Reproduce real-world incompatibilities:
        // 1) non-executable @anthropic-ai/claude-agent-sdk/sdk.mjs with #!/usr/bin/env node header
        //    (real package is 0644; also test normalizing non-exec 0660 under umask 0077)
        NodeFS.chmodSync(NodePath.join(pkg, "sdk.mjs"), umaskCmd === "0077" ? 0o660 : 0o644);
        // 2) spurious +x on plain non-shebang SDK resources (bridge.mjs / index.mjs / package.json)
        NodeFS.chmodSync(NodePath.join(pkg, "bridge.mjs"), 0o755);
        NodeFS.chmodSync(NodePath.join(sdk, "index.mjs"), 0o755);
        NodeFS.chmodSync(NodePath.join(pkg, "package.json"), 0o775);
        // 3) setgid + group-writable directory and unreadable-by-other file
        NodeFS.chmodSync(sdk, 0o2770);
        NodeFS.chmodSync(NodePath.join(sdk, "drivers/claude.mjs"), 0o660);
        NodeFS.chmodSync(NodePath.join(pkg, "sdk-tools.d.ts"), 0o600);
        // 4) setgid on $out itself (e.g. shared group workspace)
        NodeFS.mkdirSync(outDir, { recursive: true });
        NodeFS.chmodSync(outDir, 0o2775);
      },
    });
    const res = fx.run(["--commit", SHA, "--unsigned", "--with-screen"], { umaskCmd });
    NodeAssert.equal(res.status, 0, `umask ${umaskCmd}: ${res.stderr}`);
    const appDir = res.stdout.trim();
    NodeAssert.equal(appDir, NodePath.join(fx.outDir, R.BUNDLE_NAME));
    // Must never invoke codesign or security in --unsigned mode.
    NodeAssert.doesNotMatch(res.log, /^(codesign|security)\b/m);
    NodeAssert.ok(!NodeFS.existsSync(NodePath.join(appDir, "Contents/_CodeSignature")));
    NodeAssert.ok(!NodeFS.existsSync(NodePath.join(appDir, `${R.HELPER_REL}/Contents/_CodeSignature`)));
    NodeAssert.ok(NodeFS.existsSync(NodePath.join(appDir, `${R.HELPER_REL}/Contents/MacOS/ConnScreen`)));

    // Zip the staged bundle as the release workflow does, generate manifest, and verify one exact payload.
    const zipPath = fx.zipBundle(appDir, NodePath.join(fx.root, N.unsignedZip));
    const manifestPath = NodePath.join(fx.root, N.unsignedManifest);
    const runCli = (args) => NodeChildProcess.spawnSync(process.execPath, [RELEASE_CLI, ...args], { encoding: "utf8" });
    const mkManifest = runCli([
      "manifest", "--zip", zipPath, "--version", V, "--tag", N.tag, "--commit", SHA,
      "--repository", REPO, "--run-id", "42", "--run-attempt", "1", "--out", manifestPath,
    ]);
    NodeAssert.equal(mkManifest.status, 0, mkManifest.stderr);
    const checkArch = runCli(["check-archive", zipPath, "--kind", "macos-unsigned", "--version", V, "--commit", SHA]);
    NodeAssert.equal(checkArch.status, 0, checkArch.stderr);
    const checkMan = runCli([
      "check-manifest", "--manifest", manifestPath, "--zip", zipPath,
      "--version", V, "--tag", N.tag, "--commit", SHA, "--repository", REPO,
    ]);
    NodeAssert.equal(checkMan.status, 0, checkMan.stderr);
    const checkTree = runCli(["check-tree", appDir, "--manifest", manifestPath]);
    NodeAssert.equal(checkTree.status, 0, checkTree.stderr);

    // Every app_sign.rs requirement passes on the exact manifest-bound ZIP without repacking.
    const { members } = assertAppSignCompliant(zipPath, { version: V, commit: SHA });
    // Permitted non-executable sdk.mjs preserves its exact bytes (including #!/usr/bin/env node) at mode 0644.
    const stagedSdkMjs = NodeFS.readFileSync(NodePath.join(appDir, SDK_MJS_REL));
    NodeAssert.deepEqual(stagedSdkMjs, SDK_MJS_BYTES);
    const zipSdkMjs = members.find((m) => m.path === `${R.BUNDLE_NAME}/${SDK_MJS_REL}`);
    NodeAssert.ok(zipSdkMjs, "sdk.mjs missing from unsigned ZIP");
    NodeAssert.equal(zipSdkMjs.mode, 0o644);
    NodeAssert.deepEqual(zipSdkMjs.data, SDK_MJS_BYTES);
    const manifest = JSON.parse(NodeFS.readFileSync(manifestPath, "utf8"));
    NodeAssert.equal(manifest.bundle.identifier, R.BUNDLE_ID);
    NodeAssert.equal(manifest.bundle.shortVersion, V);
    NodeAssert.equal(manifest.bundle.commit, SHA);
    const manifestSdkMjs = manifest.entries.find((e) => e.path === `${R.BUNDLE_NAME}/${SDK_MJS_REL}`);
    NodeAssert.deepEqual(manifestSdkMjs, {
      path: `${R.BUNDLE_NAME}/${SDK_MJS_REL}`,
      type: "file",
      mode: 0o644,
      size: SDK_MJS_BYTES.length,
      sha256: R.sha256(SDK_MJS_BYTES),
    });

    // Simulated signing of that exact ZIP (adding _CodeSignature + signature bytes on conn-server
    // and nested Factory Portal.app) matches the manifest with zero mode drift.
    const signedExe = Buffer.concat([ARM64_MACHO, Buffer.from("devid-sig")]);
    const signedHelperExe = Buffer.concat([ARM64_MACHO, Buffer.from("portal-sig")]);
    const signedEntries = R.entries([
      ...members.map((m) => (
        m.path === R.APP_EXECUTABLE ? { ...m, size: signedExe.length, data: signedExe } :
        m.path === R.HELPER_EXECUTABLE ? { ...m, size: signedHelperExe.length, data: signedHelperExe } :
        m
      )),
      { path: `${R.BUNDLE_NAME}/Contents/_CodeSignature`, type: "dir", mode: 0o755, size: 0 },
      { path: `${R.BUNDLE_NAME}/Contents/_CodeSignature/CodeResources`, type: "file", mode: 0o644, size: 8, data: Buffer.from("<plist/>") },
      { path: `${R.HELPER_BUNDLE}/Contents/_CodeSignature`, type: "dir", mode: 0o755, size: 0 },
      { path: `${R.HELPER_BUNDLE}/Contents/_CodeSignature/CodeResources`, type: "file", mode: 0o644, size: 8, data: Buffer.from("<plist/>") },
    ]);
    NodeAssert.deepEqual(
      R.signedProblems(manifest.entries, signedEntries, {
        unsigned: { original: ARM64_MACHO, stripped: ARM64_MACHO },
        signed: { original: signedExe, stripped: ARM64_MACHO },
        helper: {
          unsigned: { original: ARM64_MACHO, stripped: ARM64_MACHO },
          signed: { original: signedHelperExe, stripped: ARM64_MACHO },
        },
      }),
      [],
    );
  }
});

test("macos-app.sh --unsigned: refuses real executable content instead of stripping +x to conceal it", (t) => {
  if (!NodeFS.existsSync(MACOS_APP)) return t.skip("macos-app.sh is outside this sparse checkout");
  const cases = [
    ["Mach-O with +x", ({ pkg }) => writeFile(NodePath.join(pkg, "claude"), ARM64_MACHO, 0o755), /Mach-O/],
    ["Mach-O without +x", ({ pkg }) => writeFile(NodePath.join(pkg, "claude"), ARM64_MACHO, 0o644), /Mach-O/],
    ["Mach-O at sdk.mjs path", ({ pkg }) => writeFile(NodePath.join(pkg, "sdk.mjs"), ARM64_MACHO, 0o644), /Mach-O/],
    ["Fat Mach-O", ({ pkg }) => writeFile(NodePath.join(pkg, "universal"), FAT_MACHO, 0o755), /Mach-O/],
    ["ELF binary with +x", ({ pkg }) => writeFile(NodePath.join(pkg, "rg"), ELF_BIN, 0o755), /ELF/],
    ["PE binary", ({ pkg }) => writeFile(NodePath.join(pkg, "tool.bin"), PE_BIN, 0o755), /PE/],
    ["dylib", ({ pkg }) => writeFile(NodePath.join(pkg, "libnative.dylib"), "placeholder", 0o644), /shared library/],
    ["so", ({ pkg }) => writeFile(NodePath.join(pkg, "native.so"), "placeholder", 0o644), /shared library/],
    ["node addon", ({ pkg }) => writeFile(NodePath.join(pkg, "addon.node"), "placeholder", 0o644), /shared library/],
    ["sdk.mjs with +x (0755)", ({ pkg }) => NodeFS.chmodSync(NodePath.join(pkg, "sdk.mjs"), 0o755), /executable script.*mode 755/],
    ["sdk.mjs with user +x (0744)", ({ pkg }) => NodeFS.chmodSync(NodePath.join(pkg, "sdk.mjs"), 0o744), /executable script.*mode 744/],
    ["sdk.mjs with group +x (0654)", ({ pkg }) => NodeFS.chmodSync(NodePath.join(pkg, "sdk.mjs"), 0o654), /executable script.*mode 654/],
    ["sdk.mjs with other +x (0645)", ({ pkg }) => NodeFS.chmodSync(NodePath.join(pkg, "sdk.mjs"), 0o645), /executable script.*mode 645/],
    ["sdk.mjs with wrong shebang (sh)", ({ pkg }) => writeFile(NodePath.join(pkg, "sdk.mjs"), "#!/bin/sh\necho hi\n", 0o644), /executable script.*header/],
    ["sdk.mjs with wrong shebang (bash)", ({ pkg }) => writeFile(NodePath.join(pkg, "sdk.mjs"), "#!/usr/bin/env bash\necho hi\n", 0o644), /executable script.*header/],
    ["sdk.mjs with node shebang args", ({ pkg }) => writeFile(NodePath.join(pkg, "sdk.mjs"), "#!/usr/bin/env node --eval 1\nexport {};\n", 0o644), /executable script.*header/],
    ["sdk.mjs with CRLF node shebang", ({ pkg }) => writeFile(NodePath.join(pkg, "sdk.mjs"), "#!/usr/bin/env node\r\nexport {};\n", 0o644), /executable script.*header/],
    ["sdk.mjs with bare node shebang (no LF)", ({ pkg }) => writeFile(NodePath.join(pkg, "sdk.mjs"), "#!/usr/bin/env node", 0o644), /executable script.*header/],
    ["non-exec node shebang at unexpected sdk-host/index.mjs", ({ sdk }) => writeFile(NodePath.join(sdk, "index.mjs"), "#!/usr/bin/env node\n// entry\n", 0o644), /executable script/],
    ["non-exec node shebang at unexpected sibling bridge.mjs", ({ pkg }) => writeFile(NodePath.join(pkg, "bridge.mjs"), "#!/usr/bin/env node\nexport {};\n", 0o644), /executable script/],
    ["non-exec node shebang at unexpected package", ({ sdk }) => writeFile(NodePath.join(sdk, "node_modules/other-pkg/sdk.mjs"), "#!/usr/bin/env node\nexport {};\n", 0o644), /executable script/],
    ["non-exec node shebang at wrong-case SDK.MJS", ({ pkg }) => { NodeFS.rmSync(NodePath.join(pkg, "sdk.mjs")); writeFile(NodePath.join(pkg, "SDK.MJS"), SDK_MJS_BYTES, 0o644); }, /executable script/],
    ["shebang shell script", ({ sdk }) => writeFile(NodePath.join(sdk, "build-sea.sh"), "#!/usr/bin/env bash\necho hi\n", 0o755), /executable script/],
    ["shebang node CLI script", ({ pkg }) => writeFile(NodePath.join(pkg, "cli.js"), "#!/usr/bin/env node\nconsole.log(1)\n", 0o755), /executable script/],
    ["shebang script even without +x", ({ pkg }) => writeFile(NodePath.join(pkg, "run.sh"), "#!/bin/sh\necho hi\n", 0o644), /executable script/],
    ["executable .sh without shebang", ({ sdk }) => writeFile(NodePath.join(sdk, "helper.sh"), "echo hi\n", 0o755), /executable script/],
  ];
  for (const [label, mutate, pattern] of cases) {
    const fx = setupFixture(t, {
      sdkMutate: (ctx) => {
        mutate(ctx);
        // Existing output must stay untouched when staging refuses bad input.
        writeFile(NodePath.join(ctx.outDir, R.BUNDLE_NAME, "keep.txt"), "keep", 0o644);
      },
    });
    const res = fx.run(["--commit", SHA, "--unsigned"]);
    NodeAssert.notEqual(res.status, 0, `${label} should fail`);
    NodeAssert.match(res.stderr, pattern, label);
    NodeAssert.equal(
      NodeFS.readFileSync(NodePath.join(fx.outDir, R.BUNDLE_NAME, "keep.txt"), "utf8"),
      "keep",
      `${label}: existing output was clobbered`,
    );
  }
});

test("macos-app.sh --unsigned: refuses unsafe resource types, bad metadata, and non-arm64 executable", (t) => {
  if (!NodeFS.existsSync(MACOS_APP)) return t.skip("macos-app.sh is outside this sparse checkout");
  const resourceCases = [
    ["symlink in sdk-host", ({ sdk }) => NodeFS.symlinkSync("index.mjs", NodePath.join(sdk, "link.mjs")), /symlinks are not permitted/],
    ["AppleDouble file", ({ sdk }) => writeFile(NodePath.join(sdk, "._index.mjs"), "x", 0o644), /disallowed metadata/],
    ["__MACOSX directory", ({ sdk }) => writeFile(NodePath.join(sdk, "__MACOSX/x"), "x", 0o644), /disallowed metadata/],
    [".DS_Store file", ({ sdk }) => writeFile(NodePath.join(sdk, ".DS_Store"), "x", 0o644), /disallowed metadata/],
    ["nested .framework", ({ pkg }) => writeFile(NodePath.join(pkg, "Evil.framework/data"), "x", 0o644), /nested bundle directory/],
    ["nested .app", ({ pkg }) => writeFile(NodePath.join(pkg, "Helper.app/data"), "x", 0o644), /nested bundle directory/],
    ["case-colliding files", ({ sdk }) => writeFile(NodePath.join(sdk, "INDEX.MJS"), "// dup\n", 0o644), /case-colliding/],
  ];
  for (const [label, mutate, pattern] of resourceCases) {
    const fx = setupFixture(t, { sdkMutate: mutate });
    const res = fx.run(["--commit", SHA, "--unsigned"]);
    NodeAssert.notEqual(res.status, 0, `${label} should fail`);
    NodeAssert.match(res.stderr, pattern, label);
  }

  // Non-arm64 main executable.
  for (const [label, exeBytes] of [["x86_64 Mach-O", X64_MACHO], ["ELF", ELF_BIN]]) {
    const fx = setupFixture(t, { exeBytes });
    const res = fx.run(["--commit", SHA, "--unsigned"]);
    NodeAssert.notEqual(res.status, 0, label);
    NodeAssert.match(res.stderr, /not a thin arm64 Mach-O/, label);
  }

  // Missing, short, or uppercase commit SHA.
  for (const [label, extra] of [
    ["missing commit", ["--unsigned"]],
    ["short commit", ["--commit", "abcdef1", "--unsigned"]],
    ["uppercase commit", ["--commit", "A".repeat(40), "--unsigned"]],
  ]) {
    const fx = setupFixture(t);
    const res = fx.run(extra);
    NodeAssert.notEqual(res.status, 0, label);
    NodeAssert.match(res.stderr, /full 40-character lowercase hex/, label);
  }

  // Invalid semantic versions for macos.app_sign.
  for (const badVersion of ["01.2.3", "0.7.7+build.1", "0.7.7-", "0.7.7foo", `0.7.7-${"a".repeat(60)}`]) {
    const fx = setupFixture(t, { versionLine: `conn-server ${badVersion} (test)` });
    const res = fx.run(["--commit", SHA, "--unsigned"]);
    NodeAssert.notEqual(res.status, 0, badVersion);
    NodeAssert.match(res.stderr, /valid semantic version/, badVersion);
  }
});

test("macos-app.sh: preserves normal signed standalone mode (without --commit or with short commit)", (t) => {
  if (!NodeFS.existsSync(MACOS_APP)) return t.skip("macos-app.sh is outside this sparse checkout");
  // Standalone local signed build without --commit removes ConnServerCommit and signs.
  const fx1 = setupFixture(t);
  const r1 = fx1.run([]);
  NodeAssert.equal(r1.status, 0, r1.stderr);
  const app1 = r1.stdout.trim();
  NodeAssert.equal(app1, NodePath.join(fx1.outDir, R.BUNDLE_NAME));
  NodeAssert.match(r1.log, /^plutil -remove ConnServerCommit /m);
  NodeAssert.match(r1.log, /^codesign --force --sign Developer ID Application:/m);
  NodeAssert.match(r1.log, /^codesign --verify --deep --strict /m);
  NodeAssert.match(r1.log, /^codesign -dv /m);
  const plist1 = NodeFS.readFileSync(NodePath.join(app1, "Contents/Info.plist"), "utf8");
  NodeAssert.doesNotMatch(plist1, /ConnServerCommit/);

  // Standalone local signed build with a short 7-char commit still works.
  const fx2 = setupFixture(t);
  const r2 = fx2.run(["--commit", "abc1234"]);
  NodeAssert.equal(r2.status, 0, r2.stderr);
  const plist2 = NodeFS.readFileSync(NodePath.join(r2.stdout.trim(), "Contents/Info.plist"), "utf8");
  NodeAssert.match(plist2, /<key>ConnServerCommit<\/key><string>abc1234<\/string>/);
});

test("macos-app.sh --with-screen: embeds Factory Portal.app in both --unsigned and signed modes", (t) => {
  if (!NodeFS.existsSync(MACOS_APP)) return t.skip("macos-app.sh is outside this sparse checkout");
  const fx = setupFixture(t);

  // Unsigned release build stages Factory Portal.app without invoking codesign.
  const u = fx.run(["--unsigned", "--commit", SHA, "--with-screen"]);
  NodeAssert.equal(u.status, 0, u.stderr);
  NodeAssert.doesNotMatch(u.log, /^(codesign|security)\b/m);
  const uHelper = NodePath.join(u.stdout.trim(), "Contents/Helpers/Factory Portal.app");
  NodeAssert.deepEqual(NodeFS.readFileSync(NodePath.join(uHelper, "Contents/MacOS/ConnScreen")), ARM64_MACHO);
  const uPlist = NodeFS.readFileSync(NodePath.join(uHelper, "Contents/Info.plist"), "utf8");
  NodeAssert.match(uPlist, new RegExp(`<key>CFBundleShortVersionString</key><string>${V}</string>`));
  NodeAssert.doesNotMatch(uPlist, /__VERSION__|__BUILD__/);
  NodeAssert.ok(NodeFS.existsSync(NodePath.join(uHelper, "Contents/Resources/com.nckrtl.conn-screen.plist")));

  // Unsigned mode still refuses a non-arm64 helper binary.
  writeFile(fx.helperExePayload, X64_MACHO, 0o644);
  const badArch = fx.run(["--unsigned", "--commit", SHA, "--with-screen"]);
  NodeAssert.notEqual(badArch.status, 0, "non-arm64 ConnScreen must be refused");
  NodeAssert.match(badArch.stderr, /not a thin arm64 Mach-O/);
  writeFile(fx.helperExePayload, ARM64_MACHO, 0o644);

  // Signed local build embeds and signs Factory Portal.app before the outer bundle.
  writeFile(fx.logFile, "", 0o644);
  const r = fx.run(["--with-screen"]);
  NodeAssert.equal(r.status, 0, r.stderr);
  const helper = NodePath.join(r.stdout.trim(), "Contents/Helpers/Factory Portal.app");
  NodeAssert.deepEqual(NodeFS.readFileSync(NodePath.join(helper, "Contents/MacOS/ConnScreen")), ARM64_MACHO);
  const plist = NodeFS.readFileSync(NodePath.join(helper, "Contents/Info.plist"), "utf8");
  NodeAssert.match(plist, new RegExp(`<key>CFBundleShortVersionString</key><string>${V}</string>`));
  NodeAssert.doesNotMatch(plist, /__VERSION__|__BUILD__/);
  NodeAssert.ok(NodeFS.existsSync(NodePath.join(helper, "Contents/Resources/com.nckrtl.conn-screen.plist")));
  NodeAssert.match(r.log, /^swift build -c release --arch arm64 --package-path .*--scratch-path /m);
  const signs = r.log.split("\n").filter((line) => line.startsWith("codesign --force"));
  NodeAssert.equal(signs.length, 2, "the helper and the outer bundle are signed");
  NodeAssert.match(signs[0], /Factory Portal\.app$/, "the helper is signed first");
  NodeAssert.match(signs[1], /Conn Server\.app$/, "then the outer bundle");
});
