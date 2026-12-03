// Run the stock input writer and materializer against the explicitly configured Swamp bundle.
const [bundle, folder] = Deno.args;
const buffer = await new Response(Deno.stdin.readable).text();
const { intent, verifier } = JSON.parse(buffer);
if (intent.roles?.length !== 0 || !/^[0-9a-f]{64}$/.test(verifier)) {
    throw new Error("Invalid base converge input");
}
const { behavior } = await import(
    `file://${bundle}/extensions/behaviors/operations/ansible-input/write.ts`
);
const context = {
    extensionFile(path: string) { return `${bundle}/${path}`; },
    async writeResource() {},
};
await behavior.methods.write.execute({ intent, path: `${folder}/intent.json` }, context);
await Deno.writeTextFile(`${folder}/secret-agent_verifier`, verifier, { mode: 0o600 });
const phases = await behavior.methods.convergeInput.execute({ folder, operation_id: 1 }, context);
console.log(JSON.stringify(phases.unchanged));
