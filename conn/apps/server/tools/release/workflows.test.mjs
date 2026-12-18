// Pull request jobs run on GitHub-hosted runners (with seven reviewed self-hosted macOS CI
// opt-in exceptions, all on orbit-nick behind ORBIT_NICK_CI_ENABLED: ci.yml macos-agent and
// release-agent-darwin, macos-ipc.yml swift, conn-gpui-checks.yml macos, conn-ios-checks.yml
// apple, and apple-signing-inputs.yml build-station/build-commander; plus the two reviewed
// conn-server-release.yml macOS jobs macos and verify-signed on orbit-nick):
// node --test tools/release/workflows.test.mjs
// Reads every workflow of the repository that holds this folder (Orbit's .github and the Conn
// tree's own .github, or Conn's alone in nckrtl/conn). The signer's prerequisites (README.md)
// depend on it: attest/draft/intake/publish and all Linux jobs stay GitHub-hosted, no workflow
// names conn-mac-release, and no other pull request job may use a self-hosted runner.
import * as NodeAssert from "node:assert/strict";
import { execFileSync, spawnSync } from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import * as R from "./release-lib.mjs";

const here = NodePath.dirname(fileURLToPath(import.meta.url));

/** Every `.github/workflows` folder from here up to the file system root. */
function workflowFolders() {
  const found = [];
  for (let dir = here; ; dir = NodePath.dirname(dir)) {
    const folder = NodePath.join(dir, ".github", "workflows");
    if (NodeFS.existsSync(folder)) found.push(folder);
    if (NodePath.dirname(dir) === dir) return found;
  }
}

test("workflows: every pull request job runs on a GitHub-hosted runner (except the reviewed self-hosted macOS CI expressions)", () => {
  const folders = workflowFolders();
  NodeAssert.ok(folders.length > 0, "no .github/workflows found above tools/release");
  let files = 0;
  const problems = [];
  for (const folder of folders) {
    for (const file of NodeFS.readdirSync(folder).filter((f) => /\.ya?ml$/.test(f))) {
      files++;
      const full = NodePath.join(folder, file);
      problems.push(...R.pullRequestRunnerProblems(rel(full), NodeFS.readFileSync(full, "utf8")));
    }
  }
  NodeAssert.ok(files > 0);
  NodeAssert.deepEqual(problems, []);
});

test("workflows: every tracked workflow is on disk, so the runner rules read the whole inventory", (t) => {
  // A sparse checkout (conn-server-checks.yml) that dropped a workflow would let the rules above pass
  // without reading it. Git's index lists every tracked file, checked out or not.
  // Git runs without the user's configuration, as in the archive test below: no global or system
  // file and a throwaway HOME, so it reads no ~/.gitconfig (check.sh's canary watches the decoys).
  const home = NodeFS.mkdtempSync(NodePath.join(NodeOS.tmpdir(), "conn-workflow-inventory-"));
  t.after(() => NodeFS.rmSync(home, { recursive: true, force: true }));
  const env = { PATH: "/usr/bin:/bin", HOME: home, GIT_CONFIG_GLOBAL: "/dev/null", GIT_CONFIG_NOSYSTEM: "1", GIT_NO_LAZY_FETCH: "1" };
  const top = spawnSync("git", ["-C", here, "rev-parse", "--show-toplevel"], { encoding: "utf8", env });
  // Only a folder outside any repository skips; any other Git failure (a checkout Git distrusts) fails.
  if (top.status !== 0 && /not a git repository/i.test(top.stderr)) return t.skip("not a Git checkout: no tracked list to compare");
  NodeAssert.equal(top.status, 0, `git rev-parse failed: ${top.stderr}`);
  const root = top.stdout.trim();
  const tracked = execFileSync("git", ["-C", root, "ls-files", "-z", "--", ":(glob)**/.github/workflows/*.yml", ":(glob)**/.github/workflows/*.yaml"], { encoding: "utf8", env })
    .split("\0").filter(Boolean);
  NodeAssert.ok(tracked.length > 0, "Git tracks no workflow");
  const missing = tracked.filter((file) => !NodeFS.existsSync(NodePath.join(root, file)));
  NodeAssert.deepEqual(missing, [], "tracked workflows missing from this checkout");
});

