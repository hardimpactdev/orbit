/**
 * `orbit proof` in a task copy (docs/cli/proof/proof.mdx#the-run). The pinned CEL evaluates the real guards and runner argv of
 * `proof-fleet-verify` and its batch child, for the intent the Gateway admits for a copy (the fixture ProofVerifyIntentTest checks)
 * and for a task VM. A copy reaches the runner only through `incus exec` and `runuser -u agent` on its Node, runs no VM-only step, and
 * resets its inner fleet before every batch.
 */
import { assert, assertEquals } from "jsr:@std/assert@1.0.19";
import { parse } from "jsr:@std/yaml@1.0.12";
import { environment, type GraphStep, runWorkflow } from "./_support/swamp_workflow.ts";
import { swampExpression } from "./_support/swamp_expression.ts";

type Step = GraphStep & { task: GraphStep["task"] & { inputs?: Record<string, unknown>; workflowIdOrName?: string } };
type Flow = { inputs: { properties: Record<string, unknown>; required: string[] }; jobs: { name: string; steps: Step[] }[] };

const copyIntent = JSON.parse(Deno.readTextFileSync(new URL("fixtures/proof-verify-copy.json", import.meta.url))).intent as Record<string, unknown>;
const { copy: _copy, container: _container, fleet: _fleet, ...withoutCopy } = copyIntent;
const vmIntent = { ...withoutCopy, checkout_path: "/home/orbit/apps/orbit/workspace", restore_first: true, final_restore: true };
const prefix = ["incus", "--project", "orbit-instances-nested", "exec", "--disable-stdin", "--cwd", "/srv/workspace", "instance-2747", "--", "/usr/sbin/runuser", "-u", "agent", "--"];
const plan = "fresh-fleet 0 new-restricted-allow already-applied\ndual-stack 1 family-ipv6";

const read = (name: string) => parse(Deno.readTextFileSync(new URL(`../workflows/workflow-${name}.yaml`, import.meta.url))) as Flow;
const parent = read("proof-fleet-verify");
const child = read("proof-fleet-verify-batch");
const step = (flow: Flow, name: string) => {
    const found = flow.jobs.flatMap((job) => job.steps).find((s) => s.name === name);
    assert(found, `missing step: ${name}`);
    return found;
};
const parentInputs = (intent: Record<string, unknown>) => ({ intent, operation_id: 1n, node_id: 9n, kind: "proof.verify", execution_secrets: {} });
const cel = (value: unknown, context: Record<string, unknown>) => environment.evaluate(swampExpression(String(value)), { run: { id: "run-1" }, ...context });
const sshOf = (s: Step, context: Record<string, unknown>) => {
    const inputs = s.task.inputs!;
    return { sudo: cel(inputs.sudo, context), argv: cel(inputs.argv, context) as string[] };
};

function run(intent: Record<string, unknown>) {
    return runWorkflow("workflow-proof-fleet-verify.yaml", "proof.verify", intent, {
        "Read the runner plan": { outputs: { stdout: plan } },
        plan: { outputs: { stdout: plan } },
    }, () => ({}));
}

Deno.test("a copy reads its plan as agent in the copy, through root on its Node", () => {
    const context = { inputs: parentInputs(copyIntent) };
    assertEquals(sshOf(step(parent, "Read the runner plan"), context), {
        sudo: true,
        argv: [...prefix, "python3", "/srv/workspace/swamp/proof/runner/runner.py", "plan", "--lines", "--file", "/srv/workspace/swamp/proof/firewall/allow.cases.yaml"],
    });
});

