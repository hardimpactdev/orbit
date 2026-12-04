import { assert, assertEquals } from "jsr:@std/assert@1.0.19";
import { parse } from "jsr:@std/yaml@1.0.12";

type Condition = { type: string; conditions?: Condition[] };
type Step = {
  name: string;
  allowFailure?: boolean;
  guard?: string;
  dependsOn?: { step: string; condition: Condition }[];
  task: { inputs?: { argv?: string[]; sudo?: boolean }; workflowIdOrName?: string };
};
async function steps(file: string): Promise<Step[]> {
  const workflow = parse(await Deno.readTextFile(new URL(`../workflows/${file}.yaml`, import.meta.url))) as { jobs: { steps: Step[] }[] };
  return workflow.jobs.flatMap((job) => job.steps);
}
const release = await steps("workflow-operation-gateway-release");
const activate = await steps("workflow-gateway-release-activate");

Deno.test("no release step admits a task VM image refresh: the VM refresh triggers are gone", () => {
  for (const step of [...release, ...activate]) {
    assert(step.name !== "Admit VM refreshes", `${step.name} must not exist`);
    assert(!step.task.inputs?.argv?.join(" ").includes("task-vms:"), `${step.name} must not run a task-vms artisan command`);
  }
  assertEquals(release.find((step) => step.name === "Hand over the release")?.dependsOn,
    [{ step: "Load Swamp on Node 209", condition: { type: "succeeded" } }]);
});

Deno.test("container rollback checks the retained Git object before workflow load", () => {
  const build = release.find((step) => step.name === "Build the release")!;
  const argv = build.task.inputs?.argv!;
  assert(argv[4].includes('exec sudo -n /usr/local/libexec/orbit-gateway-release-phase "${@:1:6}"'));
  assertEquals(argv.slice(6, 9), ["build-checked", '${{ inputs.intent.sha }}', '${{ string(inputs.operation_id) }}']);
  assertEquals(argv[11], '${{ string(has(inputs.intent.retained) && inputs.intent.retained) }}');
  // The load and activation depend on a successful build, even when retained steps skip.
  assertEquals(release.find((step) => step.name === "Snapshot the database")?.dependsOn?.[0],
    { step: build.name, condition: { type: "succeeded" } });
  assertEquals(release.find((step) => step.name === "Migrate")?.dependsOn?.[0],
    { step: "Snapshot the database", condition: { type: "succeeded" } });
});

Deno.test("Swamp load requires the bounded DB busy guard, including forced releases", () => {
  const guard = release.find((step) => step.name === "Wait for active Operations")!;
  assert(guard, "check active Operations before replacing their workflows");
  assertEquals(guard.guard, undefined);
  assertEquals(guard.allowFailure, undefined);
  assertEquals(guard.dependsOn, [{ step: "Check the migration", condition: { type: "succeeded" } }]);
  const argv = guard.task.inputs?.argv!;
  assertEquals(argv.slice(0, 2), ["/usr/bin/timeout", "630"]);
  assert(argv.join(" ").includes("gateway:release:wait-idle"));
  assertEquals(release.find((step) => step.name === "Check the candidate")?.dependsOn,
    [{ step: "Wait for active Operations", condition: { type: "succeeded" } }]);
  assertEquals(release.find((step) => step.name === "Renew Swamp tokens")?.dependsOn,
    [{ step: "Check the candidate", condition: { type: "succeeded" } }]);
  assertEquals(release.find((step) => step.name === "Load Swamp on Node 209")?.dependsOn,
    [{ step: "Renew Swamp tokens", condition: { type: "succeeded" } }]);
});

