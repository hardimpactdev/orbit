/**
 * Swamp loads a workflow only when each `type` of its input schema names one type: it skips a workflow whose schema gives a list,
 * such as `type: [string, 'null']`, as broken, and refuses every start of it. A value that may be null says so with `anyOf`.
 */
import { assertEquals } from "jsr:@std/assert@1.0.19";
import { parse } from "jsr:@std/yaml@1";

const folder = new URL("../workflows/", import.meta.url);

const listTypes = (schema: unknown, path: string): string[] => {
    if (Array.isArray(schema)) {
        return schema.flatMap((item, index) => listTypes(item, `${path}[${index}]`));
    }
    if (schema === null || typeof schema !== "object") {
        return [];
    }
    return Object.entries(schema).flatMap(([key, value]) =>
        key === "type" && typeof value !== "string" ? [`${path}.type`] : listTypes(value, `${path}.${key}`));
};

Deno.test("every workflow input schema names one type per `type`, so Swamp loads the workflow", () => {
    const broken = [...Deno.readDirSync(folder)].filter((entry) => entry.name.endsWith(".yaml")).map((entry) => entry.name).sort()
        .flatMap((name) => {
            const workflow = parse(Deno.readTextFileSync(new URL(name, folder))) as { inputs?: unknown };
            return listTypes(workflow?.inputs, "inputs").map((path) => `${name}: ${path}`);
        });
    assertEquals(broken, []);
});
