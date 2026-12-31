import { expect, test } from "bun:test";
import { reported, unchanged, type Reported } from "../lib/firewall";

const legacy: Reported = { current: "legacy", in_sync: true, applied_revision: 7, drift: [] };
const strict: Reported = { current: "strict", in_sync: true, applied_revision: 8, drift: [] };

// Answers each of these once, and the last one from then on.
function answers(...reports: Reported[]) {
  let at = 0;
  return () => reports[Math.min(at++, reports.length - 1)];
}

test("a switch waits for the Node's next report, whichever way it goes and however the report comes along", async () => {
  // The Hub has the access at once. The revision is still that of the report before the switch.
  const late = { ...strict, applied_revision: 7, in_sync: false };
  await reported(answers(late, late, strict), "strict", 8, 2);
  await reported(answers({ ...legacy, applied_revision: 8, in_sync: false }, { ...legacy, applied_revision: 9 }), "legacy", 9, 2);
  // Nor is a report enough that was taken while the change still waited, or one that could not be read.
  await reported(answers({ ...strict, drift: ["firewall.unconfirmed"] }, strict), "strict", 8, 2);
  let failed = false;
  const unread = () => {
    if (failed) return strict;
    failed = true;
    throw Error("no answer");
  };
  await reported(unread, "strict", undefined, 2);
});

test("a report that never comes, or says something else, ends the wait", async () => {
  for (const wrong of [
    { ...strict, applied_revision: 7 },
    { ...strict, in_sync: false },
    { ...strict, current: "legacy" },
    { ...strict, drift: ["firewall.boot_unit_disabled"] },
  ])
    await expect(reported(() => wrong, "strict", 8, 0.3)).rejects.toThrow("a settled report of strict access with revision 8 timed out");
});

test("a firewall counts as unchanged only once no revision followed for a while", async () => {
  const start = performance.now();
  const later = () => (performance.now() - start < 300 ? legacy : { ...legacy, applied_revision: 9 });
  expect(await unchanged(later, 400, 3)).toBe(9);
  expect(performance.now() - start).toBeGreaterThan(690);
  let revision = 0;
  await expect(unchanged(() => ({ ...legacy, applied_revision: revision++ }), 200, 0.6)).rejects.toThrow("timed out");
});