Deno.test("the copy prefix is the fixed shape of a copy turn, names from the intent only, and closed stdin", () => {
    // task-copy-turn.yml: incus --project P exec --cwd /srv/workspace NAME -- /usr/sbin/runuser -u agent -- /usr/bin/env -i HOME PATH.
    const turn = Deno.readTextFileSync(new URL("../ansible/task-copy-turn.yml", import.meta.url));
    const words = [...turn.match(/copy_exec: >-\n\s*\{\{ \[([\s\S]*?)\] \}\}/)![1].matchAll(/'([^']*)'|(intent\.runtime\.\w+)/g)]
        .map((m) => m[1] ?? (m[2] === "intent.runtime.project" ? "orbit-instances-nested" : "instance-2747"));
    const turnPrefix = words.slice(0, words.indexOf("/usr/bin/env"));
    // Two fixed differences: stdin is closed, as in the copy check, and the runner keeps the copy's recorded Incus environment
    // (its proxy settings), which `env -i` would drop, because it downloads the pinned Ansible controller and the observer agent.
    assertEquals(prefix.filter((word) => word !== "--disable-stdin"), turnPrefix);
    const named = cel(step(parent, "Read the runner plan").task.inputs!.argv, { inputs: parentInputs(copyIntent) }) as string[];
    assertEquals(named.slice(0, prefix.length), prefix);
});

Deno.test("a task VM keeps its argv and runs them as the SSH user", () => {
    const context = { inputs: parentInputs(vmIntent) };
    const checkout = "/home/orbit/apps/orbit/workspace";
    assertEquals(sshOf(step(parent, "Read the runner plan"), context), {
        sudo: false,
        argv: ["python3", `${checkout}/swamp/proof/runner/runner.py`, "plan", "--lines", "--file", `${checkout}/swamp/proof/firewall/allow.cases.yaml`],
    });
});

// The keys of the reset the batch gets: the copy's container, fleet and Node, from the Gateway's intent.
const reset = { container: copyIntent.container, fleet: copyIntent.fleet, ssh_execution: copyIntent.ssh_execution };
// A copy run that the Gateway before the reset admitted: no restore first, and no container or fleet in its intent.
const olderCopyIntent = { ...withoutCopy, copy: copyIntent.copy, restore_first: false, final_restore: false };
const batchInputs = (intent: Record<string, unknown>, index: number) => {
    const inputs = step(parent, "batch-${{ self._index }}").task.inputs!;
    const context = { inputs: parentInputs(intent), self: { _index: BigInt(index) } };
    return { restore: cel(inputs.restore, context), reset: cel(inputs.reset, context) };
};

Deno.test("a copy runs no VM restore, no re-mint and no last restore, and starts every batch with the copy prefix", () => {
    const ran = run(copyIntent);
    // The task VM's first restore, token re-mint and last restore are gone from the workflow.
    assertEquals(parent.jobs.map((job) => job.name), ["plan", "batches", "can-fail", "can-fail-batches", "report"]);
    for (const name of ["Read the token age", "Re-mint the Swamp tokens", "Check readiness", "Take base again", "Restore the clean fleet"]) {
        assertEquals(ran[name], undefined, name);
    }
    // The plan holds two batches; the forEach runs one child for each.
    assertEquals([0, 1].map((i) => ran[`batch-${"${{ self._index }}"}-${i}`]?.status), ["succeeded", "succeeded"]);
    const batches = step(parent, "batch-${{ self._index }}");
    assertEquals(cel(batches.task.inputs!.runner_prefix, { inputs: parentInputs(copyIntent) }), prefix);
    // The flagged-case replay runs the same child with the same prefix, restore and reset expressions.
    for (const input of ["runner_prefix", "restore", "reset"]) {
        assertEquals(step(parent, "fail-batch-${{ self._index }}").task.inputs![input], batches.task.inputs![input], input);
    }
});

Deno.test("a copy resets its fleet before every batch, the first included; a VM restores before every batch but the first and resets nothing", () => {
    assertEquals([0, 1].map((i) => batchInputs(copyIntent, i)), [{ restore: true, reset }, { restore: true, reset }]);
    assertEquals([0, 1].map((i) => batchInputs(vmIntent, i)), [{ restore: false, reset: {} }, { restore: true, reset: {} }]);
    // A CI proof's VM leaves `restore_first` unset.
    const { restore_first: _first, final_restore: _final, ...ciIntent } = vmIntent;
    assertEquals([0, 1].map((i) => batchInputs(ciIntent, i)), [{ restore: false, reset: {} }, { restore: true, reset: {} }]);
});