test("workflows: the rule refuses a self-hosted pull request job, same-repository ones too", () => {
  const workflow = (job) => `name: x\non:\n  pull_request:\n  push:\n    branches: [main]\njobs:\n${job}`;
  // The legacy GPUI job: same-repository pull requests on the signing Mac.
  const legacy = workflow(`  macos:
    if: >-
      github.event_name != 'pull_request' ||
      github.event.pull_request.head.repo.full_name == github.repository
    runs-on: [conn-mac-release]
    steps: []
`);
  NodeAssert.match(R.pullRequestRunnerProblems("legacy", legacy)[0], /job macos runs pull request code on \[conn-mac-release\]/);
  NodeAssert.equal(R.pullRequestRunnerProblems("t", workflow("  a:\n    runs-on: [self-hosted, macOS]\n")).length, 1);
  NodeAssert.equal(R.pullRequestRunnerProblems("t", workflow("  a:\n    runs-on: ${{ vars.RUNNER }}\n")).length, 1);
  // A reusable workflow of another repository is refused; one of this repository's own is
  // checked through its file, where workflow_call counts as a pull request trigger.
  NodeAssert.equal(R.pullRequestRunnerProblems("t", workflow("  a:\n    uses: org/repo/.github/workflows/other.yml@v1\n")).length, 1);
  NodeAssert.equal(R.pullRequestRunnerProblems("t", workflow("  a:\n    uses: ./.github/workflows/../../x.yml\n")).length, 1);
  NodeAssert.deepEqual(R.pullRequestRunnerProblems("t", workflow("  a:\n    uses: ./.github/workflows/other.yml\n")), []);
  NodeAssert.equal(R.pullRequestRunnerProblems("t", `on:\n  workflow_call:\njobs:\n  a:\n    runs-on: [conn-mac-release]\n`).length, 1);
  NodeAssert.deepEqual(R.pullRequestRunnerProblems("t", `on:\n  workflow_call:\njobs:\n  a:\n    runs-on: macos-15\n`), []);
  // ci.yml's rust job: hosted either way, with no repository variable in the expression.
  NodeAssert.deepEqual(R.pullRequestRunnerProblems("t", workflow("  a:\n    runs-on: ${{ github.event.repository.private && 'ubuntu-24.04-8core' || 'ubuntu-24.04' }}\n")), []);
  NodeAssert.equal(R.pullRequestRunnerProblems("t", workflow("  a:\n    if: github.event.pull_request.head.repo.full_name == github.repository\n    runs-on: mini\n")).length, 1);
  NodeAssert.equal(R.pullRequestRunnerProblems("t", `on:\n  pull_request_target:\njobs:\n  a:\n    runs-on: mini\n`).length, 1);
  NodeAssert.equal(R.pullRequestRunnerProblems("t", `on: [push, pull_request]\njobs:\n  a:\n    runs-on: mini\n`).length, 1);
  // GitHub's macOS 27 image is named after its Xcode: exactly xcode-27, no other xcode-* label.
  NodeAssert.deepEqual(R.pullRequestRunnerProblems("t", workflow("  a:\n    runs-on: xcode-27\n")), []);
  for (const label of ["xcode-26", "xcode-27-large", "xcode-latest", "xcode"]) {
    NodeAssert.equal(R.pullRequestRunnerProblems("t", workflow(`  a:\n    runs-on: ${label}\n`)).length, 1, label);
  }
  // Allowed: hosted labels, the main-only self-hosted job, and workflows without pull requests.
  NodeAssert.deepEqual(R.pullRequestRunnerProblems("t", workflow("  a:\n    runs-on: macos-15\n  b:\n    runs-on: [ubuntu-24.04]\n  c:\n    if: github.event_name != 'pull_request'\n    runs-on: [conn-mac-release]\n")), []);
  NodeAssert.deepEqual(R.pullRequestRunnerProblems("t", `on:\n  push:\n    tags: [x]\njobs:\n  a:\n    runs-on: [conn-mac-release]\n`), []);

  // The reviewed self-hosted macOS (orbit-nick) and Linux (orbit-linux) CI routing exceptions are
  // never treated as GitHub-hosted labels or expressions, and are scoped strictly to their exact
  // (workflow, job, runsOn, trigger) tuples.
  const reviewedList = R.REVIEWED_PR_SELF_HOSTED_RUNS_ON;
  NodeAssert.equal(reviewedList.length, 15);
  NodeAssert.equal(R.hostedRunsOn("orbit-mini-vm"), false);
  NodeAssert.equal(R.hostedRunsOn("[orbit-mini-vm]"), false);
  NodeAssert.equal(R.hostedRunsOn("orbit-nick"), false);
  NodeAssert.equal(R.hostedRunsOn("[orbit-nick]"), false);
  NodeAssert.equal(R.hostedRunsOn("orbit-studio"), false);
  NodeAssert.equal(R.hostedRunsOn("[orbit-studio]"), false);
  NodeAssert.equal(R.hostedRunsOn("orbit-linux"), false);
  NodeAssert.equal(R.hostedRunsOn("[orbit-linux]"), false);

  const callable = (job) => `name: x\non:\n  workflow_call:\n  workflow_dispatch:\njobs:\n${job}`;
  for (const reviewed of reviewedList) {
    const isLinux = reviewed.runsOn.includes("'orbit-linux'");
    const isStudio = reviewed.runsOn.includes("'orbit-studio'");
    const flagVar = isLinux ? "ORBIT_LINUX_CI_ENABLED" : "ORBIT_NICK_CI_ENABLED";
    const otherFlagVar = isLinux ? "ORBIT_NICK_CI_ENABLED" : "ORBIT_MINI_VM_ENABLED";
    const runnerLabel = isLinux ? "orbit-linux" : (isStudio ? "orbit-studio" : "orbit-nick");
    const otherRunnerLabel = isLinux ? "orbit-nick" : "orbit-mini-vm";
    NodeAssert.equal(R.hostedRunsOn(reviewed.runsOn), false, reviewed.workflow);
    const makeDoc = (jobName = reviewed.job, expr = reviewed.runsOn) =>
      (reviewed.allowWorkflowCall ? callable : workflow)(`  ${jobName}:\n    runs-on: ${expr}\n`);
    NodeAssert.deepEqual(R.pullRequestRunnerProblems(reviewed.workflow, makeDoc()), [], `${reviewed.workflow} ${reviewed.job}`);
    // Still reported as a self-hosted job.
    NodeAssert.deepEqual(R.selfHostedJobs(makeDoc()), [reviewed.job], `${reviewed.workflow} ${reviewed.job}`);
    // Refused: raw custom label, self-hosted array, or caller/needs-derived label on the approved job.
    for (const raw of [
      "orbit-mini-vm",
      "[orbit-mini-vm]",
      "[self-hosted, orbit-mini-vm]",
      "orbit-nick",
      "[orbit-nick]",
      "[self-hosted, orbit-nick]",
      "orbit-linux",
      "[orbit-linux]",
      "[self-hosted, orbit-linux]",
      "${{ vars.ORBIT_MINI_VM_RUNNER }}",
      "${{ inputs.runner }}",
      "${{ needs.plan.outputs.runner }}",
    ]) {
      NodeAssert.equal(R.pullRequestRunnerProblems(reviewed.workflow, makeDoc(reviewed.job, raw)).length, 1, `${reviewed.workflow} ${raw}`);
    }
    // Refused: exact expression copied to an unapproved job in the same workflow.
    for (const otherJob of ["plan", "lint", "verdict", "required", "publish", "checks", "attest-station", "verify-station", "other"]) {
      if (otherJob === reviewed.job) continue;
      NodeAssert.equal(R.pullRequestRunnerProblems(reviewed.workflow, makeDoc(otherJob)).length, 1, `${reviewed.workflow} ${otherJob}`);
    }
    // Refused: exact expression copied to an unapproved workflow.
    for (const otherWorkflow of [
      "t",
      ".github/workflows/other.yml",
      ".github/workflows/conn-server-release.yml",
      "conn/.github/workflows/ci.yml",
    ]) {
      NodeAssert.equal(R.pullRequestRunnerProblems(otherWorkflow, makeDoc()).length, 1, `${reviewed.workflow} -> ${otherWorkflow}`);
    }
    // Refused: swapping runner/flag expression onto the wrong approved job.
    for (const other of reviewedList) {
      if (other.runsOn === reviewed.runsOn) continue;
      NodeAssert.equal(
        R.pullRequestRunnerProblems(reviewed.workflow, makeDoc(reviewed.job, other.runsOn)).length,
        1,
        `${reviewed.workflow} ${reviewed.job} with ${other.workflow} ${other.job} expr`,
      );
    }
    // Refused: pull_request_target on any approved workflow, workflow_call on ci.yml, direct pull_request on callable workflows.
    const forbiddenTriggers = reviewed.allowWorkflowCall ? ["pull_request_target", "pull_request"] : ["pull_request_target", "workflow_call"];
    for (const trigger of forbiddenTriggers) {
      const badTrigger = `on:\n  ${trigger}:\njobs:\n  ${reviewed.job}:\n    runs-on: ${reviewed.runsOn}\n`;
      NodeAssert.equal(R.pullRequestRunnerProblems(reviewed.workflow, badTrigger).length, 1, `${reviewed.workflow} ${trigger}`);
    }
    // Refused: altered expressions on each approved (workflow, job).
    const alteredList = [
      reviewed.runsOn.replace("hardimpactdev/orbit", "other/orbit"),
      reviewed.runsOn.replace(`vars.${flagVar} == 'true' && `, ""),
      reviewed.runsOn.replace(flagVar, otherFlagVar),
      reviewed.runsOn.replace("&& !endsWith(github.actor, '[bot]') ", ""),
      reviewed.runsOn.replace("|| github.event.pull_request.author_association == 'COLLABORATOR'", "|| github.event.pull_request.author_association == 'CONTRIBUTOR'"),
      reviewed.runsOn.replace(" && github.actor_id == '18613261'", ""),
      reviewed.runsOn.replace(" && github.triggering_actor == github.actor", ""),
      reviewed.runsOn.replace("github.event.pull_request.user.id == 18613261 && ", ""),
      reviewed.runsOn.replaceAll("18613261", "99999999"),
      reviewed.runsOn.replace(
        "github.event.pull_request.user.id == 18613261 && github.actor_id == '18613261' && github.triggering_actor == github.actor",
        "github.event.pull_request.user.login == github.actor && github.triggering_actor == github.actor",
      ),
      reviewed.runsOn.replace("&& github.event.pull_request.head.repo.full_name == 'hardimpactdev/orbit' ", ""),
      reviewed.runsOn.replace("|| (github.event_name == 'pull_request' && github.event.pull_request.head.repo.full_name == 'hardimpactdev/orbit' && ((github.event.pull_request.user.type == 'Bot'", "|| (github.event_name == 'pull_request' && ((github.event.pull_request.user.type == 'Bot'"),
      reviewed.runsOn.replace("|| (github.event_name == 'pull_request' && github.event.pull_request.head.repo.full_name == 'hardimpactdev/orbit' && ((github.event.pull_request.user.type == 'Bot'", "|| ((github.event_name == 'pull_request' || github.event_name == 'push') && github.event.pull_request.head.repo.full_name == 'hardimpactdev/orbit' && ((github.event.pull_request.user.type == 'Bot'"),
      reviewed.runsOn.replace("github.event.pull_request.user.type == 'Bot' && ", ""),
      reviewed.runsOn.replace("&& github.event.pull_request.user.login == 'orbit-nckrtl[bot]' ", ""),
      reviewed.runsOn.replace(" && github.event.pull_request.user.id == 331678173", ""),
      reviewed.runsOn.replace("github.actor == 'orbit-nckrtl[bot]' && ", ""),
      reviewed.runsOn.replace("&& github.actor_id == '331678173' ", ""),
      reviewed.runsOn.replace("&& (github.triggering_actor == 'orbit-nckrtl[bot]' || github.triggering_actor == 'nckrtl') ", ""),
      reviewed.runsOn.replace("&& github.event.sender.type == 'Bot' && github.event.sender.login == 'orbit-nckrtl[bot]' ", "&& github.event.sender.login == 'orbit-nckrtl[bot]' "),
      reviewed.runsOn.replace("&& github.event.sender.login == 'orbit-nckrtl[bot]' ", ""),
      reviewed.runsOn.replace(" && github.event.sender.id == 331678173", ""),
      reviewed.runsOn.replaceAll("331678173", "5011494"),
      reviewed.runsOn.replaceAll("331678173", "164772419"),
      reviewed.runsOn.replaceAll("orbit-nckrtl[bot]", "dependabot[bot]"),
      // Merge queue bot push & merge_group mutants
      reviewed.runsOn.replace(
        "|| (github.event_name == 'push' && github.ref == 'refs/heads/main' && github.actor == 'github-merge-queue[bot]'",
        "|| ((github.event_name == 'push' || github.event_name == 'merge_group') && github.ref == 'refs/heads/main' && github.actor == 'github-merge-queue[bot]'",
      ),
      reviewed.runsOn.replace(
        "|| (github.event_name == 'push' && github.ref == 'refs/heads/main' && github.actor == 'github-merge-queue[bot]'",
        "|| (github.event_name == 'push' && github.actor == 'github-merge-queue[bot]'",
      ),
      reviewed.runsOn.replace(
        "|| (github.event_name == 'merge_group' && startsWith(github.ref, 'refs/heads/gh-readonly-queue/main/pr-') && github.actor_id == '18613261')",
        "|| (github.event_name == 'merge_group' && startsWith(github.ref, 'refs/heads/gh-readonly-queue/main/pr-'))",
      ),
      reviewed.runsOn.replace(
        "|| (github.event_name == 'merge_group' && startsWith(github.ref, 'refs/heads/gh-readonly-queue/main/pr-') && github.actor_id == '18613261')",
        "|| (github.event_name == 'merge_group' && github.actor_id == '18613261')",
      ),
      reviewed.runsOn.replace(
        "|| (github.event_name == 'merge_group' && startsWith(github.ref, 'refs/heads/gh-readonly-queue/main/pr-') && github.actor == 'orbit-nckrtl[bot]'",
        "|| (github.event_name == 'merge_group' && github.actor == 'orbit-nckrtl[bot]'",
      ),
      reviewed.runsOn.replace("&& github.actor == 'github-merge-queue[bot]' ", ""),
      reviewed.runsOn.replace("&& github.actor_id == '118344674' ", ""),
      reviewed.runsOn.replace("&& (github.triggering_actor == 'github-merge-queue[bot]' || github.triggering_actor == 'nckrtl') ", ""),
      reviewed.runsOn.replace("&& github.event.sender.type == 'Bot' && github.event.sender.login == 'github-merge-queue[bot]' ", "&& github.event.sender.login == 'github-merge-queue[bot]' "),
      reviewed.runsOn.replace("&& github.event.sender.login == 'github-merge-queue[bot]' ", ""),
      reviewed.runsOn.replace(" && github.event.sender.id == 118344674", ""),
      reviewed.runsOn.replaceAll("118344674", "118344675"),
      reviewed.runsOn.replaceAll("github-merge-queue[bot]", "github-actions[bot]"),
      reviewed.runsOn.replace("github.event_name == 'push'", "(github.event_name == 'push' || github.event_name == 'merge_group')"),
      reviewed.runsOn.replace(`'${runnerLabel}'`, `'${otherRunnerLabel}'`),
      reviewed.runsOn.replace(`'${runnerLabel}'`, "'other-vm'"),
    ];
    for (const bot of ["orbit-nckrtl[bot]", "github-merge-queue[bot]"]) {
      const trigger = `github.triggering_actor == '${bot}' || github.triggering_actor == 'nckrtl'`;
      for (const other of ["github.triggering_actor == 'other-user'", "github.triggering_actor != ''", "!endsWith(github.triggering_actor, '[bot]')"]) {
        alteredList.push(reviewed.runsOn.replace(trigger, `github.triggering_actor == '${bot}' || ${other}`));
      }
    }
    for (const altered of alteredList) {
      NodeAssert.notEqual(altered, reviewed.runsOn, reviewed.workflow);
      NodeAssert.equal(R.pullRequestRunnerProblems(reviewed.workflow, makeDoc(reviewed.job, altered)).length, 1, `${reviewed.workflow}: ${altered}`);
    }
  }

  // The two conn-server-release.yml self-hosted expressions are never treated as hosted and are
  // always rejected on any pull_request / pull_request_target / workflow_call workflow.
  NodeAssert.equal(R.REVIEWED_RELEASE_SELF_HOSTED_RUNS_ON.length, 2);
  for (const reviewed of R.REVIEWED_RELEASE_SELF_HOSTED_RUNS_ON) {
    NodeAssert.equal(R.hostedRunsOn(reviewed.runsOn), false, `${reviewed.workflow} ${reviewed.job}`);
    NodeAssert.equal(
      R.pullRequestRunnerProblems(reviewed.workflow, workflow(`  ${reviewed.job}:\n    runs-on: ${reviewed.runsOn}\n`)).length,
      1,
      `PR trigger must reject release expression for ${reviewed.job}`,
    );
    NodeAssert.equal(
      R.pullRequestRunnerProblems(reviewed.workflow, callable(`  ${reviewed.job}:\n    runs-on: ${reviewed.runsOn}\n`)).length,
      1,
      `workflow_call must reject release expression for ${reviewed.job}`,
    );
  }
  NodeAssert.equal(R.REVIEWED_MAIN_LINUX_RELEASE_RUNS_ON.length, 1);
  for (const reviewed of R.REVIEWED_MAIN_LINUX_RELEASE_RUNS_ON) {
    NodeAssert.equal(R.hostedRunsOn(reviewed.runsOn), false, `${reviewed.workflow} ${reviewed.job}`);
    NodeAssert.match(reviewed.runsOn, /github\.event_name == 'push' && github\.ref == 'refs\/heads\/main'/);
    NodeAssert.match(reviewed.runsOn, /vars\.ORBIT_LINUX_RELEASE_CI_ENABLED == 'true'/);
    NodeAssert.match(reviewed.runsOn, /'orbit-linux-release' \|\| 'ubuntu-24\.04'/);
    NodeAssert.equal(
      R.pullRequestRunnerProblems(reviewed.workflow, callable(`  ${reviewed.job}:\n    runs-on: ${reviewed.runsOn}\n`)).length,
      1,
      `workflow_call must reject main Linux release expression for ${reviewed.job}`,
    );
  }
});

