// Tests for `browser_passkeys.js`, the passkey shim Conn injects into HTTPS pages.
// Run with `node --test crates/conn-panel-browser/src/browser_passkeys.test.mjs` from `apps/gpui`.
// The shim runs in a `node:vm` context with a stand-in for the WebAuthn classes.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import vm from "node:vm";

const PREFIX = "__CONN_OVERLAY_RPC__:";
const PLACEHOLDER = '"__CONN_PASSKEY_TOKEN__"';
const source = readFileSync(new URL("./browser_passkeys.js", import.meta.url), "utf8");

function page({ protocol = "https:", topFrame = true, secure = true } = {}) {
  class CredentialsContainer {
    create() {
      return Promise.resolve("native-create");
    }
    get() {
      return Promise.resolve("native-get");
    }
  }
  class PublicKeyCredential {
    static async getClientCapabilities() {
      return { conditionalCreate: true, conditionalGet: false, hybridTransport: false };
    }
  }
  class AuthenticatorAttestationResponse {}
  class AuthenticatorAssertionResponse {}
  const messages = [];
  const timers = [];
  let uuid = 0;
  const sandbox = {
    CredentialsContainer,
    PublicKeyCredential,
    AuthenticatorAttestationResponse,
    AuthenticatorAssertionResponse,
    DOMException,
    TextEncoder,
    btoa,
    atob,
    location: { protocol },
    isSecureContext: secure,
    navigator: { credentials: new CredentialsContainer() },
    console: { debug: (line) => messages.push(line) },
    crypto: { randomUUID: () => `request-${++uuid}` },
    setTimeout: (fn, ms) => timers.push({ fn, ms, live: true }),
    clearTimeout: (handle) => {
      if (timers[handle - 1]) timers[handle - 1].live = false;
    },
  };
  sandbox.window = sandbox;
  sandbox.top = topFrame ? sandbox : {};
  vm.createContext(sandbox);
  assert.ok(source.includes(PLACEHOLDER), "the token placeholder is in the shim");
  vm.runInContext(source.replace(PLACEHOLDER, '"tok"'), sandbox);
  const sent = () =>
    messages.filter((line) => line.startsWith(PREFIX)).map((line) => JSON.parse(line.slice(PREFIX.length)));
  return { sandbox, sent, timers, CredentialsContainer, PublicKeyCredential };
}

const bytes = (...values) => new Uint8Array(values);
const getOptions = (extra = {}) => ({
  publicKey: { challenge: new Uint8Array(16).fill(1), rpId: "example.com", timeout: 5000, ...extra },
});

const assertion = {
  id: "AQID",
  rawId: "AQID",
  type: "public-key",
  authenticatorAttachment: "platform",
  clientExtensionResults: {},
  response: { clientDataJSON: "AQ", authenticatorData: "Ag", signature: "Aw", userHandle: "BA" },
};
const attestation = {
  id: "AQID",
  rawId: "AQID",
  type: "public-key",
  authenticatorAttachment: "platform",
  clientExtensionResults: { credProps: { rk: true } },
  response: {
    clientDataJSON: "AQ",
    attestationObject: "Ag",
    authenticatorData: "Aw",
    publicKey: "BA",
    publicKeyAlgorithm: -7,
    transports: ["internal"],
  },
};

test("sends a sign-in in the extension's wire format with the page token", async () => {
  const { sandbox, sent } = page();
  const options = getOptions({
    allowCredentials: [{ type: "public-key", id: bytes(1, 2, 3) }],
    user: undefined,
  });
  const result = sandbox.navigator.credentials.get(options);
  const [request] = sent();
  assert.equal(request.type, "passkey");
  assert.equal(request.token, "tok");
  assert.equal(request.op, "start");
  assert.equal(request.mode, "passkey-get");
  assert.equal(request.id, "request-1");
  const wire = JSON.parse(request.options);
  assert.deepEqual(Object.keys(wire), ["publicKey"]);
  assert.equal(wire.publicKey.challenge, "AQEBAQEBAQEBAQEBAQEBAQ");
  assert.equal(wire.publicKey.allowCredentials[0].id, "AQID");
  assert.equal(wire.publicKey.rpId, "example.com");

  sandbox.__CONN_PASSKEY_REPLY__("request-1", true, JSON.stringify(assertion));
  const credential = await result;
  assert.ok(credential instanceof sandbox.PublicKeyCredential);
  assert.ok(credential.response instanceof sandbox.AuthenticatorAssertionResponse);
  assert.equal(credential.id, "AQID");
  assert.deepEqual([...new Uint8Array(credential.rawId)], [1, 2, 3]);
  assert.deepEqual([...new Uint8Array(credential.response.signature)], [3]);
  assert.deepEqual([...new Uint8Array(credential.response.userHandle)], [4]);
  assert.equal(credential.authenticatorAttachment, "platform");
  assert.equal(JSON.stringify(credential.getClientExtensionResults()), "{}");
  assert.equal(credential.toJSON().id, "AQID");
});

