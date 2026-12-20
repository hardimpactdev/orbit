// Refusals of sign-macos.sh and verify-signed.sh, run on Linux: node --test tools/release/sign-macos.test.mjs
// The signer runs from a temporary install that differs from the real one only in its four
// trusted-place lines (SYSTEM_PATH, TRUSTED_UID, TRUST_STOP, LIBRARY). It seals its environment,
// so the stand-ins read their answers from files under the test's root, not from variables:
// `uname` says Darwin; `gh` (the install's bin/gh) answers GET requests from fixtures/ and
// refuses and logs every write method; `pgrep`, `launchctl`, `plutil` and `dsmemberutil` answer
// from files; `ditto`, `codesign` and `security` record that they ran and fail. So each case
// proves the signer stops before it extracts or signs anything. Nothing here signs. The
// preflight record is signed for real with a throwaway ssh-keygen key.
// verify-signed.sh runs against stand-ins too: `ditto` extracts with python3, and `codesign`
// prints FAKE_* answers, so its requirement and entitlement refusals are proven on Linux.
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
const V = "0.7.5";
const TAG = `conn-server-v${V}`;
const SHA = "a".repeat(40);
const OTHER = "b".repeat(40);
const REPO = "hardimpactdev/orbit";
const N = R.names(V);
const WORKFLOW = ".github/workflows/conn-server-release.yml";

function zipOf(members) {
  // Same stored, Unix-made zip as release.test.mjs, kept small here, with CRCs for a real extractor.
  const locals = [];
  const centrals = [];
  let offset = 0;
  for (const m of members) {
    const name = Buffer.from(m.type === "dir" ? `${m.path}/` : m.path);
    const data = m.type === "dir" ? Buffer.alloc(0) : Buffer.from(m.data ?? m.link ?? "");
    const kind = { file: 0o100000, dir: 0o040000, symlink: 0o120000 }[m.type];
    const crc = NodeZlib.crc32(data);
    const local = Buffer.alloc(30);
    local.writeUInt32LE(0x04034b50, 0);
    local.writeUInt32LE(crc, 14);
    local.writeUInt32LE(data.length, 18);
    local.writeUInt32LE(data.length, 22);
    local.writeUInt16LE(name.length, 26);
    const central = Buffer.alloc(46);
    central.writeUInt32LE(0x02014b50, 0);
    central.writeUInt16LE(0x031e, 4);
    central.writeUInt32LE(crc, 16);
    central.writeUInt32LE(data.length, 20);
    central.writeUInt32LE(data.length, 24);
    central.writeUInt16LE(name.length, 28);
    central.writeUInt32LE(((kind | (m.mode ?? (m.type === "dir" ? 0o755 : 0o644))) << 16) >>> 0, 38);
    central.writeUInt32LE(offset, 42);
    locals.push(local, name, data);
    centrals.push(central, name);
    offset += 30 + name.length + data.length;
  }
  const dir = Buffer.concat(centrals);
  const end = Buffer.alloc(22);
  end.writeUInt32LE(0x06054b50, 0);
  end.writeUInt16LE(members.length, 8);
  end.writeUInt16LE(members.length, 10);
  end.writeUInt32LE(dir.length, 12);
  end.writeUInt32LE(offset, 16);
  return Buffer.concat([...locals, dir, end]);
}

const MACHO = Buffer.concat([Buffer.from([0xcf, 0xfa, 0xed, 0xfe, 0x0c, 0x00, 0x00, 0x01]), Buffer.alloc(56)]);
const PLIST = (commit = SHA) => `<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0">
<dict>
  <key>CFBundleExecutable</key><string>conn-server</string>
  <key>CFBundleIdentifier</key><string>com.nckrtl.conn-server</string>
  <key>CFBundleName</key><string>Conn Server</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>${V}</string>
  <key>CFBundleVersion</key><string>0.7.5</string>
  <key>ConnServerCommit</key><string>${commit}</string>
  <key>LSUIElement</key><true/>
</dict>
</plist>
`;

const HELPER_PLIST = `<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0">
<dict>
  <key>CFBundleDisplayName</key><string>Factory Portal</string>
  <key>CFBundleExecutable</key><string>${R.HELPER_EXECUTABLE_NAME}</string>
  <key>CFBundleIdentifier</key><string>${R.HELPER_BUNDLE_ID}</string>
  <key>CFBundleName</key><string>Factory Portal</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>${V}</string>
  <key>CFBundleVersion</key><string>0.7.5</string>
  <key>LSUIElement</key><true/>
</dict>
</plist>
`;

function app({ extra = [], commit, exe = MACHO, helperExe = MACHO } = {}) {
  const a = R.BUNDLE_NAME;
  const h = R.HELPER_BUNDLE;
  return [
    { path: a, type: "dir" },
    { path: `${a}/Contents`, type: "dir" },
    { path: `${a}/Contents/Info.plist`, type: "file", data: PLIST(commit) },
    { path: `${a}/Contents/MacOS`, type: "dir" },
    { path: `${a}/Contents/MacOS/conn-server`, type: "file", mode: 0o755, data: exe },
    { path: `${a}/Contents/Resources`, type: "dir" },
    { path: `${a}/Contents/Resources/AppIcon.icns`, type: "file", data: "icns" },
    { path: `${a}/Contents/Resources/sdk-host`, type: "dir" },
    { path: `${a}/Contents/Resources/sdk-host/index.mjs`, type: "file", data: "//" },
    { path: `${a}/Contents/Resources/sdk-host/package.json`, type: "file", data: "{}" },
    { path: `${a}/Contents/Helpers`, type: "dir" },
    { path: h, type: "dir" },
    { path: `${h}/Contents`, type: "dir" },
    { path: `${h}/Contents/Info.plist`, type: "file", data: HELPER_PLIST },
    { path: `${h}/Contents/MacOS`, type: "dir" },
    { path: `${h}/Contents/MacOS/${R.HELPER_EXECUTABLE_NAME}`, type: "file", mode: 0o755, data: helperExe },
    { path: `${h}/Contents/Resources`, type: "dir" },
    { path: `${h}/Contents/Resources/${R.HELPER_BUNDLE_ID}.plist`, type: "file", data: "<plist/>" },
    ...extra,
  ];
}

