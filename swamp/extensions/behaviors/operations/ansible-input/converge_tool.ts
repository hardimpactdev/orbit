import { z } from "npm:zod@4.4.3";
import { allows, exactMatches, PackageInput, Repository, safeVersion, ToolRefusal, validateConstraint } from "../tools/contract.ts";
import { aptWrite, candidate, commands, homebrewReadable, inventory, preferences, refreshed } from "../tools/native.ts";
import { candidate as checkCandidate, writeInventory } from "../tools/write_policy.ts";

const Observation = z.object({ rc: z.number().int(), stdout: z.string(), stderr: z.string().default("") });
const step = (value: unknown) => {
    const observation = Observation.parse(value);
    return { status: "succeeded", outputs: { exitCode: observation.rc, stdout: observation.stdout, stderr: observation.stderr } };
};

/**
 * The preferences an apt repository is published with, before its source: priority 990 for the owned Tools that reference it, 1 for every
 * other package of its origins.
 */
export function repositoryState(value: unknown): Record<string, unknown> {
    const payload = z.object({ repository: Repository, repository_packages: z.array(z.string().regex(/^[a-z0-9][a-z0-9+.-]{0,254}$/)).max(256) }).parse(value);
    return { repository_preferences_held: preferences(payload.repository, [...new Set(payload.repository_packages)].sort()) };
}

/** Local policy only. Ansible owns every machine read, mutation and failure boundary. */
export function toolState(mode: string, value: unknown): Record<string, unknown> {
    if (mode === "repository") return repositoryState(value);
    const payload = z.object({
        tool: z.record(z.string(), z.unknown()), node_id: z.number().int().positive(), user: z.string(),
        version: z.unknown().optional(), query: z.unknown().optional(), candidate: z.unknown().optional(),
        os: Observation.optional(), refresh: Observation.optional(), installed: z.array(z.string()).default([]),
    }).parse(value);
    const input = { ...PackageInput.parse({ platform: "linux", architecture: "x86_64", ...payload.tool,
        node_id: payload.node_id, user: payload.user }), kind: "tool.install" as const, intent_only: false, materialize: null };
    validateConstraint(input);
    const argv = commands(input);
    if (mode === "plan") {
        if (payload.tool.manager_unavailable === true) {
            throw new ToolRefusal("tool.manager_unsupported");
        }
        if (z.array(z.string()).parse(payload.tool.protected).includes(input.package)) {
            throw new ToolRefusal("tool.package_protected");
        }
        return argv;
    }
    if (mode === "pins") {
        // The preferences this Tool's repository gets once the Tool is verified installed: its owned members, the Tools of the repository
        // this run already installed, and this one.
        const packages = [...new Set([...input.repository_packages, ...payload.installed])].sort();
        const { repository_preferences } = commands({ ...input, repository_packages: packages, package_owned: payload.tool.owned === true });
        return { repository_preferences };
    }
    const raw = inventory(input, step(payload.version), step(payload.query), payload.os ? step(payload.os) : null);
    const { facts, present } = writeInventory(raw);
    const version = present ? facts.versions![0] as string : null;
    // A package Orbit never installed, adopted or observed for this Tool is not taken over, whatever the Tool's last status.
    if (mode === "inspect" && present && payload.tool.owned !== true) {
        throw new ToolRefusal("tool.package_already_installed");
    }
    const matching = version !== null && allows(input, version) && exactMatches(input, version);
    // A held apt package is not changed: at its coordinate it needs no write, otherwise the hold blocks the Tool.
    if (mode === "inspect" && facts.held === true && !matching) throw new ToolRefusal("tool.package_held");
    if (mode === "inspect") return { installed_version: version, needs_write: !matching };
    if (mode === "verify") {
        if (!matching) throw new ToolRefusal("tool.installed_version_mismatch");
        return { installed_version: version };
    }
    if (mode !== "candidate") throw new Error("Unknown Tool policy operation");
    if (input.manager === "brew-cask" && input.platform === "linux") refreshed(payload.refresh ? step(payload.refresh) : null);
    const { version: selected } = checkCandidate(input, candidate(input, step(payload.candidate), raw));
    if (!safeVersion(selected)) throw new ToolRefusal("tool.candidate_version_unavailable");
    const write = input.manager === "apt" ? aptWrite(input.package, selected, input.desired_version !== null)
        : commands({ ...input, desired_version: selected,
            kind: present && (input.manager.startsWith("brew") || input.manager === "vp") ? "tool.update" : input.kind }).write;
    return { write };
}

if (import.meta.main) {
    // The phase asks this once, before it judges a Tool. Reaching this line proves that the runtime loaded the policy and its imports.
    if (Deno.args[0] === "check") {
        console.log(JSON.stringify({ ready: true }));
        Deno.exit(0);
    }
    // The Tools phase applies the Homebrew prefix rule with this argv whether or not a Tool wrote with brew.
    if (Deno.args[0] === "readable") {
        console.log(JSON.stringify(homebrewReadable()));
        Deno.exit(0);
    }
    try {
        const input = await new Response(Deno.stdin.readable).json();
        console.log(JSON.stringify(toolState(Deno.args[0], input)));
    } catch (error) {
        // Never return package-manager output or arbitrary exception text to an Operation.
        // Emit null for unnamed helper failures so the Gateway selects tool.install_failed or tool.update_failed.
        console.log(JSON.stringify({ error_code: error instanceof ToolRefusal ? error.code : null }));
        Deno.exit(1);
    }
}
