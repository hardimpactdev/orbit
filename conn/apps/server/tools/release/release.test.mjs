// Tests of the release checks: node --test tools/release/release.test.mjs
// Archives are written here byte by byte, so each unsafe shape (traversal, links, modes) is
// exact; the GNU tar case proves the reader on the real tool's output.
import * as NodeAssert from "node:assert/strict";
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import { test } from "node:test";
import * as NodeZlib from "node:zlib";
import { fileURLToPath } from "node:url";
import * as R from "./release-lib.mjs";

const here = NodePath.dirname(fileURLToPath(import.meta.url));
const CLI = NodePath.join(here, "release.mjs");
const V = "0.7.5";
const SHA = "a".repeat(40);
const REPO = "hardimpactdev/orbit";
const N = R.names(V);

// ---- writers --------------------------------------------------------------------------------

/** A zip of `[{ path, type, mode, data, link }]`, stored, made by Unix. */
function zip(members) {
  const locals = [];
  const centrals = [];
  let offset = 0;
  for (const m of members) {
    const name = Buffer.from(m.type === "dir" ? `${m.path}/` : m.path);
    const data = m.type === "file" ? Buffer.from(m.data ?? "") : m.type === "symlink" ? Buffer.from(m.link) : Buffer.alloc(0);
    const kind = { file: 0o100000, dir: 0o040000, symlink: 0o120000 }[m.type];
    const local = Buffer.alloc(30);
    local.writeUInt32LE(0x04034b50, 0);
    local.writeUInt16LE(10, 4);
    local.writeUInt32LE(data.length, 18);
    local.writeUInt32LE(data.length, 22);
    local.writeUInt16LE(name.length, 26);
    const central = Buffer.alloc(46);
    central.writeUInt32LE(0x02014b50, 0);
    central.writeUInt16LE(m.madeBy ?? 0x031e, 4);
    central.writeUInt16LE(10, 6);
    central.writeUInt16LE(m.flags ?? 0, 8);
    central.writeUInt32LE(data.length, 20);
    central.writeUInt32LE(data.length, 24);
    central.writeUInt16LE(name.length, 28);
    central.writeUInt32LE(((kind | (m.mode ?? (m.type === "dir" ? 0o755 : 0o644))) << 16) >>> 0, 38);
    central.writeUInt32LE(offset, 42);
    locals.push(local, name, data);
    centrals.push(central, name);
    offset += local.length + name.length + data.length;
  }
  const directory = Buffer.concat(centrals);
  const end = Buffer.alloc(22);
  end.writeUInt32LE(0x06054b50, 0);
  end.writeUInt16LE(members.length, 8);
  end.writeUInt16LE(members.length, 10);
  end.writeUInt32LE(directory.length, 12);
  end.writeUInt32LE(offset, 16);
  return Buffer.concat([...locals, directory, end]);
}

/** A ustar tar.gz of `[{ path, type, mode, data, link }]`. */
function tarGz(members) {
  const blocks = [];
  for (const m of members) {
    const data = Buffer.from(m.data ?? "");
    const header = Buffer.alloc(512);
    header.write(m.path, 0, 100);
    header.write(`${(m.mode ?? 0o644).toString(8).padStart(7, "0")}\0`, 100);
    header.write("0000000\0", 108);
    header.write("0000000\0", 116);
    header.write(`${(m.type === "file" ? data.length : 0).toString(8).padStart(11, "0")}\0`, 124);
    header.write("00000000000\0", 136);
    header.write({ file: "0", dir: "5", symlink: "2", hardlink: "1", fifo: "6" }[m.type], 156);
    if (m.link) header.write(m.link, 157, 100);
    header.write("ustar\0" + "00", 257);
    header.fill(32, 148, 156);
    let sum = 0;
    for (const byte of header) sum += byte;
    header.write(`${sum.toString(8).padStart(6, "0")}\0 `, 148);
    blocks.push(header);
    if (m.type === "file") blocks.push(data, Buffer.alloc((512 - (data.length % 512)) % 512));
  }
  blocks.push(Buffer.alloc(1024));
  return NodeZlib.gzipSync(Buffer.concat(blocks));
}

// ---- fixtures -------------------------------------------------------------------------------

const MACHO = Buffer.concat([Buffer.from([0xcf, 0xfa, 0xed, 0xfe, 0x0c, 0x00, 0x00, 0x01]), Buffer.alloc(56)]);

function infoPlist({ version = V, commit = SHA, id = R.BUNDLE_ID, build = "0.7.5" } = {}) {
  return `<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleExecutable</key><string>conn-server</string>
  <key>CFBundleIdentifier</key><string>${id}</string>
  <key>CFBundleName</key><string>Conn Server</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>${version}</string>
  <key>CFBundleVersion</key><string>${build}</string>
  <key>ConnServerCommit</key><string>${commit}</string>
  <key>LSUIElement</key><true/>
</dict>
</plist>
`;
}

function app({ plist = {}, exe = MACHO, extra = [], signed = false } = {}) {
  const a = R.BUNDLE_NAME;
  return [
    { path: a, type: "dir" },
    { path: `${a}/Contents`, type: "dir" },
    { path: `${a}/Contents/Info.plist`, type: "file", data: infoPlist(plist) },
    { path: `${a}/Contents/MacOS`, type: "dir" },
    { path: `${a}/Contents/MacOS/conn-server`, type: "file", mode: 0o755, data: exe },
    { path: `${a}/Contents/Resources`, type: "dir" },
    { path: `${a}/Contents/Resources/AppIcon.icns`, type: "file", data: "icns" },
    { path: `${a}/Contents/Resources/sdk-host`, type: "dir" },
    { path: `${a}/Contents/Resources/sdk-host/index.mjs`, type: "file", data: "// host" },
    { path: `${a}/Contents/Resources/sdk-host/package.json`, type: "file", data: "{}" },
    ...(signed ? [{ path: `${a}/Contents/_CodeSignature`, type: "dir" }, { path: `${a}/Contents/_CodeSignature/CodeResources`, type: "file", data: "<plist/>" }] : []),
    ...extra,
  ];
}

function linux(extra = [], { exeMode = 0o755 } = {}) {
  const t = N.linuxFolder;
  return [
    { path: t, type: "dir", mode: 0o755 },
    { path: `${t}/chrome.json`, type: "file", data: "{}" },
    { path: `${t}/conn-server`, type: "file", mode: exeMode, data: "\x7fELF" },
    { path: `${t}/sdk-host`, type: "dir", mode: 0o755 },
    { path: `${t}/sdk-host/index.mjs`, type: "file", data: "// host" },
    { path: `${t}/sdk-host/package.json`, type: "file", data: "{}" },
    { path: `${t}/sdk-host/node_modules/@anthropic-ai/claude-agent-sdk/package.json`, type: "file", data: "{}" },
    ...extra,
  ];
}

const problems = (members, kind) => R.archiveProblems(members, R.layout(kind, V));

function tmp() {
  return NodeFS.mkdtempSync(NodePath.join(NodeOS.tmpdir(), "conn-release-test-"));
}

function cli(args) {
  return NodeChildProcess.spawnSync(process.execPath, [CLI, ...args], { encoding: "utf8" });
}

// ---- the gate -------------------------------------------------------------------------------

const base = { sha: SHA, crateVersion: V, onMain: true };

test("gate: a pushed release tag on main publishes once publishing is approved", () => {
  NodeAssert.deepEqual(
    R.gate({ ...base, event: "push", refType: "tag", refName: `conn-server-v${V}`, publishApproved: true }),
    { mode: "publish", version: V, tag: `conn-server-v${V}`, reason: `release conn-server-v${V} at ${SHA}` },
  );
});

test("gate: publishing stays off until approved, and dry runs still build", () => {
  NodeAssert.equal(R.PUBLISH_APPROVED, false);
  for (const publishApproved of [undefined, false, "true", 1]) {
    NodeAssert.throws(
      () => R.gate({ ...base, event: "push", refType: "tag", refName: `conn-server-v${V}`, publishApproved }),
      /not approved yet/,
    );
  }
  NodeAssert.equal(R.gate({ ...base, event: "workflow_dispatch", refType: "branch", refName: "main" }).mode, "dry-run");
});