// The budget lookup (`budgets`), judged once in `runner seconds` for both dispatches. The plan holds both batches of instance:destroy.
const budgetPlan = "fresh-fleet 0 work-read-ordinary\nreal-copy-shapes 0 work-read-real-copy-shapes";
const runnerFile = new URL("../proof/runner/runner.py", import.meta.url).pathname;
const destroyCases = new URL("../proof/instance/destroy.cases.yaml", import.meta.url).pathname;
// The runner of this head, or the same runner as a head before `--budgets` had it: argparse never registers the option.
const runnerBudgets = (older: boolean) => {
    const older_ = older ? 'add = argparse._ActionsContainer.add_argument\nargparse._ActionsContainer.add_argument = lambda self, *a, **k: None if "--budgets" in a else add(self, *a, **k)\n' : "";
    const code = `import argparse, sys\nsys.path.insert(0, sys.argv[1])\n${older_}import runner\nsys.exit(runner.main(sys.argv[2:]))`;
    const done = new Deno.Command("python3", { args: ["-I", "-c", code, runnerFile.replace(/\/runner\.py$/, ""), "plan", "--budgets", "--file", destroyCases] }).outputSync();
    const text = new TextDecoder();
    return { exitCode: BigInt(done.code), stdout: text.decode(done.stdout), stderr: text.decode(done.stderr) };
};
// What the parent hands each batch child: `runner seconds` judges the lookup, then each dispatch picks its batch's line.
const dispatched = (budgets: Record<string, unknown> | undefined, batch: string, dispatch = "batch-${{ self._index }}") => {
    const steps: Record<string, unknown> = { plan: { outputs: { stdout: budgetPlan } }, ...(budgets === undefined ? {} : { budgets: { outputs: budgets } }) };
    const env = step(parent, "runner seconds").task.inputs!.env as unknown as Record<string, string>;
    const judged = new Deno.Command("sh", { args: ["-c", String(step(parent, "runner seconds").task.inputs!.run)],
        env: { SECONDS_OF: String(cel(env.SECONDS_OF, { inputs: parentInputs(copyIntent), steps })) } }).outputSync();
    return cel(step(parent, dispatch).task.inputs!.runner_seconds,
        { inputs: parentInputs(copyIntent), self: { _index: 0n, batch: { batch } }, steps: { "runner seconds": { outputs: { stdout: new TextDecoder().decode(judged.stdout) } } } });
};
const bothDispatches = ["batch-${{ self._index }}", "fail-batch-${{ self._index }}"];
// The child for a batch of real-copy-shapes, given what the parent dispatched.
const shapesChild = (runnerSeconds: unknown) => ({ ...childInputs(prefix, true, reset), batch: "real-copy-shapes", cases: ["work-read-real-copy-shapes"], runner_seconds: runnerSeconds });

