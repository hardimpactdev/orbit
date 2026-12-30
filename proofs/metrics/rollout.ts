// What a Node's change to whole Instances has to show, from times and counts that Prometheus stored. The live proof checks its
// own measurement with it, and the offline checks the one that is kept in rollout.json.
import { expect } from "bun:test";

export type Rollout = {
  // `series` counts the container_* series of the Node with a sample in the time before and after the change, `samples` what
  // Prometheus stored of one scrape, and `exported` what cAdvisor sent for it.
  size: { instances: number; series_before: number; series_after: number; samples_before: number; samples_after: number; exported_before: number; exported_after: number };
  change: { began: number; changed: number };
  // The time of every stored sample of one Instance, per measure.
  lines: { measure: string; times: number[] }[];
  // One Instance that came and was removed, and one container that stopped, with the times of all of their samples.
  follow: { created: number; gone: number; exporter: [string, string]; removed: number[]; stopped: number[] };
};
// Prometheus scrapes once a minute, and cAdvisor measures an idle container as rarely. So two samples of a series that goes on are
// at most two minutes apart.
const apart = 130;

export function checkRollout({ size, change: { began, changed }, lines, follow }: Rollout) {
  expect(size.instances).toBeGreaterThanOrEqual(20);
  expect(size.series_after).toBeLessThan(size.series_before / 10);
  expect(size.samples_after).toBeLessThan(size.samples_before / 10);
  expect(size.exported_after).toBeGreaterThan(size.samples_after);

  expect(lines.map((line) => line.measure)).toEqual(["container_cpu_usage_seconds_total", "container_memory_usage_bytes", "container_memory_working_set_bytes"]);
  for (const { times } of lines) {
    expect(times).toEqual(times.toSorted((a, b) => a - b));
    const [before, after] = [times.filter((time) => time < began), times.filter((time) => time > changed)];
    expect(Math.min(before.length, after.length)).toBeGreaterThan(1);
    // The replacement can cost what it takes, and no more.
    const gaps = times.slice(1).map((time, i) => time - times[i]);
    expect(Math.max(...gaps)).toBeLessThan(changed - began + apart);
    expect(after[0] - before.at(-1)!).toBeLessThan(changed - began + apart);
  }

  // Each series starts with its Instance and ends with it, through one exporter.
  expect(follow.exporter[0]).toBe(follow.exporter[1]);
  expect(Math.min(...follow.removed)).toBeGreaterThan(follow.created - 1);
  expect(Math.min(...follow.stopped)).toBeLessThan(follow.created);
  for (const times of [follow.removed, follow.stopped]) expect(Math.max(...times)).toBeLessThan(follow.gone + 1);
}
