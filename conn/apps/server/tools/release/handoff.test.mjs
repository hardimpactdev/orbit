// The release handoff under GitHub's real permission model: node --test tools/release/handoff.test.mjs
// Fixtures in fixtures/ (README.md there) are GitHub REST responses in their real shapes. Each
// case changes one field. Covered: what a read-only token cannot see (bypass actors, the draft),
// the admin's preflight record, approval and rerun binding, and the hosted intake of the draft.
import * as NodeAssert from "node:assert/strict";
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import * as R from "./release-lib.mjs";

const here = NodePath.dirname(fileURLToPath(import.meta.url));
const fixture = (name) => JSON.parse(NodeFS.readFileSync(NodePath.join(here, "fixtures", name), "utf8"));
const lines = (name) => NodeFS.readFileSync(NodePath.join(here, "fixtures", name), "utf8").trim().split("\n").map((l) => JSON.parse(l));
const TAG = "conn-server-v0.7.5";
const SHA = "a".repeat(40);
const TOKEN = `github_pat_${"A1b2".repeat(20)}`;
const NOW = new Date("2026-12-12T11:00:00Z");

/** The settings as a read-only token sees them, or as a repository admin does. */
function view(kind) {
  return {
    rulesets: [fixture(`ruleset-101.${kind}.json`), fixture(`ruleset-102.${kind}.json`)],
    environment: fixture("environment.json"),
    policies: fixture("policies.json"),
  };
}

function preflight(change = {}) {
  return R.preflightRecord({
    repository: R.REPOSITORY,
    ...view("admin"),
    approvers: ["release-maintainer"],
    reviewMode: "single-maintainer",
    token: { sha256: R.sha256(Buffer.from(TOKEN)), permissions: { ...R.SIGNER_TOKEN_PERMISSIONS }, repositories: [R.REPOSITORY], expires_at: "2026-12-15T00:00:00Z" },
    checkedBy: "release-maintainer",
    now: new Date("2026-12-12T09:00:00Z"),
    ...change,
  });
}

const signerCheck = ({ record = preflight().record, live = view("public"), token = TOKEN, tokenExpiration, now = NOW } = {}) =>
  R.signerControlsProblems({ record, live, tokenSha256: R.sha256(Buffer.from(token)), tokenExpiration, now });

const some = (problems, pattern) => NodeAssert.ok(problems.some((p) => pattern.test(p)), `no problem matches ${pattern}: ${JSON.stringify(problems)}`);

// ---- what a read-only token sees -------------------------------------------------------------

test("read-only view: bypass actors are hidden and stay unknown, never a pass", () => {
  const ro = R.controlsView(view("public"));
  NodeAssert.deepEqual(ro.problems, []);
  NodeAssert.deepEqual(ro.unknown, ["ruleset 101 bypass actors (shown only with write access)", "ruleset 102 bypass actors (shown only with write access)"]);
  const admin = R.controlsView(view("admin"));
  NodeAssert.deepEqual(admin, { ...admin, problems: [], unknown: [] });
});

test("read-only view: can_admins_bypass is required false, and a missing value refuses", () => {
  const v = view("public");
  v.environment.can_admins_bypass = true;
  some(R.controlsView(v).problems, /lets administrators bypass/);
  delete v.environment.can_admins_bypass;
  some(R.controlsView(v).problems, /does not show can_admins_bypass/);
});