test("gate: workflow_dispatch is a dry run on branches and tags", () => {
  for (const [refType, refName] of [["branch", "main"], ["branch", "feature/x"], ["tag", `conn-server-v${V}`]]) {
    const d = R.gate({ ...base, event: "workflow_dispatch", refType, refName, onMain: false });
    NodeAssert.equal(d.mode, "dry-run");
    NodeAssert.equal(d.tag, null);
  }
});

test("gate: pull requests and other events are refused", () => {
  for (const event of ["pull_request", "pull_request_target", "pull_request_review", "schedule", "workflow_run", "issue_comment"]) {
    NodeAssert.throws(() => R.gate({ ...base, event, refType: "tag", refName: `conn-server-v${V}` }), R.ReleaseError);
  }
});

test("gate: branch pushes, foreign tags, version mismatches and tags off main are refused", () => {
  const cases = [
    [{ refType: "branch", refName: "main" }, /does not release/],
    [{ refType: "branch", refName: `conn-server-v${V}` }, /does not release/],
    [{ refType: "tag", refName: `v${V}` }, /not conn-server-v/],
    [{ refType: "tag", refName: "conn-server-v0.7" }, /not conn-server-v/],
    [{ refType: "tag", refName: "conn-server-v0.7.5;rm" }, /not conn-server-v/],
    [{ refType: "tag", refName: "conn-server-v0.7.6" }, /does not match the crate version/],
    [{ refType: "tag", refName: `conn-server-v${V}`, onMain: false }, /not on main/],
  ];
  for (const [input, message] of cases) {
    NodeAssert.throws(() => R.gate({ ...base, event: "push", publishApproved: true, ...input }), message);
  }
  NodeAssert.throws(() => R.gate({ ...base, sha: "abc", event: "push", refType: "tag", refName: `conn-server-v${V}` }), /not a commit/);
});

test("gate CLI: prints outputs, exits 1 on refusal, reads the workspace version", () => {
  const dir = tmp();
  const toml = NodePath.join(dir, "Cargo.toml");
  NodeFS.writeFileSync(toml, `[workspace]\nmembers = []\n\n[workspace.package]\nversion = "${V}"\nedition = "2024"\n`);
  // While publishing is not approved, the reviewed tag a release would use is refused.
  const tag = cli(["gate", "--event", "push", "--ref-type", "tag", "--ref-name", `conn-server-v${V}`, "--sha", SHA, "--cargo-toml", toml, "--on-main", "true"]);
  NodeAssert.equal(tag.status, 1);
  NodeAssert.equal(tag.stdout, "");
  NodeAssert.match(tag.stderr, /not approved yet/);
  const ok = cli(["gate", "--event", "workflow_dispatch", "--ref-type", "branch", "--ref-name", "main", "--sha", SHA, "--cargo-toml", toml, "--on-main", "true"]);
  NodeAssert.equal(ok.status, 0, ok.stderr);
  NodeAssert.equal(ok.stdout, `mode=dry-run\nversion=${V}\ntag=\n`);
  const pr = cli(["gate", "--event", "pull_request", "--ref-type", "branch", "--ref-name", "1/merge", "--sha", SHA, "--cargo-toml", toml, "--on-main", "false"]);
  NodeAssert.equal(pr.status, 1);
  NodeAssert.equal(pr.stdout, "");
  NodeAssert.match(pr.stderr, /never runs for pull_request/);
});

// ---- archives -------------------------------------------------------------------------------

/**
 * Packs the release folder in `stage` into `out` with GNU tar and release-tarball.mjs's flags. macOS has only
 * bsdtar, without --sort, --mtime and --mode: there it writes the same GNU format, owner and modes.
 */
function packTar(stage, out, folder = N.linuxFolder) {
  const gnu = /GNU tar/.test(NodeChildProcess.spawnSync("tar", ["--version"], { encoding: "utf8" }).stdout ?? "");
  const script = gnu
    ? 'tar --sort=name --owner=0 --group=0 --numeric-owner --mtime=@0 --mode=u+rwX,go+rX,go-w -C "$1" -cf - "$2" | gzip -n -9 > "$3"'
    : 'chmod -R u+rwX,go+rX,go-w "$1/$2" && COPYFILE_DISABLE=1 tar --format gnutar --uid 0 --gid 0 --numeric-owner -C "$1" -cf - "$2" | gzip -n -9 > "$3"';
  const tar = NodeChildProcess.spawnSync("sh", ["-c", script, "sh", stage, folder, out], { encoding: "utf8" });
  NodeAssert.equal(tar.status, 0, tar.stderr);
}

test("linux tarball: the expected layout passes, read from a real tar's output", () => {
  const dir = tmp();
  const stage = NodePath.join(dir, "stage");
  for (const m of linux()) {
    const path = NodePath.join(stage, m.path);
    if (m.type === "dir") NodeFS.mkdirSync(path, { recursive: true });
    else { NodeFS.mkdirSync(NodePath.dirname(path), { recursive: true }); NodeFS.writeFileSync(path, m.data); NodeFS.chmodSync(path, m.mode ?? 0o644); }
  }
  // Long names take GNU's 'L' records.
  const deep = NodePath.join(stage, N.linuxFolder, "sdk-host/node_modules/@anthropic-ai/claude-agent-sdk", "x".repeat(120));
  NodeFS.writeFileSync(deep, "long");
  const out = NodePath.join(dir, N.linuxTarball);
  packTar(stage, out);
  const members = R.archiveMembers(out);
  NodeAssert.ok(members.some((m) => m.path.endsWith("x".repeat(120))));
  NodeAssert.deepEqual(problems(members, "linux"), []);
  NodeFS.writeFileSync(`${out}.sha256`, `${R.sha256(NodeFS.readFileSync(out))}  ${N.linuxTarball}\n`);
  const ok = cli(["check-archive", out, "--kind", "linux", "--version", V, "--sha256-file", `${out}.sha256`]);
  NodeAssert.equal(ok.status, 0, ok.stderr);
});

test("linux tarball: wrong sha256 and wrong names in the checksum file fail", () => {
  const dir = tmp();
  const out = NodePath.join(dir, N.linuxTarball);
  NodeFS.writeFileSync(out, tarGz(linux()));
  NodeFS.writeFileSync(`${out}.sha256`, `${"0".repeat(64)}  ${N.linuxTarball}\n`);
  const wrong = cli(["check-archive", out, "--kind", "linux", "--version", V, "--sha256-file", `${out}.sha256`]);
  NodeAssert.equal(wrong.status, 1);
  NodeAssert.match(wrong.stderr, /sha256 does not match/);
  NodeFS.writeFileSync(`${out}.sha256`, `${R.sha256(NodeFS.readFileSync(out))}  other.tar.gz\n`);
  NodeAssert.match(cli(["check-archive", out, "--kind", "linux", "--version", V, "--sha256-file", `${out}.sha256`]).stderr, /names other.tar.gz/);
});

test("archives: unsafe paths, links, devices and modes fail", () => {
  const t = N.linuxFolder;
  const cases = [
    [{ path: `${t}/../escape`, type: "file", data: "x" }, /unsafe path/],
    [{ path: `/etc/passwd`, type: "file", data: "x" }, /unsafe path/],
    [{ path: `${t}//double`, type: "file", data: "x" }, /unsafe path/],
    [{ path: `${t}/./dot`, type: "file", data: "x" }, /unsafe path/],
    [{ path: `${t}/a\\b`, type: "file", data: "x" }, /unsafe path/],
    [{ path: `other/file`, type: "file", data: "x" }, /outside/],
    [{ path: `${t}/link`, type: "symlink", link: "/etc" }, /symlink members are not accepted/],
    [{ path: `${t}/rel`, type: "symlink", link: "conn-server" }, /symlink members are not accepted/],
    [{ path: `${t}/hard`, type: "hardlink", link: `${t}/conn-server` }, /hardlink members/],
    [{ path: `${t}/fifo`, type: "fifo" }, /other members/],
    [{ path: `${t}/suid`, type: "file", mode: 0o4755, data: "x" }, /setuid/],
    [{ path: `${t}/ww`, type: "file", mode: 0o666, data: "x" }, /writable/],
    [{ path: `${t}/chrome.json`, type: "file", data: "dup" }, /listed twice/],
  ];
  for (const [bad, message] of cases) {
    const found = problems(R.tarMembers(tarGz(linux([bad]))), "linux");
    NodeAssert.ok(found.some((p) => message.test(p)), `${bad.path}: ${JSON.stringify(found)}`);
  }
  NodeAssert.ok(problems(R.tarMembers(tarGz(linux([], { exeMode: 0o644 }))), "linux").some((p) => /mode 644, expected 755/.test(p)));
  NodeAssert.ok(problems(R.tarMembers(tarGz(linux().filter((m) => !m.path.endsWith("chrome.json")))), "linux").some((p) => /chrome.json: missing/.test(p)));
});