test("workflows: only the owner can rerun a verified app PR on a self-hosted runner", () => {
  const expressions = new Set();
  for (const reviewed of R.REVIEWED_PR_SELF_HOSTED_RUNS_ON) {
    const { job, runsOn } = reviewed;
    const isLinux = runsOn.includes("'orbit-linux'");
    const isStudio = runsOn.includes("'orbit-studio'");
    const trusted = isLinux ? "orbit-linux" : (isStudio ? "orbit-studio" : "orbit-nick");
    const fallback = isLinux ? "ubuntu-24.04" : "xcode-27";
    expressions.add(runsOn);
    // All other checks pass for a verified same-repo app PR. Read its trigger alternatives
    // and runner labels from the reviewed expression, independently of the merge queue.
    const triggers = runsOn.match(/github\.actor_id == '331678173' && \(github\.triggering_actor == '([^']+)' \|\| github\.triggering_actor == '([^']+)'\) && github\.event\.sender\.type/);
    const labels = runsOn.match(/&& '([^']+)' \|\| '([^']+)' \}\}$/);
    NodeAssert.ok(triggers && labels, job);
    for (const [actor, expected] of [
      ["orbit-nckrtl[bot]", trusted],
      ["nckrtl", trusted],
      ["maintainer", fallback],
      ["github-merge-queue[bot]", fallback],
    ]) {
      NodeAssert.equal(triggers.slice(1).includes(actor) ? labels[1] : labels[2], expected, `${job} ${actor}`);
    }
  }
  NodeAssert.equal(expressions.size, 11);
});

