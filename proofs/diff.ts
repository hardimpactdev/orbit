import { readFileSync, writeFileSync } from "node:fs";
import { bin, proofSources, verifiedBuild } from "./lib/candidates";
import { diagnostic, serialize } from "./lib/diagnostics";
import { isChart, receiptPath } from "./lib/evidence";
import { readWorld, type World } from "./lib/incus";
import { spec } from "./lib/topology";
import { attest, identityDigest } from "./lib/world";

// Bind a receipt to one build, image, world and set of running processes, and to the proof's own sources. The
// test's own assertions decide behavior. Its outcomes stay in the receipt as a record.
export function bind(
  receipt: any,
  w: World,
  build: ReturnType<typeof verifiedBuild>,
  live: Awaited<ReturnType<typeof attest>>,
  expectedChart: string,
  sources: ReturnType<typeof proofSources>,
) {
  if (receipt.passed !== true) throw Error("proof did not pass");
  if (receipt.world !== w.id || receipt.topology !== w.topology)
    throw Error("receipt belongs to another world");
  if (!isChart(expectedChart) || receipt.chart !== expectedChart)
    throw Error("receipt belongs to another chart");
  if (!/^[0-9a-f]{64}$/.test(w.image_fingerprint) || receipt.image_fingerprint !== w.image_fingerprint)
    throw Error("wrong guest image");
  if (receipt.sources?.tree !== sources.tree || receipt.sources.changed?.length !== 0 || sources.changed.length)
    throw Error("the proof did not run from the sources of the commit");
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
    const live = await attest(w);
    bind(receipt, w, build, live, chart, proofSources());
    receipt.live = live;
    console.log(serialize({ chart, world: w.id, build_sha: build.build_sha, digest: live.digest, sources: receipt.sources }));
  } catch (error) {
    receipt.passed = false;
    receipt.diff_error = diagnostic(error);
    console.error(receipt.diff_error);
    process.exitCode = 1;
  }
  writeFileSync(receiptPath, serialize(receipt));
}
