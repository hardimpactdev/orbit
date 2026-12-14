// `node tests/exposure.mjs <docs/openapi.json>` (check.sh step 1): the export lets a panel name
// exactly operation-show, and every other operation the document publishes with
// `"x-orbit-http-only": false` stays out. instance-wake (a write) must be among those, so
// check.sh 4g refuses it on its method and not on the flag.
import { readFileSync } from "node:fs";
import { document, scope } from "../gateway-bridge.export.ts";

const doc = JSON.parse(readFileSync(process.argv[2], "utf8"));
const same = (actual, expected, what) => {
  if (JSON.stringify(actual) !== JSON.stringify(expected)) {
    console.error(`exposure: ${what} is ${JSON.stringify(actual)}, expected ${JSON.stringify(expected)}`);
    process.exit(1);
  }
};

same(Object.keys(scope.eligible), ["operation-show"], "eligible");
same(scope.eligible["operation-show"], { method: "GET", path: "/api/v1/operations/{id}" }, "operation-show's route");
same(Object.keys(scope.denied), ["conn-environment-session"], "denied");
same(Object.keys(document.paths), ["/api/v1/operations/{id}"], "the exported paths");
same(Object.keys(document.paths["/api/v1/operations/{id}"]), ["get"], "the exported methods");

const kept = [];
for (const [path, item] of Object.entries(doc.paths)) {
  for (const [method, op] of Object.entries(item)) {
    if (op?.["x-orbit-http-only"] === false && op.operationId !== "operation-show") {
      kept.push(`${op.operationId} ${method.toUpperCase()} ${path}`);
    }
  }
}
if (!kept.includes("instance-wake POST /api/v1/instances/{instance}/wake")) {
  console.error(`exposure: the document no longer publishes POST instance-wake with x-orbit-http-only false: ${kept}`);
  process.exit(1);
}
console.log("   exposed: operation-show GET /api/v1/operations/{id}");
for (const line of kept) console.log(`   kept out by the allowlist (x-orbit-http-only false): ${line}`);