test("read-only view: the token's own user must not bypass the immutable ruleset", () => {
  const v = view("public");
  v.rulesets[0].current_user_can_bypass = "always";
  some(R.controlsView(v).problems, /this token's user can bypass it/);
});

test("rulesets: distinct creation and immutable rulesets; refusals for every widening", () => {
  const broken = (change) => { const v = view("admin"); change(v); return R.controlsView(v).problems; };
  some(broken((v) => { v.rulesets = [v.rulesets[1]]; }), /update and deletion rules/);
  some(broken((v) => { v.rulesets = [v.rulesets[0]]; }), /with a creation rule/);
  some(broken((v) => { v.rulesets[0].enforcement = "evaluate"; }), /update and deletion rules/);
  some(broken((v) => { v.rulesets[0].conditions.ref_name.exclude = ["refs/tags/conn-server-v9*"]; }), /update and deletion rules/);
  // Any bypass of the immutable ruleset, administrators included.
  some(broken((v) => { v.rulesets[0].bypass_actors = [{ actor_id: 5, actor_type: "RepositoryRole", bypass_mode: "always" }]; }), /must have no bypass actor, administrators included/);
  // One ruleset with creation, update and deletion, bypassed by the admin role: admins could move tags.
  some(broken((v) => { v.rulesets = [{ ...v.rulesets[1], rules: [{ type: "creation" }, { type: "update" }, { type: "deletion" }] }]; }), /must have no bypass actor/);
  // Creation: the release admin role, a team or a user only.
  for (const actor of [{ actor_id: 1, actor_type: "OrganizationAdmin" }, { actor_id: 4, actor_type: "RepositoryRole" }, { actor_id: null, actor_type: "DeployKey" }, { actor_id: 77, actor_type: "Integration" }]) {
    some(broken((v) => { v.rulesets[1].bypass_actors.push({ ...actor, bypass_mode: "always" }); }), /may create release tags/);
  }
  NodeAssert.deepEqual(broken((v) => { v.rulesets[1].bypass_actors.push({ actor_id: 9, actor_type: "Team", bypass_mode: "always" }); }), []);
  some(broken((v) => { v.rulesets[1].bypass_actors = []; }), /to nobody/);
  some(broken((v) => { v.policies.branch_policies.push({ name: "main", type: "branch" }); }), /expected only tag/);
  some(broken((v) => { v.environment.protection_rules = []; }), /no required reviewers/);
});

// ---- the admin's preflight record ------------------------------------------------------------

test("preflight: an admin view makes a record; a read-only view cannot", () => {
  const { record, problems } = preflight();
  NodeAssert.deepEqual(problems, []);
  NodeAssert.equal(record.review_mode, "single-maintainer");
  NodeAssert.deepEqual(record.rulesets.map((r) => [r.id, r.bypass_actors.length]), [[101, 0], [102, 1]]);
  NodeAssert.equal(record.environment.can_admins_bypass, false);
  NodeAssert.ok(!JSON.stringify(record).includes(TOKEN), "the record holds the token");
  some(preflight(view("public")).problems, /bypass actors are not visible; run the preflight as a repository admin/);
});

test("preflight: modes agree with prevent self-review; the token spec is exact", () => {
  some(preflight({ reviewMode: "two-person" }).problems, /two-person mode needs "prevent self-review" on/);
  const two = view("admin");
  two.environment.protection_rules[0].prevent_self_review = true;
  NodeAssert.deepEqual(preflight({ ...two, reviewMode: "two-person", approvers: ["release-maintainer", "second-reviewer"] }).problems, []);
  some(preflight({ ...two, reviewMode: "two-person" }).problems, /at least two approvers/);
  some(preflight(two).problems, /single-maintainer mode needs "prevent self-review" off/);
  const token = (change) => preflight({ token: { ...preflight().record.signing_token, ...change } }).problems;
  some(token({ permissions: { ...R.SIGNER_TOKEN_PERMISSIONS, contents: "write" } }), /expected exactly/);
  some(token({ permissions: { ...R.SIGNER_TOKEN_PERMISSIONS, deployments: "read" } }), /expected exactly/);
  some(token({ repositories: [R.REPOSITORY, "hardimpactdev/other"] }), /must reach/);
  some(token({ expires_at: "2027-01-30T00:00:00Z" }), /more than 8 days/);
  some(token({ expires_at: "2026-12-12T08:00:00Z" }), /already expired/);
});

// ---- the signer against the record -----------------------------------------------------------

test("signer: a read-only view with the admin's record passes", () => {
  NodeAssert.deepEqual(signerCheck(), []);
  NodeAssert.deepEqual(signerCheck({ tokenExpiration: "2026-12-14 23:00:00 UTC" }), []);
});

test("signer: refuses a stale, foreign or failed record, and another token", () => {
  const { record } = preflight();
  some(signerCheck({ now: new Date("2026-12-20T09:00:01Z") }), /older than 7 days/);
  some(signerCheck({ record: { ...record, repository: "someone/fork" } }), /for someone\/fork/);
  some(signerCheck({ record: { ...record, result: "fail" } }), /did not pass/);
  some(signerCheck({ record: { ...record, kind: "x" } }), /not a Conn Server release preflight record/);
  some(signerCheck({ token: `github_pat_${"Z".repeat(40)}` }), /not the token the preflight reviewed/);
  some(signerCheck({ now: new Date("2026-12-15T00:00:01Z") }), /has expired/);
  some(signerCheck({ tokenExpiration: "2027-01-30 00:00:00 UTC" }), /later than the preflight/);
});

test("signer: a settings change after the preflight refuses until it is run again", () => {
  const live = (change) => { const v = view("public"); change(v); return signerCheck({ live: v }); };
  some(live((v) => { v.rulesets[0].updated_at = "2026-12-12T10:59:00.000Z"; }), /ruleset 101 changed since the preflight/);
  some(live((v) => { v.rulesets[1].updated_at = "2026-12-12T10:59:00.000Z"; }), /ruleset 102 changed since the preflight/);
  some(live((v) => { v.rulesets.push({ ...v.rulesets[0], id: 103 }); }), /ruleset 103 is not in the preflight/);
  some(live((v) => { v.environment.updated_at = "2026-12-12T10:59:00Z"; }), /environment conn-server-release changed/);
  some(live((v) => { v.environment.protection_rules[0].prevent_self_review = true; }), /prevent_self_review differs/);
  some(live((v) => { v.environment.can_admins_bypass = true; }), /lets administrators bypass/);
  // A record that claims an admin bypass of the immutable ruleset is refused even if signed.
  const { record } = preflight();
  record.rulesets[0].bypass_actors = [{ actor_type: "RepositoryRole", actor_id: 5, bypass_mode: "always" }];
  some(signerCheck({ record }), /administrators included/);
});

test("token: fine-grained only, checked without writing", () => {
  for (const scopes of ["", "X-OAuth-Scopes:\r\n", "x-oauth-scopes: \t \r\n"]) {
    const empty = R.responseHeaders(`HTTP/2.0 200 OK\r\n${scopes}\r\n{}`);
    NodeAssert.deepEqual(R.tokenProblems(TOKEN, empty), []);
    for (const bad of [`ghp_${"a".repeat(36)}`, `gho_${"a".repeat(36)}`, `ghs_${"a".repeat(36)}`, "", undefined]) some(R.tokenProblems(bad, empty), /not a fine-grained/);
  }
  const headers = R.responseHeaders("HTTP/2.0 200 OK\r\nX-OAuth-Scopes: repo\r\nGitHub-Authentication-Token-Expiration: 2026-12-14 23:00:00 UTC\r\n\r\n{}");
  NodeAssert.equal(headers["github-authentication-token-expiration"], "2026-12-14 23:00:00 UTC");
  some(R.tokenProblems(TOKEN, headers), /OAuth scopes/);
  some(R.tokenProblems(TOKEN, R.responseHeaders("HTTP/2.0 200 OK\r\nX-OAuth-Scopes: repo\r\nx-oauth-scopes:\r\n\r\n{}")), /OAuth scopes/);
});

// ---- approval, attempt and rerun binding (Actions read) --------------------------------------

function runCheck(change = () => {}, { record = preflight().record, bind = true } = {}) {
  const c = { run: fixture("run.json"), jobs: lines("jobs.jsonl"), approvals: lines("approvals.jsonl"), manifest: { run: { id: "9001", attempt: "1" } }, attestation: fixture("attestation.json") };
  change(c);
  return R.runProblems({
    run: c.run, jobs: c.jobs, approvals: c.approvals, record, runId: "9001", tag: TAG, commit: SHA,
    ...(bind ? { manifest: c.manifest, attestations: [{ file: "unsigned.zip", results: c.attestation }] } : {}),
  }).problems;
}
const job = (c, name) => c.jobs.find((j) => j.name === name);

test("run: the draft job approved and done in this attempt, intake waiting, artifact bound", () => {
  NodeAssert.deepEqual(runCheck(), []);
  NodeAssert.deepEqual(runCheck(() => {}, { bind: false }), []);
});

test("run: refuses another run, a finished run, and a draft job that did not succeed", () => {
  some(runCheck((c) => { c.run.event = "workflow_dispatch"; }), /not the release push run/);
  some(runCheck((c) => { c.run.head_sha = "b".repeat(40); }), /not the release push run/);
  some(runCheck((c) => { c.run.status = "completed"; c.run.conclusion = "cancelled"; }), /is completed \(cancelled\)/);
  some(runCheck((c) => { Object.assign(job(c, R.JOBS.draft), { status: "waiting", conclusion: null }); }), /draft job did not succeed/);
  some(runCheck((c) => { job(c, R.JOBS.draft).conclusion = "failure"; }), /draft job did not succeed/);
  some(runCheck((c) => { job(c, R.JOBS.draft).labels = ["self-hosted", "conn-mac-release"]; }), /draft job did not succeed/);
  some(runCheck((c) => { Object.assign(job(c, R.JOBS.intake), { status: "completed", conclusion: "success" }); }), /already finished/);
  some(runCheck((c) => { c.jobs = c.jobs.filter((j) => j.name !== R.JOBS.intake); }), /is not waiting/);
});

test("rerun: a new attempt needs its own approval of the draft job", () => {
  // Attempt 2 of the run (re-run of failed jobs): the draft job is the one of attempt 1.
  some(runCheck((c) => { c.run.run_attempt = 2; c.run.run_started_at = "2026-12-12T12:00:00Z"; for (const j of c.jobs) if (j.name === R.JOBS.intake) j.run_attempt = 2; }), /did not succeed after approval in attempt 2/);
  // A draft job listed in attempt 2 that started before attempt 2 began is a carried-over one.
  some(runCheck((c) => { c.run.run_attempt = 2; c.run.run_started_at = "2026-12-12T12:00:00Z"; for (const j of c.jobs) j.run_attempt = 2; }), /did not succeed after approval in attempt 2/);
  // Re-approved in attempt 2: passes; the build and attestation of attempt 1 still bind.
  NodeAssert.deepEqual(runCheck((c) => {
    c.run.run_attempt = 2;
    c.run.run_started_at = "2026-12-12T12:00:00Z";
    c.jobs.push({ ...job(c, R.JOBS.draft), id: 65, run_attempt: 2, started_at: "2026-12-12T12:05:00Z", completed_at: "2026-12-12T12:06:00Z" });
    c.jobs.push({ ...job(c, R.JOBS.intake), id: 66, run_attempt: 2 });
    c.approvals.push(c.approvals[0]);
  }), []);
});

test("approval: an approved review by a preflight approver; two-person needs another person", () => {
  some(runCheck((c) => { c.approvals = []; }), /no approved review/);
  some(runCheck((c) => { c.approvals[0].state = "rejected"; }), /no approved review/);
  some(runCheck((c) => { c.approvals[0].environments[0].name = "other"; }), /no approved review/);
  some(runCheck((c) => { c.approvals[0].user.login = "someone-else"; }), /no approved review/);
  const two = preflight({ ...(() => { const v = view("admin"); v.environment.protection_rules[0].prevent_self_review = true; return v; })(), reviewMode: "two-person", approvers: ["release-maintainer", "second-reviewer"] }).record;
  some(runCheck(() => {}, { record: two }), /two-person mode: no approval .* by someone other than release-maintainer/);
  NodeAssert.deepEqual(runCheck((c) => { c.approvals[0].user = { login: "second-reviewer", id: 1002, type: "User" }; }, { record: two }), []);
});

test("binding: the artifact's manifest and attestation come from this run's build and attest jobs", () => {
  some(runCheck((c) => { c.manifest.run.id = "8999"; }), /manifest is from run 8999/);
  some(runCheck((c) => { c.manifest.run.attempt = "2"; }), /attempt 2 has no successful macOS build/);
  // Unsigned macOS build job accepts GitHub-hosted xcode-27 or repo-level orbit-nick in Default.
  NodeAssert.deepEqual(
    runCheck((c) => { Object.assign(job(c, R.JOBS.macos), { labels: ["orbit-nick"], runner_group_name: "Default" }); }),
    [],
  );
  // Rejects missing/wrong runner group, extra labels, other self-hosted labels, or non-xcode-27.
  for (const [labels, group] of [
    [["orbit-nick"], null],
    [["orbit-nick"], undefined],
    [["orbit-nick"], "GitHub Actions"],
    [["orbit-nick"], "Custom Group"],
    [["orbit-nick"], "default"],
    [["self-hosted", "orbit-nick"], "Default"],
    [["self-hosted"], "Default"],
    [["orbit-mini-vm"], "Default"],
    [["xcode-27"], "Default"],
    [["xcode-26"], "GitHub Actions"],
    [["ubuntu-24.04"], "GitHub Actions"],
  ]) {
    some(
      runCheck((c) => { Object.assign(job(c, R.JOBS.macos), { labels, runner_group_name: group }); }),
      /no successful macOS build/,
    );
  }
  // Draft and attest jobs stay strictly GitHub-hosted: orbit-nick in Default is refused.
  some(
    runCheck((c) => { Object.assign(job(c, R.JOBS.draft), { labels: ["orbit-nick"], runner_group_name: "Default" }); }),
    /draft job did not succeed/,
  );
  some(
    runCheck((c) => { Object.assign(job(c, R.JOBS.attest), { labels: ["orbit-nick"], runner_group_name: "Default" }); }),
    /no attestation from run 9001/,
  );
  const uri = (u) => (c) => { c.attestation[0].verificationResult.signature.certificate.runInvocationURI = u; };
  some(runCheck(uri("https://github.com/hardimpactdev/orbit/actions/runs/8999/attempts/1")), /no attestation from run 9001/);
  some(runCheck(uri("https://github.com/hardimpactdev/orbit/actions/runs/9001/attempts/3")), /no attestation from run 9001/);
  some(runCheck(uri("https://github.com/someone/fork/actions/runs/9001/attempts/1")), /no attestation from run 9001/);
  some(runCheck((c) => { c.attestation = []; }), /no attestation from run 9001/);
});

// ---- hosted intake of the actual draft -------------------------------------------------------

function draftDir(change = () => {}) {
  const dir = NodeFS.mkdtempSync(NodePath.join(NodeOS.tmpdir(), "conn-draft-test-"));
  const release = fixture("draft-release.json");
  for (const a of release.assets) NodeFS.writeFileSync(NodePath.join(dir, a.name), `bytes of ${a.name}\n`);
  change(release, dir);
  NodeFS.writeFileSync(NodePath.join(dir, "..", `${NodePath.basename(dir)}.json`), JSON.stringify(release));
  return { dir, json: NodePath.join(dir, "..", `${NodePath.basename(dir)}.json`) };
}
function intake(change) {
  const { dir, json } = draftDir(change);
  return NodeChildProcess.spawnSync(process.execPath, [NodePath.join(here, "release.mjs"), "check-draft", "--release", json, "--release-id", "7700", "--tag", TAG, "--version", "0.7.5", "--dir", dir], { encoding: "utf8" });
}

test("intake: the actual draft of this run, exactly four files, digests equal the bytes", () => {
  const good = intake();
  NodeAssert.equal(good.status, 0, good.stderr);
  NodeAssert.match(good.stdout, /ok draft 7700: exactly the four files/);
  NodeAssert.match(good.stdout, /macos-arm64\.zip: uploaded by release-maintainer/);
  NodeAssert.match(intake((r) => { r.id = 7701; }).stderr, /not the draft 7700 of this run/);
  NodeAssert.match(intake((r) => { r.draft = false; }).stderr, /is not a draft/);
  NodeAssert.match(intake((r) => { r.tag_name = "conn-server-v0.7.4"; }).stderr, /is for conn-server-v0\.7\.4/);
  NodeAssert.match(intake((r) => { r.author = { login: "release-maintainer", type: "User" }; }).stderr, /not the release workflow/);
  NodeAssert.match(intake((r, dir) => { r.assets.push({ ...r.assets[0], id: 8009, name: "extra.txt" }); NodeFS.writeFileSync(NodePath.join(dir, "extra.txt"), "x"); }).stderr, /expected exactly/);
  NodeAssert.match(intake((r, dir) => { NodeFS.writeFileSync(NodePath.join(dir, r.assets[2].name), "swapped"); }).stderr, /digest .* is not the downloaded/);
  NodeAssert.match(intake((r) => { r.assets[2].state = "open"; }).stderr, /state open/);
  // No digest reported: the bytes are still checked by the job; the note says so.
  NodeAssert.match(intake((r) => { r.assets[2].digest = null; }).stdout, /reports no digest/);
});

// ---- preflight.sh, with a stand-in admin gh --------------------------------------------------

function runPreflight({ kind = "admin", admin = "true", identity = false, token = TOKEN, extra = [] } = {}) {
  const root = NodeFS.mkdtempSync(NodePath.join(NodeOS.tmpdir(), "conn-preflight-test-"));
  const bin = NodePath.join(root, "bin");
  NodeFS.mkdirSync(bin);
  const put = (name, body) => { NodeFS.writeFileSync(NodePath.join(bin, name), body); NodeFS.chmodSync(NodePath.join(bin, name), 0o755); };
  const fx = NodePath.join(here, "fixtures");
  put("gh", `#!/bin/bash
echo "gh $*" >> ${root}/log
for a in "$@"; do case "$a" in -X|--method|-f|-F|--field|--input) echo WRITE >> ${root}/log; exit 99 ;; esac; done
R=repos/${R.REPOSITORY}
case "$*" in
  "api $R --jq .permissions.admin") echo ${admin} ;;
  "api user --jq .login") echo release-maintainer ;;
  "api --paginate $R/rulesets?"*) printf '101\\n102\\n' ;;
  "api $R/rulesets/"*) id="\${2#$R/rulesets/}"; tr -d '\\n' < "${fx}/ruleset-\${id%%\\?*}.${kind}.json"; echo ;;
  "api $R/environments/conn-server-release/deployment-branch-policies") cat ${fx}/policies.json ;;
  "api $R/environments/conn-server-release") cat ${fx}/environment.json ;;
  *) echo "unexpected gh $*" >&2; exit 98 ;;
esac
`);
  put("security", identity ? '#!/bin/bash\necho \'  1) ABC "Developer ID Application: X (9SVJ4SYB9B)"\'\n' : "#!/bin/bash\n");
  NodeChildProcess.execFileSync("ssh-keygen", ["-q", "-t", "ed25519", "-N", "", "-C", "admin", "-f", NodePath.join(root, "key")]);
  NodeFS.writeFileSync(NodePath.join(root, "log"), "");
  const out = NodePath.join(root, "preflight.json");
  const expires = new Date(Date.now() + 3 * 86400000).toISOString();
  const result = NodeChildProcess.spawnSync("bash", [NodePath.join(here, "preflight.sh"), "--review-mode", "single-maintainer", "--approvers", "release-maintainer",
    "--token-expires-at", expires, "--token-permissions", "actions:read,attestations:read,contents:read,metadata:read", "--signing-key", NodePath.join(root, "key"), "--out", out, ...extra],
  { encoding: "utf8", input: `${token}\n`, env: { PATH: `${bin}:${NodePath.dirname(process.execPath)}:/usr/bin:/bin`, HOME: root } });
  return { ...result, root, out, log: NodeFS.readFileSync(NodePath.join(root, "log"), "utf8") };
}

test("preflight.sh: an admin's GET-only view writes a signed record without the token", () => {
  const r = runPreflight();
  NodeAssert.equal(r.status, 0, r.stderr);
  const record = JSON.parse(NodeFS.readFileSync(r.out, "utf8"));
  NodeAssert.equal(record.signing_token.sha256, R.sha256(Buffer.from(TOKEN)));
  NodeAssert.ok(!NodeFS.readFileSync(r.out, "utf8").includes(TOKEN));
  const allowed = NodePath.join(r.root, "allowed");
  NodeFS.writeFileSync(allowed, `admin namespaces="${R.PREFLIGHT_NAMESPACE}" ${NodeFS.readFileSync(NodePath.join(r.root, "key.pub"), "utf8")}`);
  NodeChildProcess.execFileSync("ssh-keygen", ["-Y", "verify", "-f", allowed, "-I", "admin", "-n", R.PREFLIGHT_NAMESPACE, "-s", `${r.out}.sig`], { input: NodeFS.readFileSync(r.out) });
  NodeAssert.doesNotMatch(r.log, /WRITE/);
});

test("preflight.sh: refuses a non-admin view, the signing account, a classic token and a bad mode", () => {
  for (const [opts, message] of [
    [{ admin: "false" }, /run as an admin/],
    [{ kind: "public" }, /bypass actors are not visible/],
    [{ identity: true }, /holds the Developer ID identity/],
    [{ token: `ghp_${"a".repeat(36)}` }, /not a fine-grained/],
    [{ extra: ["--review-mode", "two-person"] }, /two-person mode needs/],
  ]) {
    const r = runPreflight(opts);
    NodeAssert.notEqual(r.status, 0, JSON.stringify(opts));
    NodeAssert.match(r.stderr, message);
    NodeAssert.ok(!NodeFS.existsSync(r.out) && !NodeFS.existsSync(`${r.out}.sig`), "a refused preflight wrote a record");
  }
});
