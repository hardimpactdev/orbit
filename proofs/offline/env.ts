// A host that runs live proofs exports its settings. None of them may reach these
// tests, so every one imports this file before the modules that read them.
for (const name of Object.keys(process.env)) if (/^(ORBIT_PROOF|WORLD)_/.test(name)) delete process.env[name];
