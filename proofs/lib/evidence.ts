import { writeFileSync } from "node:fs";
import { readWorld, type World } from "./incus";
import { operationTimings, resetTimings } from "./api";
import { attest } from "./world";
import type { Topology } from "./topology";
import { diagnostic, serialize } from "./diagnostics";

export type Outcome = {
  id: string;
  lane: string;
  status: string;
  code: string;
  operation?: string;
  derived?: boolean;
};
export type Observations = { facts: unknown[]; outcomes: Outcome[] };
export const receiptPath = process.env.WORLD_RECEIPT || "receipt.json";

export function isChart(value: unknown): value is string {
  return typeof value === "string" && /^[a-z0-9][a-z0-9-]*\/[a-z0-9][a-z0-9-]*$/.test(value);
}

// Run one part of a proof and keep how long it took. The log says so at once, which tells how
// far a failed proof got.
export async function section<T>({ facts }: Observations, name: string, work: () => T | Promise<T>) {
  const start = performance.now();
  const result = await work();
  const ms = Math.round(performance.now() - start);
  facts.push({ section: name, ms });
  console.error(`${name}: ${(ms / 1000).toFixed(1)}s`);
  return result;
}

// Keep observations as they arrive. A release may legitimately replace a PID
// between the enrollment snapshot and the final sample used by diff.
export async function record(
  topology: Topology,
  chart: string,
  run: (w: World, observations: Observations, initial: Awaited<ReturnType<typeof attest>>) => Promise<void>,
) {
  if (!isChart(chart)) throw Error("invalid proof chart, expected family/command");
  const start = Date.now();
  resetTimings();
  const observations: Observations = { facts: [], outcomes: [] };
  const receipt = { topology, chart, ...observations, passed: false };
  try {
    const w = readWorld();
    if (w.topology !== topology) throw Error("wrong proof topology");
    const { build_sha, candidates, release, image_fingerprint, ips, commits } = w;
    Object.assign(receipt, { world: w.id, build_sha, candidates, release, image_fingerprint, ips, commits });
    const initial = await attest(w);
    Object.assign(receipt, { initial });
    if (initial.digest !== w.attestation_digest) throw Error("world changed since enrollment");
    await run(w, observations, initial);
    const identity = await attest(w);
    Object.assign(receipt, { identity });
    if (!w.release && initial.digest !== identity.digest) throw Error("processes changed during proof");
    receipt.passed = true;
  } catch (error) {
    const message = diagnostic(error);
    Object.assign(receipt, { error: message });
    throw Error(message);
  } finally {
    try {
      writeFileSync(receiptPath, serialize({ ...receipt, operations: operationTimings(), start, duration_ms: Date.now() - start }), {
        mode: 0o600,
      });
    } catch (error) {
      if (receipt.passed) throw error;
      console.error(diagnostic(error));
    }
  }
}