test("archives: a corrupt tar header fails", () => {
  const raw = NodeZlib.gunzipSync(tarGz(linux()));
  raw[0] ^= 1;
  NodeAssert.throws(() => R.tarMembers(NodeZlib.gzipSync(raw)), /checksum/);
});

test("zip: the unsigned app passes; symlinks, AppleDouble, signatures and non-Unix members fail", () => {
  const good = R.zipMembers(zip(app()));
  NodeAssert.deepEqual(problems(good, "macos-unsigned"), []);
  NodeAssert.deepEqual(R.bundleProblems(good, { version: V, commit: SHA }), []);
  const a = R.BUNDLE_NAME;
  const cases = [
    [app({ extra: [{ path: `${a}/Contents/Resources/sdk-host/evil`, type: "symlink", link: "../../../../etc" }] }), /symlink members/],
    [app({ extra: [{ path: `__MACOSX/${a}/._Info.plist`, type: "file", data: "x" }] }), /outside|AppleDouble/],
    [app({ extra: [{ path: `${a}/Contents/._Info.plist`, type: "file", data: "x" }] }), /AppleDouble/],
    [app({ extra: [{ path: `${a}/../x`, type: "file", data: "x" }] }), /unsafe path/],
    [app({ signed: true }), /must not be in this archive/],
    [app({ extra: [{ path: `${a}/Contents/Resources/sdk-host/node_modules/@anthropic-ai/claude-agent-sdk/sdk.mjs`, type: "file", mode: 0o755, data: "export const query = () => {};\n" }] }), /unexpected executable mode 755/],
    [app({ extra: [{ path: `${a}/Contents/Resources/sdk-host/helper`, type: "file", mode: 0o644, data: MACHO }] }), /unexpected native binary/],
    [app({ extra: [{ path: `${a}/Contents/Resources/sdk-host/fat`, type: "file", mode: 0o644, data: Buffer.from([0xca, 0xfe, 0xba, 0xbe, 0x00, 0x00, 0x00, 0x02]) }] }), /unexpected native binary/],
    [app({ extra: [{ path: `${a}/Contents/Resources/sdk-host/libfoo.dylib`, type: "file", mode: 0o644, data: "text" }] }), /unexpected native binary/],
    [app({ extra: [{ path: `${a}/Contents/Resources/sdk-host/addon.so`, type: "file", mode: 0o644, data: "text" }] }), /unexpected native binary/],
    [app({ extra: [{ path: `${a}/Contents/Resources/Evil.framework`, type: "dir", mode: 0o755 }] }), /nested code bundle/],
    [app({ extra: [{ path: `${a}/Contents/Bad.bundle`, type: "dir", mode: 0o755 }] }), /nested code bundle/],
    [app({ extra: [{ path: `${a}/Contents/Resources/sdk-host/INDEX.MJS`, type: "file", mode: 0o644, data: "//" }] }), /case-colliding/],
  ];
  for (const [members, message] of cases) {
    const found = problems(R.zipMembers(zip(members)), "macos-unsigned");
    NodeAssert.ok(found.some((p) => message.test(p)), JSON.stringify(found));
  }
  // A pure resource .bundle inside Contents/Resources without executables is allowed by app_sign.rs.
  NodeAssert.deepEqual(
    problems(
      R.zipMembers(zip(app({ extra: [{ path: `${a}/Contents/Resources/Assets.bundle`, type: "dir", mode: 0o755 }, { path: `${a}/Contents/Resources/Assets.bundle/data.json`, type: "file", mode: 0o644, data: "{}" }] }))),
      "macos-unsigned",
    ),
    [],
  );
  // A Java class file (0xCAFEBABE with major version >= 45, not fat nfat_arch 1..=32) is not a Mach-O.
  NodeAssert.deepEqual(
    problems(
      R.zipMembers(zip(app({ extra: [{ path: `${a}/Contents/Resources/sdk-host/Sample.class`, type: "file", mode: 0o644, data: Buffer.from([0xca, 0xfe, 0xba, 0xbe, 0x00, 0x00, 0x00, 0x41]) }] }))),
      "macos-unsigned",
    ),
    [],
  );
  NodeAssert.throws(() => R.zipMembers(zip(app().map((m) => ({ ...m, madeBy: 0x0014 })))), /no Unix mode/);
  NodeAssert.throws(() => R.zipMembers(zip(app().map((m) => ({ ...m, flags: 1 })))), /encrypted/);
  NodeAssert.throws(() => R.zipMembers(Buffer.from("not a zip at all, just some bytes here")), /not a zip/);
});

test("bundle metadata: wrong id, version, commit, build number and non-arm64 binaries fail", () => {
  const cases = [
    [{ plist: { id: "com.example.other" } }, /CFBundleIdentifier/],
    [{ plist: { version: "0.7.4" } }, /CFBundleShortVersionString/],
    [{ plist: { commit: "b".repeat(40) } }, /ConnServerCommit/],
    [{ plist: { build: "0.7.5-abc" } }, /CFBundleVersion/],
    [{ exe: Buffer.from("\x7fELF\x02\x01\x01\x00") }, /not an arm64 Mach-O/],
    [{ exe: Buffer.from([0xcf, 0xfa, 0xed, 0xfe, 0x07, 0x00, 0x00, 0x01]) }, /not an arm64 Mach-O/],
  ];
  for (const [input, message] of cases) {
    const found = R.bundleProblems(R.zipMembers(zip(app(input))), { version: V, commit: SHA });
    NodeAssert.ok(found.some((p) => message.test(p)), JSON.stringify(found));
  }
  const shortCommit = "abcdef1";
  NodeAssert.ok(
    R.bundleProblems(R.zipMembers(zip(app({ plist: { commit: shortCommit } }))), { version: V, commit: shortCommit })
      .some((p) => /40-character lowercase hex SHA/.test(p)),
  );
  const longVersion = `0.7.5-${"a".repeat(60)}`;
  NodeAssert.ok(
    R.bundleProblems(R.zipMembers(zip(app({ plist: { version: longVersion } }))), { version: longVersion, commit: SHA })
      .some((p) => /valid semantic version/.test(p)),
  );
  NodeAssert.throws(() => R.names(longVersion), R.ReleaseError);
  NodeAssert.throws(() => R.plist(`<plist version="1.0"><dict><key>A</key><array/></dict></plist>`), /other than strings/);
  NodeAssert.throws(() => R.plist(`<plist version="1.0"><dict><key>A</key><string>1</string><key>A</key><string>2</string></dict></plist>`), /twice/);
});

// ---- manifests and the signed comparison ----------------------------------------------------

function manifestFor(bytes, overrides = {}) {
  return R.unsignedManifest({ zipName: N.unsignedZip, zipBytes: bytes, version: V, tag: N.tag, commit: SHA, repository: REPO, runId: 42, runAttempt: 1, ...overrides });
}

test("manifest: binds the zip's bytes, version, tag, commit and repository", () => {
  const bytes = zip(app());
  const manifest = manifestFor(bytes);
  const expect = { version: V, tag: N.tag, commit: SHA, repository: REPO, zipBytes: bytes };
  NodeAssert.deepEqual(R.manifestProblems(manifest, expect), []);
  NodeAssert.equal(manifest.bundle.identifier, R.BUNDLE_ID);
  NodeAssert.match(R.manifestProblems(manifest, { ...expect, zipBytes: zip(app({ plist: { build: "1" } })) })[0], /sha256/);
  NodeAssert.match(R.manifestProblems(manifest, { ...expect, commit: "b".repeat(40) })[0], /commit/);
  NodeAssert.match(R.manifestProblems(manifest, { ...expect, tag: "conn-server-v9.9.9" })[0], /tag/);
  NodeAssert.match(R.manifestProblems(manifest, { ...expect, repository: "nckrtl/conn" })[0], /repository/);
  NodeAssert.match(R.manifestProblems({ ...manifest, kind: "other" }, expect)[0], /not an unsigned/);
  // A manifest edited to match a swapped zip's sha still fails on its entries.
  const swapped = zip(app({ extra: [{ path: `${R.BUNDLE_NAME}/Contents/Resources/x`, type: "file", data: "x" }] }));
  NodeAssert.match(R.manifestProblems({ ...manifest, zip: { ...manifest.zip, sha256: R.sha256(swapped) } }, { ...expect, zipBytes: swapped })[0], /members/);
});

