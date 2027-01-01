import { until } from "./incus";

// What a Node's own state report says of its firewall: the `access` of its preview, and its drift.
export type Reported = {
  current: string;
  in_sync: boolean;
  applied_revision: number | null;
  drift: readonly string[];
};
type Read = () => Reported;

// An Operation ends on the Node's own answer. The preview and the drift come from its next state report, which is later on a busy host.
// So wait for the report that has the access, and the revision of the Operation when there is one, and for no longer than that needs.
export const reported = (read: Read, access: string, revision?: number, seconds = 60) =>
  until(
    `a settled report of ${access} access` + (revision === undefined ? "" : ` with revision ${revision}`),
    seconds,
    () => {
      const now = read();
      const settled = now.current === access && now.in_sync && now.drift.length === 0;
      return settled && (revision === undefined || now.applied_revision === revision);
    },
    true,
  );

// The Hub derives the exposures again every five seconds. A change of the records has reached the Node once nothing followed for longer.
// Answers the revision it has then.
export async function unchanged(read: Read, milliseconds = 7000, seconds = 90) {
  let last: number | null = null;
  let since = performance.now();
  await until(
    "a firewall that nothing changes any more",
    seconds,
    () => {
      const { applied_revision, in_sync } = read();
      if (!in_sync || applied_revision !== last) {
        last = applied_revision;
        since = performance.now();
      }
      return in_sync && last !== null && performance.now() - since >= milliseconds;
    },
    true,
  );
  return last!;
}
