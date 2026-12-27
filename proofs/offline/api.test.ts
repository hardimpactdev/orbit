import "./env";
import { test, expect } from "bun:test";
import { randomUUID } from "node:crypto";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { admitted, observe, operationFact, automaticTimings, operationTimings, resetTimings, ruleFact, stepCount } from "../lib/api";

test("an Operation is followed to its own end, and never past its deadline", async () => {
  const states = ["queued", "running", "failed"];
  const { op, readAt } = await observe("a", () => ({ id: "a", status: states.shift() }), 1000, 1);
  expect([op, states]).toEqual([{ id: "a", status: "failed" }, []]);
  expect(readAt).toBeLessThanOrEqual(Date.now());
  await expect(observe("a", () => ({ id: "b", status: "succeeded" }), 100, 1)).rejects.toThrow("wrong");
  await expect(observe("a", () => ({ id: "a", status: "running" }), 5, 1)).rejects.toThrow("deadline");
});

test("the facts of an Operation and of a rule hold no raw sensitive fields", () => {
  const secret = "synthetic-confidential";
  const raw = { id: randomUUID(), kind: "firewall.allow", status: "succeeded", node: "node-a", error: secret, result: { token: secret }, input: { key: secret }, message: secret, phases: { run: {} } };
  expect(JSON.stringify([operationFact(raw), ruleFact(raw)])).not.toContain(secret);
});

test("every Operation of a proof carries its times and the steps it reports, whoever records it", async () => {
  resetTimings();
  const [asked, quiet, automatic, lost] = [randomUUID(), randomUUID(), randomUUID(), randomUUID()];
  const start = Date.parse("2026-01-01T00:00:00.000Z");
  const at = (ms: number) => new Date(start + ms).toISOString();
  const running = (id: string, kind: string) => ({ id, kind, node: "dev", status: "running" });
  const ended = (id: string, kind: string, ms: number, more: object = {}) => ({ ...running(id, kind), status: "succeeded", created_at: at(20), finished_at: at(ms), ...more });
  const progress = ["build", "clone", "ready"].map((phase) => ({ phase, state: "done", seconds: 1 }));

  admitted(running(asked, "instance.deploy"), start, start + 40);
  admitted(running(quiet, "instance.wake"), start, start + 30);
  admitted(running(lost, "instance.sleep"), start, start + 10);
  // The same request again finds the Operation that already runs, or one that has ended.
  admitted(running(asked, "instance.deploy"), start + 900, start + 905);
  admitted(undefined, start);
  // A helper that only follows, one that only records and one that does both count the same.
  await observe(asked, () => ended(asked, "instance.deploy", 5000, { progress }), 100);
  expect(operationFact(ended(quiet, "instance.wake", 700, { progress: [] }))).toMatchObject({ admission_ms: 30, terminal_ms: 700, steps: null });
  operationFact(ended(asked, "instance.deploy", 5000, { progress }));
  operationFact(ended(automatic, "node.converge", 120, { result: { phases: { a: 1, b: 2 } } }));
  expect(operationTimings()).toEqual([
    { id: asked, kind: "instance.deploy", node: "dev", status: "succeeded", admission_ms: 40, terminal_ms: 5000, steps: 3 },
    { id: quiet, kind: "instance.wake", node: "dev", status: "succeeded", admission_ms: 30, terminal_ms: 700, steps: null },
    // Nobody followed this one to its end, and the receipt says so.
    { id: lost, kind: "instance.sleep", node: "dev", status: "running", admission_ms: 10, terminal_ms: null, steps: null },
  ]);
  // The Hub started this one by itself. Nobody waited for its admission, and no number says so.
  expect(automaticTimings()).toEqual([{ id: automatic, kind: "node.converge", node: "dev", status: "succeeded", terminal_ms: 100, steps: 2 }]);
  resetTimings();
  expect([operationTimings(), automaticTimings()]).toEqual([[], []]);
});

test("an Operation's own report decides its step count", () => {
  expect(stepCount({ progress: [{}, {}], result: { phases: [{}] } })).toBe(2);
  expect(stepCount({ progress: [], result: { phases: [{}, {}, {}] } })).toBe(3);
  for (const none of [{}, { progress: [] }, { result: null }, { progress: null, result: { phases: {} } }]) expect(stepCount(none)).toBeNull();
});

test("an Operation is on the receipt however its request was sent", () => {
  const dir = mkdtempSync(tmpdir() + "/proof-");
  try {
    // The client answers with the body it is sent, under the status the path names.
    writeFileSync(
      dir + "/incus",
      `#!/bin/sh
read -r _
for last; do :; done
printf 'HTTP/1.1 %s Reply\\r\\n\\r\\n%s' "\${last##*/}" "$(cat)"
`,
      { mode: 0o755 },
    );
    writeFileSync(
      dir + "/ask.ts",
      `import { api, operationTimings, request } from "${process.cwd()}/proofs/lib/api";
const w = { id: "op0123456789ab", topology: "control", ips: { gateway: "192.0.2.1" }, WORLD_API_URL: "http://192.0.2.1" } as any;
const operation = (id: string) => ({ data: { id, kind: "tool.apt_repository_add", node: "node-a", status: "running" } });
const [raw, plain, read] = Bun.argv.slice(2);
const seen = [request(w, "/202", "POST", operation(raw)).status, api(w, "/202", "POST", operation(plain)).data.id === plain];
// Neither a reply of another status nor one that is no JSON admits an Operation.
seen.push(api(w, "/200", "POST", operation(read)).status, request(w, "/202", "POST", "later").text);
console.log(JSON.stringify({ seen, operations: operationTimings() }));
`,
    );
    const [raw, plain, read] = [randomUUID(), randomUUID(), randomUUID()];
    const run = Bun.spawnSync([process.execPath, dir + "/ask.ts", raw, plain, read], {
      env: { PATH: dir + ":" + process.env.PATH },
      timeout: 4000,
    });
    expect(run.stderr.toString()).toBe("");
    const { seen, operations } = JSON.parse(run.stdout.toString());
    expect(seen).toEqual([202, true, 200, "later"]);
    const entry = { kind: "tool.apt_repository_add", node: "node-a", status: "running", admission_ms: expect.any(Number), terminal_ms: null, steps: null };
    expect(operations).toEqual([{ id: raw, ...entry }, { id: plain, ...entry }]);
  } finally {
    rmSync(dir, { recursive: true });
  }
});