/** An artifact folder: the unsigned zip and its manifest, optionally tampered. */
function artifact(dir, { members = app(), manifestTag = TAG, manifestCommit = SHA, swapZip, runId = 9001, runAttempt = 1 } = {}) {
  NodeFS.mkdirSync(dir, { recursive: true });
  const bytes = zipOf(members);
  const manifest = R.unsignedManifest({ zipName: N.unsignedZip, zipBytes: bytes, version: V, tag: manifestTag, commit: manifestCommit, repository: REPO, runId, runAttempt });
  NodeFS.writeFileSync(NodePath.join(dir, N.unsignedZip), swapZip ? zipOf(swapZip) : bytes);
  NodeFS.writeFileSync(NodePath.join(dir, N.unsignedManifest), JSON.stringify(manifest));
  return dir;
}

const fixture = (name) => NodeFS.readFileSync(NodePath.join(here, "fixtures", name), "utf8");
const TOKEN = `github_pat_${"A1b2".repeat(20)}`;
const RUN = "9001";
const PREFLIGHT_NS = "conn-server-release-preflight";

/** One throwaway admin key for the preflight signatures of this test file. */
const adminKey = (() => {
  const dir = NodeFS.mkdtempSync(NodePath.join(NodeOS.tmpdir(), "conn-preflight-key-"));
  const key = NodePath.join(dir, "admin");
  NodeChildProcess.execFileSync("ssh-keygen", ["-q", "-t", "ed25519", "-N", "", "-C", "admin", "-f", key]);
  return { key, pub: NodeFS.readFileSync(`${key}.pub`, "utf8").trim() };
})();

/** A preflight record from the admin view of the fixtures, signed with the admin key. */
function signedPreflight(dir, change = (record) => record) {
  const rulesets = [JSON.parse(fixture("ruleset-101.admin.json")), JSON.parse(fixture("ruleset-102.admin.json"))];
  const now = new Date();
  const { record, problems } = R.preflightRecord({
    repository: REPO, rulesets, environment: JSON.parse(fixture("environment.json")), policies: JSON.parse(fixture("policies.json")),
    approvers: ["release-maintainer"], reviewMode: "single-maintainer", checkedBy: "release-maintainer", now,
    token: { sha256: R.sha256(Buffer.from(TOKEN)), permissions: { ...R.SIGNER_TOKEN_PERMISSIONS }, repositories: [REPO], expires_at: new Date(now.getTime() + 3 * 86400000).toISOString() },
  });
  NodeAssert.deepEqual(problems, []);
  const file = NodePath.join(dir, "preflight.json");
  NodeFS.writeFileSync(file, JSON.stringify(change(record)));
  NodeChildProcess.execFileSync("ssh-keygen", ["-Y", "sign", "-f", adminKey.key, "-n", PREFLIGHT_NS, file], { stdio: "ignore" });
  return file;
}

const write = (file, body, mode = 0o755) => { NodeFS.writeFileSync(file, body); NodeFS.chmodSync(file, mode); };

/**
 * A temporary install of the signer, root of trust `root`, with stand-ins. Returns the paths.
 * `fake` holds the stand-ins' answers as files; tests change them before running.
 */
function install(root, { trustedUid = process.getuid() } = {}) {
  const dir = NodePath.join(root, "install");
  const stubs = NodePath.join(root, "stubs");
  const fake = NodePath.join(root, "fake");
  const log = NodePath.join(root, "log");
  for (const d of [dir, NodePath.join(dir, "bin"), stubs, fake, NodePath.join(root, "Library")]) { NodeFS.mkdirSync(d); NodeFS.chmodSync(d, 0o755); }
  NodeFS.chmodSync(root, 0o755);
  write(log, "", 0o644);
  for (const file of ["verify-signed.sh", "release.mjs", "release-lib.mjs"]) write(NodePath.join(dir, file), NodeFS.readFileSync(NodePath.join(here, file)), file.endsWith(".sh") ? 0o755 : 0o644);
  let script = NodeFS.readFileSync(NodePath.join(here, "sign-macos.sh"), "utf8");
  for (const [line, value] of [["SYSTEM_PATH=\"/usr/bin:/bin:/usr/sbin:/sbin\"", `SYSTEM_PATH="${stubs}:/usr/bin:/bin"`], ["TRUSTED_UID=0", `TRUSTED_UID=${trustedUid}`], ["TRUST_STOP=\"/\"", `TRUST_STOP="${root}"`], ["LIBRARY=\"/Library\"", `LIBRARY="${root}/Library"`]]) {
    NodeAssert.equal(script.split("\n").filter((l) => l === line).length, 1, line);
    script = script.replace(`\n${line}\n`, `\n${value}\n`);
  }
  write(NodePath.join(dir, "sign-macos.sh"), script);
  write(NodePath.join(dir, "preflight_allowed_signers"), `admin namespaces="${PREFLIGHT_NS}" ${adminKey.pub}\n`, 0o644);
  write(NodePath.join(dir, "bin", "node"), `#!/bin/bash\nexec ${process.execPath} "$@"\n`);
  write(NodePath.join(dir, "bin", "gh"), `#!/bin/bash
F=${fake}
{ printf 'gh'; printf ' %s' "$@"; echo; } >> ${log}
for v in GH_HOST NODE_OPTIONS DYLD_INSERT_LIBRARIES; do [ -n "\${!v:-}" ] && echo "leaked $v" >> ${log}; done
# The signer sends GET requests only: any write method is logged and refused.
for a in "$@"; do case "$a" in -X|--method|-f|-F|--field|--raw-field|--input|upload|create|edit|delete|graphql) echo "WRITE gh $*" >> ${log}; exit 99 ;; esac; done
R=repos/${REPO}
case "$*" in
  "auth token"*) exit "$(cat $F/gh-login)" ;;
  "api -i $R") cat $F/headers ;;
  "api --paginate $R/rulesets?"*) cat $F/ruleset-ids ;;
  "api $R/rulesets/"*) id="\${2#$R/rulesets/}"; tr -d '\\n' < "$F/ruleset-\${id%%\\?*}.json"; echo ;;
  "api $R/environments/conn-server-release/deployment-branch-policies") cat $F/policies.json ;;
  "api $R/environments/conn-server-release") cat $F/environment.json ;;
  "api $R/git/ref/tags/"*) echo "commit $(cat $F/tag-commit)" ;;
  "api $R/compare/"*) cat $F/compare ;;
  "api $R/actions/runs/${RUN}") cat $F/run.json ;;
  "api --paginate $R/actions/runs/${RUN}/jobs?filter=all"*) cat $F/jobs.jsonl ;;
  "api --paginate $R/actions/runs/${RUN}/approvals"*) cat $F/approvals.jsonl ;;
  "run download ${RUN} "*) dir=""; while (($#)); do [ "$1" = --dir ] && dir="$2"; shift; done; cp $F/artifact/* "$dir/" ;;
  "attestation verify"*) code="$(cat $F/attest)"; [ "$code" = 0 ] && cat $F/attestation.json; exit "$code" ;;
  *) echo "unexpected gh $*" >&2; exit 98 ;;
esac
`);
  write(NodePath.join(stubs, "uname"), "#!/bin/bash\necho Darwin\n");
  for (const tool of ["ditto", "codesign", "security", "shasum"]) write(NodePath.join(stubs, tool), `#!/bin/bash\necho "${tool} $*" >> ${log}; echo "${tool} must not run in this case" >&2; exit 97\n`);
  write(NodePath.join(stubs, "pgrep"), `#!/bin/bash\necho "pgrep $*" >> ${log}; u="$(cat ${fake}/runner-uid)"; [ -n "$u" ] && [ "$2" = "$u" ] && exit 0; exit 1\n`);
  write(NodePath.join(stubs, "launchctl"), `#!/bin/bash\ncat ${fake}/launchctl\n`);
  // The signing user's name comes from the stand-in answers, never the machine's (GitHub's runner is
  // itself named `runner`); its uid stays real for pgrep and ownership.
  write(NodePath.join(stubs, "id"), `#!/bin/bash\nif [ "$*" = "-un" ]; then cat ${fake}/me; else exec /usr/bin/id "$@"; fi\n`);
  write(NodePath.join(stubs, "plutil"), '#!/bin/bash\ncat "${@: -1}"\n');
  write(NodePath.join(stubs, "dsmemberutil"), `#!/bin/bash\nif grep -qx "$3" ${fake}/admins; then echo "user is a member of the group"; else echo "user is not a member of the group"; fi\n`);
  write(NodePath.join(stubs, "ssh-add"), `#!/bin/bash\ncat ${fake}/agent-keys\n`);
  const files = {
    "gh-login": "1", "ruleset-ids": "101\n102\n", "ruleset-101.json": fixture("ruleset-101.public.json"), "ruleset-102.json": fixture("ruleset-102.public.json"),
    "environment.json": fixture("environment.json"), "policies.json": fixture("policies.json"), "run.json": fixture("run.json"),
    "jobs.jsonl": fixture("jobs.jsonl"), "approvals.jsonl": fixture("approvals.jsonl"), "attestation.json": fixture("attestation.json"),
    headers: "HTTP/2.0 200 OK\r\nContent-Type: application/json; charset=utf-8\r\nX-Accepted-GitHub-Permissions: metadata=read\r\n\r\n{}\n",
    "tag-commit": SHA, compare: "behind", attest: "0", "runner-uid": "", launchctl: "", admins: "", "agent-keys": "", me: "conn-signer\n",
  };
  for (const [name, body] of Object.entries(files)) write(NodePath.join(fake, name), body, 0o644);
  return { dir, fake, log };
}

