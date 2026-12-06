import { assert, assertEquals } from "jsr:@std/assert@1.0.19";
import { parse } from "jsr:@std/yaml@1.0.12";

/**
 * Installing a package that should be present must never upgrade one that is already installed, least of all a held one.
 *
 * The official `@swamp/cfgmgmt/apt` model (2026.11.01.1) reads a package as installed only when `dpkg-query` says
 * `install ok installed`. A held package says `hold ok installed`, so its `apply` treats it as missing and runs
 * `apt-get install -y <package>`. When the archive holds a newer version, that is an upgrade of a held package: apt refuses it
 * ("Held packages were changed") and the step fails with exit 100. Orbit holds the packages it pins, so a Node whose held
 * openssl is outdated could not enable Metrics.
 *
 * The rule here: no workflow installs packages with the official apt model's `apply` and `ensure: present`, and every
 * `apt-get install` argv a workflow runs carries `--no-upgrade`, which leaves an installed package, held or not, unchanged.
 * Its `check` method installs nothing and stays allowed.
 */

type Task = {
    type?: string;
    behaviorType?: string;
    methodName?: string;
    globalArgs?: Record<string, unknown>;
    inputs?: Record<string, unknown>;
};
type Step = { name: string; task?: Task };
type Workflow = { jobs?: { name: string; steps?: Step[] }[] };

const folder = new URL("../workflows/", import.meta.url);

async function workflows(): Promise<[string, Workflow][]> {
    const found: [string, Workflow][] = [];
    for await (const entry of Deno.readDir(folder)) {
        if (entry.isFile && entry.name.endsWith(".yaml")) {
            found.push([entry.name, parse(await Deno.readTextFile(new URL(entry.name, folder))) as Workflow]);
        }
    }
    return found.sort(([a], [b]) => a.localeCompare(b));
}

function steps(workflow: Workflow): Step[] {
    return (workflow.jobs ?? []).flatMap((job) => job.steps ?? []);
}

/** Whether an argv (a literal list) runs `apt-get install`. Expressions that build an argv are checked by their text. */
function aptInstall(argv: unknown): string[] | null {
    if (Array.isArray(argv)) {
        const words = argv.map(String);
        const at = words.findIndex((word) => word === "apt-get" || word.endsWith("/apt-get"));
        return at >= 0 && words.slice(at + 1).includes("install") ? words : null;
    }
    if (typeof argv === "string" && /apt-get/.test(argv) && /"install"/.test(argv)) {
        return [argv];
    }
    return null;
}

Deno.test("no workflow installs packages with the official apt model, which upgrades a held package it reads as missing", async () => {
    const offenders: string[] = [];
    for (const [file, workflow] of await workflows()) {
        for (const step of steps(workflow)) {
            const task = step.task ?? {};
            if (task.behaviorType === "@swamp/cfgmgmt/apt" && task.methodName === "apply" && (task.globalArgs?.ensure ?? "present") === "present") {
                offenders.push(`${file}: ${step.name}`);
            }
        }
    }
    assertEquals(offenders, []);
});

Deno.test("every apt-get install a workflow runs leaves installed packages as they are (--no-upgrade)", async () => {
    const offenders: string[] = [];
    let installs = 0;
    for (const [file, workflow] of await workflows()) {
        for (const step of steps(workflow)) {
            const words = aptInstall(step.task?.inputs?.argv);
            if (words === null) {
                continue;
            }
            installs++;
            if (!words.some((word) => word === "--no-upgrade" || word.includes('"--no-upgrade"'))) {
                offenders.push(`${file}: ${step.name}`);
            }
        }
    }
    assert(installs >= 3, `expected the metrics Docker, metrics exporter and Tool Manager installs, found ${installs}`);
    assertEquals(offenders, []);
});

Deno.test("the Metrics package installs name their packages and no upgrade", async () => {
    const all = new Map(await workflows());
    for (const [file, packages] of [
        ["workflow-metrics-docker.yaml", ["docker.io", "openssl"]],
        ["workflow-metrics-exporter-node.yaml", ["prometheus-node-exporter"]],
    ] as const) {
        const step = steps(all.get(file)!).find((candidate) => candidate.name === "package");
        assert(step, `${file} has a package step`);
        assertEquals(step.task?.behaviorType, "@swamp/ssh");
        assertEquals(step.task?.inputs?.sudo, true);
        const argv = step.task?.inputs?.argv as string[];
        assertEquals(argv.slice(argv.indexOf("--") + 1), [...packages]);
        assert(argv.includes("--no-upgrade"));
    }
});

Deno.test("no workflow reads package state with the official apt model's check, which reads a held package as missing", async () => {
    const offenders: string[] = [];
    for (const [file, workflow] of await workflows()) {
        for (const step of steps(workflow)) {
            const task = step.task ?? {};
            if (task.behaviorType === "@swamp/cfgmgmt/apt" && task.methodName === "check") {
                offenders.push(`${file}: ${step.name}`);
            }
        }
    }
    assertEquals(offenders, []);
});

Deno.test("the Tool workflows read apt state with dpkg's own status, held or not", async () => {
    const all = new Map(await workflows());
    const manager = steps(all.get("workflow-operation-tool-manager-setup.yaml")!);
    for (const name of ["Read pinned APT state", "Check pinned APT packages"]) {
        const step = manager.find((candidate) => candidate.name === name);
        assert(step, name);
        assertEquals(step.task?.behaviorType, "@swamp/ssh");
        const argv = String(step.task?.inputs?.argv);
        assert(argv.includes('"dpkg-query"') && argv.includes("${db:Status-Status} ${Version}"), name);
        assertEquals(step.task?.inputs?.okExitCodes, [0, 1]);
    }
    // Tool install, update and removal end with the manager's inventory read for apt too: no apt-only check step.
    for (const [file, check] of [
        ["workflow-operation-tool-write-209.yaml", "Check the package"],
        ["workflow-operation-tool-remove-209.yaml", "Check it is gone"],
    ] as const) {
        const names = steps(all.get(file)!).map((step) => step.name);
        assert(names.includes(check), `${file}: ${check}`);
        assert(!names.some((name) => /^Check apt /.test(name)), `${file} keeps an apt-only check`);
    }
});

Deno.test("no expression reads the apt model's status from the dpkg reads that replaced it", async () => {
    // An @swamp/ssh step has no `status` output: CEL fails with "No such key: status" and the whole run fails.
    const text = await Deno.readTextFile(new URL("workflow-operation-tool-manager-setup.yaml", folder));
    const reads = ["Read pinned APT state", "Check pinned APT packages"];
    const offenders = text.split("\n").filter((line) =>
        reads.some((name) => line.includes(name)) && /outputs\.status\b/.test(line)
    );
    assertEquals(offenders.map((line) => line.trim().slice(0, 120)), []);
    assert(/Read pinned APT state-"\+string\(a\.index\)\]\.outputs\.stdout\.trim\(\) != "installed "/.test(text));
});