test("sends a creation and rebuilds the attestation response", async () => {
  const { sandbox, sent } = page();
  const result = sandbox.navigator.credentials.create({
    publicKey: {
      challenge: bytes(...new Array(16).fill(9)),
      rp: { name: "Example", id: "example.com" },
      user: { id: bytes(7, 8), name: "nick", displayName: "Nick" },
      pubKeyCredParams: [{ type: "public-key", alg: -7 }],
      excludeCredentials: [{ type: "public-key", id: bytes(5) }],
    },
  });
  const [request] = sent();
  assert.equal(request.mode, "passkey-create");
  const wire = JSON.parse(request.options).publicKey;
  assert.equal(wire.user.id, "Bwg");
  assert.equal(wire.user.name, "nick");
  assert.equal(wire.excludeCredentials[0].id, "BQ");

  sandbox.__CONN_PASSKEY_REPLY__(request.id, true, JSON.stringify(attestation));
  const credential = await result;
  assert.ok(credential.response instanceof sandbox.AuthenticatorAttestationResponse);
  assert.deepEqual([...new Uint8Array(credential.response.attestationObject)], [2]);
  assert.deepEqual([...new Uint8Array(credential.response.getAuthenticatorData())], [3]);
  assert.deepEqual([...new Uint8Array(credential.response.getPublicKey())], [4]);
  assert.equal(credential.response.getPublicKeyAlgorithm(), -7);
  assert.equal(JSON.stringify(credential.response.getTransports()), '["internal"]');
  assert.equal(JSON.stringify(credential.getClientExtensionResults()), '{"credProps":{"rk":true}}');
});

test("maps Vault errors to DOMException names", async () => {
  for (const name of ["NotAllowedError", "InvalidStateError", "SecurityError", "NotSupportedError", "AbortError"]) {
    const { sandbox, sent } = page();
    const result = sandbox.navigator.credentials.get(getOptions());
    sandbox.__CONN_PASSKEY_REPLY__(sent()[0].id, false, name);
    await assert.rejects(result, (error) => error instanceof DOMException && error.name === name);
  }
  for (const unknown of ["Surprise", undefined]) {
    const { sandbox, sent } = page();
    const result = sandbox.navigator.credentials.get(getOptions());
    sandbox.__CONN_PASSKEY_REPLY__(sent()[0].id, false, unknown);
    await assert.rejects(result, (error) => error.name === "NotAllowedError");
  }
});

test("a bad credential rejects with NotAllowedError", async () => {
  const { sandbox, sent } = page();
  const result = sandbox.navigator.credentials.get(getOptions());
  sandbox.__CONN_PASSKEY_REPLY__(sent()[0].id, true, "not json");
  await assert.rejects(result, (error) => error.name === "NotAllowedError");
});

test("ignores a reply for a request it does not hold", async () => {
  const { sandbox, sent } = page();
  const result = sandbox.navigator.credentials.get(getOptions());
  sandbox.__CONN_PASSKEY_REPLY__("someone-else", true, JSON.stringify(assertion));
  sandbox.__CONN_PASSKEY_REPLY__(sent()[0].id, false, "NotAllowedError");
  await assert.rejects(result, (error) => error.name === "NotAllowedError");
});

test("allows one ceremony at a time", async () => {
  const { sandbox, sent } = page();
  const first = sandbox.navigator.credentials.get(getOptions());
  await assert.rejects(sandbox.navigator.credentials.get(getOptions()), (error) => error.name === "NotAllowedError");
  assert.equal(sent().length, 1);
  sandbox.__CONN_PASSKEY_REPLY__(sent()[0].id, true, JSON.stringify(assertion));
  await first;
  // The slot is free again.
  const next = sandbox.navigator.credentials.get(getOptions());
  assert.equal(sent().length, 2);
  sandbox.__CONN_PASSKEY_REPLY__(sent()[1].id, false, "NotAllowedError");
  await assert.rejects(next);
});

