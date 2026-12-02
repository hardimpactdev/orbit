import { behavior as inspection } from "./extensions/behaviors/operations/project-maintenance/inspect.ts";
import { behavior as metadata } from "./extensions/behaviors/operations/project-maintenance/metadata.ts";

const args = JSON.parse(await new Response(Deno.stdin.readable).text());
const context = {
    queryData: () => Promise.resolve([]),
    writeResource(_spec: string, _name: string, value: unknown) {
        console.log(JSON.stringify(value));
        return Promise.resolve(null);
    },
};
if (Deno.args[0] === "project.detect") {
    await inspection.methods.select.execute(args, context);
} else if (Deno.args[0] === "project.observe") {
    await metadata.methods.evidence.execute(args, context);
}