Deno.test("every release renews Swamp tokens before the load and revokes replaced Gateway tokens only after the handover", async () => {
  const renew = release.find((step) => step.name === "Renew Swamp tokens")!;
  assertEquals(renew.allowFailure, undefined);
  assert(renew.task.inputs?.argv?.join(" ").includes("gateway:swamp-credentials --release"));
  const revoke = release.find((step) => step.name === "Revoke replaced tokens")!;
  assertEquals(revoke.dependsOn, [{ step: "Hand over the release", condition: { type: "succeeded" } }]);
  assert(revoke.task.inputs?.argv?.join(" ").includes("gateway:swamp-credentials --revoke"));
  assertEquals(revoke.task.inputs?.argv?.[6], "swamp-credentials-revoke");
  // The container route: the production release runs the same phases through its dispatcher, for Gateway releases only.
  const production = await steps("workflow-production-release");
  const containerRenew = production.find((step) => step.name === "Renew Swamp tokens")!;
  assertEquals(containerRenew.dependsOn, [{ step: "Check the candidate", condition: { type: "succeeded" } }]);
  assertEquals(containerRenew.task.inputs?.argv?.[4], "swamp-credentials");
  assert(containerRenew.guard?.includes('inputs.kind != "gateway.release"'));
  const containerWait = production.find((step) => step.name === "Wait for active Operations");
  assert(containerWait, "container rollback must drain incompatible Operations before changing served workflows");
  assertEquals(containerWait.dependsOn, [{ step: "Renew Swamp tokens", condition: { type: "succeeded" } }]);
  assertEquals(containerWait.allowFailure, undefined);
  assertEquals(containerWait.task.inputs?.argv?.slice(0, 4), ["/usr/bin/timeout", "630", "/bin/sh", "-c"]);
  assert(containerWait.task.inputs?.argv?.[4].includes("wait-idle"));
  assertEquals(production.find((step) => step.name === "Load Swamp on Node 209")?.dependsOn,
    [{ step: "Wait for active Operations", condition: { type: "succeeded" } }]);
  const containerRevoke = production.find((step) => step.name === "Revoke replaced tokens")!;
  assertEquals(containerRevoke.dependsOn, [{ step: "Hand over the release", condition: { type: "succeeded" } }]);
  assertEquals(containerRevoke.task.inputs?.argv?.[4], "swamp-credentials-revoke");
  assert(containerRevoke.guard?.includes('inputs.kind != "gateway.release"'));
  const dispatcher = await Deno.readTextFile(new URL("../../bin/gateway-release-phase", import.meta.url));
  for (const phase of ["swamp-credentials", "swamp-credentials-revoke"]) {
    assert(new RegExp(`\\|${phase}\\)`).test(dispatcher), `the installed dispatcher accepts ${phase}`);
  }
  const container = await Deno.readTextFile(new URL("../scripts/gateway-release-container.sh", import.meta.url));
  assert(container.includes("gateway:swamp-credentials --release --no-interaction"));
  // The guest's env is a read-only projection: the host installs each due token as orbit, then publishes it.
  assert(container.includes('--mint-for-host="$kind"'));
  assert(container.includes("runuser -u orbit -- python3 -I -c \"$(src swamp/scripts/gateway-swamp-token-install.py)\""));
  assert(container.includes("gateway:swamp-credentials --revoke --no-interaction"));
});

Deno.test("the Gateway check reads the root CA under the private certificate folder as root", () => {
  const verify = activate.find((step) => step.name === "Verify the Gateway")!;
  assert(verify.task.inputs?.argv?.join(" ").includes("--cacert /etc/caddy/orbit-cert-current/root-ca.pem"));
  assertEquals(verify.task.inputs?.sudo, true);
});

Deno.test("the nested-fleet refresh is admitted after successful verify and the new Horizon start, best effort, once per release", () => {
  for (const step of [...release, ...activate]) {
    assert(!step.task.inputs?.argv?.join(" ").includes("instances:refresh-nested-fleets"),
      `${step.name} must leave the refresh to verified release fleet admission`);
  }
});

Deno.test("the sealed web build precedes clone; sleep can start in parallel with candidate preparation", () => {
  const clone = release.find((step) => step.name === "Clone the prepared release")!;
  assertEquals(clone.dependsOn, [{ step: "Install the web build", condition: { type: "succeeded" } }]);
  assertEquals(release.find((step) => step.name === "Sleep preparation")?.dependsOn,
    [{ step: clone.name, condition: { type: "always" } }]);
  assert(release.find((step) => step.name === "Migrate")?.dependsOn?.some(
    (edge) => edge.step === "Sleep preparation" && edge.condition.type === "succeeded"));
  assert(release.find((step) => step.name === "Snapshot the database")?.dependsOn?.some((edge) => edge.step === clone.name));
});

