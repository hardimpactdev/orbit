import { behavior as metadata } from "./stock/extensions/behaviors/operations/project-maintenance/metadata.ts";
import { behavior as inspection } from "./stock/extensions/behaviors/operations/project-maintenance/inspect.ts";

const [inputs, captures, root] = Deno.args;
const intent = JSON.parse(await Deno.readTextFile(inputs));
await metadata.methods.routine.execute(intent, {
    queryData: () => Promise.resolve([]),
    async writeResource(_spec, _name, value) {
        await Deno.writeTextFile(
            `${captures}/routine.json`,
            JSON.stringify({ maintenance: value.result }),
        );
    },
});

const previous = {
    '["apps/gateway","composer","composer"]': {
        "apps/gateway/composer.json": "a".repeat(40),
        "apps/gateway/composer.lock": "c".repeat(40),
    },
};
const tree = [
    { path: "README.md", sha: "e".repeat(40), type: "blob" },
    ...Object.entries(Object.values(previous)[0])
        .map(([path, sha]) => ({ path, sha, type: "blob" })),
];
await Deno.writeTextFile(
    `${root}/tree.json`,
    JSON.stringify({ sha: "d".repeat(40), truncated: false, tree }),
);
await inspection.methods.select.execute({
    project: {
        id: 78,
        repository: "https://github.com/hardimpactdev/orbit.git",
        default_branch: "main",
        check: "composer check",
    },
    commit: "b".repeat(40),
    root,
    previous,
}, {
    queryData: () => Promise.resolve([]),
    async writeResource(_spec, _name, value) {
        await Deno.writeTextFile(
            `${captures}/detect.json`,
            JSON.stringify({ manifests: value }),
        );
    },
});