/** Every workflow file above this folder, by its path from the repository that holds it. */
function workflowFiles() {
  return workflowFolders().flatMap((folder) => NodeFS.readdirSync(folder).filter((f) => /\.ya?ml$/.test(f)).map((f) => NodePath.join(folder, f)));
}
const rel = (file) => NodePath.relative(NodePath.resolve(here, "../../../../.."), file);

/**
 * The only jobs allowed on a runner that is not GitHub-hosted:
 * - Orbit's nightly Core YAML job (schedule and manual runs on main, an isolated task runner that
 *   is not the signing Mac, contents: read only);
 * - The seven reviewed macOS CI/build opt-in jobs under `REVIEWED_PR_SELF_HOSTED_RUNS_ON`
 *   (`ORBIT_NICK_CI_ENABLED` -> `orbit-nick`):
 *   - `.github/workflows/ci.yml` `macos-agent`,
 *   - `.github/workflows/ci.yml` `release-agent-darwin`,
 *   - `.github/workflows/macos-ipc.yml` `swift`,
 *   - `.github/workflows/conn-gpui-checks.yml` `macos`,
 *   - `.github/workflows/conn-ios-checks.yml` `apple`,
 *   - `.github/workflows/apple-signing-inputs.yml` `build-station`,
 *   - `.github/workflows/apple-signing-inputs.yml` `build-commander`;
 * - The two reviewed `conn-server-release.yml` macOS jobs under
 *   `REVIEWED_RELEASE_SELF_HOSTED_RUNS_ON` (`ORBIT_NICK_CI_ENABLED` -> `orbit-nick`):
 *   - `.github/workflows/conn-server-release.yml` `macos`,
 *   - `.github/workflows/conn-server-release.yml` `verify-signed`.
 * None runs on the signing Mac, none uses secrets, and no workflow names `conn-mac-release`.
 * Attest/draft/intake/publish jobs and all Linux jobs stay GitHub-hosted for every event.
 */
