import { assert, assertEquals } from "jsr:@std/assert@1";
import { parse, stringify } from "jsr:@std/yaml@1";
import { nativeAuth } from "./_support/native_auth.ts";
import { Swamp } from "../extensions/behaviors/node-worker/config.ts";

const binary = Deno.env.get("ORBIT_SWAMP_PROOF_BINARY");
const decode = (bytes: Uint8Array) => new TextDecoder().decode(bytes);
const shell = (name: string, run: string, env: Record<string, string> = {}) => ({
    type: "behavior", behaviorType: "command/shell", behaviorName: name, methodName: "execute", inputs: { run, env },
});

Deno.test({ name: "registration keeps the site published during setup when the Route child installs its Caddyfile", ignore: !binary, async fn() {
    const folder = Deno.makeTempDirSync({ prefix: "register-publication-" });
    try {
        const auth = await nativeAuth(folder);
        const call = async (...args: string[]) => {
            const result = await new Deno.Command(binary!, { args, cwd: folder, ...auth }).output();
            assert(result.success, args.slice(0, 3).join(" ") + ": " + decode(result.stderr));
            return decode(result.stdout);
        };
        assert((await call("--version")).includes(Swamp.version));
        await call("repo", "init", folder, "--tool", "none", "--no-vault");
        const create = async (name: string) => JSON.parse(await call("workflow", "create", name, "--json"));
        const child = await create("operation-route-create");
        // Stand in for the Node's whole-file install. Preserve the real parent's child input expression.
        Deno.writeTextFileSync(child.path, stringify({ id: child.id, name: child.name, inputs: { type: "object" }, jobs: [
            { name: "publish", steps: [{ name: "install", task: shell("install", 'printf "%s" "$CONTENT" > Caddyfile',
                { CONTENT: "${{ inputs.intent.caddy[0].content }}" }) }] },
        ] }));
        const parent = await create("operation-instance-register");
        const flow = parse(Deno.readTextFileSync(new URL("../workflows/workflow-operation-instance-register.yaml", import.meta.url))) as {
            id: string; vaults?: string[]; jobs: { labels?: unknown; steps: { labels?: unknown; name: string; task: { inputs?: { env?: Record<string, string> } } }[] }[];
        };
        flow.id = parent.id;
        delete flow.vaults;
        const own = "own.test { respond 200 }\n";
        const sibling = "sibling.test { respond 204 }\n";
        const route = { caddy: [{ node_id: 1, content: own }] };
        // Run the production hold command against a local curl stand-in. Its response is based on the site setup actually wrote.
        Deno.writeTextFileSync(folder + "/curl", `#!/bin/sh
case "$ORBIT_HOLD_URL" in
    */route-hold) exec jq -nc --rawfile current Caddyfile --arg own "$OWN" '{data:{held:[1],route:{caddy:[{node_id:1,content:($current+$own)}]}}}' ;;
    */route-release) touch released ;;
    *) exit 1 ;;
esac
`, { mode: 0o700 });
        for (const job of flow.jobs) {
            delete job.labels;
            for (const step of job.steps) {
                delete step.labels;
                if (step.name === "Create the Route") continue;
                if (step.name === "Run Project setup steps") {
                    step.task = shell("setup", 'printf "%s" "$SITE" > Caddyfile', { SITE: sibling });
                } else if (step.name === "Hold the Route Nodes" || step.name === "Release the Route Nodes") {
                    Object.assign(step.task.inputs!.env!, { PATH: folder + ":/usr/bin:/bin", OWN: own });
                } else {
                    step.task = shell("unused", "true");
                }
            }
        }
        Deno.writeTextFileSync(parent.path, stringify(flow));
        const input = { operation_id: 1, node_id: 1, kind: "instance.register", execution_secrets: {}, intent: {
            protect_environment: false, run_setup: true, setup_steps: [{}], processes: [], route, route_secrets: {},
        } };
        Deno.writeTextFileSync(folder + "/input.json", JSON.stringify(input));
        await call("workflow", "validate", parent.name);
        await call("workflow", "run", parent.name, "--input-file", folder + "/input.json", "--json");
        assertEquals(Deno.readTextFileSync(folder + "/Caddyfile"), sibling + own);
        // The Gateway records publication at terminal projection. Another writer must wait until then.
        assertEquals(await Deno.stat(folder + "/released").catch(() => null), null);

        // A setup-only registration skips publication entirely.
        Deno.writeTextFileSync(folder + "/input.json", JSON.stringify({ ...input, intent: { ...input.intent, route: null } }));
        await call("workflow", "run", parent.name, "--input-file", folder + "/input.json", "--json");
        assertEquals(Deno.readTextFileSync(folder + "/Caddyfile"), sibling);
    } finally {
        Deno.removeSync(folder, { recursive: true });
    }
} });