/**
 * Runs the installed signer. `fake` overrides stand-in answers (file name -> body or a function
 * of the current body); `setup(paths)` changes anything else first.
 */
function sign(args, { fake = {}, env = {}, artifact: tamper, setup, preflight } = {}) {
  const root = NodeFS.mkdtempSync(NodePath.join(NodeOS.tmpdir(), "conn-sign-test-"));
  const paths = install(root);
  const home = NodePath.join(root, "home");
  NodeFS.mkdirSync(home);
  artifact(NodePath.join(paths.fake, "artifact"), tamper);
  const record = signedPreflight(root, preflight);
  for (const [name, body] of Object.entries(fake)) {
    const file = NodePath.join(paths.fake, name);
    write(file, typeof body === "function" ? body(NodeFS.readFileSync(file, "utf8")) : body, 0o644);
  }
  setup?.({ ...paths, root, home, record });
  const full = {
    PATH: `${NodePath.dirname(process.execPath)}:/usr/bin:/bin`,
    HOME: home,
    TMPDIR: NodeOS.tmpdir(),
    GH_TOKEN: TOKEN,
    // Must not reach the signer's tools: it seals its environment.
    NODE_OPTIONS: `--require ${NodePath.join(root, "evil.cjs")}`,
    GH_HOST: "evil.example",
    ...env,
  };
  for (const [key, value] of Object.entries(full)) if (value === undefined) delete full[key];
  const out = NodePath.join(root, "out");
  const result = NodeChildProcess.spawnSync("bash", [NodePath.join(paths.dir, "sign-macos.sh"), ...args(out, root, record)], { encoding: "utf8", env: full });
  return { ...result, log: NodeFS.readFileSync(paths.log, "utf8") };
}

const release = (extra = []) => (out, root, record) => ["--tag", TAG, "--commit", SHA, "--run-id", RUN, "--preflight", record, "--out", out, ...extra];
const json = (change) => (body) => { const value = JSON.parse(body); change(value); return JSON.stringify(value); };
const jsonLines = (change) => (body) => { const values = body.trim().split("\n").map((l) => JSON.parse(l)); change(values); return values.map((v) => JSON.stringify(v)).join("\n") + "\n"; };

function refused(result, message) {
  NodeAssert.notEqual(result.status, 0, result.stdout);
  NodeAssert.match(result.stderr, message);
  NodeAssert.doesNotMatch(result.log, /^(ditto|codesign|security)/m, "the signer went past its checks");
  NodeAssert.doesNotMatch(result.log, /^WRITE /m, "the signer sent a write");
  NodeAssert.doesNotMatch(result.log, /^leaked /m, "the environment was not sealed");
}

test("signer: refuses branch-like tags, short commits, bad run ids and a missing preflight", () => {
  refused(sign((out, _r, p) => ["--tag", "main", "--commit", SHA, "--run-id", RUN, "--preflight", p, "--out", out]), /--tag must be conn-server-v/);
  refused(sign((out, _r, p) => ["--tag", "refs/heads/conn-server-v0.7.5", "--commit", SHA, "--run-id", RUN, "--preflight", p, "--out", out]), /--tag must be/);
  refused(sign((out, _r, p) => ["--tag", TAG, "--commit", "abc123", "--run-id", RUN, "--preflight", p, "--out", out]), /full 40-character commit/);
  refused(sign((out, _r, p) => ["--tag", TAG, "--commit", SHA, "--run-id", "7;x", "--preflight", p, "--out", out]), /--run-id/);
  refused(sign((out) => ["--tag", TAG, "--commit", SHA, "--run-id", RUN, "--out", out]), /--preflight is required/);
  refused(sign((out) => ["--rehearse", "--upload", "--commit", SHA, "--out", out]), /never uploads/);
  refused(sign(release(["--upload"])), /never uploads/);
  refused(sign((out, root, p) => ["--tag", TAG, "--commit", SHA, "--run-id", RUN, "--preflight", p, "--out", root]), /already exists/);
});