Deno.test("each batch's runner step takes what the batch's own deadline leaves it, read from the copy's own runner", () => {
    const read = runnerBudgets(false);
    assertEquals(read.exitCode, 0n, read.stderr);
    for (const dispatch of bothDispatches) {
        assertEquals([dispatched(read, "fresh-fleet", dispatch), dispatched(read, "real-copy-shapes", dispatch)], [3120n, 1920n], dispatch);
    }
    // The budgets come from the copy's own runner, as agent in the copy; every exit reaches the judge.
    const budgetStep = step(parent, "budgets") as Step & { allowFailure?: boolean };
    assert(budgetStep.allowFailure);
    assertEquals(budgetStep.task.inputs!.okExitCodes, "any");
    assertEquals(sshOf(budgetStep, { inputs: parentInputs(copyIntent) }).argv,
        [...prefix, "python3", "/srv/workspace/swamp/proof/runner/runner.py", "plan", "--budgets", "--file", "/srv/workspace/" + String(copyIntent.file)]);
    assertEquals(cel(step(child, "batch").task.inputs!.timeoutSec, { inputs: { ...childInputs(prefix, true, reset), runner_seconds: 1920n } }), 1920n);
    assert(child.inputs.required.includes("runner_seconds"));
    // The lookup shares the build's SSH lock, so it starts only once a long build has ended.
    const ran = runWorkflow("workflow-proof-fleet-verify.yaml", "proof.verify", copyIntent, {
        "Read the runner plan": { outputs: { stdout: plan } }, "Build the agent under test": { duration: 1500 }, plan: { outputs: { stdout: plan } },
    }, () => ({}));
    assertEquals(ran.budgets.status, "succeeded");
    assert(ran.budgets.start >= ran["Build the agent under test"].end, JSON.stringify([ran.budgets, ran["Build the agent under test"]]));
});

Deno.test("only a runner that refuses --budgets as an unknown option keeps 3600 s, on both dispatches", () => {
    const older = runnerBudgets(true);
    assertEquals([older.exitCode, older.stderr.includes("unrecognized arguments: --budgets")], [2n, true], older.stderr);
    for (const dispatch of bothDispatches) {
        assertEquals([dispatched(older, "fresh-fleet", dispatch), dispatched(older, "real-copy-shapes", dispatch)], [3600n, 3600n], dispatch);
    }
});

Deno.test("a failed or incomplete lookup on a current runner fails the batch with proof.batch_budget_unread, on both dispatches", () => {
    const current = runnerBudgets(false);
    const lookups: Record<string, Record<string, unknown> | undefined> = {
        "no output (SSH failed)": undefined,
        "SSH exit 255": { exitCode: 255n, stdout: "", stderr: "ssh: connect to host 10.0.0.9 port 22: Connection refused" },
        "spec error": { exitCode: 3n, stdout: "", stderr: "cases file refused: x" },
        "another argparse error": { exitCode: 2n, stdout: "", stderr: "runner: error: the following arguments are required: --file" },
        "the batch's line missing": { ...current, stdout: "fresh-fleet 3120\n" },
        "the batch's line malformed": { ...current, stdout: "fresh-fleet 3120\nreal-copy-shapes 19x0\n" },
        "the batch's line repeated": { ...current, stdout: current.stdout + "real-copy-shapes 1920\n" },
        "exit 0 but empty": { exitCode: 0n, stdout: "", stderr: "" },
    };
    for (const [name, lookup] of Object.entries(lookups)) {
        for (const dispatch of bothDispatches) assertEquals(dispatched(lookup, "real-copy-shapes", dispatch), 0n, `${name}, ${dispatch}`);
    }
    // The child starts nothing (no restore, reset, setup or runner step) and fails every case with the code; none is passed or unrun.
    const inputs = shapesChild(0n);
    assertEquals(["restore", "reset", "setup", "batch"].map((name) => guard(name, inputs)), [true, true, true, true]);
    const lines = String(cel((step(child, "report").task.inputs!.env as unknown as Record<string, string>).LINES, { inputs, steps: {} })).split("\n").map((line) => JSON.parse(line));
    assertEquals(lines.map((line) => [line.id, line.verdict, line.cause]), [["work-read-real-copy-shapes", "failed", "infrastructure"]]);
    assert(lines[0].failed[0].startsWith("proof.batch_budget_unread: "), lines[0].failed[0]);
    assertEquals((child.inputs.properties.runner_seconds as { minimum: number }).minimum, 0);
});