const SELF_HOSTED_ALLOWED = new Set([
  ".github/workflows/core-yaml-nightly.yml upgrade",
  ".github/workflows/ci.yml release-binaries",
  ".github/workflows/ci.yml release-agent-darwin",
  ".github/workflows/ci.yml rust",
  ".github/workflows/ci.yml rust-clippy",
  ".github/workflows/ci.yml nats",
  ".github/workflows/conn-gpui-checks.yml core",
  ".github/workflows/conn-gpui-checks.yml macos",
  ".github/workflows/conn-ios-checks.yml bindings",
  ".github/workflows/conn-ios-checks.yml apple",
  ".github/workflows/conn-server-checks.yml check",
  ".github/workflows/conn-server-ci.yml musl",
  ".github/workflows/conn-checks.yml api",
  ".github/workflows/conn-checks.yml contracts",
  ".github/workflows/apple-signing-inputs.yml build-station",
  ".github/workflows/apple-signing-inputs.yml build-commander",
  ".github/workflows/apple-signing-inputs.yml build-orbit",
  ".github/workflows/conn-server-release.yml macos",
  ".github/workflows/conn-server-release.yml verify-signed",
]);

test("workflows: no self-hosted job outside the reviewed list; attest/draft/intake/publish/release-Linux stay hosted", () => {
  const found = [];
  for (const file of workflowFiles()) {
    const text = NodeFS.readFileSync(file, "utf8");
    const path = rel(file);
    const selfHosted = R.selfHostedJobs(text);
    for (const job of selfHosted) found.push(`${path} ${job}`);
    if (NodePath.basename(file) === "conn-gpui-checks.yml") NodeAssert.deepEqual(selfHosted, ["core", "macos"], path);
    if (NodePath.basename(file) === "conn-ios-checks.yml") NodeAssert.deepEqual(selfHosted, ["bindings", "apple"], path);
    if (NodePath.basename(file) === "conn-server-checks.yml") NodeAssert.deepEqual(selfHosted, ["check"], path);
    if (NodePath.basename(file) === "conn-server-ci.yml") NodeAssert.deepEqual(selfHosted, ["musl"], path);
    if (NodePath.basename(file) === "conn-checks.yml") NodeAssert.deepEqual(selfHosted, ["api", "contracts"], path);
    if (NodePath.basename(file) === "macos-ipc.yml") NodeAssert.deepEqual(selfHosted, [], path);
    if (NodePath.basename(file) === "apple-signing-inputs.yml") NodeAssert.deepEqual(selfHosted, ["build-station", "build-commander", "build-orbit"], path);
    if (NodePath.basename(file) === "conn-server-release.yml") NodeAssert.deepEqual(selfHosted, ["macos", "verify-signed"], path);
    NodeAssert.ok(!/conn-mac-release/.test(text.split("\n").filter((l) => !/^\s*#/.test(l)).join("\n")), `${path} names the signing Mac's runner`);
  }
  for (const job of found) NodeAssert.ok(SELF_HOSTED_ALLOWED.has(job), `self-hosted job not in the reviewed list: ${job}`);
  for (const reviewed of [...R.REVIEWED_PR_SELF_HOSTED_RUNS_ON, ...R.REVIEWED_MAIN_LINUX_RELEASE_RUNS_ON, ...R.REVIEWED_RELEASE_SELF_HOSTED_RUNS_ON]) {
    if (workflowFiles().some((f) => rel(f) === reviewed.workflow)) {
      NodeAssert.ok(
        found.includes(`${reviewed.workflow} ${reviewed.job}`),
        `${reviewed.workflow} ${reviewed.job} must remain classified as non-hosted`,
      );
      const wfText = NodeFS.readFileSync(NodePath.resolve(here, "../../../../..", reviewed.workflow), "utf8");
      const parsed = new Map(R.workflowJobs(wfText).map((j) => [j.job, j]));
      NodeAssert.equal(parsed.get(reviewed.job)?.runsOn, reviewed.runsOn, `${reviewed.workflow} ${reviewed.job} runs-on`);
      const jobMatch = new RegExp(`^ {2}${reviewed.job}:\\n([\\s\\S]*?)(?=^ {2}[A-Za-z0-9_-]+:|(?![\\s\\S]))`, "m").exec(wfText);
      NodeAssert.ok(jobMatch, `${reviewed.workflow} missing job block ${reviewed.job}`);
      const jobBlock = jobMatch[1];
      const resetIdx = jobBlock.indexOf("- name: Reset self-hosted workspace");
      const checkoutIdx = jobBlock.indexOf("uses: actions/checkout@");
      NodeAssert.ok(resetIdx !== -1, `${reviewed.workflow} ${reviewed.job} must reset self-hosted workspace before checkout`);
      NodeAssert.ok(checkoutIdx !== -1 && resetIdx < checkoutIdx, `${reviewed.workflow} ${reviewed.job} reset must precede actions/checkout`);
      const resetSlice = jobBlock.slice(resetIdx, checkoutIdx);
      NodeAssert.match(resetSlice, /if:\s*runner\.environment != 'github-hosted'/);
      NodeAssert.match(resetSlice, /working-directory:\s*\$\{\{\s*runner\.temp\s*\}\}/);
    }
  }
});

test("workflows: the release workflow's job names, environments and write separation", () => {
  const file = workflowFiles().find((f) => rel(f) === ".github/workflows/conn-server-release.yml");
  if (file === undefined) return; // nckrtl/conn alone has no Orbit release workflow.
  const text = NodeFS.readFileSync(file, "utf8");
  const jobs = new Map(R.workflowJobs(text).map((j) => [j.job, j]));
  for (const [key, name] of Object.entries({ macos: R.JOBS.macos, attest: R.JOBS.attest, draft: R.JOBS.draft, "signed-intake": R.JOBS.intake })) {
    NodeAssert.equal(jobs.get(key)?.name, name, `job ${key}`);
  }
  NodeAssert.deepEqual(R.selfHostedJobs(text), ["macos", "verify-signed"]);
  // Each job's block: an environment only on the two approval jobs, and no job holds both
  // contents: write and an id-token.
  const blocks = text.split(/\n(?= {2}[a-z-]+:\n)/);
  for (const block of blocks.slice(1)) {
    const job = /^ {2}([a-z-]+):/.exec(block)?.[1];
    NodeAssert.equal(/^ {4}environment: conn-server-release$/m.test(block), job === "draft" || job === "signed-intake", `environment on ${job}`);
    NodeAssert.ok(!(/^ {6}contents: write$/m.test(block) && /^ {6}id-token: write$/m.test(block)), `${job} holds contents: write and id-token: write`);
  }
});

test("workflows: the release scripts the workflows and the README run are executable", () => {
  for (const script of ["sign-macos.sh", "verify-signed.sh", "verify-release.sh", "preflight.sh"]) {
    NodeAssert.ok(NodeFS.statSync(NodePath.join(here, script)).mode & 0o111, `${script} is not executable`);
  }
});

test("the documented git archive installs the signer and its dependencies at the install root", (t) => {
  const root = NodePath.resolve(here, "../../../../..");
  if (!NodeFS.existsSync(NodePath.join(root, ".github/workflows/conn-server-release.yml"))) return t.skip("Orbit release only");
  const readme = NodeFS.readFileSync(NodePath.join(here, "README.md"), "utf8");
  const archive = /git -C <trusted clone> archive <commit> (\S+) \\\n\s*\| sudo tar -x --strip-components (\d+) -C \/usr\/local\/libexec\/conn-server-signer/.exec(readme);
  NodeAssert.ok(archive, "expected the signer install command");
  const dir = NodeFS.mkdtempSync(NodePath.join(NodeOS.tmpdir(), "conn-archive-"));
  t.after(() => NodeFS.rmSync(dir, { recursive: true, force: true }));
  const env = { PATH: "/usr/bin:/bin", HOME: dir, GIT_CONFIG_GLOBAL: "/dev/null", GIT_CONFIG_NOSYSTEM: "1", GIT_NO_LAZY_FETCH: "1",
    GIT_AUTHOR_NAME: "t", GIT_AUTHOR_EMAIL: "t@example.invalid", GIT_COMMITTER_NAME: "t", GIT_COMMITTER_EMAIL: "t@example.invalid" };
  const git = (...args) => execFileSync("git", args, { env }).toString().trim();
  // The documented command runs on a full trusted clone. Hosted CI has a blob-less sparse checkout, where
  // archiving HEAD reads blobs outside the path (the in-tree attributes) that it never fetched. So a scratch
  // repository borrows this checkout's objects and commits HEAD's tree for the documented path at the same
  // place, then runs the documented archive on it: no fetch, no unrelated blob, and a missing object fails.
  const path = archive[1];
  const repo = NodePath.join(dir, "repo");
  git("init", "-q", "--bare", repo);
  const objects = NodePath.join(git("-C", root, "rev-parse", "--path-format=absolute", "--git-common-dir"), "objects");
  NodeFS.writeFileSync(NodePath.join(repo, "objects/info/alternates"), objects + "\n");
  let tree = git("-C", root, "rev-parse", `HEAD:${path}`);
  for (const name of path.split("/").reverse()) {
    tree = execFileSync("git", ["-C", repo, "mktree"], { env, input: `040000 tree ${tree}\t${name}\n` }).toString().trim();
  }
  const commit = git("-C", repo, "commit-tree", tree, "-m", "the documented signer path");
  const install = NodePath.join(dir, "install");
  NodeFS.mkdirSync(install);
  const input = execFileSync("git", ["-C", repo, "archive", commit, path], { env });
  execFileSync("tar", ["-x", "--strip-components", archive[2], "-C", install], { input, env });
  for (const file of ["sign-macos.sh", "verify-signed.sh", "release.mjs", "release-lib.mjs", "preflight_allowed_signers"]) {
    const stat = NodeFS.statSync(NodePath.join(install, file));
    NodeAssert.ok(stat.isFile(), file);
    if (file.endsWith(".sh")) NodeAssert.ok(stat.mode & 0o111, file);
    NodeAssert.ok(NodeFS.readFileSync(NodePath.join(install, file)).equals(execFileSync("git", ["-C", root, "cat-file", "blob", `HEAD:${path}/${file}`], { env })), `${file} is not the committed file`);
  }
});

test("signed intake stages the app only when both Linux files match the build", (t) => {
  const file = workflowFiles().find((f) => rel(f) === ".github/workflows/conn-server-release.yml");
  if (!file) return t.skip("Orbit release only");
  // Run the rest of the real intake step after the draft download and metadata checks.
  const workflow = NodeFS.readFileSync(file, "utf8");
  const tail = /--dir draft \| tee -a "\$GITHUB_STEP_SUMMARY"\n([\s\S]*?)\n\n/.exec(workflow);
  NodeAssert.ok(tail, "expected the signed intake step");
  const dir = NodeFS.mkdtempSync(NodePath.join(NodeOS.tmpdir(), "conn-intake-"));
  t.after(() => NodeFS.rmSync(dir, { recursive: true, force: true }));
  const linux = "linux.tar.gz", app = "app.zip";
  for (const sub of ["built", "draft"]) NodeFS.mkdirSync(NodePath.join(dir, sub));
  NodeFS.writeFileSync(NodePath.join(dir, "draft", app), "app");
  NodeFS.writeFileSync(NodePath.join(dir, "draft", app + ".sha256"), R.sha256(Buffer.from("app")) + "  " + app + "\n");
  for (const mismatch of [linux, linux + ".sha256", null]) {
    for (const name of [linux, linux + ".sha256"]) {
      NodeFS.writeFileSync(NodePath.join(dir, "built", name), "built");
      NodeFS.writeFileSync(NodePath.join(dir, "draft", name), mismatch === name ? "changed" : "built");
    }
    const result = spawnSync("bash", ["-e", "-o", "pipefail", "-c", tail[1]], { cwd: dir, env: { PATH: "/usr/bin:/bin", linux, app }, encoding: "utf8" });
    NodeAssert.equal(result.status, mismatch ? 1 : 0, result.stderr);
    for (const name of [app, app + ".sha256"]) NodeAssert.equal(NodeFS.existsSync(NodePath.join(dir, "signed", name)), !mismatch);
  }
});

// ---- the Linux Agent Station on builds-main ---------------------------------------------------
// station-linux.yml (main) and station-linux-build.yml (shared with ci.yml's pull request check):
// the release Linux job's pins, hosted runners, pinned actions, no persisted credentials, write
// access only where the pair is published or pruned, and the consumer's job name.

const ROOT_WORKFLOWS = NodePath.resolve(here, "../../../../../.github/workflows");
const stationFile = (name) => NodeFS.readFileSync(NodePath.join(ROOT_WORKFLOWS, name), "utf8");

/** `{ job: its block }` of a workflow's `jobs:`, by two-space indentation. */
function jobBlocks(text) {
  const blocks = {};
  let current = null;
  let inJobs = false;
  for (const line of text.split("\n")) {
    if (line.startsWith("jobs:")) { inJobs = true; continue; }
    if (inJobs && /^\S/.test(line) && !line.startsWith("#")) inJobs = false;
    const job = inJobs && /^ {2}([A-Za-z0-9_-]+):\s*$/.exec(line);
    if (job) { current = job[1]; blocks[current] = []; continue; }
    if (inJobs && current) blocks[current].push(line);
  }
  return Object.fromEntries(Object.entries(blocks).map(([name, lines]) => [name, lines.join("\n")]));
}

const envValue = (text, key) => new RegExp(`^ {2}${key}: "([^"]+)"`, "m").exec(text)?.[1];

test("station: the shared build reuses the release Linux job's pins and locked steps", { skip: !NodeFS.existsSync(ROOT_WORKFLOWS) && "not in the Orbit monorepo" }, () => {
  const build = stationFile("station-linux-build.yml");
  const release = stationFile("conn-server-release.yml");
  NodeAssert.equal(envValue(build, "RUST_TOOLCHAIN"), "1.99.1");
  NodeAssert.equal(envValue(build, "RUST_TOOLCHAIN"), envValue(release, "RUST_TOOLCHAIN"));
  NodeAssert.match(NodeFS.readFileSync(NodePath.join(here, "../../rust-toolchain.toml"), "utf8"), /channel = "1\.99\.1"/);
  NodeAssert.equal(envValue(build, "NODE_VERSION"), "26.12.1");
  NodeAssert.equal(envValue(build, "NODE_VERSION"), envValue(release, "NODE_VERSION"));
  const buildJobs = jobBlocks(build);
  const archive = buildJobs.archive;
  const reproduce = buildJobs.reproduce;
  const linux = jobBlocks(release).linux;
  for (const line of ["targets: x86_64-unknown-linux-musl", "sudo apt-get update -q && sudo apt-get install -y -q musl-tools",
    "/contracts/gateway-operations/", "/contracts/github-pr/", "/conn/apps/server/"]) {
    NodeAssert.ok(archive.includes(line), line);
    NodeAssert.ok(reproduce.includes(line), line);
    NodeAssert.ok(linux.includes(line), line);
  }
  // conn-server no longer builds orbit-target-notices (managed mode removed in 2D-3).
  for (const block of [archive, reproduce, linux]) {
    NodeAssert.ok(!block.includes("/contracts/target-notices/"));
  }
  for (const action of ["actions/checkout@", "dtolnay/rust-toolchain@", "actions/setup-node@"]) {
    const pin = (text) => new RegExp(`uses: (${action.replace(/[/@]/g, "\\$&")}[0-9a-f]{40})`).exec(text)?.[1];
    NodeAssert.equal(pin(archive), pin(linux), action);
    NodeAssert.equal(pin(reproduce), pin(linux), action);
  }
  NodeAssert.match(archive, /cargo metadata --locked --no-deps/);
  NodeAssert.match(reproduce, /cargo metadata --locked --no-deps/);
  // Both parallel clean VMs build at one absolute target path (OUT_DIR is in the binary), verified empty.
  NodeAssert.equal(build.match(/CARGO_TARGET_DIR="\$RUNNER_TEMP\/target" node tools\/release-tarball\.mjs --platform linux-x64/g)?.length, 2);
  NodeAssert.doesNotMatch(build, /target-[ab]/);
  NodeAssert.doesNotMatch(archive, /--binary/);
  NodeAssert.doesNotMatch(reproduce, /--binary/);
  NodeAssert.match(archive, /git log -1 --format=%ct HEAD/);
  NodeAssert.match(reproduce, /git log -1 --format=%ct HEAD/);
  NodeAssert.match(build, /CARGO_INCREMENTAL: 0/);
  NodeAssert.match(archive, /printf '%s {2}%s\\n' "\$digest" "\$archive"/);
  NodeAssert.match(archive, /archive="orbit-station-\$GITHUB_SHA-linux-x86_64\.tar\.gz"/);
  // The packager's sdk-host install is npm ci from the lockfile with a fresh cache per build.
  const tarball = NodeFS.readFileSync(NodePath.join(here, "../release-tarball.mjs"), "utf8");
  NodeAssert.match(tarball, /run\("npm", \["ci", "--omit=dev", "--omit=optional", "--ignore-scripts"/);
  NodeAssert.match(tarball, /npm_config_cache: NodePath\.join\(work, "npm-cache"\)/);
  NodeAssert.match(tarball, /SOURCE_DATE_EPOCH/);
});

test("station: hosted runners, pinned actions, no persisted credentials, writes only to publish and prune", { skip: !NodeFS.existsSync(ROOT_WORKFLOWS) && "not in the Orbit monorepo" }, () => {
  for (const name of ["station-linux.yml", "station-linux-build.yml"]) {
    const text = stationFile(name);
    NodeAssert.doesNotMatch(text, /self-hosted|orbit-nick|orbit-mini|secrets\./, name);
    for (const runsOn of text.matchAll(/runs-on: (.+)/g)) NodeAssert.equal(runsOn[1].trim(), "ubuntu-24.04", name);
    for (const uses of text.matchAll(/uses: (\S+)/g)) {
      if (uses[1].startsWith("./")) NodeAssert.equal(uses[1], "./.github/workflows/station-linux-build.yml");
      else NodeAssert.match(uses[1], /^[\w.-]+\/[\w.-]+(?:\/[\w.-]+)?@[0-9a-f]{40}$/, `${name}: ${uses[1]}`);
    }
    const checkouts = [...text.matchAll(/uses: actions\/checkout@/g)].length;
    NodeAssert.ok(checkouts > 0);
    NodeAssert.equal([...text.matchAll(/persist-credentials: false/g)].length, checkouts, name);
  }
  const station = stationFile("station-linux.yml");
  const jobs = jobBlocks(station);
  NodeAssert.deepEqual(Object.keys(jobs), ["plan", "checks", "build", "publish", "verify", "prune"]);
  NodeAssert.match(jobs.checks, /github\.py station-checks "\$GITHUB_SHA"/);
  NodeAssert.doesNotMatch(jobs.checks, /contents: write/);
  NodeAssert.match(station, /^permissions: \{\}$/m);
  for (const [job, block] of Object.entries(jobs)) {
    NodeAssert.equal(/contents: write/.test(block), job === "publish" || job === "prune", job);
  }
  NodeAssert.doesNotMatch(stationFile("station-linux-build.yml"), /contents: write/);
  NodeAssert.match(jobs.verify, /^ {4}name: Verify Linux Station archive$/m);
  NodeAssert.doesNotMatch(jobs.verify, /GH_TOKEN|github\.token/);
  NodeAssert.match(jobs.verify, /releases\/download\/builds-main\/\$name/);
  NodeAssert.match(jobs.verify, /tools\/release\/station-verify\.sh "\$RUNNER_TEMP\/download" "\$GITHUB_SHA" "\$VERSION" "\$SHA256"/);
  NodeAssert.match(station, /^on:\n {2}push:\n {4}branches: \[main\]\n/m);
  NodeAssert.doesNotMatch(station, /^concurrency:/m);
});

test("station: the verifier and the commands the workflows run exist", () => {
  const verify = NodePath.join(here, "station-verify.sh");
  NodeAssert.ok(NodeFS.statSync(verify).mode & 0o100, "station-verify.sh is executable");
  const text = NodeFS.readFileSync(verify, "utf8");
  for (const piece of ["release.mjs\" check-station", "sha256sum --check --strict", "--version", '"t":"ready"', "@anthropic-ai/claude-agent-sdk", "env -i \"HOME="]) {
    NodeAssert.ok(text.includes(piece), piece);
  }
  const cli = NodeFS.readFileSync(NodePath.join(here, "release.mjs"), "utf8");
  for (const command of ["check-archive", "check-station", "names"]) NodeAssert.match(cli, new RegExp(`case "${command}":`));
});