test("check-tree: an extracted folder must equal the manifest, symlinks included", () => {
  const dir = tmp();
  const bytes = zip(app());
  const manifestFile = NodePath.join(dir, "m.json");
  NodeFS.writeFileSync(manifestFile, JSON.stringify(manifestFor(bytes)));
  const root = NodePath.join(dir, "x");
  for (const m of app()) {
    const path = NodePath.join(root, m.path);
    if (m.type === "dir") { NodeFS.mkdirSync(path, { recursive: true }); NodeFS.chmodSync(path, 0o755); }
    else { NodeFS.writeFileSync(path, m.data); NodeFS.chmodSync(path, m.mode ?? 0o644); }
  }
  const appDir = NodePath.join(root, R.BUNDLE_NAME);
  NodeAssert.equal(cli(["check-tree", appDir, "--manifest", manifestFile]).status, 0);
  NodeFS.symlinkSync("/etc", NodePath.join(appDir, "Contents/Resources/planted"));
  const bad = cli(["check-tree", appDir, "--manifest", manifestFile]);
  NodeAssert.equal(bad.status, 1);
  NodeAssert.match(bad.stderr, /planted: not in the manifest/);
});

test("signed comparison: only _CodeSignature and the executable's signature may differ", () => {
  const unsigned = R.entries(R.zipMembers(zip(app())));
  const signedExe = Buffer.concat([MACHO, Buffer.from("signature")]);
  const signed = R.entries(R.zipMembers(zip(app({ signed: true, exe: signedExe }))));
  const same = { unsigned: { original: MACHO, stripped: MACHO }, signed: { original: signedExe, stripped: MACHO } };
  NodeAssert.deepEqual(R.signedProblems(unsigned, signed, same), []);
  NodeAssert.match(R.signedProblems(unsigned, signed, { ...same, signed: { original: signedExe, stripped: signedExe } })[0], /differs beyond its signature/);
  NodeAssert.match(R.signedProblems(unsigned, signed, {})[0], /missing executable comparison/);
  NodeAssert.match(R.signedProblems(unsigned, signed, { ...same, signed: same.unsigned })[0], /differs from archive/);
  const changed = R.entries(R.zipMembers(zip(app({ signed: true, exe: signedExe, plist: { build: "1" } }))));
  NodeAssert.match(R.signedProblems(unsigned, changed, same)[0], /Info.plist: contents changed/);
  const added = R.entries(R.zipMembers(zip(app({ signed: true, exe: signedExe, extra: [{ path: `${R.BUNDLE_NAME}/Contents/Resources/new`, type: "file", data: "x" }] }))));
  NodeAssert.ok(R.signedProblems(unsigned, added, same).some((p) => /added by signing/.test(p)));
  const chmod = R.entries(R.zipMembers(zip(app({ signed: true, exe: signedExe }).map((m) => (m.path.endsWith("index.mjs") ? { ...m, mode: 0o755 } : m)))));
  NodeAssert.ok(R.signedProblems(unsigned, chmod, same).some((p) => /mode 644 became 755/.test(p)));
  NodeAssert.ok(problems(R.zipMembers(zip(app({ signed: true }))), "macos-signed").length === 0);
  NodeAssert.ok(problems(R.zipMembers(zip(app())), "macos-signed").some((p) => /CodeResources: missing/.test(p)));
});

test("signature details: Developer ID, team, runtime and timestamp are required", () => {
  const good = `Executable=/x/Conn Server.app/Contents/MacOS/conn-server
Identifier=dev.hardimpact.conn.server
Format=app bundle with Mach-O thin (arm64)
CodeDirectory v=20500 size=1 flags=0x10000(runtime) hashes=1+7 location=embedded
Signature size=9000
Authority=Developer ID Application: Example (9SVJ4SYB9B)
Authority=Developer ID Certification Authority
Authority=Apple Root CA
Timestamp=12 Dec 2026 at 10:00:00
TeamIdentifier=9SVJ4SYB9B
`;
  const want = { identifier: R.BUNDLE_ID, team: "9SVJ4SYB9B" };
  NodeAssert.deepEqual(R.signatureProblems(good, want), []);
  NodeAssert.ok(R.signatureProblems(good.replace("Timestamp=", "Signed Time="), want).some((p) => /timestamp/.test(p)));
  NodeAssert.ok(R.signatureProblems(good.replace("(runtime)", "(none)"), want).some((p) => /runtime/.test(p)));
  NodeAssert.ok(R.signatureProblems(good, { ...want, team: "OTHER" }).some((p) => /TeamIdentifier/.test(p)));
  NodeAssert.ok(R.signatureProblems(good.replaceAll("Developer ID Application", "Apple Development"), want).some((p) => /Developer ID/.test(p)));
  // The whole chain: a leaf of this team under Apple's Developer ID intermediate and root.
  NodeAssert.ok(R.signatureProblems(good.replace("Authority=Developer ID Certification Authority\n", ""), want).some((p) => /chain/.test(p)));
  NodeAssert.ok(R.signatureProblems(good.replace("Apple Root CA", "Example Root CA"), want).some((p) => /chain/.test(p)));
  NodeAssert.ok(R.signatureProblems(good.replace("(9SVJ4SYB9B)\nAuthority=Developer", "(OTHERTEAM1)\nAuthority=Developer"), want).some((p) => /chain/.test(p)));
  NodeAssert.ok(R.signatureProblems(good.replace("Authority=Apple Root CA\n", "Authority=Apple Root CA\nAuthority=Extra\n"), want).some((p) => /chain/.test(p)));
  const adhoc = `Identifier=dev.hardimpact.conn.server\nCodeDirectory v=20500 size=1 flags=0x10002(adhoc,runtime) hashes=1\nSignature=adhoc\nTeamIdentifier=not set\n`;
  NodeAssert.deepEqual(R.signatureProblems(adhoc, { identifier: R.BUNDLE_ID, adhoc: true }), []);
  // An ad-hoc signature never passes as a release signature.
  NodeAssert.ok(R.signatureProblems(adhoc, want).length >= 2);
});

test("designated requirement: Apple anchor, Developer ID intermediate and leaf OIDs, team and identifier", () => {
  NodeAssert.equal(
    R.designatedRequirement(),
    'anchor apple generic and identifier "dev.hardimpact.conn.server" and certificate 1[field.1.2.840.113635.100.6.2.6] exists and certificate leaf[field.1.2.840.113635.100.6.1.13] exists and certificate leaf[subject.OU] = "9SVJ4SYB9B"',
  );
  NodeAssert.equal(cli(["requirement"]).stdout.trim(), R.designatedRequirement());
  // As `codesign -d -r-` prints it: `exists` as a comment.
  const printed = `Executable=/x/Conn Server.app/Contents/MacOS/conn-server
designated => anchor apple generic and identifier "dev.hardimpact.conn.server" and certificate 1[field.1.2.840.113635.100.6.2.6] /* exists */ and certificate leaf[field.1.2.840.113635.100.6.1.13] /* exists */ and certificate leaf[subject.OU] = "9SVJ4SYB9B"
`;
  NodeAssert.deepEqual(R.requirementProblems(printed), []);
  // codesign's default Developer ID requirement also accepts a Mac App Store leaf: not ours.
  const appleDefault = 'designated => anchor apple generic and identifier "dev.hardimpact.conn.server" and (certificate leaf[field.1.2.840.113635.100.6.1.9] /* exists */ or certificate 1[field.1.2.840.113635.100.6.2.6] /* exists */ and certificate leaf[field.1.2.840.113635.100.6.1.13] /* exists */ and certificate leaf[subject.OU] = "9SVJ4SYB9B")';
  NodeAssert.equal(R.requirementProblems(appleDefault).length, 1);
  NodeAssert.equal(R.requirementProblems(printed.replace("9SVJ4SYB9B", "OTHERTEAM1")).length, 1);
  NodeAssert.equal(R.requirementProblems(printed.replace("dev.hardimpact.conn.server", "com.example.other")).length, 1);
  NodeAssert.equal(R.requirementProblems(printed.replace("anchor apple generic", "anchor trusted")).length, 1);
  NodeAssert.equal(R.requirementProblems(printed.replace("6.2.6", "6.2.1")).length, 1);
  NodeAssert.equal(R.requirementProblems('designated => cdhash H"0123"').length, 1);
  NodeAssert.match(R.requirementProblems("Executable=/x\n")[0], /found 0/);
  NodeAssert.match(R.requirementProblems(`${printed}${printed}`)[0], /found 2/);
});