Deno.test("only host PHP-FPM drains Horizon before the switch", async () => {
  const drain = activate.find((step) => step.name === "Drain Horizon")!;
  assertEquals(drain.guard, '${{ inputs.intent.horizon_unit == "" }}');
  assertEquals(activate.find((step) => step.name === "Switch the release")?.dependsOn, [{
    step: drain.name,
    condition: { type: "or", conditions: [{ type: "succeeded" }, { type: "skipped" }] },
  }]);
  const start = activate.find((step) => step.name === "Start Horizon")!;
  const scratch = await Deno.makeTempDir();
  const inventory = `${scratch}/inventory`;
  const hostDrain = `${scratch}/host-drain.sh`;
  const unit = "orbit-process-71-horizon.service";
  try {
    await Deno.writeTextFile(hostDrain, 'printf "drain %s" "$1"\n');
    await Deno.writeTextFile(`${scratch}/systemctl`, '#!/bin/sh\nprintf "%s %s" "$1" "$2"\n', { mode: 0o700 });
    await Deno.writeTextFile(`${scratch}/sudo`, '#!/bin/sh\nprintf "%s" "$3"\n', { mode: 0o700 });
    async function invoke(step: Step, verified: boolean) {
      const [shell, option, script, ...args] = step.task.inputs!.argv!;
      const substitutions = new Map([
        ["/home/orbit/releases/${{ inputs.intent.id }}/swamp/scripts/gateway-release-drain.sh", hostDrain],
        ["/usr/bin/systemctl", `${scratch}/systemctl`],
        ["${{ inputs.intent.horizon_unit }}", unit],
        ['${{ "Verify the Gateway" in steps && steps["Verify the Gateway"].status == "succeeded" ? "true" : "false" }}', String(verified)],
      ]);
      const result = await new Deno.Command(shell, {
        args: [option, script.replace("/home/orbit/.orbit/gateway-containers.json", inventory),
          ...args.map((argument) => substitutions.get(argument) ?? argument)],
        env: { PATH: `${scratch}:${Deno.env.get("PATH")}` },
      }).output();
      assertEquals(result.code, 0, new TextDecoder().decode(result.stderr));
      return new TextDecoder().decode(result.stdout);
    }
    assertEquals(await invoke(drain, false), `drain ${unit}`);
    assertEquals(await invoke(start, false), `start ${unit}`);
    await Deno.writeTextFile(inventory, "{}");
    assertEquals(await invoke(drain, false), "");
    assertEquals(await invoke(start, false), "");
    assertEquals(await invoke(start, true), "start-horizon");
  } finally {
    await Deno.remove(scratch, { recursive: true });
  }
});

Deno.test("only a verified public switch retires the former live container; pruning follows the handover", () => {
  const horizon = activate.find((step) => step.name === "Start Horizon")!;
  assertEquals(horizon.dependsOn?.map(({ step, condition }) => [step, condition.type]), [
    ["Drain Horizon", "always"], ["Switch the release", "always"],
    ["Verify the Gateway", "always"], ["Switch back", "always"],
  ]);
  const argv = horizon.task.inputs?.argv!;
  assert(argv[2].includes('test "$5" != true || exec sudo -n /usr/local/libexec/orbit-gateway-release-phase "${@:1:4}"'));
  assertEquals(argv[4], "start-horizon");
  assertEquals(argv[8], '${{ "Verify the Gateway" in steps && steps["Verify the Gateway"].status == "succeeded" ? "true" : "false" }}');
  assertEquals(argv.slice(-3), ["/usr/bin/systemctl", "start", "${{ inputs.intent.horizon_unit }}"]);
  const retire = activate.find((step) => step.name === "Retire the previous live")!;
  assertEquals(retire.allowFailure, undefined);
  assertEquals(retire.dependsOn, [
    { step: "Verify the Gateway", condition: { type: "succeeded" } },
    { step: "Start Horizon", condition: { type: "or", conditions: [{ type: "succeeded" }, { type: "skipped" }] } },
  ]);
  assertEquals(activate.find((step) => step.name === "Prune old releases")?.dependsOn,
    [{ step: retire.name, condition: { type: "succeeded" } }]);
});

Deno.test("failure cleanup runs after every handover outcome", () => {
  assertEquals(release.find((step) => step.name === "Release unused candidate")?.dependsOn,
    [{ step: "Hand over the release", condition: { type: "always" } }]);
});