Deno.test("shapes cases that take 3,100 s in total fail: the runner step ends at the batch's budget, and a failed lookup gives them no 3600 s", () => {
    // real-copy-shapes has budget_seconds 3000 (swamp/proof/batches.yaml): 1920 s for its runner step, under the cases' 3,100 s.
    const current = runnerBudgets(false);
    const failedLookups = [undefined, { exitCode: 255n, stdout: "", stderr: "" }, { ...current, stdout: "fresh-fleet 3120\n" }];
    for (const dispatch of bothDispatches) {
        const given = [current, ...failedLookups].map((lookup) => dispatched(lookup, "real-copy-shapes", dispatch) as bigint);
        assertEquals(given, [1920n, 0n, 0n, 0n], dispatch);
        // Swamp stops the runner step at its timeoutSec, before the 3,100 s cases could print a verdict; 0 does not start it at all.
        for (const seconds of given) {
            const inputs = shapesChild(seconds);
            assert(seconds === 0n ? guard("batch", inputs) === true : (cel(step(child, "batch").task.inputs!.timeoutSec, { inputs }) as bigint) < 3100n);
            // A runner step stopped before it printed a line leaves the case failed or unrun, never passed.
            const stopped = { restore: { status: "skipped", outputs: {} }, reset: { status: "succeeded", outputs: {} }, setup: { status: "succeeded", outputs: { stdout: '{"setup": "ok"}' } },
                batch: { status: "failed", outputs: { stdout: "" } } };
            const verdicts = String(cel((step(child, "report").task.inputs!.env as unknown as Record<string, string>).LINES, { inputs, steps: seconds === 0n ? {} : stopped }))
                .split("\n").map((line) => JSON.parse(line).verdict);
            assert(verdicts.length === 1 && verdicts[0] !== "passed", `${dispatch} ${seconds}: ${verdicts}`);
        }
    }
});

Deno.test("a copy run that an older Gateway admitted reads no key of the reset, and its later batches do not start", () => {
    assertEquals([0, 1].map((i) => batchInputs(olderCopyIntent, i)), [{ restore: false, reset: {} }, { restore: true, reset: {} }]);
    const later = { ...childInputs(prefix, true), reset: {} };
    assertEquals([guard("restore", later), guard("reset", later), guard("setup", later)], [true, true, true]);
});

// Swamp locks a behavior by name for the whole step; a second run waits 60 s and then fails. A batch holds its lock for its setup and
// its cases. On a task VM every step acts on the host's one fleet, so the Node's name keeps two proofs apart there. In a task copy the
// steps act only inside that copy, so the copy's name keeps two proofs of one copy apart and lets two copies on one Node prove at once.
Deno.test("in a copy the steps that run there lock on the copy; on a task VM they keep the Node's lock", () => {
    const names = (intent: Record<string, unknown>) => {
        const context = { inputs: parentInputs(intent) };
        const plan = step(parent, "Read the runner plan").task;
        const batch = cel(step(parent, "batch-${{ self._index }}").task.inputs!.ssh_name, context);
        // The behavior and its SSH model carry the same name, and the flagged-case replay passes the same one as the batches.
        assertEquals(cel(plan.behaviorName, context), cel((plan as { globalArgs?: { name: string } }).globalArgs!.name, context));
        assertEquals(step(parent, "fail-batch-${{ self._index }}").task.inputs!.ssh_name, step(parent, "batch-${{ self._index }}").task.inputs!.ssh_name);
        return { plan: cel(plan.behaviorName, context), batch };
    };
    assertEquals(names(copyIntent), { plan: "proof-verify-ssh-9-2747", batch: "proof-verify-ssh-9-2747" });
    assertEquals(names({ ...copyIntent, instance_id: 2748, copy: { project: "orbit-instances-nested", name: "instance-2748" } }).batch, "proof-verify-ssh-9-2748");
    assertEquals(names(vmIntent), { plan: "proof-verify-ssh-9", batch: "proof-verify-ssh-9" });
    for (const name of ["setup", "batch"]) {
        const task = step(child, name).task as Step["task"] & { behaviorName: string; globalArgs: { name: string } };
        for (const sshName of ["proof-verify-ssh-9-2747", "proof-verify-ssh-9"]) {
            const inputs = { ...childInputs(prefix, false), ssh_name: sshName };
            assertEquals([cel(task.behaviorName, { inputs }), cel(task.globalArgs.name, { inputs })], [sshName, sshName]);
        }
    }
    const pattern = new RegExp((child.inputs.properties.ssh_name as { pattern: string }).pattern);
    assert(pattern.test("proof-verify-ssh-9-2747") && pattern.test("proof-verify-ssh-9") && !pattern.test("x".repeat(65)));
    assert(child.inputs.required.includes("ssh_name"));
});