test("entitlements: none at all; any key fails", () => {
  NodeAssert.deepEqual(R.entitlementProblems(""), []);
  NodeAssert.deepEqual(R.entitlementProblems('<?xml version="1.0"?><plist version="1.0"><dict/></plist>'), []);
  NodeAssert.deepEqual(R.entitlementProblems('<?xml version="1.0"?>\n<plist version="1.0">\n<dict>\n</dict>\n</plist>\n'), []);
  const one = '<?xml version="1.0"?><plist version="1.0"><dict><key>com.apple.security.cs.disable-library-validation</key><true/></dict></plist>';
  NodeAssert.deepEqual(R.entitlementProblems(one), ["unexpected entitlement com.apple.security.cs.disable-library-validation"]);
  NodeAssert.deepEqual(R.entitlementProblems("garbage"), ["entitlements are not an empty property list"]);
  const dir = tmp();
  NodeFS.writeFileSync(NodePath.join(dir, "e"), one);
  const bad = cli(["check-entitlements", "--file", NodePath.join(dir, "e")]);
  NodeAssert.equal(bad.status, 1);
  NodeAssert.match(bad.stderr, /disable-library-validation/);
});

/** A published release as repos/{repo}/releases/tags/{tag} returns it. */
function publishedRelease(version = V, { tag = `conn-server-v${version}`, repo = REPO } = {}) {
  return {
    tag_name: tag,
    draft: false,
    prerelease: false,
    assets: R.names(version).releaseAssets.map((name, i) => ({ name, state: "uploaded", size: 10 + i, browser_download_url: `https://github.com/${repo}/releases/download/${tag}/${name}` })),
  };
}

test("published release: exactly the four files at their old download paths", () => {
  const want = { repository: REPO, tag: `conn-server-v${V}`, version: V, server: "https://github.com" };
  const good = R.publishedProblems(publishedRelease(), want);
  NodeAssert.deepEqual(good.problems, []);
  NodeAssert.deepEqual(good.assets.map((a) => a.url), [
    `https://github.com/${REPO}/releases/download/conn-server-v${V}/conn-server-${V}-linux-x64.tar.gz`,
    `https://github.com/${REPO}/releases/download/conn-server-v${V}/conn-server-${V}-linux-x64.tar.gz.sha256`,
    `https://github.com/${REPO}/releases/download/conn-server-v${V}/conn-server-${V}-macos-arm64.zip`,
    `https://github.com/${REPO}/releases/download/conn-server-v${V}/conn-server-${V}-macos-arm64.zip.sha256`,
  ]);
  const broken = (change) => { const r = publishedRelease(); change(r); return R.publishedProblems(r, want).problems; };
  NodeAssert.ok(broken((r) => { r.draft = true; }).some((p) => /not published/.test(p)));
  NodeAssert.ok(broken((r) => { r.assets.push({ name: "extra.txt", state: "uploaded", browser_download_url: `https://github.com/${REPO}/releases/download/conn-server-v${V}/extra.txt` }); }).some((p) => /expected exactly/.test(p)));
  NodeAssert.ok(broken((r) => { r.assets.pop(); }).some((p) => /expected exactly/.test(p)));
  NodeAssert.ok(broken((r) => { r.assets[0].state = "starter"; }).some((p) => /state starter/.test(p)));
  NodeAssert.ok(broken((r) => { r.assets[2].browser_download_url = "https://example.com/x.zip"; }).some((p) => /served from/.test(p)));
  NodeAssert.ok(broken((r) => { r.tag_name = "conn-server-v0.7.4"; }).some((p) => /release tag/.test(p)));
});

test("names: one place for the release file names", () => {
  NodeAssert.equal(N.linuxTarball, "conn-server-0.7.5-linux-x64.tar.gz");
  NodeAssert.equal(N.macosZip, "conn-server-0.7.5-macos-arm64.zip");
  NodeAssert.equal(N.unsignedArtifact, "conn-server-0.7.5-macos-arm64-unsigned");
  NodeAssert.throws(() => R.names("0.7"), R.ReleaseError);
  NodeAssert.throws(() => R.names("0.7.5 x"), R.ReleaseError);
  NodeAssert.equal(R.tagVersion("conn-server-v1.2.3-rc.1"), "1.2.3-rc.1");
  NodeAssert.equal(R.tagVersion("conn-server-v01.2.3"), null);
});

// ---- verify-release.sh with stand-in gh and curl ---------------------------------------------

/** The four public files of a good release, and a folder of the verified copies. */
function publicFiles(dir) {
  NodeFS.mkdirSync(dir, { recursive: true });
  const tarball = tarGz(linux());
  const appZip = zip(app({ signed: true }));
  NodeFS.writeFileSync(NodePath.join(dir, N.linuxTarball), tarball);
  NodeFS.writeFileSync(NodePath.join(dir, `${N.linuxTarball}.sha256`), `${R.sha256(tarball)}  ${N.linuxTarball}\n`);
  NodeFS.writeFileSync(NodePath.join(dir, N.macosZip), appZip);
  NodeFS.writeFileSync(NodePath.join(dir, `${N.macosZip}.sha256`), `${R.sha256(appZip)}  ${N.macosZip}\n`);
  return dir;
}

function verifyRelease({ env = {}, change, extra = [] } = {}) {
  const root = tmp();
  const verified = publicFiles(NodePath.join(root, "verified"));
  const served = NodePath.join(root, "served");
  NodeFS.cpSync(verified, served, { recursive: true });
  change?.(served);
  const tag = `conn-server-v${V}`;
  const json = publishedRelease();
  for (const a of json.assets) a.size = NodeFS.statSync(NodePath.join(served, a.name)).size;
  json.assets.push(...extra);
  const bin = NodePath.join(root, "bin");
  NodeFS.mkdirSync(bin);
  const write = (name, body) => { NodeFS.writeFileSync(NodePath.join(bin, name), `#!/bin/bash\n${body}\n`); NodeFS.chmodSync(NodePath.join(bin, name), 0o755); };
  NodeFS.writeFileSync(NodePath.join(root, "release.json"), JSON.stringify(json));
  write("gh", `
echo "gh $*" >> "$FAKE_LOG"
case "$*" in
  "api repos/${REPO}/git/ref/tags/"*) echo "commit $FAKE_TAG_COMMIT" ;;
  "api repos/${REPO}/releases/tags/${tag}") cat "$FAKE_RELEASE" ;;
  "attestation verify "*) case " $FAKE_UNATTESTED " in *" $(basename "$3") "*) exit 1 ;; esac ;;
  *) echo "unexpected gh $*" >&2; exit 98 ;;
esac`);
  write("curl", `
echo "curl $*" >> "$FAKE_LOG"
out=""; url=""
while (($#)); do case "$1" in -o) out="$2"; shift 2 ;; https://*) url="$1"; shift ;; *) shift ;; esac; done
cp "$FAKE_SERVED/$(basename "$url")" "$out"`);
  const log = NodePath.join(root, "log");
  NodeFS.writeFileSync(log, "");
  const result = NodeChildProcess.spawnSync("bash", [NodePath.join(here, "verify-release.sh"), "--tag", tag, "--commit", SHA, "--out", NodePath.join(root, "out"), "--expect-dir", verified], {
    encoding: "utf8",
    env: { PATH: `${bin}:${NodePath.dirname(process.execPath)}:/usr/bin:/bin`, HOME: root, FAKE_LOG: log, FAKE_TAG_COMMIT: SHA, FAKE_RELEASE: NodePath.join(root, "release.json"), FAKE_SERVED: served, FAKE_UNATTESTED: "", ...env },
  });
  return { ...result, log: NodeFS.readFileSync(log, "utf8") };
}

