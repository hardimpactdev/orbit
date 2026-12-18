// Inputs used only by the optional provider audit.
import { spawnSync } from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodeModule from "node:module";
import * as NodePath from "node:path";
import * as NodeURL from "node:url";

import { gitEnv } from "./sealed-env.mjs";

export const repoRoot = NodePath.resolve(import.meta.dirname, "..");

// Current layout (since T3 #55708) and historical layout (checkpoint 1068d8a6c6 and earlier).
const SERVER_TESTKIT_CANDIDATES = [
  "apps/server/testkit",
  "apps/server/src/orchestration-v2/testkit",
];

let verifiedRoot;

function verifyCheckout(root) {
  const git = (...args) => spawnSync("git", ["-C", root, ...args], {
    encoding: "utf8",
    env: { ...gitEnv(), GIT_NO_LAZY_FETCH: "1" },
  });
  const origin = git("config", "--local", "--get", "remote.origin.url").stdout?.trim().toLowerCase();
  const upstreamOrigin = origin?.replace(/\/$/, "").replace(/\.git$/, "");
  if (![
    "https://github.com/pingdotgg/t3code",
    "ssh://git@github.com/pingdotgg/t3code",
    "git@github.com:pingdotgg/t3code",
  ].includes(upstreamOrigin)) {
    throw new Error("Use a checkout of pingdotgg/t3code with the official repository as origin.");
  }
  if (git("merge-base", "--is-ancestor", "HEAD", "refs/remotes/origin/main").status !== 0) {
    throw new Error("HEAD is outside the fetched upstream main history. Fetch origin/main and select an upstream commit.");
  }
  if (git("diff", "--quiet", "--no-ext-diff", "HEAD", "--").status !== 0) {
    throw new Error("The upstream checkout has tracked changes. Use a clean checkout for comparisons.");
  }
}

export function t3Root() {
  const checkout = process.env.CONN_T3_CHECKOUT;
  if (!checkout) throw new Error("Set CONN_T3_CHECKOUT to the path printed by tools/t3-checkout.sh.");
  const root = NodeFS.realpathSync(checkout);
  const conn = NodePath.resolve(repoRoot, "../..");
  if (root === conn || root.startsWith(conn + NodePath.sep)) {
    throw new Error("Use a separate upstream T3 checkout outside the Conn source tree.");
  }
  if (!NodeFS.existsSync(NodePath.join(root, "packages/contracts/package.json"))) {
    throw new Error(`No upstream T3 contracts at ${root}.`);
  }
  // audit.sh verifies once before starting adapters that write temporary upstream test files.
  if (root !== verifiedRoot && root !== process.env.CONN_T3_AUDIT_VERIFIED_ROOT) {
    verifyCheckout(root);
    verifiedRoot = root;
  }
  return root;
}

export const inT3 = (...parts) => NodePath.join(t3Root(), ...parts);
export const importT3 = (relative) => import(NodeURL.pathToFileURL(inT3(relative)).href);

export function t3PackageImporter(fromPackage) {
  const require = NodeModule.createRequire(inT3(fromPackage, "package.json"));
  return (specifier) => import(NodeURL.pathToFileURL(require.resolve(specifier)).href);
}

export function t3VpBin(root = t3Root()) {
  const bin = NodePath.join(root, "node_modules/vite-plus/bin/vp");
  if (!NodeFS.existsSync(bin)) {
    throw new Error(
      `Upstream T3 dependencies are not installed at ${root} (missing node_modules/vite-plus/bin/vp). Prepare the checkout with tools/t3-checkout.sh --install.`,
    );
  }
  return bin;
}

export function t3ServerTestkitDir(root = t3Root()) {
  const matches = SERVER_TESTKIT_CANDIDATES.filter((rel) =>
    NodeFS.existsSync(NodePath.join(root, rel, "ProviderReplayFixtures.ts")),
  );
  if (matches.length === 1) return NodePath.join(root, matches[0]);
  if (matches.length > 1) {
    throw new Error(
      `Ambiguous upstream T3 server testkit layout at ${root}: found both ${matches.join(" and ")}.`,
    );
  }
  const checked = SERVER_TESTKIT_CANDIDATES.map((rel) => `${rel}/ProviderReplayFixtures.ts`).join(" and ");
  throw new Error(`No upstream T3 server testkit found at ${root} (checked ${checked}).`);
}

