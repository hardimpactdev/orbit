import { chartName, outcomeRows, paths, type Cycle } from "./gateway/release";
import { exec, ExecFailure, readWorld, type World } from "./lib/incus";
import { get } from "./lib/api";
import { samples, visits } from "./lib/https";
import * as transfer from "./instance/transfer-evidence";
import { snapshot } from "./instance/transfer-observations";
import { attest } from "./lib/world";
import * as deploy from "./instance/evidence";
import { bin, verifiedBuild } from "./lib/candidates";
import { isIPv4 } from "node:net";
import { readFileSync, writeFileSync } from "node:fs";

// Each chart ID describes a particular request and a particular kind of evidence.
// A missing Operation never converts a successful create into an HTTP refusal.
const requirements = new Map([
  [
    "applied-deny",
    { kind: "operation", action: "deny", ports: ["19410", "19419"], restricted: false },
  ],
  ["applied-allow", { kind: "operation", action: "allow", ports: ["19410"], restricted: true }],
  ["unchanged-repeat", { kind: "operation", action: "allow", ports: ["19410"], restricted: true }],
  ["refused-protected-port", { kind: "refusal", action: "deny", ports: ["22"], restricted: false }],
  ["refused-conflict", { kind: "refusal", action: "deny", ports: ["19410"], restricted: true }],
]);
type Outcome = { lane?: string; id: string; status: string; code: string; operation?: string };
export function chart(name = "firewall-rule/create"): Outcome[] {
  const result = Bun.spawnSync(["python3", "docs/flows/check.py", "--outcomes", name]);
  if (!result.success) throw Error("chart export failed");
  return JSON.parse(result.stdout.toString());
}

export function coverage(rows: Outcome[], exported = chart()) {
  const covered = new Set<string>();
  const errors: string[] = [];
  for (const row of rows) {
    const expected = exported.find((o) => o.id === row.id);
    if (!expected || !requirements.has(row.id)) errors.push("unknown outcome " + row.id);
    else if (expected.status !== row.status || expected.code !== row.code)
      errors.push("mismatched outcome " + row.id);
    else covered.add(row.id);
  }
  for (const id of requirements.keys()) if (!covered.has(id)) errors.push("missing " + id);
  return {
    covered: [...covered],
    unexercised: exported.map((o) => o.id).filter((id) => !covered.has(id)),
    errors,
  };
}

type Receipt = {
  outcomes: Outcome[];
  facts: any[];
  ips?: { allowed: string };
  identity: { digest: string };
  build_sha: string;
};

function witnessed(row: Outcome, { facts, ips }: Receipt) {
  const spec = requirements.get(row.id);
  if (!spec || (spec.restricted && !isIPv4(ips?.allowed ?? ""))) return false;
  const source = spec.restricted ? ips!.allowed + "/32" : "any";
  return facts.some((f) => {
    const { request, http } = f;
    if (
      http?.method !== "POST" ||
      http.path !== "/nodes/app-dev/firewall-rules" ||
      request?.protocol !== "tcp" ||
      request.action !== spec.action ||
      !spec.ports.includes(request.port) ||
      request.source !== source
    )
      return false;

    if (spec.kind === "refusal") {
      return (
        row.operation === undefined && http.status === Number(row.status) && http.code === row.code
      );
    }
    const { admission_ms, terminal_ms, effect_ms, verify_ms } = f;
    if (
      typeof row.operation !== "string" ||
      !row.operation.trim() ||
      f.id !== row.operation ||
      http.status !== 202 ||
      f.kind !== "firewall." + spec.action ||
      f.status !== row.status ||
      f.outcome !== row.code ||
      !Number.isSafeInteger(f.rule_id) ||
      f.rule_id <= 0 ||
      !["operation.updated", "http"].includes(f.transport) ||
      ![admission_ms, terminal_ms, effect_ms, verify_ms].every(Number.isFinite) ||
      admission_ms < 0 ||
      terminal_ms < admission_ms ||
      effect_ms <= terminal_ms ||
      verify_ms < effect_ms
    )
      return false;
    // Link effect_ms to the first peer sample on the requested port. The
    // individual test checks the traffic verdict for every connection.
    return (
      typeof f.stage === "string" &&
      facts.some(
        (group) =>
          group.stage === f.stage &&
          Array.isArray(group.probes) &&
          group.probes.some(
            (p: any) =>
              p.peer === "allowed" &&
              p.port === Number(request.port) &&
              ["connect=0", "connect=124"].includes(p.output),
          ),
      )
    );
  });
}

