import { readFileSync, writeFileSync } from "node:fs";

const required = [
  "applied-deny",
  "applied-allow",
  "unchanged-repeat",
  "refused-protected-port",
  "refused-conflict",
];
type Outcome = { id: string; status: string; code: string; operation?: string };
export function chart(): Outcome[] {
  const result = Bun.spawnSync([
    "python3",
    "docs/flows/check.py",
    "--outcomes",
    "firewall-rule/create",
  ]);
  if (!result.success) throw Error("chart export failed");
  return JSON.parse(result.stdout.toString());
}

export function coverage(rows: Outcome[], exported = chart()) {
  const covered = new Set<string>();
  const errors = [];
  for (const row of rows) {
    const expected = exported.find((o) => o.id === row.id);
    if (!expected || !required.includes(row.id)) errors.push("unknown outcome " + row.id);
    else if (expected.status !== row.status || expected.code !== row.code)
      errors.push("mismatched outcome " + row.id);
    else covered.add(row.id);
  }
  for (const id of required) if (!covered.has(id)) errors.push("missing " + id);
  return {
    covered: [...covered],
    unexercised: exported.map((o) => o.id).filter((id) => !covered.has(id)),
    errors,
  };
}

// An outcome belongs to a measured Operation or the observed HTTP refusal.
// Offline chart fixtures have neither and must never add coverage to an artifact.
export function compare(receipt: {
  outcomes: Outcome[];
  facts: any[];
  identity: { digest: string };
  build_sha: string;
}) {
  if (!/^[a-f0-9]{64}$/.test(receipt.identity?.digest) || !/^[a-f0-9]{40}$/.test(receipt.build_sha))
    throw Error("missing execution identity");
  const errors = [];
  const executed = receipt.outcomes.filter((row) => {
    const found = receipt.facts.some((f) =>
      row.operation
        ? f.id === row.operation &&
          f.status === row.status &&
          f.outcome === row.code &&
          Number.isFinite(f.effect_ms) &&
          f.transport &&
          (row.id !== "applied-deny" || f.kind === "firewall.deny") &&
          (row.id !== "applied-allow" || f.kind === "firewall.allow")
        : f.request && String(f.status) === row.status && f.code === row.code,
    );
    if (!found) errors.push("no execution evidence for " + row.id);
    return found;
  });
  const result = coverage(executed);
  result.errors.push(...errors);
  return result;
}

if (import.meta.main) {
  const path = process.env.WORLD_RECEIPT || "receipt.json";
  const receipt = JSON.parse(readFileSync(path, "utf8"));
  receipt.coverage = compare(receipt);
  writeFileSync(path, JSON.stringify(receipt, null, 2));
  console.log(JSON.stringify(receipt.coverage));
  if (!receipt.passed || receipt.coverage.errors.length) process.exitCode = 1;
}