Deno.test("failed web installation cannot migrate even when its clone is skipped", () => {
  const snapshot = release.find((step) => step.name === "Snapshot the database")!;
  const installation = snapshot.dependsOn!.find((edge) => edge.step === "Install the web build")!;
  assertEquals(installation.condition.conditions?.some((entry) => entry.type === "failed"), false);
  const conditions = Object.fromEntries(snapshot.dependsOn!.map((edge) => [edge.step, edge.condition]));
  const permits = (name: string, value: string) => {
    const condition = conditions[name];
    return condition.type === value || condition.conditions?.some((entry) => entry.type === value);
  };
  const reachesSnapshot = (build: string, web: string, clone: string) =>
    Boolean(permits("Build the release", build) && permits("Install the web build", web) && permits("Clone the prepared release", clone));
  assertEquals(reachesSnapshot("succeeded", "failed", "skipped"), false);
  assertEquals(reachesSnapshot("succeeded", "succeeded", "failed"), false);
  assertEquals(reachesSnapshot("failed", "skipped", "skipped"), false);
  assertEquals(reachesSnapshot("succeeded", "skipped", "skipped"), true);
});

Deno.test("cleanup resumes only after scheduler handover or switch-back has ended", () => {
  const cleanup = activate.find((step) => step.name === "Resume document cleanup")!;
  assertEquals(cleanup.allowFailure, true);
  assert(cleanup.dependsOn?.some((edge) => edge.step === "Retire the previous live" && edge.condition.type === "always"));
  assert(cleanup.dependsOn?.some((edge) => edge.step === "Switch back" && edge.condition.type === "always"));
});

Deno.test("serving reconciliation renews Swamp tokens before Load (without revoking) and brackets Load with read-only checks", async () => {
  const reconcile = await steps("workflow-operation-gateway-reconcile");
  assertEquals(reconcile.map((step) => step.name), [
    "Check the serving release",
    "Renew Swamp tokens",
    "Reload serving workflows",
    "Verify the serving release",
    "Release the serving generation",
  ]);
  assert(reconcile[0].task.inputs?.argv?.includes("reconcile-begin"));
  assert(reconcile[1].task.inputs?.argv?.includes("swamp-credentials"));
  assertEquals(reconcile[1].dependsOn, [{ step: reconcile[0].name, condition: { type: "succeeded" } }]);
  assertEquals(reconcile[2].task.workflowIdOrName, "operation-gateway-swamp-load");
  assertEquals(reconcile[2].dependsOn, [{ step: reconcile[1].name, condition: { type: "succeeded" } }]);
  assertEquals(reconcile[3].dependsOn, [{ step: reconcile[2].name, condition: { type: "succeeded" } }]);
  assert(reconcile[3].task.inputs?.argv?.includes("reconcile-verify"));
  assert(reconcile[4].task.inputs?.argv?.includes("reconcile-end"));
  assert(reconcile[4].dependsOn?.some((edge) => edge.step === "Renew Swamp tokens" && edge.condition.type === "always"));
  assertEquals(reconcile.some((step) => step.task.inputs?.argv?.includes("swamp-credentials-revoke")), false);
});