export function compare(receipt: Receipt) {
  if (!/^[a-f0-9]{64}$/.test(receipt.identity?.digest) || !/^[a-f0-9]{40}$/.test(receipt.build_sha))
    throw Error("missing execution identity");
  const errors: string[] = [];
  const executed = receipt.outcomes.filter((row) => {
    const found = witnessed(row, receipt);
    if (!found) errors.push("no execution evidence for " + row.id);
    return found;
  });
  const result = coverage(executed);
  result.errors.push(...errors);
  return result;
}

type ReleaseReceipt = Cycle & { passed: boolean; outcomes: Outcome[] };

export function compareRelease(receipt: ReleaseReceipt, exported = chart(chartName)) {
  const errors: string[] = [];
  const covered: string[] = [];
  let witnessed: Outcome[] = [];
  try {
    witnessed = outcomeRows(receipt);
  } catch {
    errors.push("invalid release evidence");
  }
  if (receipt.passed !== true || !Array.isArray(receipt.outcomes)) errors.push("incomplete proof");
  else
    for (const row of receipt.outcomes) {
      const expected = exported.find((o) => o.id === row?.id);
      const fact = witnessed.find((o) => o.id === row?.id);
      if (!expected || !paths.includes(row.id)) errors.push("unknown release outcome");
      else if (
        !fact ||
        !Bun.deepEquals(fact, row, true) ||
        covered.includes(row.id) ||
        expected.status !== row.status ||
        expected.code !== row.code
      )
        errors.push("mismatched or unwitnessed " + expected.id);
      else covered.push(row.id);
    }
  for (const id of paths) if (!covered.includes(id)) errors.push("missing " + id);
  return {
    covered,
    unexercised: exported.map((o) => o.id).filter((id) => !covered.includes(id)),
    errors,
  };
}

// Do not trust a self-consistent receipt from another run or revision.
function compareLocalRelease(receipt: ReleaseReceipt) {
  const result = compareRelease(receipt);
  if (!result.errors.length) {
    const w = readWorld();
    const build = verifiedBuild(bin, true);
    if (
      receipt.identity.digest !== w.attestation_digest ||
      receipt.allowed !== w.ips.allowed ||
      receipt.build_sha !== build.build_sha ||
      !Bun.deepEquals(receipt.candidates, build.candidates) ||
      !Bun.deepEquals(receipt.release, build.release) ||
      !Bun.deepEquals(receipt.release, w.release)
    )
      throw Error("release receipt does not match the attested world and locked builds");
  }
  return result;
}

type DeployReceipt = deploy.Cycle & ReturnType<typeof deploy.evidence> & { passed: boolean };
type Binding = Pick<World, "id" | "commits" | "attestation_digest" | "candidates" | "build_sha"> & {
  ips: Record<string, string>;
};

export function compareDeploy(
  receipt: DeployReceipt,
  world: Binding,
  exported = chart(deploy.chartName),
) {
  const errors: string[] = [];
  const covered: string[] = [];
  try {
    const actual = deploy.evidence(receipt);
    if (
      receipt.passed !== true ||
      receipt.world !== world.id ||
      receipt.build_sha !== world.build_sha ||
      receipt.identity.digest !== world.attestation_digest ||
      receipt.peer !== world.ips.allowed ||
      receipt.prod !== world.ips["app-prod"] ||
      !Bun.deepEquals(world.commits, receipt.commits, true) ||
      !Bun.deepEquals(world.candidates, receipt.candidates, true) ||
      !Bun.deepEquals(actual.https, receipt.https, true)
    )
      throw Error();
    for (const row of receipt.outcomes) {
      const expected = exported.find((o) => o.id === row?.id);
      const fact = actual.outcomes.find((o) => o.id === row?.id);
      if (!expected || !fact) errors.push("unknown deploy outcome");
      else if (
        covered.includes(row.id) ||
        !Bun.deepEquals(row, fact, true) ||
        expected.status !== row.status ||
        expected.code !== row.code ||
        expected.lane !== row.lane
      )
        errors.push("mismatched or unwitnessed " + expected.id);
      else covered.push(row.id);
    }
  } catch {
    errors.push("invalid deploy evidence or world");
  }
  for (const id of deploy.paths) if (!covered.includes(id)) errors.push("missing " + id);
  return {
    covered,
    unexercised: exported.map((o) => o.id).filter((id) => !covered.includes(id)),
    errors,
  };
}

function compareLocalDeploy(receipt: DeployReceipt) {
  const w = readWorld();
  const result = compareDeploy(receipt, { ...w, ...verifiedBuild(bin) });
  if (!result.errors.length) {
    // Re-read independent sources before teardown. Consistent local JSON alone
    // cannot witness an Operation or a stream of HTTPS responses.
    if (
      !w.deploy ||
      w.build_sha !== receipt.build_sha ||
      !Bun.deepEquals(samples(w, "trace"), receipt.trace, true) ||
      !Bun.deepEquals(samples(w, "broken"), [receipt.broken], true) ||
      !receipt.stages.every((s) =>
        Bun.deepEquals(s.operation, deploy.operationFact(get(w, "/operations/" + s.post.id)), true),
      )
    )
      throw Error("deploy receipt disagrees with running world");
  }
  return result;
}