test("signer: runs only from a root-owned install of exactly its files", () => {
  refused(sign(release(), { setup: ({ dir }) => NodeFS.chmodSync(NodePath.join(dir, "release-lib.mjs"), 0o664) }), /release-lib\.mjs is missing, a link, not owned .* or writable by others/);
  refused(sign(release(), { setup: ({ dir }) => NodeFS.chmodSync(dir, 0o775) }), /install is not owned by uid .* or is writable by others/);
  refused(sign(release(), { setup: ({ root }) => NodeFS.chmodSync(root, 0o777) }), /is not owned by uid .* or is writable by others/);
  refused(sign(release(), { setup: ({ dir }) => write(NodePath.join(dir, "bin", "codesign"), "#!/bin/bash\n") }), /must hold only gh and node/);
  refused(sign(release(), { setup: ({ dir }) => { NodeFS.rmSync(NodePath.join(dir, "bin", "gh")); NodeFS.symlinkSync("/usr/bin/true", NodePath.join(dir, "bin", "gh")); } }), /bin\/gh is missing, a link/);
  refused(sign(release(), { setup: ({ dir }) => write(NodePath.join(dir, "sign-macos.sh"), NodeFS.readFileSync(NodePath.join(dir, "sign-macos.sh"), "utf8").replace(/^TRUSTED_UID=\d+$/m, `TRUSTED_UID=${process.getuid() + 1}`)) }), /not owned by uid/);
});

test("signer: the real script's trusted places are the system's", () => {
  const text = NodeFS.readFileSync(NodePath.join(here, "sign-macos.sh"), "utf8");
  for (const line of ['SYSTEM_PATH="/usr/bin:/bin:/usr/sbin:/sbin"', "TRUSTED_UID=0", 'TRUST_STOP="/"', 'LIBRARY="/Library"']) NodeAssert.ok(text.split("\n").includes(line), line);
  NodeAssert.doesNotMatch(text, /CONN_SIGN_IDENTITY/, "the identity comes from the environment");
});

test("signer: fails closed while an Actions runner shares its user, root or an admin", () => {
  const uid = String(process.getuid());
  refused(sign(release(), { fake: { "runner-uid": uid } }), /runner runs as .* or as root/);
  refused(sign(release(), { fake: { "runner-uid": "0" } }), /runner runs as .* or as root/);
  // An early match must still refuse when launchctl writes more than a pipe buffer after it.
  const services = "-\t0\tactions.runner.nckrtl-conn.mini-conn\n" + "-\t0\tcom.example.agent\n".repeat(65536);
  refused(sign(release(), { fake: { launchctl: services } }), /runner service is loaded/);
  refused(sign(release(), { setup: ({ fake }) => NodeFS.unlinkSync(NodePath.join(fake, "launchctl")) }), /cannot list launch services/);
  refused(sign(release(), { setup: ({ home }) => { NodeFS.mkdirSync(NodePath.join(home, "Library/LaunchAgents"), { recursive: true }); write(NodePath.join(home, "Library/LaunchAgents/actions.runner.nckrtl-conn.mini-conn.plist"), "", 0o644); } }), /runner service is installed/);
  refused(sign(release(), { setup: ({ home }) => { NodeFS.mkdirSync(NodePath.join(home, "actions-runner")); write(NodePath.join(home, "actions-runner/.runner"), "{}", 0o644); } }), /runner is configured/);
  // As GitHub's runner user and as a typical signing user; the daemon's user is a third, distinct name.
  for (const me of ["runner", "signer"]) {
    const daemon = (user, admins = "") => ({ fake: { me: `${me}\n`, admins }, setup: ({ root }) => { NodeFS.mkdirSync(NodePath.join(root, "Library/LaunchDaemons")); write(NodePath.join(root, "Library/LaunchDaemons/actions.runner.x.plist"), user, 0o644); } });
    refused(sign(release(), daemon("")), /runs as root; it must run as its own user/);
    refused(sign(release(), daemon("root")), /runs as root; it must run as its own user/);
    refused(sign(release(), daemon(me)), new RegExp(`runs as ${me}; it must run as its own user`));
    refused(sign(release(), daemon("ci-runner", "ci-runner\n")), /runs as ci-runner, an administrator; use a standard user/);
    // A standard user of its own passes this check (and the run goes on to the next ones).
    NodeAssert.match(sign(release(), daemon("ci-runner")).log, /^ditto -x -k/m, me);
  }
});

test("signer: fails closed with a stored login, no token, or a classic token; writes nothing", () => {
  refused(sign(release(), { fake: { "gh-login": "0" } }), /stored login/);
  refused(sign(release(), { env: { GH_TOKEN: undefined } }), /set GH_TOKEN/);
  refused(sign(release(), { env: { GH_TOKEN: `ghp_${"a".repeat(36)}` } }), /not a fine-grained personal access token/);
  refused(sign(release(), { fake: { headers: "HTTP/2.0 200 OK\r\nX-OAuth-Scopes: repo, workflow\r\n\r\n{}" } }), /OAuth scopes/);
  refused(sign(release(), { env: { GH_TOKEN: `github_pat_${"Z".repeat(40)}` } }), /not the token the preflight reviewed/);
});

test("signer: the preflight must be signed by a trusted key that this account does not hold", () => {
  refused(sign(release(), { setup: ({ record }) => NodeFS.rmSync(`${record}.sig`) }), /needs the record and its signature/);
  refused(sign(release(), { setup: ({ record }) => NodeFS.appendFileSync(record, " ") }), /signature does not verify/);
  refused(sign(release(), { setup: ({ dir }) => write(NodePath.join(dir, "preflight_allowed_signers"), NodeFS.readFileSync(NodePath.join(here, "preflight_allowed_signers")), 0o644) }), /not signed by a key in/);
  refused(sign(release(), { setup: ({ home }) => { NodeFS.mkdirSync(NodePath.join(home, ".ssh")); write(NodePath.join(home, ".ssh", "id_ed25519.pub"), `${adminKey.pub}\n`, 0o644); } }), /holds the preflight key/);
  refused(sign(release(), { env: { SSH_AUTH_SOCK: "/tmp/agent.sock" }, fake: { "agent-keys": `${adminKey.pub}\n` } }), /SSH agent holds the preflight key/);
  refused(sign(release(), { preflight: (r) => ({ ...r, repository: "someone/fork" }) }), /preflight is for someone\/fork/);
});