Deno.test("retained rollback tolerates an older target without swamp-credentials in both container and host routes, and a current host target runs it", async () => {
  const scratch = await Deno.makeTempDir();
  try {
    // 1. Container route: bin/gateway-release-phase skips swamp-credentials and swamp-credentials-revoke when target predates them.
    const mirror = `${scratch}/shared/orbit.git`;
    const state = `${scratch}/.orbit`;
    const libexec = `${scratch}/libexec`;
    await Deno.mkdir(`${mirror}/swamp/scripts`, { recursive: true });
    await Deno.mkdir(`${mirror}/swamp/workflows`, { recursive: true });
    await Deno.mkdir(state, { recursive: true });
    await Deno.mkdir(libexec, { recursive: true });
    await Deno.writeTextFile(`${state}/gateway-release.lock`, "");
    const git = async (...args: string[]) => {
      const done = await new Deno.Command("git", {
        args: ["-C", mirror, ...args],
        env: {
          GIT_AUTHOR_NAME: "t",
          GIT_AUTHOR_EMAIL: "t@t",
          GIT_COMMITTER_NAME: "t",
          GIT_COMMITTER_EMAIL: "t@t",
        },
        stdout: "piped",
        stderr: "piped",
      }).output();
      assertEquals(done.code, 0, new TextDecoder().decode(done.stderr));
      return new TextDecoder().decode(done.stdout).trim();
    };
    await git("init", "--quiet");
    await Deno.writeTextFile(
      `${mirror}/swamp/scripts/gateway-release-container.sh`,
      "# orbit-gateway-recovery-protocol: 4\nexit 64\n",
    );
    await Deno.writeTextFile(
      `${mirror}/swamp/workflows/workflow-production-release-activate.yaml`,
      "# orbit-gateway-recovery-protocol: 4\n",
    );
    await git("add", ".");
    await git("commit", "--quiet", "-m", "older target");
    const olderSha = await git("rev-parse", "HEAD");
    const dispatcherSource = (await Deno.readTextFile(new URL("../../bin/gateway-release-phase", import.meta.url)))
      .replaceAll("/home/orbit", scratch)
      .replaceAll("/var/lib/orbit", `${scratch}/var`)
      .replaceAll("/usr/local/libexec", libexec);
    const dispatcher = `${libexec}/orbit-gateway-release-phase`;
    await Deno.writeTextFile(dispatcher, dispatcherSource, { mode: 0o700 });
    for (const phase of ["swamp-credentials", "swamp-credentials-revoke"]) {
      const done = await new Deno.Command(dispatcher, {
        args: [phase, olderSha, "99"],
        stdout: "piped",
        stderr: "piped",
      }).output();
      const stderr = new TextDecoder().decode(done.stderr);
      assertEquals(done.code, 0, stderr);
      assert(stderr.includes("gateway.swamp_credentials_skipped"), stderr);
    }

    // 2. Host route: the step reads `artisan list --raw` as `php artisan list --raw` prints it, a name and then its description.
    // A target with gateway:swamp-credentials runs it; an older target skips with one clear line.
    const fakePhp = (commands: string[]) =>
      `#!/bin/sh\nif [ "$2" = "list" ]; then printf '%s\\n' ${
        commands.map((line) => `'${line}'`).join(" ")
      }; exit 0; fi\necho "ran $*" >&2\nexit 0\n`;
    const older = ["migrate                                    Run the database migrations", "gateway:release:wait-idle                  Wait until the Gateway is idle"];
    const current = [...older, "gateway:swamp-credentials                  Renew the Gateway Swamp read and run tokens within ten days of expiry; revoke predecessors no process holds."];
    for (const [label, commands, runs] of [["older", older, false], ["current", current, true]] as const) {
      const php = `${scratch}/php-${label}`;
      await Deno.writeTextFile(php, fakePhp([...commands]), { mode: 0o700 });
      for (const stepName of ["Renew Swamp tokens", "Revoke replaced tokens"]) {
        const step = release.find((item) => item.name === stepName)!;
        const argv = step.task.inputs!.argv!;
        const script = argv[4].replace("/home/orbit/.orbit/gateway-containers.json", `${scratch}/absent-containers.json`);
        const option = stepName === "Renew Swamp tokens" ? "--release" : "--revoke";
        const done = await new Deno.Command("/bin/bash", {
          args: ["-c", script, "bash", argv[6], olderSha, "99", php, `${scratch}/artisan`, "gateway:swamp-credentials", option, "--no-interaction"],
          stdout: "piped",
          stderr: "piped",
        }).output();
        const stderr = new TextDecoder().decode(done.stderr);
        assertEquals(done.code, 0, stderr);
        assertEquals(stderr.includes("gateway.swamp_credentials_skipped"), !runs, `${label} ${stepName}: ${stderr}`);
        assertEquals(stderr.includes(`ran ${scratch}/artisan gateway:swamp-credentials ${option} --no-interaction`), runs, `${label} ${stepName}: ${stderr}`);
      }
    }
  } finally {
    await Deno.remove(scratch, { recursive: true });
  }
});

