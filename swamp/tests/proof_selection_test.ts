/** Validates `swamp/proof/selection.txt`: every rule parses under the Gateway/CI grammar and maps to real fleet proof cases. */
import { assert, assertEquals } from "jsr:@std/assert@1";
import { fromFileUrl, join } from "jsr:@std/path@1";

const ROOT = fromFileUrl(new URL("../../", import.meta.url));
const SELECTION_PATH = join(ROOT, "swamp/proof/selection.txt");
const GLOB_PATTERN = /^[^\s\\\[\]{}!/][^\s\\\[\]{}!]*$/;
const COMMAND_PATTERN = /^[a-z][a-z0-9_-]*(?::[a-z][a-z0-9_-]*)+$/;

type ParsedRule =
    | { line: number; glob: string; kind: "skip" }
    | { line: number; glob: string; kind: "everything" }
    | { line: number; glob: string; kind: "none"; reason: string }
    | { line: number; glob: string; kind: "commands"; commands: string[] };

function selectionRegex(glob: string): RegExp {
    let pattern = "^";
    for (let i = 0; i < glob.length;) {
        if (glob.startsWith("**/", i)) {
            pattern += "(?:.*/)?";
            i += 3;
        } else if (glob.startsWith("**", i)) {
            pattern += ".*";
            i += 2;
        } else if (glob[i] === "*") {
            pattern += "[^/]*";
            i += 1;
        } else if (glob[i] === "?") {
            pattern += "[^/]";
            i += 1;
        } else {
            pattern += glob[i].replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
            i += 1;
        }
    }
    return new RegExp(`${pattern}$`);
}

function parseSelection(text: string): ParsedRule[] {
    const rules: ParsedRule[] = [];
    const lines = text.split(/\r\n|\n|\r/);
    for (let index = 0; index < lines.length; index++) {
        const line = lines[index].trim();
        const lineNumber = index + 1;
        if (!line || line.startsWith("#")) continue;
        const match = /^(\S+)\s+(.+)$/.exec(line);
        assert(match !== null, `selection.txt line ${lineNumber}: expected '<glob> <value>'`);
        const [, glob, rawValue] = match;
        assert(GLOB_PATTERN.test(glob), `selection.txt line ${lineNumber}: invalid glob [${glob}]`);
        const value = rawValue.trim();
        if (value === "skip") {
            rules.push({ line: lineNumber, glob, kind: "skip" });
        } else if (value === "*") {
            rules.push({ line: lineNumber, glob, kind: "everything" });
        } else if (value.startsWith("none:")) {
            const reason = value.slice(5).trim();
            assert(reason.length > 0, `selection.txt line ${lineNumber}: 'none:' requires a reason`);
            rules.push({ line: lineNumber, glob, kind: "none", reason });
        } else {
            const commands = value.split(/\s+/);
            for (const command of commands) {
                assert(COMMAND_PATTERN.test(command), `selection.txt line ${lineNumber}: invalid command [${command}]`);
            }
            rules.push({ line: lineNumber, glob, kind: "commands", commands });
        }
    }
    return rules;
}

function casesFileFor(command: string): string {
    const colon = command.indexOf(":");
    const family = command.slice(0, colon);
    const name = command.slice(colon + 1).replaceAll(":", "-");
    return `swamp/proof/${family}/${name}.cases.yaml`;
}

function hasCasesFile(command: string): boolean {
    try {
        return Deno.statSync(join(ROOT, casesFileFor(command))).isFile;
    } catch {
        return false;
    }
}

function matchRule(rules: ParsedRule[], path: string): ParsedRule | null {
    for (let i = rules.length - 1; i >= 0; i--) {
        if (selectionRegex(rules[i].glob).test(path)) return rules[i];
    }
    return null;
}

Deno.test("every rule in swamp/proof/selection.txt parses and every command rule resolves to an existing fleet proof case", () => {
    const rules = parseSelection(Deno.readTextFileSync(SELECTION_PATH));
    assert(rules.length > 0, "selection.txt must not be empty");

    for (const rule of rules) {
        if (rule.kind !== "commands") continue;
        const existing = rule.commands.filter(hasCasesFile);
        assert(
            existing.length > 0,
            `selection.txt line ${rule.line} (${rule.glob}): none of [${rule.commands.join(", ")}] has a cases file under swamp/proof/`,
        );
    }

    const selfRule = matchRule(rules, "swamp/proof/selection.txt");
    assert(selfRule !== null && selfRule.kind === "none", "swamp/proof/selection.txt must map to a 'none:' rule");
});

function listFiles(dir: string, prefix = ""): string[] {
    const out: string[] = [];
    for (const entry of Deno.readDirSync(dir)) {
        if (entry.name === "target" || entry.name === "node_modules" || entry.name === ".git") continue;
        const rel = prefix ? `${prefix}/${entry.name}` : entry.name;
        const full = join(dir, entry.name);
        if (entry.isDirectory) {
            out.push(...listFiles(full, rel));
        } else if (entry.isFile) {
            out.push(rel);
        }
    }
    return out;
}

Deno.test("every Rust Gateway proof mapping in swamp/proof/selection.txt matches real sources and selects an existing cases file", () => {
    const rules = parseSelection(Deno.readTextFileSync(SELECTION_PATH));
    const rustCommandRules = rules.filter((rule): rule is Extract<ParsedRule, { kind: "commands" }> =>
        rule.kind === "commands" && rule.glob.startsWith("apps/gateway-rust/")
    );
    assert(rustCommandRules.length > 0, "expected apps/gateway-rust/ command mappings in selection.txt");
    const rustFiles = listFiles(join(ROOT, "apps/gateway-rust"), "apps/gateway-rust");

    for (const rule of rustCommandRules) {
        const regex = selectionRegex(rule.glob);
        const matchedFiles = rustFiles.filter((file) => regex.test(file) && !/\.(md|mdx|mmd)$/.test(file));
        assert(matchedFiles.length > 0, `selection.txt line ${rule.line}: glob [${rule.glob}] matches no non-doc files in the repository`);
        for (const file of matchedFiles) {
            const winning = matchRule(rules, file);
            assert(winning !== null && winning.kind === "commands", `${file}: expected a command rule, got ${winning?.kind ?? "unmapped"}`);
            assert(
                winning.commands.some(hasCasesFile),
                `${file}: winning commands [${winning.commands.join(", ")}] resolve to no existing cases file`,
            );
        }
    }

    const packaging = matchRule(rules, "apps/gateway-rust/swamp/service-packaging/probe");
    assert(packaging !== null && packaging.kind === "commands");
    assertEquals(packaging.commands, ["gateway:release-deploy"]);
    assert(hasCasesFile("gateway:release-deploy"));
});