test("signer: refuses when the controls differ from the preflight or are wrong", () => {
  refused(sign(release(), { fake: { "ruleset-101.json": json((r) => { r.updated_at = "2026-12-12T23:00:00.000Z"; }) } }), /ruleset 101 changed since the preflight/);
  refused(sign(release(), { fake: { "ruleset-ids": "102\n" } }), /update and deletion rules/);
  refused(sign(release(), { fake: { "environment.json": json((e) => { e.can_admins_bypass = true; }) } }), /lets administrators bypass/);
  refused(sign(release(), { fake: { "environment.json": json((e) => { delete e.can_admins_bypass; }) } }), /does not show can_admins_bypass/);
  refused(sign(release(), { fake: { "policies.json": JSON.stringify({ branch_policies: [{ name: "*", type: "branch" }] }) } }), /expected only tag/);
  refused(sign(release(), { preflight: (r) => { r.rulesets[0].bypass_actors = [{ actor_type: "RepositoryRole", actor_id: 5, bypass_mode: "always" }]; return r; } }), /administrators included/);
});

test("signer: refuses a moved tag, a commit off main, and runs that are not the release run", () => {
  refused(sign(release(), { fake: { "tag-commit": OTHER } }), /points at .*not a{40}/);
  for (const status of ["ahead", "diverged"]) refused(sign(release(), { fake: { compare: status } }), /not on main/);
  for (const [key, value] of [["event", "pull_request"], ["event", "workflow_dispatch"], ["head_branch", "feature/x"], ["path", ".github/workflows/ci.yml"]]) {
    refused(sign(release(), { fake: { "run.json": json((r) => { r[key] = value; }) } }), /not the release push run/);
  }
  refused(sign(release(), { fake: { "run.json": json((r) => { r.repository.full_name = "someone/fork"; }) } }), /not the release push run/);
});

test("signer: needs the draft job approved in the current attempt, not the draft itself", () => {
  refused(sign(release(), { fake: { "approvals.jsonl": "" } }), /no approved review/);
  refused(sign(release(), { fake: { "jobs.jsonl": jsonLines((jobs) => { Object.assign(jobs.find((j) => j.name === R.JOBS.draft), { status: "waiting", conclusion: null }); }) } }), /draft job did not succeed/);
  refused(sign(release(), { fake: { "run.json": json((r) => { r.run_attempt = 2; r.run_started_at = "2026-12-12T12:00:00Z"; }) } }), /attempt 2/);
  refused(sign(release(), { fake: { "jobs.jsonl": jsonLines((jobs) => { Object.assign(jobs.find((j) => j.name === R.JOBS.intake), { status: "completed", conclusion: "success" }); }) } }), /already finished/);
});

test("signer: refuses an artifact without provenance from this run and attempt", () => {
  const result = sign(release(), { fake: { attest: "1" } });
  refused(result, /no valid provenance/);
  NodeAssert.match(result.log, /--source-ref refs\/tags\/conn-server-v0\.7\.5 --source-digest a{40} --deny-self-hosted-runners --format json/);
  NodeAssert.match(result.log, new RegExp(`--signer-workflow ${REPO}/${WORKFLOW.replaceAll(".", "\\.")}`));
  refused(sign(release(), { fake: { "attestation.json": (body) => body.replaceAll("/runs/9001/attempts/1", "/runs/8999/attempts/1") } }), /no attestation from run 9001/);
  refused(sign(release(), { artifact: { runId: 8999 } }), /manifest is from run 8999/);
});