test("an AbortSignal cancels the ceremony and tells Conn", async () => {
  const { sandbox, sent } = page();
  const controller = new AbortController();
  const result = sandbox.navigator.credentials.get({ ...getOptions(), signal: controller.signal });
  controller.abort();
  await assert.rejects(result, (error) => error.name === "AbortError");
  assert.deepEqual(
    sent().map((message) => message.op),
    ["start", "abort"],
  );
  assert.equal(sent()[1].id, sent()[0].id);
  // A late reply cannot resolve it.
  sandbox.__CONN_PASSKEY_REPLY__(sent()[0].id, true, JSON.stringify(assertion));
});

test("an already aborted signal rejects without asking Conn", async () => {
  const { sandbox, sent } = page();
  const controller = new AbortController();
  controller.abort();
  await assert.rejects(
    sandbox.navigator.credentials.get({ ...getOptions(), signal: controller.signal }),
    (error) => error.name === "AbortError",
  );
  assert.equal(sent().length, 0);
});

test("times out like the extension: the page's timeout, between 1 s and 120 s", async () => {
  for (const [requested, expected] of [
    [500, 1000],
    [5000, 5000],
    [900000, 120000],
    [undefined, 120000],
  ]) {
    const { sandbox, sent, timers } = page();
    const result = sandbox.navigator.credentials.get(getOptions({ timeout: requested }));
    assert.equal(timers[0].ms, expected);
    timers[0].fn();
    await assert.rejects(result, (error) => error.name === "NotAllowedError");
    assert.deepEqual(
      sent().map((message) => message.op),
      ["start", "abort"],
    );
  }
});

test("other credential types, silent requests and conditional creation stay native", async () => {
  const { sandbox, sent } = page();
  assert.equal(await sandbox.navigator.credentials.get({ password: true }), "native-get");
  assert.equal(await sandbox.navigator.credentials.get({}), "native-get");
  assert.equal(await sandbox.navigator.credentials.get(), "native-get");
  assert.equal(await sandbox.navigator.credentials.create({ password: { id: "a", password: "b" } }), "native-create");
  assert.equal(
    await sandbox.navigator.credentials.create({ ...getOptions(), mediation: "conditional" }),
    "native-create",
  );
  assert.equal(await sandbox.navigator.credentials.get({ ...getOptions(), mediation: "silent" }), "native-get");
  assert.equal(sent().length, 0);
});

test("reports platform support and conditional sign-in, but no conditional creation", async () => {
  const { sandbox } = page();
  assert.equal(await sandbox.PublicKeyCredential.isUserVerifyingPlatformAuthenticatorAvailable(), true);
  assert.equal(await sandbox.PublicKeyCredential.isConditionalMediationAvailable(), true);
  const capabilities = await sandbox.PublicKeyCredential.getClientCapabilities();
  assert.equal(capabilities.conditionalGet, true);
  assert.equal(capabilities.conditionalCreate, false);
  assert.equal(capabilities.passkeyPlatformAuthenticator, true);
  assert.equal(capabilities.hybridTransport, false, "the browser's other answers stay");
});

// What a login page does as it loads: offer a passkey under its form, with no user gesture.
const offer = (sandbox, extra = {}) =>
  sandbox.navigator.credentials.get({ ...getOptions({ allowCredentials: [] }), mediation: "conditional", ...extra });
// Listens for both outcomes first, then gives them a whole turn to arrive.
const isPending = async (promise) => {
  let pending = true;
  const settled = () => {
    pending = false;
  };
  promise.then(settled, settled);
  await new Promise((resolve) => setImmediate(resolve));
  return pending;
};
// A reply whose credential names the request it answers, so a test can tell whose it got.
const replyFor = (id, answer = assertion) => JSON.stringify({ ...answer, id: `credential-of-${id}` });
const ops = (sent) => sent().map((message) => `${message.op}:${message.id}`);

test("the pending check tells a settled promise from a pending one", async () => {
  assert.equal(await isPending(new Promise(() => {})), true);
  assert.equal(await isPending(Promise.resolve("a credential")), false);
  assert.equal(await isPending(Promise.reject(new Error("no"))), false);
  // As the shim settles one: by a reply to the request.
  const { sandbox, sent } = page();
  const answered = offer(sandbox);
  assert.equal(await isPending(answered), true);
  sandbox.__CONN_PASSKEY_REPLY__(sent()[0].id, true, JSON.stringify(assertion));
  assert.equal(await isPending(answered), false);
  const refused = offer(sandbox);
  sandbox.__CONN_PASSKEY_REPLY__(sent()[1].id, false, "SecurityError");
  assert.equal(await isPending(refused), false);
});