export function t3ServerTestkitFixturesDir(root = t3Root()) {
  const matches = SERVER_TESTKIT_CANDIDATES.filter((rel) =>
    NodeFS.existsSync(NodePath.join(root, rel, "fixtures/index.ts")),
  );
  if (matches.length === 1) return NodePath.join(root, matches[0], "fixtures");
  if (matches.length > 1) {
    throw new Error(
      `Ambiguous upstream T3 testkit fixture layout at ${root}: found both ${matches.map((rel) => `${rel}/fixtures/index.ts`).join(" and ")}.`,
    );
  }
  const checked = SERVER_TESTKIT_CANDIDATES.map((rel) => `${rel}/fixtures/index.ts`).join(" and ");
  throw new Error(`No upstream T3 testkit fixtures found at ${root} (checked ${checked}).`);
}

export function t3ServerFixtureFile(relativePath, root = t3Root()) {
  const fixturesDir = t3ServerTestkitFixturesDir(root);
  const file = NodePath.join(fixturesDir, relativePath);
  if (!NodeFS.existsSync(file)) {
    throw new Error(`Missing upstream T3 fixture file "${relativePath}" under ${fixturesDir}.`);
  }
  return file;
}

// The provider adapters, under apps/server. Upstream #55591 (68e94006f) dropped the V2 suffix:
// `ClaudeAdapterV2.ts` became `ClaudeAdapter.ts`, `CodexAdapterV2.testkit.ts` became
// `CodexAdapter.testkit.ts`. Name a module by its current spelling; exactly one spelling must
// exist, or none with `optional` (then null). tools/t3-exports.mjs resolves the renamed exports
// the same way.
export const T3_ADAPTERS_DIR = "src/orchestration-v2/Adapters";
const ADAPTER_MODULE = /^[A-Za-z0-9]+Adapter(\.[a-z]+)*\.ts$/;

export function t3AdapterModule(name, root = t3Root(), { optional = false } = {}) {
  if (!ADAPTER_MODULE.test(name)) throw new Error(`Not an adapter module name: ${name}`);
  const dir = NodePath.join(root, "apps/server", T3_ADAPTERS_DIR);
  const candidates = [name, name.replace(/Adapter(?=\.)/, "AdapterV2")];
  const found = candidates.filter((file) => NodeFS.existsSync(NodePath.join(dir, file)));
  if (found.length === 1) return `${T3_ADAPTERS_DIR}/${found[0]}`;
  if (found.length > 1) {
    throw new Error(`Ambiguous upstream T3 adapter at ${dir}: found both ${found.join(" and ")}.`);
  }
  if (optional) return null;
  throw new Error(`No upstream T3 adapter module at ${dir} (checked ${candidates.join(" and ")}).`);
}

// A module that exists only in some upstream revisions, such as `CodexAdapterSupport.ts`
// (split out of the adapter by upstream #50768). Its path under apps/server, or null.
export function t3OptionalServerModule(underServer, root = t3Root()) {
  return NodeFS.existsSync(NodePath.join(root, "apps/server", underServer)) ? underServer : null;
}

export function t3ServerRelativeImport(fromDir, targetUnderServer, root = t3Root()) {
  const target = NodePath.join(root, "apps/server", targetUnderServer);
  const rel = NodePath.relative(fromDir, target).split(NodePath.sep).join("/");
  return rel.startsWith(".") ? rel : `./${rel}`;
}

function isEntryPoint() {
  if (!process.argv[1]) return false;
  try {
    return NodeFS.realpathSync(NodeURL.fileURLToPath(import.meta.url)) === NodeFS.realpathSync(process.argv[1]);
  } catch {
    return import.meta.url === NodeURL.pathToFileURL(process.argv[1]).href;
  }
}

if (isEntryPoint()) {
  try {
    const flag = process.argv[2];
    if (flag === undefined) {
      console.log(t3Root());
    } else if (flag === "--testkit") {
      console.log(t3ServerTestkitDir());
    } else if (flag === "--testkit-fixtures") {
      console.log(t3ServerTestkitFixturesDir());
    } else if (flag === "--vp-bin") {
      console.log(t3VpBin());
    } else if (flag === "--adapter" && process.argv[3]) {
      console.log(t3AdapterModule(process.argv[3]));
    } else {
      console.error("usage: node tools/t3.mjs [--testkit|--testkit-fixtures|--vp-bin|--adapter <Name>Adapter.ts]");
      process.exitCode = 2;
    }
  } catch (error) {
    console.error(error.message);
    process.exitCode = 2;
  }
}