test("verify-release: the four public files equal the verified ones and are each attested", () => {
  const good = verifyRelease();
  NodeAssert.equal(good.status, 0, good.stderr);
  NodeAssert.match(good.stdout, /ok conn-server-v0\.7\.5: the four public files are attested/);
  for (const name of N.releaseAssets) {
    NodeAssert.ok(good.log.includes(`curl --fail --silent --show-error --location --proto =https --max-time 300 -o `), good.log);
    NodeAssert.ok(good.log.includes(`https://github.com/${REPO}/releases/download/conn-server-v${V}/${name}\n`), name);
    NodeAssert.match(good.log, new RegExp(`gh attestation verify \\S+/${name.replaceAll(".", "\\.")} --repo ${REPO} --signer-workflow ${REPO}/\\.github/workflows/conn-server-release\\.yml --source-ref refs/tags/conn-server-v0\\.7\\.5 --source-digest a{40} --deny-self-hosted-runners`));
  }
});

test("verify-release: a replaced, unattested, extra or moved file fails", () => {
  // A file replaced after publication (same name, other bytes).
  const replaced = verifyRelease({ change: (dir) => NodeFS.appendFileSync(NodePath.join(dir, `${N.macosZip}.sha256`), " ") });
  NodeAssert.notEqual(replaced.status, 0);
  // Its attestation no longer matches, even with no verified copy to compare.
  for (const name of N.releaseAssets) {
    const r = verifyRelease({ env: { FAKE_UNATTESTED: name } });
    NodeAssert.notEqual(r.status, 0, name);
    NodeAssert.match(r.stderr, /no valid attestation/);
  }
  const extra = verifyRelease({ extra: [{ name: "notes.txt", state: "uploaded", size: 1, browser_download_url: `https://github.com/${REPO}/releases/download/conn-server-v${V}/notes.txt` }] });
  NodeAssert.match(extra.stderr, /expected exactly/);
  NodeAssert.match(verifyRelease({ env: { FAKE_TAG_COMMIT: "b".repeat(40) } }).stderr, /points at b{40}/);
  const truncated = verifyRelease({ change: (dir) => NodeFS.writeFileSync(NodePath.join(dir, N.linuxTarball), "x") });
  NodeAssert.notEqual(truncated.status, 0);
});

// ---- the Linux Conn Server on builds-main ---------------------------------------------------

const CONN_SERVER_SHA = "c".repeat(40);
const SN = R.connServerNames(CONN_SERVER_SHA);

/** A minimal static x86-64 ELF that prints `conn-server <version>` and exits 0, or one that names
 * a program interpreter (dynamically linked). */
function elf({ version = V, dynamic = false, machine = 62 } = {}) {
  const message = Buffer.from(`conn-server ${version}\n`);
  const code = Buffer.concat([
    Buffer.from([0xb8, 1, 0, 0, 0, 0xbf, 1, 0, 0, 0, 0x48, 0x8d, 0x35, 16, 0, 0, 0, 0xba, message.length, 0, 0, 0, 0x0f, 0x05]),
    Buffer.from([0xb8, 60, 0, 0, 0, 0x31, 0xff, 0x0f, 0x05]),
    message,
  ]);
  const phnum = dynamic ? 2 : 1;
  const start = 64 + 56 * phnum;
  const total = start + code.length;
  const header = Buffer.alloc(64);
  Buffer.from([0x7f, 0x45, 0x4c, 0x46, 2, 1, 1, 0]).copy(header);
  header.writeUInt16LE(2, 16);
  header.writeUInt16LE(machine, 18);
  header.writeUInt32LE(1, 20);
  header.writeBigUInt64LE(0x400000n + BigInt(start), 24);
  header.writeBigUInt64LE(64n, 32);
  header.writeUInt16LE(64, 52);
  header.writeUInt16LE(56, 54);
  header.writeUInt16LE(phnum, 56);
  const load = Buffer.alloc(56);
  load.writeUInt32LE(1, 0);
  load.writeUInt32LE(5, 4);
  load.writeBigUInt64LE(0x400000n, 16);
  load.writeBigUInt64LE(0x400000n, 24);
  load.writeBigUInt64LE(BigInt(total), 32);
  load.writeBigUInt64LE(BigInt(total), 40);
  load.writeBigUInt64LE(0x1000n, 48);
  const interp = Buffer.alloc(56);
  interp.writeUInt32LE(3, 0);
  return Buffer.concat([header, load, ...(dynamic ? [interp] : []), code]);
}

/** The release folder's members, with a runnable static conn-server and a working SDK host. */
function connServerMembers({ exe = elf(), folder = N.linuxFolder, drop = [], extra = [] } = {}) {
  const t = folder;
  const sdk = `${t}/sdk-host/node_modules/@anthropic-ai/claude-agent-sdk`;
  return [
    { path: t, type: "dir", mode: 0o755 },
    { path: `${t}/chrome.json`, type: "file", data: '{"version":"1"}' },
    { path: `${t}/conn-server`, type: "file", mode: 0o755, data: exe },
    { path: `${t}/sdk-host`, type: "dir", mode: 0o755 },
    { path: `${t}/sdk-host/index.mjs`, type: "file", data: 'process.stdin.on("data", () => { process.stdout.write(\'{"t":"ready"}\\n\'); process.exit(0); });\n' },
    { path: `${t}/sdk-host/package.json`, type: "file", data: '{"type":"module"}' },
    { path: `${t}/sdk-host/node_modules`, type: "dir", mode: 0o755 },
    { path: `${t}/sdk-host/node_modules/@anthropic-ai`, type: "dir", mode: 0o755 },
    { path: sdk, type: "dir", mode: 0o755 },
    { path: `${sdk}/package.json`, type: "file", data: '{"name":"@anthropic-ai/claude-agent-sdk","type":"module","exports":"./index.js"}' },
    { path: `${sdk}/index.js`, type: "file", data: "export function query() {}\n" },
    ...extra,
  ].filter((m) => !drop.some((rel) => m.path === `${t}/${rel}`));
}

/** A folder with the archive and its sidecar. */
function connServerPair(options = {}, { sidecar, platform = R.CONN_SERVER_PLATFORM } = {}) {
  const dir = tmp();
  const stage = NodePath.join(dir, "stage");
  const pairNames = R.connServerNames(CONN_SERVER_SHA, platform);
  const folder = platform === "linux-aarch64" ? N.linuxArm64Folder : N.linuxFolder;
  const defaultExe = platform === "linux-aarch64" ? elf({ machine: 183 }) : elf();
  const members = connServerMembers({ folder, exe: defaultExe, ...options });
  const topFolder = options.folder ?? folder;
  for (const m of members) {
    const path = NodePath.join(stage, m.path);
    if (m.type === "dir") NodeFS.mkdirSync(path, { recursive: true });
    else { NodeFS.mkdirSync(NodePath.dirname(path), { recursive: true }); NodeFS.writeFileSync(path, m.data); NodeFS.chmodSync(path, m.mode ?? 0o644); }
  }
  const out = NodePath.join(dir, "out");
  NodeFS.mkdirSync(out);
  const archive = NodePath.join(out, pairNames.archive);
  packTar(stage, archive, topFolder);
  const digest = R.sha256(NodeFS.readFileSync(archive));
  NodeFS.writeFileSync(NodePath.join(out, pairNames.sidecar), sidecar ?? R.connServerSidecar(digest, pairNames.archive));
  return { out, archive, digest, pairNames };
}

const checkConnServer = (out, extra = []) => cli(["check-conn-server", out, "--sha", CONN_SERVER_SHA, "--version", V, ...extra]);
const VERIFY = NodePath.join(here, "conn-server-verify.sh");
const runsHere = process.platform === "linux" && process.arch === "x64";
const verify = (out, extra = []) => NodeChildProcess.spawnSync("bash", [VERIFY, out, CONN_SERVER_SHA, V, ...extra], {
  encoding: "utf8",
  env: { PATH: process.env.PATH, HOME: tmp() },
});

test("conn-server: names are commit-keyed and refuse anything but a full lowercase commit or supported platform", () => {
  NodeAssert.deepEqual(SN, { archive: `conn-server-${CONN_SERVER_SHA}-linux-x86_64.tar.gz`, sidecar: `conn-server-${CONN_SERVER_SHA}-linux-x86_64.tar.gz.sha256` });
  NodeAssert.deepEqual(R.connServerNames(CONN_SERVER_SHA, "linux-aarch64"), {
    archive: `conn-server-${CONN_SERVER_SHA}-linux-aarch64.tar.gz`,
    sidecar: `conn-server-${CONN_SERVER_SHA}-linux-aarch64.tar.gz.sha256`,
  });
  for (const bad of ["C".repeat(40), "c".repeat(39), "", undefined, `${"c".repeat(40)}/..`]) NodeAssert.throws(() => R.connServerNames(bad), R.ReleaseError);
  for (const badPlatform of ["darwin-arm64", "linux-arm64", "windows-x86_64", ""]) {
    NodeAssert.throws(() => R.connServerNames(CONN_SERVER_SHA, badPlatform), R.ReleaseError);
  }
});