test("a conditional sign-in says so on the wire and resolves with the credential", async () => {
  const { sandbox, sent, timers } = page();
  const result = offer(sandbox);
  assert.equal(sent().length, 1);
  const [request] = sent();
  assert.equal(request.op, "start");
  assert.equal(request.mode, "passkey-get");
  assert.equal(request.token, "tok");
  assert.equal(request.conditional, true);
  assert.equal(JSON.parse(request.options).publicKey.rpId, "example.com");
  assert.equal(timers.length, 0, "a passive request never times out by itself");

  sandbox.__CONN_PASSKEY_REPLY__(request.id, true, JSON.stringify(assertion));
  const credential = await result;
  assert.ok(credential instanceof sandbox.PublicKeyCredential);
  assert.deepEqual([...new Uint8Array(credential.response.signature)], [3]);
});

test("explicit requests carry no conditional field", () => {
  for (const [method, mediation] of [
    ["get", undefined],
    ["get", "optional"],
    ["get", "required"],
    ["create", undefined],
  ]) {
    const { sandbox, sent } = page();
    void sandbox.navigator.credentials[method]({ ...getOptions(), mediation });
    assert.deepEqual(Object.keys(sent()[0]), ["type", "token", "op", "id", "mode", "options"]);
  }
});

test("a conditional sign-in without a match stays pending until its AbortSignal", async () => {
  for (const name of ["NotAllowedError", "AbortError", "InvalidStateError", "Surprise", undefined]) {
    const { sandbox, sent } = page();
    const controller = new AbortController();
    const result = offer(sandbox, { signal: controller.signal });
    sandbox.__CONN_PASSKEY_REPLY__(sent()[0].id, false, name);
    assert.ok(await isPending(result), `${name}`);
    // Conn already ended it: a second answer changes nothing.
    sandbox.__CONN_PASSKEY_REPLY__(sent()[0].id, true, JSON.stringify(assertion));
    assert.ok(await isPending(result), `${name}`);
    controller.abort();
    await assert.rejects(result, (error) => error.name === "AbortError");
  }
  const { sandbox, sent } = page();
  const result = offer(sandbox);
  sandbox.__CONN_PASSKEY_REPLY__(sent()[0].id, true, "not json");
  assert.ok(await isPending(result), "a broken answer is no match");
});

test("a conditional sign-in Vault can never serve rejects", async () => {
  for (const name of ["SecurityError", "NotSupportedError"]) {
    const { sandbox, sent } = page();
    const result = offer(sandbox);
    sandbox.__CONN_PASSKEY_REPLY__(sent()[0].id, false, name);
    await assert.rejects(result, (error) => error instanceof DOMException && error.name === name);
  }
});

test("an AbortSignal cancels a conditional sign-in and tells Conn", async () => {
  const { sandbox, sent } = page();
  const controller = new AbortController();
  const result = offer(sandbox, { signal: controller.signal });
  const reason = new Error("the form was sent");
  controller.abort(reason);
  await assert.rejects(result, (error) => error === reason);
  assert.deepEqual(ops(sent), ["start:request-1", "abort:request-1"]);
  sandbox.__CONN_PASSKEY_REPLY__("request-1", true, JSON.stringify(assertion));
});

test("a conditional sign-in is checked like an explicit one", async () => {
  const { sandbox, sent } = page();
  const aborted = new AbortController();
  aborted.abort();
  await assert.rejects(offer(sandbox, { signal: aborted.signal }), (error) => error.name === "AbortError");
  await assert.rejects(offer(sandbox, { publicKey: { rpId: "example.com" } }), (error) => error.name === "TypeError");
  await assert.rejects(
    offer(sandbox, { publicKey: { challenge: new Uint8Array(5000) } }),
    (error) => error.name === "NotSupportedError",
  );
  const many = Array.from({ length: 400 }, () => ({ type: "public-key", id: bytes(1, 2, 3, 4, 5, 6) }));
  await assert.rejects(offer(sandbox, getOptions({ allowCredentials: many })), (error) => error.name === "NotSupportedError");
  assert.equal(sent().length, 0);
});

