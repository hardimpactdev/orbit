const fs = require('node:fs');
const https = require('node:https');
const Module = require('node:module');

const origin = new URL(process.env.ORBIT_VAULT_ORIGIN).origin;
const agent = new https.Agent({
    ca: fs.readFileSync(process.env.ORBIT_VAULT_CA),
    rejectUnauthorized: true,
});

// Bitwarden CLI 2026.6.0 sets its global fetch from this CommonJS import.
const load = Module._load;
Module._load = function (name, ...args) {
    const dependency = load.call(this, name, ...args);
    if (name !== 'node-fetch') return dependency;

    const fetch = Object.assign((input, options) => {
        const request = new dependency.Request(input, options);
        if (new URL(request.url).origin !== origin) {
            throw new Error('Vault origin refused');
        }
        return dependency(request, {agent, redirect: 'error'});
    }, dependency);
    fetch.default = fetch;
    return fetch;
};
