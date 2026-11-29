import { assert, assertEquals } from "jsr:@std/assert@1";
import { parse } from "jsr:@std/yaml@1";

Deno.test("task-copy-turn.yml mirrors InstanceContainer::AntigravityModels exactly", () => {
    const plays = parse(Deno.readTextFileSync(new URL("../ansible/task-copy-turn.yml", import.meta.url))) as {
        vars?: { antigravity_models?: Record<string, string[]> };
    }[];
    const playbookModels = plays[1]?.vars?.antigravity_models;
    const php = Deno.readTextFileSync(new URL("../../apps/gateway/app/Domain/Instances/InstanceContainer.php", import.meta.url));
    const block = /public const array AntigravityModels = \[([\s\S]*?)\];/.exec(php)?.[1];
    assert(block, "InstanceContainer::AntigravityModels constant not found");
    const phpModels: Record<string, string[]> = {};
    for (const match of block.matchAll(/'([^']+)'\s*=>\s*\[([^\]]+)\]/g)) {
        phpModels[match[1]] = [...match[2].matchAll(/'([^']+)'/g)].map((effort) => effort[1]);
    }
    assertEquals(playbookModels, phpModels);
});
