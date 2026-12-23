import { readFileSync, writeFileSync } from "node:fs";
import { bin, verifiedBuild } from "./lib/candidates";
import { diagnostic, serialize } from "./lib/diagnostics";
import { isChart, receiptPath, type Outcome } from "./lib/evidence";
import { command, readWorld, type World } from "./lib/incus";
import { spec } from "./lib/topology";
import { attest, identityDigest } from "./lib/world";

export function coverage(rows: Outcome[], chart: Outcome[]) {
  if (!Array.isArray(rows) || !rows.length) throw Error("no witnessed outcomes");
  const covered = new Set<string>();
  for (const row of rows) {
    const expected = chart.find((entry) => entry.id === row.id);
    if (
      !expected ||
      expected.lane !== row.lane ||
      expected.status !== row.status ||
      expected.code !== row.code
    )
      throw Error("chart mismatch for " + serialize(row));
    covered.add(row.id);
  }
  return { covered: [...covered], unexercised: chart.map((r) => r.id).filter((id) => !covered.has(id)) };
}

export function bind(
  receipt: any,
  w: World,
  build: ReturnType<typeof verifiedBuild>,
  live: ReturnType<typeof attest>,
  expectedChart: string,
) {
  if (receipt.passed !== true) throw Error("proof did not pass");
  if (receipt.world !== w.id || receipt.topology !== w.topology)
    throw Error("receipt belongs to another world");
  if (!isChart(expectedChart) || receipt.chart !== expectedChart)
    throw Error("receipt belongs to another chart");
  if (!/^[0-9a-f]{64}$/.test(w.image_fingerprint) || receipt.image_fingerprint !== w.image_fingerprint)
    throw Error("wrong guest image");
  for (const source of [receipt, w]) {
    if (
      source.build_sha !== build.build_sha ||
      source.release?.commit !== build.release?.commit ||
      source.release?.sha256 !== build.release?.sha256
    )
      throw Error("wrong candidate build");
    for (const [service, hash] of Object.entries(build.candidates))
      if (source.candidates?.[service] !== hash) throw Error("wrong candidate for " + service);
  }
  for (const [sample, digest] of [
    [receipt.initial, w.attestation_digest],
    [receipt.identity, live.digest],
  ]) {
    if (
      !digest ||
      sample?.build_sha !== build.build_sha ||
      sample.digest !== digest ||
      identityDigest({ ...w, ips: receipt.ips, commits: receipt.commits }, sample.processes) !== digest
    )
      throw Error("process identity mismatch");
  }
}

if (import.meta.main) {
  const [flag, chart, ...extra] = Bun.argv.slice(2);
  if (flag !== "--chart" || !isChart(chart) || extra.length)
    throw Error("usage: bun proofs/diff.ts --chart <family>/<command>");
  const receipt = JSON.parse(readFileSync(receiptPath, "utf8"));
  try {
    const w = readWorld();
    const build = verifiedBuild(bin, spec(w).managed);
    const live = attest(w);
    bind(receipt, w, build, live, chart);
    const outcomes = JSON.parse(command(["python3", "docs/flows/check.py", "--outcomes", chart]));
    receipt.coverage = coverage(receipt.outcomes, outcomes);
    receipt.live = live;
    console.log(serialize(receipt.coverage));
  } catch (error) {
    receipt.passed = false;
    receipt.diff_error = diagnostic(error);
    console.error(receipt.diff_error);
    process.exitCode = 1;
  }
  writeFileSync(receiptPath, serialize(receipt));
}
