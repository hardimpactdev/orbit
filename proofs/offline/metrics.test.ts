import { expect, test } from "bun:test";
import { checkRollout, type Rollout } from "../metrics/rollout";
import measured from "../metrics/rollout.json";

const kept = measured.rollout as Rollout;

test("the measured change of a Node keeps whole Instances on one line and drops nine tenths of the series", () => checkRollout(kept));

test("a change that stores as much, breaks a line or restarts the exporter is no such change", () => {
  const [cpu, ...memory] = kept.lines;
  const { began, changed } = kept.change;
  const bad: Partial<Rollout>[] = [
    { size: { ...kept.size, series_after: Math.ceil(kept.size.series_before / 10) } },
    { size: { ...kept.size, instances: 19 } },
    // The CPU stops at the change, and the memory goes on.
    { lines: [{ ...cpu, times: cpu.times.filter((time) => time < began) }, ...memory] },
    { lines: [{ ...cpu, times: cpu.times.filter((time) => time < began || time > changed + 300) }, ...memory] },
    { follow: { ...kept.follow, exporter: ["a", "b"] } },
    { follow: { ...kept.follow, stopped: [...kept.follow.stopped, kept.follow.gone + 30] } },
  ];
  for (const change of bad) expect(() => checkRollout({ ...kept, ...change })).toThrow();
});