test("conn-server: static ELF check accepts matching static x86-64 and aarch64 executables and refuses cross-arch or dynamic", () => {
  NodeAssert.deepEqual(R.staticElfProblems(elf()), []);
  NodeAssert.deepEqual(R.staticElfProblems(elf(), "linux-x86_64"), []);
  NodeAssert.deepEqual(R.staticElfProblems(elf({ machine: 183 }), "linux-aarch64"), []);
  NodeAssert.deepEqual(R.staticElfProblems(elf({ machine: 183 }), "linux-arm64"), []);
  NodeAssert.match(R.staticElfProblems(elf({ dynamic: true })).join(), /program interpreter/);
  NodeAssert.match(R.staticElfProblems(elf({ machine: 183, dynamic: true }), "linux-aarch64").join(), /program interpreter/);
  NodeAssert.match(R.staticElfProblems(elf({ machine: 183 })).join(), /not x86-64/);
  NodeAssert.match(R.staticElfProblems(elf(), "linux-aarch64").join(), /not aarch64/);
  NodeAssert.match(R.staticElfProblems(MACHO).join(), /not an ELF/);
  NodeAssert.match(R.staticElfProblems(MACHO, "linux-aarch64").join(), /not an ELF/);
  NodeAssert.match(R.staticElfProblems(Buffer.from("\x7fELF")).join(), /not an ELF/);
});

/** Writes `bytes` as an executable file in a fresh folder and returns its path. */
function executable(bytes, name = "conn-server") {
  const path = NodePath.join(tmp(), name);
  NodeFS.writeFileSync(path, bytes);
  NodeFS.chmodSync(path, 0o755);
  return path;
}

test("release-tarball: Linux binary checks enforce static matching-arch ELF; macos-arm64 skips it", () => {
  NodeAssert.deepEqual(R.releaseBinaryProblems("linux-x64", executable(elf())), []);
  NodeAssert.deepEqual(R.releaseBinaryProblems("linux-arm64", executable(elf({ machine: 183 }))), []);
  const dynamic = executable(elf({ dynamic: true }));
  NodeAssert.deepEqual(R.releaseBinaryProblems("linux-x64", dynamic), [`${dynamic}: dynamically linked: it names a program interpreter`]);
  const dynamicArm = executable(elf({ machine: 183, dynamic: true }));
  NodeAssert.deepEqual(R.releaseBinaryProblems("linux-arm64", dynamicArm), [`${dynamicArm}: dynamically linked: it names a program interpreter`]);
  NodeAssert.match(R.releaseBinaryProblems("linux-x64", executable(elf({ machine: 183 }))).join(), /not x86-64/);
  NodeAssert.match(R.releaseBinaryProblems("linux-arm64", executable(elf())).join(), /not aarch64/);
  NodeAssert.match(R.releaseBinaryProblems("linux-x64", executable(MACHO)).join(), /not an ELF/);
  NodeAssert.match(R.releaseBinaryProblems("linux-arm64", executable(MACHO)).join(), /not an ELF/);
  NodeAssert.match(R.releaseBinaryProblems("linux-x64", NodePath.join(tmp(), "missing")).join(), /unreadable/);
  NodeAssert.match(R.releaseBinaryProblems("linux-arm64", NodePath.join(tmp(), "missing")).join(), /unreadable/);
  // The Mac build is a Mach-O; the Linux check never reads it, nor a path that is not there.
  NodeAssert.deepEqual(R.releaseBinaryProblems("macos-arm64", executable(MACHO)), []);
  NodeAssert.deepEqual(R.releaseBinaryProblems("macos-arm64", NodePath.join(tmp(), "missing")), []);
});

// The real packager with `--binary`. Each run stops before `npm ci`: a refused binary at the ELF
// check, an accepted one at the `--version` check (its version is not the workspace's), so no
// run touches the network.
const TARBALL = NodePath.join(here, "..", "release-tarball.mjs");
const packager = (binary) => NodeChildProcess.spawnSync(process.execPath, [TARBALL, "--binary", binary, "--out", tmp()], {
  cwd: NodePath.dirname(binary),
  encoding: "utf8",
  env: { PATH: process.env.PATH, HOME: tmp() },
});

test("release-tarball.mjs: a dynamic or non-ELF --binary fails before it runs; a static one reaches --version", { skip: !runsHere && "needs Linux x86-64" }, () => {
  const dynamic = executable(elf({ dynamic: true }));
  const refused = packager(dynamic);
  NodeAssert.equal(refused.status, 1, refused.stderr);
  NodeAssert.match(refused.stderr, /not a static x86-64 Linux executable/);
  NodeAssert.ok(refused.stderr.includes(`${dynamic}: dynamically linked: it names a program interpreter`), refused.stderr);
  NodeAssert.doesNotMatch(refused.stderr, /--version printed/);

  // A script that would leave a marker if it ran: the check refuses it unrun.
  const dir = tmp();
  const marker = NodePath.join(dir, "ran");
  const script = executable(`#!/bin/sh\ntouch '${marker}'\necho conn-server 0.0.0\n`);
  const unrun = packager(script);
  NodeAssert.equal(unrun.status, 1, unrun.stderr);
  NodeAssert.match(unrun.stderr, /not an ELF executable/);
  NodeAssert.equal(NodeFS.existsSync(marker), false, "the packager ran a refused binary");

  const accepted = packager(executable(elf({ version: "0.0.1" })));
  NodeAssert.equal(accepted.status, 1, accepted.stderr);
  NodeAssert.doesNotMatch(accepted.stderr, /not a static x86-64/);
  NodeAssert.match(accepted.stderr, /--version printed "conn-server 0\.0\.1\\n", not version/);
});

test("release-tarball.mjs: rejects a dynamic build result before --version", { skip: !runsHere && "needs Linux x86-64" }, (t) => {
  const dir = tmp();
  t.after(() => NodeFS.rmSync(dir, { recursive: true, force: true }));
  const release = NodePath.join(dir, "x86_64-unknown-linux-musl", "release");
  NodeFS.mkdirSync(release, { recursive: true });
  // Stand in for Cargo so the packager resolves its own build output offline.
  NodeFS.writeFileSync(NodePath.join(dir, "fixture"), elf({ dynamic: true }), { mode: 0o755 });
  NodeFS.writeFileSync(NodePath.join(dir, "cargo"), `#!/bin/sh
set -eu
test "$1" = build-musl-release
mv "$CARGO_TARGET_DIR/fixture" "$CARGO_TARGET_DIR/x86_64-unknown-linux-musl/release/conn-server"
`, { mode: 0o755 });
  const result = NodeChildProcess.spawnSync(process.execPath, [TARBALL, "--out", dir], {
    cwd: dir,
    encoding: "utf8",
    env: { PATH: `${dir}:${process.env.PATH}`, HOME: dir, CARGO_TARGET_DIR: dir },
  });
  NodeAssert.equal(result.status, 1, result.stderr);
  NodeAssert.ok(result.stderr.includes(`${release}/conn-server: dynamically linked: it names a program interpreter`), result.stderr);
  NodeAssert.doesNotMatch(result.stderr, /--version printed/);
});

test("conn-server: check-conn-server passes the real packager layout and binds the expected digest", () => {
  const { out, digest } = connServerPair();
  const ok = checkConnServer(out, ["--sha256", digest]);
  NodeAssert.equal(ok.status, 0, ok.stderr);
  NodeAssert.match(ok.stdout, new RegExp(`ok ${SN.archive}: sha256 ${digest}`));
  const other = checkConnServer(out, ["--sha256", "e".repeat(64)]);
  NodeAssert.equal(other.status, 1);
  NodeAssert.match(other.stderr, /expected e{64}/);
});