const childInputs = (runnerPrefix: string[], restore: boolean, resetOf: Record<string, unknown> = {}) => ({
    ssh_execution: copyIntent.ssh_execution, checkout_path: "/srv/workspace", group_id: 4993n, file: "swamp/proof/firewall/allow.cases.yaml",
    runner_prefix: runnerPrefix, ssh_name: runnerPrefix.length > 0 ? "proof-verify-ssh-9-2747" : "proof-verify-ssh-9", batch: "fresh-fleet", setup: false, restore, reset: resetOf, cases: ["new-restricted-allow", "already-applied"],
    runner_seconds: 3120n,
});
const guard = (name: string, inputs: Record<string, unknown>, steps: Record<string, unknown> = {}) => cel(step(child, name).guard, { inputs, steps });

Deno.test("every batch of a copy resets the fleet, then runs its setup and cases as agent in the copy", () => {
    const inputs = childInputs(prefix, true, reset);
    assertEquals([guard("restore", inputs), guard("reset", inputs), guard("setup", inputs)], [true, false, false]);
    const resetStep = step(child, "reset");
    assertEquals(resetStep.task.workflowIdOrName, "proof-copy-fleet-reset");
    assertEquals(cel(resetStep.task.inputs!.intent, { inputs }), reset);
    // The setup waits for the reset and runs only after it passed.
    assert((resetStep as { allowFailure?: boolean }).allowFailure);
    assert(step(child, "setup").dependsOn!.some((d) => d.step === "reset" && JSON.stringify(d.condition).includes('"succeeded"')));
    const evidence = "/srv/workspace/.orbit-artifacts/4993/verify";
    const file = "/srv/workspace/swamp/proof/firewall/allow.cases.yaml";
    assertEquals(sshOf(step(child, "setup"), { inputs }),
        { sudo: true, argv: [...prefix, "python3", "/srv/workspace/swamp/proof/runner/runner.py", "setup", "fresh-fleet", "--file", file, "--evidence", evidence] });
    assertEquals(sshOf(step(child, "batch"), { inputs }), {
        sudo: true,
        argv: [...prefix, "python3", "/srv/workspace/swamp/proof/runner/runner.py", "batch", "fresh-fleet", "--file", file, "--evidence", evidence, "--only",
            "new-restricted-allow already-applied"],
    });
});

