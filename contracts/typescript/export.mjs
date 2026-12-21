#!/usr/bin/env node
// Exports the Gateway operations a panel may call through Conn's `api.send` Desktop
// bridge from the published docs/openapi.json as one TypeScript module. The module is a slice of
// the document, not a translation: the operations' path items and the components they reference,
// byte-for-byte as JSON values. TypeScript derives the types from it (src/schema.ts). Nothing pins
// the whole document: an edit to an operation the slice does not hold leaves the export as it was.
//
//   node export.mjs                       # write gateway-bridge.export.ts
//   node export.mjs --check               # fail when the file on disk is not the export
//   node export.mjs --document <path> --out <path>
//
// Refused: an eligible operation that is not a GET under /api/v1/, that does not publish
// `"x-orbit-http-only": false` (absent, true or not a boolean all refuse), or whose answers carry
// a secret-shaped field or set Cache-Control; a denied operation the same guard does not refuse
// (the denial would rest on a name alone). Nothing is fetched.
import { readFileSync, writeFileSync } from "node:fs";
import { dirname, isAbsolute, join, relative } from "node:path";
import { fileURLToPath } from "node:url";

const here = dirname(fileURLToPath(import.meta.url));
const repo = join(here, "..", "..");

/** Operations a panel may call through `api.send`, by operationId. */
const ELIGIBLE = ["operation-show"];
/** Operations the bridge contract refuses, by operationId, with the reason panels see. */
const DENIED = {
  "conn-environment-session":
    "HTTP-only: the held session answer carries a bearer token that must not reach a panel, agent, log or tool.",
};
const SECRET_FIELD = /(^|_)(access_token|token|secret|password|private_key)$/i;

const args = process.argv.slice(2);
const flag = (name) => {
  const at = args.indexOf(name);
  return at < 0 ? undefined : args[at + 1];
};
const documentPath = flag("--document") ?? join(repo, "docs", "openapi.json");
const outPath = flag("--out") ?? join(here, "gateway-bridge.export.ts");
const check = args.includes("--check");

/** `path` relative to the repository when inside it, else as given. */
const shown = (path) => {
  const inRepo = relative(repo, path);
  return inRepo.startsWith("..") || isAbsolute(inRepo) ? path : inRepo;
};
const fail = (message) => {
  console.error(`export: ${message}`);
  process.exit(1);
};

const bytes = readFileSync(documentPath);
const doc = JSON.parse(bytes.toString("utf8"));

function find(operationId) {
  for (const [path, item] of Object.entries(doc.paths ?? {})) {
    for (const [method, op] of Object.entries(item)) {
      if (op && typeof op === "object" && op.operationId === operationId) return { path, method, op };
    }
  }
  fail(`the document does not serve ${operationId}`);
}

function resolve(ref) {
  const parts = ref.startsWith("#/") ? ref.slice(2).split("/") : null;
  let node = doc;
  for (const part of parts ?? fail(`unsupported $ref ${ref}`)) node = node?.[part];
  return node ?? fail(`unresolved $ref ${ref}`);
}

/** Every component `$ref` reachable from `value`, in first-seen order. */
function references(value, seen = new Set()) {
  if (Array.isArray(value)) value.forEach((v) => references(v, seen));
  else if (value && typeof value === "object") {
    for (const [key, v] of Object.entries(value)) {
      if (key === "examples" || key === "example") continue;
      if (key === "$ref" && typeof v === "string") {
        if (!seen.has(v)) {
          seen.add(v);
          references(resolve(v), seen);
        }
      } else references(v, seen);
    }
  }
  return seen;
}

/** Why an operation must not reach a panel, or null. */
function secretReason({ op }) {
  const httpOnly = op["x-orbit-http-only"];
  if (httpOnly === true) return "marked x-orbit-http-only";
  if (httpOnly !== false) return `x-orbit-http-only is ${httpOnly === undefined ? "absent" : "not a boolean"}`;
  const answers = { responses: op.responses };
  const refs = references(answers);
  const nodes = [answers, ...[...refs].map(resolve)];
  const fields = [];
  const walk = (value) => {
    if (Array.isArray(value)) value.forEach(walk);
    else if (value && typeof value === "object") {
      for (const [key, v] of Object.entries(value)) {
        if (key === "examples" || key === "example") continue;
        if (key === "properties") Object.keys(v).filter((f) => SECRET_FIELD.test(f)).forEach((f) => fields.push(f));
        walk(v);
      }
    }
  };
  nodes.forEach(walk);
  if (fields.length) return `answer carries ${[...new Set(fields)].join(", ")}`;
  for (const response of Object.values(op.responses ?? {})) {
    if (response?.headers?.["Cache-Control"]) return "answer sets Cache-Control";
  }
  return null;
}

const paths = {};
const refs = new Set();
const eligible = {};
for (const id of ELIGIBLE) {
  const found = find(id);
  if (found.method !== "get") fail(`${id} is ${found.method.toUpperCase()}; the pilot exports reads only`);
  if (!found.path.startsWith("/api/v1/")) fail(`${id} is outside /api/v1/`);
  const reason = secretReason(found);
  if (reason) fail(`${id} is not eligible for the scoped bridge: ${reason}`);
  (paths[found.path] ??= {})[found.method] = found.op;
  references(found.op, refs);
  eligible[id] = { method: found.method.toUpperCase(), path: found.path };
}
const denied = {};
for (const [id, reason] of Object.entries(DENIED)) {
  const found = find(id);
  const detected = secretReason(found);
  if (!detected) fail(`the guard no longer refuses denied ${id}; review its denial`);
  // Only the route's identity is exported: never its schemas or examples.
  denied[id] = { method: found.method.toUpperCase(), path: found.path, reason, detected };
}

const components = {};
for (const ref of [...refs].sort()) {
  const [, section, name] = ref.split("/").slice(1);
  (components[section] ??= {})[name] = resolve(ref);
}

const json = (value) => JSON.stringify(value, null, 2);
const out = `// Exported from docs/openapi.json by contracts/typescript/export.mjs. Do not edit: run
// \`node contracts/typescript/export.mjs\` after the document changes.

/** The exported document, as on disk when this file was written. */
export const source = ${json({ document: "docs/openapi.json", openapi: doc.openapi, version: doc.info?.version ?? null })} as const;

/** Operations a panel may and may not call through the \`api.send\` bridge. */
export const scope = ${json({ origin: "https://gateway.orbit", eligible, denied })} as const;

/** The eligible operations' path items and the components they reference, as published. */
export const document = ${json({ paths, components })} as const;
`;

if (check) {
  let current = "";
  try {
    current = readFileSync(outPath, "utf8");
  } catch {
    fail(`${shown(outPath)} is missing`);
  }
  if (current !== out) {
    fail(`${shown(outPath)} is not the export of ${shown(documentPath)}: an exported operation or a component it references changed`);
  }
  console.log(`export: up to date with ${shown(documentPath)}`);
} else {
  writeFileSync(outPath, out);
  console.log(`export: wrote ${shown(outPath)} from ${shown(documentPath)}`);
}
