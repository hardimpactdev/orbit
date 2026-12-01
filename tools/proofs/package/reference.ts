// Generate the exact pinned APT command arguments used by Tool write and converge.
import { aptWrite, commands } from "../../../swamp/extensions/behaviors/operations/tools/native.ts";
const input = {manager: "apt", package: "proof-coordinate", user: "root", platform: "linux", architecture: "x86_64",
    repository: null, repository_packages: [], kind: "tool.install", desired_version: "1.0-1"} as const;
const { inventory, candidate, plan } = commands({...input, repository_packages: []});
console.log(JSON.stringify({install: aptWrite(input.package, input.desired_version, true), inventory, candidate, plan}));