type TransferReceipt = transfer.Cycle & { passed: boolean; outcomes: Outcome[] };

export function compareTransfer(
  receipt: TransferReceipt,
  world: Binding,
  exported = chart(transfer.chartName),
) {
  const covered: string[] = [];
  const errors: string[] = [];
  try {
    const actual = transfer.evidence(receipt);
    if (
      receipt.passed !== true ||
      receipt.world !== world.id ||
      receipt.build_sha !== world.build_sha ||
      receipt.identity.digest !== world.attestation_digest ||
      !Bun.deepEquals(receipt.ips, world.ips, true) ||
      !Bun.deepEquals(receipt.commits, world.commits, true) ||
      !Bun.deepEquals(receipt.candidates, world.candidates, true)
    )
      throw Error();
    for (const row of receipt.outcomes) {
      const expected = exported.find((o) => o.id === row?.id);
      const fact = actual.find((o) => o.id === row?.id);
      if (!expected || !fact) errors.push("unknown transfer outcome");
      else if (
        covered.includes(row.id) ||
        !Bun.deepEquals(row, fact, true) ||
        expected.status !== row.status ||
        expected.code !== row.code ||
        expected.lane !== row.lane
      )
        errors.push("mismatched or unwitnessed " + expected.id);
      else covered.push(row.id);
    }
  } catch {
    errors.push("invalid transfer evidence or world");
  }
  for (const id of transfer.paths) if (!covered.includes(id)) errors.push("missing " + id);
  return {
    covered,
    unexercised: exported.map((o) => o.id).filter((id) => !covered.includes(id)),
    errors,
  };
}

function compareLocalTransfer(receipt: TransferReceipt) {
  const w = readWorld();
  const result = compareTransfer(receipt, { ...w, ...verifiedBuild(bin) });
  if (!result.errors.length) {
    // The development guests were reused. Check the original observations on
    // the peer, all stored Operations and the surviving production placement.
    if (
      !w.transfer ||
      attest(w).digest !== receipt.identity.digest ||
      !receipt.stages.every(
        (s, i) =>
          exec(w, "allowed", ["cat", `/run/visits-${i}/checkpoint`]) ===
            deploy.digest(JSON.stringify(s)) &&
          Bun.deepEquals(visits(w, i), s.trace, true) &&
          Bun.deepEquals(
            transfer.operationFact(get(w, "/operations/" + s.post.id)),
            s.operation,
            true,
          ),
      ) ||
      !receipt.deploys.every((d) => {
        const op = get(w, "/operations/" + d.id);
        return (
          op.id === d.id &&
          op.kind === "instance.deploy" &&
          op.status === "succeeded" &&
          op.input.instance_id === receipt.production &&
          op.result.live === d.commit &&
          op.result.artifact === d.artifact
        );
      }) ||
      !Bun.deepEquals(snapshot(w, receipt.production, true), receipt.stages[2].after, true)
    )
      throw Error("transfer receipt disagrees with running world");
  }
  return result;
}

if (import.meta.main) {
  const path = process.env.WORLD_RECEIPT || "receipt.json";
  const receipt = JSON.parse(readFileSync(path, "utf8"));
  if (process.env.WORLD_TRANSFER === "1" || receipt.chart === transfer.chartName) {
    try {
      receipt.coverage = compareLocalTransfer(receipt);
    } catch (error) {
      // A stale or missing live world cannot lend coverage to a local fixture.
      receipt.coverage = {
        covered: [],
        unexercised: chart(transfer.chartName).map((o) => o.id),
        errors: ["transfer world, build or live observations could not be verified"],
      };
      if (error instanceof ExecFailure) receipt.exec = error.fact;
    }
    if (receipt.coverage.errors.length) receipt.passed = false;
  } else if (process.env.WORLD_DEPLOY === "1" || receipt.chart === deploy.chartName)
    receipt.coverage = compareLocalDeploy(receipt);
  else if (receipt.chart !== undefined && receipt.chart !== chartName) throw Error("unknown chart");
  else
    receipt.coverage =
      receipt.chart === chartName || process.env.WORLD_RELEASE === "1"
        ? compareLocalRelease(receipt)
        : compare(receipt);
  writeFileSync(path, JSON.stringify(receipt, null, 2));
  console.log(JSON.stringify(receipt.coverage));
  if (!receipt.passed || receipt.coverage.errors.length) process.exitCode = 1;
}