Deno.test("a failed reset stops the batch and reports its cases unrun with the reason of the reset", () => {
    const inputs = childInputs(prefix, true, reset);
    const report = (resetOutputs: Record<string, unknown>) => {
        const failed = { restore: { status: "skipped", outputs: {} }, reset: { status: "failed", outputs: resetOutputs }, setup: { status: "skipped", outputs: {} } };
        assertEquals(guard("batch", inputs, failed), true);
        return String(cel((step(child, "report").task.inputs!.env as unknown as Record<string, string>).LINES, { inputs, steps: failed })).split("\n").map((line) => JSON.parse(line));
    };
    // The child's result step prints the result file, then the safe reason (proof-copy-fleet-reset, `result`).
    const result = { stdout: JSON.stringify({ error_code: "instance.container_fleet_reset_failed", detail: "x" }) +
        "\nreason=Check the restores: nested-app-prod did not restore base: Error: Snapshot not found" };
    const lines = report({ result });
    assertEquals(lines.map((line) => [line.id, line.verdict, line.cause]),
        [["new-restricted-allow", "unrun", "infrastructure"], ["already-applied", "unrun", "infrastructure"]]);
    assertEquals(lines.map((line) => line.failed),
        Array(2).fill(["run stopped: the fleet reset failed: Check the restores: nested-app-prod did not restore base: Error: Snapshot not found"]));
    // A child that kept no output still names the reset.
    assertEquals(report({}).map((line) => line.failed[0]), Array(2).fill("run stopped: the fleet reset failed"));
    // A batch whose own setup failed keeps its message.
    const setupFailed = { restore: { status: "skipped", outputs: {} }, reset: { status: "succeeded", outputs: {} }, setup: { status: "succeeded", outputs: { stdout: '{"setup": "failed"}' } } };
    const setupLines = String(cel((step(child, "report").task.inputs!.env as unknown as Record<string, string>).LINES, { inputs, steps: setupFailed })).split("\n");
    assertEquals(JSON.parse(setupLines[0]).failed, ["run stopped: the batch setup did not succeed"]);
});

Deno.test("the reset child prints the reason of a failure on a line of its own, safe inside a JSON string", () => {
    const folder = Deno.makeTempDirSync();
    try {
        Deno.writeTextFileSync(`${folder}/result.json`, JSON.stringify({ error_code: "instance.container_fleet_reset_failed", detail: 'Check the restores: "x" a\\b\nnext' }));
        Deno.writeTextFileSync(`${folder}/reset_ms`, "15900");
        const run = String(step(resetFlow, "result").task.inputs!.run).replace("/opt/orbit/ansible/venv/bin/python", "python3");
        const done = new Deno.Command("sh", { args: ["-c", run], env: { ORBIT_RUN: folder } }).outputSync();
        const [first, reason] = new TextDecoder().decode(done.stdout).split("\n");
        assertEquals(JSON.parse(first).reset_seconds, 15.9);
        assertEquals(reason, "reason=Check the restores: 'x' a/b next");
    } finally {
        Deno.removeSync(folder, { recursive: true });
    }
});

Deno.test("a later batch of a task VM restores, then runs its setup as the SSH user", () => {
    const inputs = { ...childInputs([], true), checkout_path: "/home/orbit/apps/orbit/workspace" };
    assertEquals([guard("restore", inputs), guard("reset", inputs), guard("setup", inputs)], [false, true, false]);
    const setup = sshOf(step(child, "setup"), { inputs });
    assertEquals([setup.sudo, setup.argv[0], setup.argv[2]], [false, "python3", "setup"]);
});

// The reset child (docs/reference/development-containers.md#reset): the phase `fleet_reset` of instance-container.yml from the copy's
// Node, as the start of a stopped clone runs its phases, with no secret.
const resetFlow = read("proof-copy-fleet-reset");
const resetContext = { inputs: { intent: reset }, steps: { input: { outputs: { assets: "/opt/swamp/assets" } } }, run: { id: "run-1" } };

