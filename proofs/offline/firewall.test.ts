import { mkdtempSync, writeFileSync, rmSync, readFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { test, expect } from "bun:test";
import { checkConnection } from "../firewall-rule/traffic";
import { chart, coverage, compare } from "../diff";
import { Events, observe, relayUrl } from "../lib/api";
import { operationFact, ruleFact, timings } from "../lib/evidence";

test("discovery accepts the Gateway's serialized WSS URL and only its address", () => {
  for (const suffix of ["", "/"])
    expect(relayUrl("wss://192.0.2.1:8443" + suffix, "192.0.2.1")).toBe("wss://192.0.2.1:8444/");
  expect(() => relayUrl("wss://192.0.2.2:8443/", "192.0.2.1")).toThrow();
});

test("fragmented NATS messages wake only the matching terminal Operation and fetch its result", async () => {
  const events = new Events();
  const msg = (id: string, status: string) => {
    const body = JSON.stringify({ id, type: "operation.updated", data: { status } });
    return `MSG orbit.events.operation.updated 1 ${Buffer.byteLength(body)}\r\n${body}\r\n`;
  };
  const bytes = Buffer.from(
    "PING\r\n" + msg("a", "running") + msg("b", "failed") + msg("a", "succeeded"),
  );
  const sent: string[] = [];
  const feed = (b: Buffer) =>
    events.feed(
      b,
      (line) => sent.push(line),
      () => {},
    );
  feed(bytes.subarray(0, -8));
  expect(events.finished.has("a")).toBe(false);
  feed(bytes.subarray(-8));
  expect(sent).toEqual(["PONG\r\n"]);
  const op = { id: "a", status: "succeeded", result: { outcome: "applied" } };
  const result = await observe("a", events, () => op);
  expect(result.transport).toBe("operation.updated");
  expect(result.op).toEqual(op);
});

test("bounded HTTP fallback records transport and rejects unrelated Operations", async () => {
  const events = new Events();
  const result = await observe("a", events, () => ({ id: "a", status: "failed" }), 100, 0);
  expect(result.transport).toBe("http");
  await expect(observe("a", events, () => ({ id: "b" }), 100, 0)).rejects.toThrow("wrong");
  await expect(observe("a", events, () => ({ id: "a", status: "running" }), 1, 0)).rejects.toThrow(
    "deadline",
  );
});

test("receipt keeps distinct timings and excludes arbitrary sensitive fields", () => {
  expect(timings(10, 11, 14, 20, 50)).toEqual({
    admission_ms: 1,
    terminal_ms: 4,
    effect_ms: 10,
    verify_ms: 40,
  });
  const secret = "synthetic-super-secret";
  const raw = {
    id: 12,
    token: secret,
    error: secret,
    input: { password: secret },
    result: { key: secret, outcome: "applied" },
  };
  expect(JSON.stringify([operationFact(raw), ruleFact(raw)])).not.toContain(secret);
  expect(operationFact(raw).outcome).toBe("applied");
});

test("a broken probe or a still-green sabotaged path cannot count as a drop", () => {
  const sample = { peer: "allowed" as const, host: "192.0.2.1", port: 19410, output: "connect=0" };
  checkConnection(sample, true);
  checkConnection({ ...sample, output: "connect=124" }, false);
  for (const output of [
    "connect=0",
    "connect=1",
    "connect=127",
    "",
    "timeout",
    "connect=124\nerror",
  ])
    expect(() => checkConnection({ ...sample, output }, false)).toThrow();
});

test("compare to the real chart, including every uncovered ID and exact status/code", () => {
  const exported = chart();
  const rows = [
    { id: "applied-allow", status: "succeeded", code: "applied" },
    { id: "applied-deny", status: "succeeded", code: "applied" },
    { id: "unchanged-repeat", status: "succeeded", code: "rule_exists" },
    { id: "refused-protected-port", status: "422", code: "firewall_rule.protected_port" },
    { id: "refused-conflict", status: "409", code: "firewall_rule.conflict" },
  ];
  const ids = rows.map((o) => o.id);
  const synthetic = compare({
    outcomes: rows,
    facts: [],
    identity: { digest: "a".repeat(64) },
    build_sha: "b".repeat(40),
  });
  expect(synthetic.covered).toEqual([]);
  expect(synthetic.errors).toContain("missing applied-deny");
  const result = coverage(rows, exported);
  expect(result.errors).toEqual([]);
  expect(result.covered.sort()).toEqual(ids.sort());
  expect(result.unexercised).toContain("protected-allow");
  expect([...result.unexercised, ...result.covered].sort()).toEqual(
    exported.map((o) => o.id).sort(),
  );
  expect(coverage(rows.slice(1), exported).errors).toContain("missing " + rows[0].id);
  for (const change of [{ code: "wrong" }, { status: "202" }, { id: "fake" }])
    expect(coverage([...rows, { ...rows[0], ...change }], exported).errors.length).toBeGreaterThan(
      0,
    );
});

test("diff CLI gives no credit for copied chart rows with empty requests and no Operations", () => {
  const dir = mkdtempSync(tmpdir() + "/proof-");
  try {
    const path = dir + "/receipt.json";
    const outcomes = chart().filter((o) =>
      [
        "applied-deny",
        "applied-allow",
        "unchanged-repeat",
        "refused-protected-port",
        "refused-conflict",
      ].includes(o.id),
    );
    expect(outcomes).toHaveLength(5);
    writeFileSync(
      path,
      JSON.stringify({
        passed: true,
        identity: { digest: "a".repeat(64) },
        build_sha: "b".repeat(40),
        outcomes,
        facts: outcomes.map(({ status, code }) => ({ request: {}, status, code })),
      }),
    );
    const result = Bun.spawnSync([process.execPath, "proofs/diff.ts"], {
      env: { ...process.env, WORLD_RECEIPT: path },
    });
    expect(result.exitCode).toBe(1);
    const diff = JSON.parse(readFileSync(path, "utf8")).coverage;
    expect(diff.covered).toEqual([]);
    for (const { id } of outcomes) expect(diff.errors).toContain("missing " + id);
  } finally {
    rmSync(dir, { recursive: true });
  }
});

test("coverage links the actual scoped POST to a measured Operation or an HTTP refusal", () => {
  const post = { method: "POST", path: "/nodes/app-dev/firewall-rules" };
  const ips = { allowed: "192.0.2.1" };
  const request = { action: "allow", protocol: "tcp", port: "19410", source: ips.allowed + "/32" };
  const operation = {
    ...operationFact({
      id: "op1",
      kind: "firewall.allow",
      status: "succeeded",
      result: { rule_id: 3, outcome: "applied" },
    }),
    stage: "restricted allow",
    request,
    http: { ...post, status: 202 },
    transport: "operation.updated",
    ...timings(0, 1, 2, 3, 4),
  };
  const traffic = {
    stage: operation.stage,
    probes: [{ peer: "allowed", port: 19410, output: "connect=0" }],
  };
  const refusal = {
    request: { ...request, action: "deny" },
    http: { ...post, status: 409, code: "firewall_rule.conflict" },
  };
  const receipt = {
    outcomes: [
      { id: "applied-allow", operation: "op1", status: "succeeded", code: "applied" },
      { id: "refused-conflict", status: "409", code: "firewall_rule.conflict" },
    ],
    identity: { digest: "a".repeat(64) },
    build_sha: "b".repeat(40),
    ips,
  };
  const covered = (...facts: unknown[]) => compare({ ...receipt, facts }).covered;
  expect(covered(operation, traffic, refusal)).toEqual(["applied-allow", "refused-conflict"]);
  expect(
    covered(operation, { ...refusal, request: { ...refusal.request, source: "any" } }),
  ).toEqual([]);
  expect(
    covered({ ...operation, id: "op2" }, traffic, {
      ...refusal,
      http: { ...refusal.http, status: 422 },
    }),
  ).toEqual([]);
  expect(covered({ ...operation, effect_ms: operation.terminal_ms }, traffic)).toEqual([]);
  expect(covered({ ...operation, transport: "" }, traffic)).toEqual([]);
});