test("signer: refuses a wrong SHA, a manifest for another commit and unsafe archives", () => {
  refused(sign(release(), { artifact: { swapZip: app({ extra: [{ path: `${R.BUNDLE_NAME}/Contents/Resources/x`, type: "file", data: "x" }] }) } }), /sha256 is not the manifest's/);
  refused(sign(release(), { artifact: { manifestCommit: OTHER } }), /manifest commit/);
  refused(sign(release(), { artifact: { manifestTag: "conn-server-v0.7.4" } }), /manifest tag/);
  refused(sign(release(), { artifact: { members: app({ extra: [{ path: `${R.BUNDLE_NAME}/Contents/Resources/sdk-host/evil`, type: "symlink", link: "/etc" }] }) } }), /symlink members/);
  refused(sign(release(), { artifact: { members: app({ extra: [{ path: `${R.BUNDLE_NAME}/../../escape`, type: "file", data: "x" }] }) } }), /unsafe path/);
  refused(sign(release(), { artifact: { members: app({ commit: OTHER }) } }), /ConnServerCommit/);
});

test("signer: with a read-only token that cannot see the draft, a good run passes every check", () => {
  // The stand-in gh answers no release endpoint at all, as GitHub answers a read-only token
  // for a draft. The signer passes every check, sends GET requests only, and stops only at
  // extraction (ditto) on Linux.
  const result = sign(release());
  NodeAssert.notEqual(result.status, 0);
  NodeAssert.match(result.stdout, /ok release controls and signing token match the preflight/);
  NodeAssert.match(result.stdout, /ok run 9001 attempt 1: draft approved in this attempt, artifact bound to it/);
  NodeAssert.match(result.stdout, /ok conn-server-0\.7\.5-macos-arm64-unsigned\.zip/);
  NodeAssert.match(result.log, /^ditto -x -k/m);
  NodeAssert.doesNotMatch(result.log, /^codesign/m);
  NodeAssert.doesNotMatch(result.log, /releases|gh release|^WRITE|^leaked/m);
  for (const call of result.log.split("\n").filter((l) => l.startsWith("gh "))) {
    NodeAssert.match(call, /^gh (auth token|api |run download |attestation verify )/, call);
  }
});

test("signer: its code has no write method, no upload and no stored login", () => {
  const code = NodeFS.readFileSync(NodePath.join(here, "sign-macos.sh"), "utf8").split("\n").filter((l) => !/^\s*#/.test(l)).join("\n");
  NodeAssert.doesNotMatch(code, /gh api[^\n]*\s(-X|--method|-f|-F|--field|--raw-field|--input)\s/);
  NodeAssert.doesNotMatch(code, /gh (release|api graphql|auth login|auth setup-git)/);
  NodeAssert.doesNotMatch(code, /git\/refs"/, "the old write probe is back");
});

test("shell names: the scripts' file names equal release-lib.mjs names()", () => {
  const all = { unsignedZip: N.unsignedZip, unsignedManifest: N.unsignedManifest, macosZip: N.macosZip, linuxTarball: N.linuxTarball };
  for (const [file, keys] of [["sign-macos.sh", ["unsignedZip", "unsignedManifest", "macosZip"]], ["verify-signed.sh", ["unsignedZip", "unsignedManifest", "macosZip"]], ["verify-release.sh", ["linuxTarball", "macosZip"]]]) {
    const text = NodeFS.readFileSync(NodePath.join(here, file), "utf8");
    for (const key of keys) {
      const line = new RegExp(`^n_${key}="([^"]+)"$`, "m").exec(text)?.[1];
      NodeAssert.equal(line?.replaceAll("$version", V), all[key], `${file} ${key}`);
    }
  }
});

test("signer: signs inside-out with the release's designated requirements and no entitlements", () => {
  const text = NodeFS.readFileSync(NodePath.join(here, "sign-macos.sh"), "utf8");
  const lines = text.split("\n");
  const idx = lines.reduce((acc, l, i) => (/codesign --force --sign "\$identity"/.test(l) ? [...acc, i] : acc), []);
  NodeAssert.equal(idx.length, 2, "expected Developer ID codesign calls for nested helper and outer app");
  const helperCall = `${lines[idx[0]]}\n${lines[idx[0] + 1]}`;
  const appCall = `${lines[idx[1]]}\n${lines[idx[1] + 1]}`;
  NodeAssert.match(helperCall, /--options runtime --timestamp \\\n\s+--requirements "=designated => \$\(release requirement --identifier com\.nckrtl\.conn-screen\)" "\$helper"/);
  NodeAssert.match(appCall, /--options runtime --timestamp \\\n\s+--requirements "=designated => \$\(release requirement\)" "\$app"/);
  const code = text.split("\n").filter((l) => !/^\s*#/.test(l)).join("\n");
  NodeAssert.doesNotMatch(code, /--entitlements/);
  NodeAssert.doesNotMatch(code, /gh release (upload|create|edit|delete)/);
});

// ---- verify-signed.sh with stand-in codesign -------------------------------------------------

const DETAILS = `Executable=/x/Conn Server.app/Contents/MacOS/conn-server
Identifier=com.nckrtl.conn-server
CodeDirectory v=20500 size=1 flags=0x10000(runtime) hashes=1+7 location=embedded
Authority=Developer ID Application: Example (9SVJ4SYB9B)
Authority=Developer ID Certification Authority
Authority=Apple Root CA
Timestamp=12 Dec 2026 at 10:00:00
TeamIdentifier=9SVJ4SYB9B
`;
const HELPER_DETAILS = `Executable=/x/Conn Server.app/Contents/Helpers/Factory Portal.app/Contents/MacOS/ConnScreen
Identifier=com.nckrtl.conn-screen
CodeDirectory v=20500 size=1 flags=0x10000(runtime) hashes=1+7 location=embedded
Authority=Developer ID Application: Example (9SVJ4SYB9B)
Authority=Developer ID Certification Authority
Authority=Apple Root CA
Timestamp=12 Dec 2026 at 10:00:00
TeamIdentifier=9SVJ4SYB9B
`;
const PRINTED_DR = `designated => ${R.designatedRequirement().replaceAll(" exists", " /* exists */")}`;
const PRINTED_HELPER_DR = `designated => ${R.designatedRequirement(R.HELPER_BUNDLE_ID).replaceAll(" exists", " /* exists */")}`;

// Model signatures on opposite sides of a 16 KiB boundary.
// The stand-in strips the command, signature and eight alignment bytes. Both
// copies retain their original __LINKEDIT allocation. No real code is signed.
function executable(slot, dataoff = 0x7c00) {
  const original = Buffer.alloc(dataoff + slot);
  const words = (at, ...values) => values.forEach((v, i) => original.writeUInt32LE(v, at + i * 4));
  words(0, 0xfeedfacf, 0x0100000c, 0, 2, 5, 496, 0x200085);
  function segment(at, name, address, vmSize, start, size, protection, sections = 0) {
    words(at, 0x19, 72 + 80 * sections);
    original.write(name, at + 8);
    [address, vmSize, start, size].forEach((v, i) => original.writeBigUInt64LE(BigInt(v), at + 24 + i * 8));
    words(at + 56, protection, protection, sections);
  }
  segment(32, "__PAGEZERO", 0, 0x100000000, 0, 0, 0);
  segment(104, "__TEXT", 0x100000000, 0x4000, 0, 0x4000, 5, 3);
  for (const [i, name] of ["__text", "__const", "__cstring"].entries()) {
    const at = 176 + i * 80;
    original.write(name, at);
    original.write("__TEXT", at + 16);
    words(at + 32, 0x1000 + i * 4, 1, 4, 0, 0x1000 + i * 4, 2);
  }
  words(0x1000, 0xd65f03c0); // ret
  const payload = dataoff - 8 - 0x4000;
  segment(416, "__LINKEDIT", 0x100004000, original.length <= 32768 ? 0x4000 : 0x8000, 0x4000, original.length - 0x4000, 1);
  words(488, 2, 24, 0x4000, 0, 0x4000, payload); // LC_SYMTAB
  words(512, 0x1d, 16, dataoff, slot);
  original.write("fade0cc000000040000000010000000000000014fade0c020000002c", dataoff, "hex");
  const stripped = Buffer.from(original.subarray(0, dataoff - 8));
  stripped.writeUInt32LE(4, 16);
  stripped.writeUInt32LE(480, 20);
  stripped.writeBigUInt64LE(BigInt(payload), 464);
  stripped.fill(0, 512, 528);
  return { original, stripped };
}

function verify(fake = {}, candidate = executable(0x2400), linker = executable(0x400)) {
  const root = NodeFS.mkdtempSync(NodePath.join(NodeOS.tmpdir(), "conn-verify-test-"));
  const bin = NodePath.join(root, "bin");
  NodeFS.mkdirSync(bin);
  const write = (name, body) => { NodeFS.writeFileSync(NodePath.join(bin, name), `#!/bin/bash\n${body}\n`); NodeFS.chmodSync(NodePath.join(bin, name), 0o755); };
  write("uname", "echo Darwin");
  write("ditto", 'python3 -I -c "import sys, zipfile; zipfile.ZipFile(sys.argv[1]).extractall(sys.argv[2])" "${@: -2:1}" "${@: -1}"');
  write("codesign", `
echo "codesign $*" >> "$FAKE_LOG"
target="\${@: -1}"
case "$*" in
  "--verify "*) exit "$FAKE_VERIFY" ;;
  "-dvv "*)
    case "$target" in
      *"/Factory Portal.app") printf '%s' "$FAKE_HELPER_DETAILS" >&2 ;;
      *) printf '%s' "$FAKE_DETAILS" >&2 ;;
    esac
    ;;
  "-d -r- "*)
    case "$target" in
      *"/Factory Portal.app") printf '%s\\n' "$FAKE_HELPER_DR" >&2 ;;
      *) printf '%s\\n' "$FAKE_DR" >&2 ;;
    esac
    ;;
  "-d --entitlements - --xml "*) printf '%s' "$FAKE_ENTITLEMENTS" ;;
  "--remove-signature "*) cp "$HOME/\${2##*/}" "$2" ;;
  *) echo "unexpected codesign $*" >&2; exit 98 ;;
esac`);
  NodeFS.writeFileSync(NodePath.join(root, "unsigned-exe"), linker.stripped);
  NodeFS.writeFileSync(NodePath.join(root, "signed-exe"), candidate.stripped);
  NodeFS.writeFileSync(NodePath.join(root, "unsigned-helper-exe"), linker.stripped);
  NodeFS.writeFileSync(NodePath.join(root, "signed-helper-exe"), candidate.stripped);
  const unsigned = artifact(NodePath.join(root, "unsigned"), { members: app({ exe: linker.original, helperExe: linker.original }) });
  const signedDir = NodePath.join(root, "signed");
  NodeFS.mkdirSync(signedDir);
  const signedBytes = zipOf(app({
    exe: candidate.original,
    helperExe: candidate.original,
    extra: [
      { path: `${R.BUNDLE_NAME}/Contents/_CodeSignature`, type: "dir" },
      { path: `${R.BUNDLE_NAME}/Contents/_CodeSignature/CodeResources`, type: "file", data: "<plist/>" },
      { path: `${R.HELPER_BUNDLE}/Contents/_CodeSignature`, type: "dir" },
      { path: `${R.HELPER_BUNDLE}/Contents/_CodeSignature/CodeResources`, type: "file", data: "<plist/>" },
    ],
  }));
  NodeFS.writeFileSync(NodePath.join(signedDir, N.macosZip), signedBytes);
  NodeFS.writeFileSync(NodePath.join(signedDir, `${N.macosZip}.sha256`), `${R.sha256(signedBytes)}  ${N.macosZip}\n`);
  const log = NodePath.join(root, "log");
  NodeFS.writeFileSync(log, "");
  const env = {
    PATH: `${bin}:${NodePath.dirname(process.execPath)}:/usr/bin:/bin`,
    HOME: root,
    FAKE_LOG: log,
    FAKE_VERIFY: "0",
    FAKE_DETAILS: DETAILS,
    FAKE_HELPER_DETAILS: HELPER_DETAILS,
    FAKE_DR: PRINTED_DR,
    FAKE_HELPER_DR: PRINTED_HELPER_DR,
    FAKE_ENTITLEMENTS: "",
    ...fake,
  };
  const args = ["--unsigned-dir", unsigned, "--signed-dir", signedDir, "--version", V, "--tag", TAG, "--commit", SHA, "--repository", REPO, "--team", "9SVJ4SYB9B", "--no-run"];
  const result = NodeChildProcess.spawnSync("bash", [NodePath.join(here, "verify-signed.sh"), ...args], { encoding: "utf8", env });
  return { ...result, log: NodeFS.readFileSync(log, "utf8") };
}

test("verify-signed: tests the explicit Developer ID requirement and refuses entitlements", () => {
  const good = verify();
  NodeAssert.equal(good.status, 0, good.stderr);
  NodeAssert.match(good.stdout, /ok designated requirement/);
  NodeAssert.match(good.stdout, /ok no entitlements/);
  NodeAssert.ok(good.log.includes(`codesign --verify --strict --deep --verbose=2 --test-requirement =${R.designatedRequirement(R.HELPER_BUNDLE_ID)} `), good.log);
  NodeAssert.ok(good.log.includes(`codesign --verify --strict --deep --verbose=2 --test-requirement =${R.designatedRequirement()} `), good.log);
  // codesign says the requirement is not met (another team, a non-Apple anchor, ...).
  NodeAssert.notEqual(verify({ FAKE_VERIFY: "3" }).status, 0);
  // Embedded requirement weaker than the release's: codesign's default, which also takes a Mac App Store leaf.
  const weak = verify({ FAKE_DR: 'designated => anchor apple generic and identifier "com.nckrtl.conn-server" and (certificate leaf[field.1.2.840.113635.100.6.1.9] /* exists */ or certificate 1[field.1.2.840.113635.100.6.2.6] /* exists */ and certificate leaf[field.1.2.840.113635.100.6.1.13] /* exists */ and certificate leaf[subject.OU] = "9SVJ4SYB9B")' });
  NodeAssert.notEqual(weak.status, 0);
  NodeAssert.match(weak.stderr, /designated requirement is/);
  const entitled = verify({ FAKE_ENTITLEMENTS: '<?xml version="1.0"?><plist version="1.0"><dict><key>com.apple.security.get-task-allow</key><true/></dict></plist>' });
  NodeAssert.notEqual(entitled.status, 0);
  NodeAssert.match(entitled.stderr, /unexpected entitlement com\.apple\.security\.get-task-allow/);
  const noTimestamp = verify({ FAKE_DETAILS: DETAILS.replace(/^Timestamp=.*\n/m, "") });
  NodeAssert.match(noTimestamp.stderr, /no secure timestamp/);
  const appleDevelopment = verify({ FAKE_DETAILS: DETAILS.replaceAll("Developer ID", "Apple Development") });
  NodeAssert.match(appleDevelopment.stderr, /Developer ID chain/);
});

test("verify-signed: accepts retained page rounding but refuses a re-signed instruction change", () => {
  const candidate = executable(0x2400);
  const linker = executable(0x400);
  NodeAssert.deepEqual([...candidate.stripped.keys()].filter((i) => candidate.stripped[i] !== linker.stripped[i]), [449]);
  const accepted = verify({}, candidate);
  NodeAssert.equal(accepted.status, 0, accepted.stderr);
  NodeAssert.match(accepted.stdout, /ok verified __LINKEDIT\.vmsize rounding/);
  NodeAssert.equal(accepted.log.match(/codesign --remove-signature/g)?.length, 4);
  for (const bytes of [candidate.original, candidate.stripped]) bytes[0x1000] ^= 1;
  const changed = verify({}, candidate);
  NodeAssert.equal(changed.status, 1);
  NodeAssert.match(changed.stderr, /differs beyond its signature/);
});

test("verify-signed: Apple can retain the linker byte at the end of a shorter signature slot", () => {
  // Measured arm64 layout. The ad-hoc SuperBlob occupies 335 of 336 bytes.
  const linker = executable(376, 32416);
  const candidate = executable(336, 32416);
  function blob(file, at, ...words) {
    words.forEach((v, i) => file.original.writeUInt32BE(v, 32416 + at + i * 4));
  }
  blob(linker, 0, 0xfade0cc0, 376, 1, 0, 20);
  blob(linker, 20, 0xfade0c02, 356);
  blob(candidate, 0, 0xfade0cc0, 335, 3, 0, 36, 2, 315, 0x10000, 327);
  blob(candidate, 36, 0xfade0c02, 279);
  blob(candidate, 315, 0xfade0c01, 12, 0);
  blob(candidate, 327, 0xfade0b01, 8);
  linker.original[32750] = 0xa8; // A match at a different offset is insufficient.
  linker.original[32751] = candidate.original[32751] = 0xa7;
  NodeAssert.deepEqual([...candidate.stripped.keys()].filter((i) => candidate.stripped[i] !== linker.stripped[i]), [449]);
  const clean = verify({}, candidate, linker);
  NodeAssert.equal(clean.status, 0, clean.stderr);
  NodeAssert.match(clean.stdout, /ok verified __LINKEDIT\.vmsize rounding/);

  const entries = (file) => [{ path: R.APP_EXECUTABLE, type: "file", mode: 0o755, sha256: R.sha256(file.original) }];
  const unsigned = entries(linker);
  const compare = () => R.signedProblems(unsigned, entries(candidate), { unsigned: linker, signed: candidate });
  candidate.original[32751] = 0;
  NodeAssert.deepEqual(compare(), []);
  candidate.original[32751] = 0xa8;
  NodeAssert.match(compare()[0], /differs beyond its signature/);
  candidate.original[32751] = 0xa7;
  for (const bytes of [candidate.original, candidate.stripped]) bytes[0x1000] ^= 1;
  NodeAssert.match(compare()[0], /differs beyond its signature/);
  for (const bytes of [candidate.original, candidate.stripped]) bytes[0x1000] ^= 1;
  linker.original[32751] ^= 1;
  NodeAssert.match(compare()[0], /differs from archive/);
});

test("retained rounding needs two valid layouts and identical bytes outside vmsize", () => {
  const entries = ({ original }) => [{ path: R.APP_EXECUTABLE, type: "file", mode: 0o755, sha256: R.sha256(original) }];
  const pair = () => ({ unsigned: executable(0x400), signed: executable(0x2400) });
  const reject = (files, label) => {
    const problems = R.signedProblems(entries(files.unsigned), entries(files.signed), files);
    NodeAssert.match(problems[0], /differs beyond its signature/, label);
  };
  // Give both sides the same malformed layout. The stripped bytes still
  // differ only at 449, so comparing everything else cannot catch this.
  const layouts = {
    "fat magic": (b) => b.writeUInt32BE(0xcafebabe),
    "non-executable text layout": (b) => b.write("__DATA", 112),
    "wrong CPU": (b) => b.writeUInt32LE(0x01000007, 4),
    "arm64e": (b) => b.writeUInt32LE(2, 8),
    "dylib": (b) => b.writeUInt32LE(6, 12),
    "command count": (b) => b.writeUInt32LE(6, 16),
    "command bounds": (b) => b.writeUInt32LE(0xffffffff, 20),
    "short command": (b) => b.writeUInt32LE(0, 36),
    "bad section count": (b) => b.writeUInt32LE(1, 480),
    "duplicate linkedit": (b) => b.write("__LINKEDIT", 40),
    "duplicate signature": (b) => b.writeUInt32LE(0x1d, 488),
    "bad segment name": (b) => b[439] = 1,
    "overlapping VM range": (b) => b.writeBigUInt64LE(0x100000000n, 440),
    "executable linkedit": (b) => b.writeUInt32LE(5, 476),
    "huge file offset": (b) => b.writeBigUInt64LE(1n << 63n, 456),
    "misplaced segment": (b) => b.writeBigUInt64LE(0x2000n, 456),
  };
  for (const [name, mutate] of Object.entries(layouts)) {
    const files = pair();
    for (const { original, stripped } of Object.values(files)) {
      mutate(original);
      mutate(stripped);
    }
    reject(files, name);
  }

  const mutations = {
    "extra aligned page": ({ original, stripped }) => {
      for (const b of [original, stripped]) b.writeBigUInt64LE(0xc000n, 448);
    },
    "not rounded": ({ original, stripped }) => { original[448] ^= 1; stripped[448] ^= 1; },
    "wrong retained size": ({ stripped }) => stripped.writeBigUInt64LE(0xc000n, 448),
    "unrelated header byte": ({ original, stripped }) => { original[24] ^= 1; stripped[24] ^= 1; },
    "changed linkedit content": ({ original, stripped }) => { original[0x4123] ^= 1; stripped[0x4123] ^= 1; },
    "wrong file extent": ({ original }) => original[464] ^= 1,
    "bad stripped length": (file) => file.stripped = file.stripped.subarray(0, -1),
    "nonzero alignment padding": ({ original }) => original[0x7bf8] = 1,
    "shifted signature ending at EOF": ({ original }) => {
      original.writeUInt32LE(0x7bf0, 520);
      original.writeUInt32LE(original.length - 0x7bf0, 524);
    },
    "signature past EOF": ({ original }) => original[524] ^= 1,
    "invalid signature length": ({ original }) => original.writeUInt32BE(0xffffffff, 0x7c04),
    "nonzero signature padding": ({ original }) => original[original.length - 1] = 1,
  };
  for (const [name, mutate] of Object.entries(mutations)) {
    for (const side of ["unsigned", "signed"]) {
      const files = pair();
      mutate(files[side]);
      reject(files, side + " " + name);
    }
  }
});