test("conn-server: corrupted, incomplete and wrong archives fail with a recomputed sidecar", () => {
  const cases = {
    "missing chrome.json": [{ drop: ["chrome.json"] }, /chrome.json: missing/],
    "missing runtime member": [{ drop: ["sdk-host/node_modules/@anthropic-ai/claude-agent-sdk/package.json"] }, /claude-agent-sdk\/package.json: missing/],
    "missing executable": [{ drop: ["conn-server"] }, /conn-server: missing/],
    "dynamic executable": [{ exe: elf({ dynamic: true }) }, /program interpreter/],
    "bare non-ELF executable": [{ exe: Buffer.from("#!/bin/sh\necho conn-server\n") }, /not an ELF/],
    "extra node module": [{ extra: [{ path: `${N.linuxFolder}/sdk-host/node_modules/left-pad/index.js`, type: "file", data: "x" }] }, /left-pad: only/],
  };
  for (const [label, [options, pattern]] of Object.entries(cases)) {
    const { out } = connServerPair(options);
    const result = checkConnServer(out);
    NodeAssert.equal(result.status, 1, label);
    NodeAssert.match(result.stderr, pattern, label);
  }
  // A corrupted archive: its bytes changed after the sidecar was written.
  const { out, archive } = connServerPair();
  const bytes = NodeFS.readFileSync(archive);
  bytes[bytes.length - 12] ^= 0xff;
  NodeFS.writeFileSync(archive, bytes);
  const corrupt = checkConnServer(out);
  NodeAssert.equal(corrupt.status, 1);
  NodeAssert.match(corrupt.stderr, /not exactly/);
  // Truncated and unreadable, even with a matching sidecar.
  NodeFS.writeFileSync(archive, bytes.subarray(0, 100));
  NodeFS.writeFileSync(NodePath.join(out, SN.sidecar), R.connServerSidecar(R.sha256(bytes.subarray(0, 100)), SN.archive));
  NodeAssert.match(checkConnServer(out).stderr, /unreadable archive/);
});

test("conn-server: only the strict sidecar and exactly the pair are accepted", () => {
  const good = connServerPair();
  const sidecars = {
    "packager name": (d) => `${d}  ${N.linuxTarball}\n`,
    "one space": (d) => `${d} ${SN.archive}\n`,
    "binary marker": (d) => `${d} *${SN.archive}\n`,
    uppercase: (d) => `${d.toUpperCase()}  ${SN.archive}\n`,
    "no LF": (d) => `${d}  ${SN.archive}`,
    "CRLF": (d) => `${d}  ${SN.archive}\r\n`,
    "two LF": (d) => `${d}  ${SN.archive}\n\n`,
  };
  for (const [label, line] of Object.entries(sidecars)) {
    NodeFS.writeFileSync(NodePath.join(good.out, SN.sidecar), line(good.digest));
    const result = checkConnServer(good.out);
    NodeAssert.equal(result.status, 1, label);
  }
  NodeFS.writeFileSync(NodePath.join(good.out, SN.sidecar), R.connServerSidecar(good.digest, SN.archive));
  NodeAssert.equal(checkConnServer(good.out).status, 0);
  // The same bytes under another name never stand in for, or beside, the staged one.
  const other = SN.archive.replace("conn-server-", "orbit-other-");
  NodeFS.copyFileSync(good.archive, NodePath.join(good.out, other));
  NodeAssert.match(checkConnServer(good.out).stderr, /exactly/);
  NodeFS.rmSync(NodePath.join(good.out, other));
  NodeFS.writeFileSync(NodePath.join(good.out, "extra.txt"), "x");
  NodeAssert.match(checkConnServer(good.out).stderr, /exactly/);
  NodeFS.rmSync(NodePath.join(good.out, "extra.txt"));
  NodeFS.rmSync(NodePath.join(good.out, SN.sidecar));
  NodeAssert.match(checkConnServer(good.out).stderr, /exactly/);
  const wrongCommit = cli(["check-conn-server", good.out, "--sha", "d".repeat(40), "--version", V]);
  NodeAssert.equal(wrongCommit.status, 1);
  const wrongVersion = connServerPair();
  NodeAssert.match(cli(["check-conn-server", wrongVersion.out, "--sha", CONN_SERVER_SHA, "--version", "9.9.9"]).stderr, /outside conn-server-9.9.9-linux-x64/);
});

test("conn-server-verify.sh: runs the extracted executable and SDK host after the read-only checks", { skip: !runsHere && "needs Linux x86-64" }, () => {
  const { out, digest } = connServerPair();
  const ok = verify(out, [digest]);
  NodeAssert.equal(ok.status, 0, `${ok.stdout}${ok.stderr}`);
  NodeAssert.match(ok.stdout, new RegExp(`ok ${SN.archive}: conn-server ${V.replaceAll(".", "\\.")}, ${digest}`));
  // An executable reporting another version fails after extraction.
  const stale = connServerPair({ exe: elf({ version: "0.0.1" }) });
  const result = verify(stale.out);
  NodeAssert.equal(result.status, 1);
  NodeAssert.match(result.stderr, /not version/);
  // A broken SDK host fails.
  const host = connServerPair({ extra: [] });
  const work = tmp();
  NodeChildProcess.spawnSync("tar", ["-xzf", host.archive, "-C", work]);
  NodeFS.writeFileSync(NodePath.join(work, N.linuxFolder, "sdk-host/index.mjs"), "process.exit(0);\n");
  packTar(work, host.archive);
  NodeFS.writeFileSync(NodePath.join(host.out, SN.sidecar), R.connServerSidecar(R.sha256(NodeFS.readFileSync(host.archive)), SN.archive));
  NodeAssert.match(verify(host.out).stderr, /did not start/);
  // The read-only checks still refuse first: a corrupted archive never runs.
  const bytes = NodeFS.readFileSync(host.archive);
  bytes[40] ^= 0xff;
  NodeFS.writeFileSync(host.archive, bytes);
  NodeAssert.equal(verify(host.out).status, 1);
});

test("conn-server: check-conn-server passes linux-aarch64 layout and rejects cross-arch x86-64 binaries", () => {
  const arm = connServerPair({}, { platform: "linux-aarch64" });
  const ok = checkConnServer(arm.out, ["--platform", "linux-aarch64", "--sha256", arm.digest]);
  NodeAssert.equal(ok.status, 0, ok.stderr);
  NodeAssert.match(ok.stdout, new RegExp(`ok ${arm.pairNames.archive}: sha256 ${arm.digest}`));

  // check-archive accepts linux-arm64 without --commit.
  const archiveCheck = cli(["check-archive", arm.archive, "--kind", "linux-arm64", "--version", V]);
  NodeAssert.equal(archiveCheck.status, 0, archiveCheck.stderr);

  // An x86-64 executable packaged under linux-aarch64 is rejected.
  const wrongBinary = connServerPair({ exe: elf() }, { platform: "linux-aarch64" });
  const badBinary = checkConnServer(wrongBinary.out, ["--platform", "linux-aarch64"]);
  NodeAssert.equal(badBinary.status, 1);
  NodeAssert.match(badBinary.stderr, /not aarch64/);

  // A linux-x64 folder inside a linux-aarch64 archive is rejected.
  const wrongFolder = connServerPair({ folder: N.linuxFolder, exe: elf({ machine: 183 }) }, { platform: "linux-aarch64" });
  const badFolder = checkConnServer(wrongFolder.out, ["--platform", "linux-aarch64"]);
  NodeAssert.equal(badFolder.status, 1);
  NodeAssert.match(badFolder.stderr, new RegExp(`outside ${N.linuxArm64Folder}`));

  // An aarch64 pair cannot pass under linux-x86_64.
  const wrongPlatform = checkConnServer(arm.out);
  NodeAssert.equal(wrongPlatform.status, 1);
  NodeAssert.match(wrongPlatform.stderr, /must hold exactly/);
});

test("conn-server-verify.sh: refuses to run downloads while a GitHub token is set or on unsupported platform", () => {
  const { out } = connServerPair();
  const result = NodeChildProcess.spawnSync("bash", [VERIFY, out, CONN_SERVER_SHA, V], { encoding: "utf8", env: { PATH: process.env.PATH, HOME: tmp(), GITHUB_TOKEN: "x" } });
  NodeAssert.equal(result.status, 1);
  NodeAssert.match(result.stderr, /token set/);
  NodeAssert.equal(NodeChildProcess.spawnSync("bash", [VERIFY, out], { encoding: "utf8" }).status, 2);
  const badPlatform = NodeChildProcess.spawnSync("bash", [VERIFY, "--platform", "darwin-arm64", out, CONN_SERVER_SHA, V], { encoding: "utf8" });
  NodeAssert.equal(badPlatform.status, 2);
  NodeAssert.match(badPlatform.stderr, /unsupported platform/);
});