Deno.test("Gateway and AppProd share the clone, handover, compensation and readback boundaries", async () => {
  const release = await steps("workflow-production-release");
  const handover = await steps("workflow-production-release-activate");
  const find = (steps: Step[], name: string) => {
    const step = steps.find((step) => step.name === name);
    assert(step, name);
    return step;
  };
  const clone = find(release, "Clone the prepared release");
  for (const name of ["Build the release", "Build the Instance release"]) {
    assert(clone.dependsOn?.some((edge) => edge.step === name));
  }
  assertEquals(release.some((step) => step.name === "Snapshot the database"), false);
  for (const name of ["Sleep preparation", "Migrate", "Check the Instance candidate"]) {
    assert(find(release, name).dependsOn?.some((edge) => edge.step === clone.name));
  }
  assert(find(release, "Migrate").dependsOn?.some((edge) =>
    edge.step === "Sleep preparation" && edge.condition.type === "succeeded"));
  const activate = find(release, "Hand over the release");
  assertEquals(activate.task.workflowIdOrName, "production-release-activate");
  for (const name of ["Sleep preparation", "Check the candidate", "Check the Instance candidate"]) {
    assert(activate.dependsOn?.some((edge) => edge.step === name));
  }
  const verify = find(handover, "Verify the serving release");
  assertEquals(find(handover, "Switch back").dependsOn, [{ step: verify.name, condition: { type: "failed" } }]);
  assertEquals(find(handover, "Switch back").guard, '${{ inputs.kind == "gateway.release" }}');
  assert(find(release, "Wait for active Operations").guard?.includes('inputs.kind != "gateway.release"'));
  assertEquals(find(handover, "Start Horizon").dependsOn, [
    { step: "Switch the release", condition: { type: "succeeded" } },
  ]);
  // Quiesce stops the former web server; a bounded Ansible wait for queued response bytes runs before retire stops
  // the container, and a timeout there never blocks retire.
  const quiesce = find(handover, "Quiesce the previous live");
  assert(quiesce.dependsOn?.some((edge) => edge.step === verify.name &&
    edge.condition.conditions?.some((condition) => condition.type === "failed")));
  const wait = find(handover, "Wait for queued responses");
  assertEquals(wait.allowFailure, true);
  assert(JSON.stringify(wait.task).includes("timeout 720"));
  const retire = find(handover, "Retire the previous live");
  assertEquals(retire.dependsOn, [
    { step: quiesce.name, condition: { type: "succeeded" } },
    { step: "Write the response wait input", condition: { type: "always" } },
    { step: wait.name, condition: { type: "always" } },
  ]);
  const review = find(handover, "Record eligible versions for cleanup Tasks");
  assertEquals(review.allowFailure, true);
  assertEquals(review.task.workflowIdOrName, "gateway-operation-cleanup");
  const record = find(await steps("workflow-gateway-operation-cleanup"), "Record cleanup candidates");
  assert(record.task.inputs?.argv?.includes("cleanup-versions"));
  // A failed first public check followed by a passing retire probe fails the confirmation, so nothing is filed.
  const confirm = find(handover, "Confirm the Gateway handover");
  assertEquals(review.dependsOn, [
    { step: confirm.name, condition: { type: "succeeded" } },
  ]);
  assert(confirm.dependsOn?.some((edge) => edge.step === retire.name && edge.condition.type === "always"));
  assert(confirm.dependsOn?.some((edge) => edge.step === verify.name && edge.condition.type === "always"));
  assert(JSON.stringify(confirm.task).includes('steps[\\"Verify the serving release\\"].status == \\"succeeded\\"'));
  assert(find(release, "Read the serving release").dependsOn?.every((edge) => edge.condition.type === "always"));
});

Deno.test("a Gateway rollback starts the stopped old without fetch, web, clone or migration and still checks it", async () => {
  const release = await steps("workflow-production-release");
  const find = (name: string) => {
    const step = release.find((step) => step.name === name);
    assert(step, name);
    return step;
  };
  const retained = "(has(inputs.intent.retained) && inputs.intent.retained)";
  for (const name of ["Fetch the commit", "Install the web build", "Clone the prepared release", "Migrate", "Check the migration"]) {
    assert(find(name).guard?.includes(retained), name);
  }
  const build = find("Build the release").task.inputs as unknown as { argv: string };
  assert(build.argv.includes('string(has(inputs.intent.retained) && inputs.intent.retained)'));
  // A skipped migration check must not skip the private readiness check of old.
  assert(find("Check the candidate").dependsOn?.some((edge) => edge.step === "Check the migration" &&
    edge.condition.conditions?.some((condition) => condition.type === "skipped")));
  assert(find("Check the candidate").guard?.includes('steps.exists(k, steps[k].status in ["failed", "cancelled"])'));
  const load = find("Load Swamp on Node 209").task as unknown as { inputs: { intent: { retained: string } } };
  assertEquals(load.inputs.intent.retained, "${{ has(inputs.intent.retained) && inputs.intent.retained }}");
});