Deno.test("the reset child writes the intent, runs fleet_reset under a timeout on the copy's lock, records its seconds and cleans up", () => {
    assertEquals(resetFlow.inputs.required, ["intent"]);
    assertEquals((resetFlow as unknown as { vaults: string[] }).vaults, []);
    const input = step(resetFlow, "input");
    assertEquals((input.task as unknown as { behaviorType: string }).behaviorType, "@nckrtl/ansible-input");
    assertEquals(cel(input.task.inputs!.intent, resetContext), reset);
    assertEquals(cel(input.task.inputs!.path, resetContext), "/tmp/orbit-ansible-run-1/intent.json");
    const play = step(resetFlow, "Reset the inner fleet");
    const run = String(play.task.inputs!.run);
    assert(/timeout \d+ \/opt\/orbit\/ansible\/venv\/bin\/ansible-playbook -i localhost, --tags fleet_reset "\$ORBIT_ANSIBLE\/instance-container.yml"/.test(run), run);
    assert(run.includes('> "$ORBIT_RUN/reset_ms"; exit $rc'), run);
    assertEquals(cel((play.task as unknown as { behaviorName: string }).behaviorName, resetContext), "proof-copy-fleet-reset-2747");
    const env = play.task.inputs!.env as unknown as Record<string, string>;
    assertEquals(cel(env.ORBIT_RUN, resetContext), "/tmp/orbit-ansible-run-1");
    assertEquals(cel(env.ORBIT_ANSIBLE, resetContext), "/opt/swamp/assets");
    // The reset only tests that the Club key is there: no key and no execution secret reach it.
    assert(!("ORBIT_CLUB_KEY" in env) && !JSON.stringify(resetFlow).includes("vault.get"));
    assert(play.dependsOn!.some((d) => d.step === "input" && d.condition.type === "succeeded"));
    assert(step(resetFlow, "result").dependsOn!.some((d) => d.step === "Reset the inner fleet" && d.condition.type === "always"));
    assert(String(step(resetFlow, "result").task.inputs!.run).includes('"reset_seconds"'));
    assert(step(resetFlow, "cleanup").dependsOn!.some((d) => d.step === "result" && d.condition.type === "always"));
    assertEquals(String(step(resetFlow, "cleanup").task.inputs!.run), 'timeout 5 rm -rf -- "$ORBIT_RUN"');
});

Deno.test("the intent of the reset holds what the play of the fleet reads", () => {
    // swamp/ansible/instance-container.yml addresses the Node from ssh_execution; instance-fleet.yml reads container and fleet.
    const play = Deno.readTextFileSync(new URL("../ansible/instance-container.yml", import.meta.url));
    assert(play.includes("intent.ssh_execution.target") && play.includes("intent.ssh_execution.identity_file"));
    const fleet = Deno.readTextFileSync(new URL("../ansible/tasks/instance-fleet.yml", import.meta.url));
    assert(fleet.includes("intent.container.project") && fleet.includes("intent.fleet.guests"));
    assertEquals(Object.keys(reset).sort(), ["container", "fleet", "ssh_execution"]);
});

Deno.test("batch reset seconds reach the parent report without becoming case verdicts", () => {
    const inputs = childInputs(prefix, true, reset);
    const env = step(child, "report").task.inputs!.env as unknown as Record<string, string>;
    for (const status of ["succeeded", "failed"]) {
        const steps = {
            reset: { status, outputs: { result: { stdout: JSON.stringify({ reset_seconds: 70.2 }) + "\nreason=example" } } },
            batch: { outputs: { stdout: '{"id": "new-restricted-allow", "verdict": "passed", "secs": 1}' } },
        };
        const timing = String(cel(env.RESET, { inputs, steps }));
        assertEquals(JSON.parse(timing), { batch: "fresh-fleet", reset: { reset_seconds: 70.2 } });
        const script = String(step(child, "report").task.inputs!.run);
        const done = new Deno.Command("sh", { args: ["-c", script], env: { LINES: String(cel(env.LINES, { inputs, steps })), RESET: timing } }).outputSync();
        assert(done.success);
        const report = new TextDecoder().decode(done.stdout);
        const parentEnv = step(parent, "report").task.inputs!.env as unknown as Record<string, string>;
        const joined = String(cel(parentEnv.LINES, { steps: { "batch-0": { outputs: { report: { stdout: report } } }, plan: { outputs: { stdout: "fresh-fleet 0 new-restricted-allow already-applied" } } } }));
        const rows = joined.split("\n").filter(Boolean).map((line) => JSON.parse(line));
        assertEquals(rows.filter((row) => row.batch), [{ batch: "fresh-fleet", reset: { reset_seconds: 70.2 } }]);
        assertEquals(rows.filter((row) => row.verdict).length, 2);
    }
    assertEquals(cel(env.RESET, { inputs, steps: {} }), "");
});