test("an explicit ceremony takes the place of a conditional sign-in at once", async () => {
  for (const [method, answer] of [
    ["get", assertion],
    ["create", attestation],
  ]) {
    const { sandbox, sent } = page();
    const controller = new AbortController();
    const passive = offer(sandbox, { signal: controller.signal });
    const explicit = sandbox.navigator.credentials[method](getOptions());
    // Conn hears that the offer is gone before it hears of the ceremony.
    assert.deepEqual(ops(sent), ["start:request-1", "abort:request-1", "start:request-2"]);

    // A late credential for the offer reaches neither promise.
    sandbox.__CONN_PASSKEY_REPLY__("request-1", true, replyFor("request-1"));
    assert.ok(await isPending(passive), `${method}: the lost offer`);
    assert.ok(await isPending(explicit), `${method}: the ceremony`);

    sandbox.__CONN_PASSKEY_REPLY__("request-2", true, replyFor("request-2", answer));
    assert.equal((await explicit).id, "credential-of-request-2", "its own credential, not the offer's");
    assert.ok(await isPending(passive), "the page hears nothing of the offer it lost");
    controller.abort();
    await assert.rejects(passive, (error) => error.name === "AbortError");
    assert.equal(sent().length, 3, "Conn was told already");
  }
});

test("a conditional sign-in never disturbs an explicit ceremony", async () => {
  const { sandbox, sent } = page();
  const explicit = sandbox.navigator.credentials.get(getOptions());
  const passive = offer(sandbox);
  assert.ok(!ops(sent).includes("abort:request-1"));
  // Conn declines the offer while the ceremony runs.
  sandbox.__CONN_PASSKEY_REPLY__("request-2", false, "NotAllowedError");
  assert.ok(await isPending(passive));
  assert.ok(await isPending(explicit));
  sandbox.__CONN_PASSKEY_REPLY__("request-1", true, replyFor("request-1"));
  assert.equal((await explicit).id, "credential-of-request-1");
  assert.ok(await isPending(passive));
});

test("a newer conditional sign-in takes the place of the last one", async () => {
  const { sandbox, sent } = page();
  const first = offer(sandbox);
  const second = offer(sandbox);
  assert.deepEqual(ops(sent), ["start:request-1", "abort:request-1", "start:request-2"]);
  sandbox.__CONN_PASSKEY_REPLY__("request-1", true, replyFor("request-1"));
  assert.ok(await isPending(first));
  assert.ok(await isPending(second));
  sandbox.__CONN_PASSKEY_REPLY__("request-2", true, replyFor("request-2"));
  assert.equal((await second).id, "credential-of-request-2");
  assert.ok(await isPending(first));
});

test("rejects options it cannot encode", async () => {
  const { sandbox, sent } = page();
  await assert.rejects(
    sandbox.navigator.credentials.get({ publicKey: { rpId: "example.com" } }),
    (error) => error.name === "TypeError",
  );
  await assert.rejects(
    sandbox.navigator.credentials.get({ publicKey: { challenge: new Uint8Array(5000) } }),
    (error) => error.name === "NotSupportedError",
  );
  await assert.rejects(
    sandbox.navigator.credentials.get(getOptions({ allowCredentials: [{ type: "public-key", id: new Uint8Array(0) }] })),
    (error) => error.name === "TypeError",
  );
  const big = sandbox.navigator.credentials.get(
    getOptions({ allowCredentials: Array.from({ length: 400 }, () => ({ type: "public-key", id: bytes(1, 2, 3, 4, 5, 6) })) }),
  );
  await assert.rejects(big, (error) => error.name === "NotSupportedError");
  assert.equal(sent().length, 0);
});

test("installs nothing outside the top frame of a secure HTTPS page", async () => {
  for (const options of [{ protocol: "http:" }, { topFrame: false }, { secure: false }]) {
    const { sandbox, sent, CredentialsContainer } = page(options);
    assert.equal(sandbox.__CONN_PASSKEY_REPLY__, undefined);
    assert.equal(sandbox.__CONN_GPUI_PASSKEYS__, undefined);
    assert.equal(await sandbox.navigator.credentials.get(getOptions()), "native-get");
    assert.equal(CredentialsContainer.prototype.get.name, "get");
    assert.equal(sent().length, 0);
  }
});

test("a second injection into the same page does nothing", () => {
  const { sandbox, sent } = page();
  const reply = sandbox.__CONN_PASSKEY_REPLY__;
  const get = sandbox.CredentialsContainer.prototype.get;
  vm.runInContext(source.replace(PLACEHOLDER, '"other"'), sandbox);
  assert.equal(sandbox.__CONN_PASSKEY_REPLY__, reply);
  assert.equal(sandbox.CredentialsContainer.prototype.get, get);
  sandbox.navigator.credentials.get(getOptions());
  assert.equal(sent()[0].token, "tok");
});
