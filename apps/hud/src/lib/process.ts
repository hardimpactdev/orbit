import type { OrbitProcess } from "@/types";

/** systemd's ActiveState for a running unit is `active`; `activating` and `reloading` count as up. */
const UP = new Set(["active", "activating", "reloading", "running"]);

export function isUp(p: OrbitProcess): boolean {
  return p.runtime_status !== null && UP.has(p.runtime_status);
}

/** The unit's state disagrees with what the Process wants. Unknown (null) state is no mismatch. */
export function isMismatched(p: OrbitProcess): boolean {
  if (p.runtime_status === null) return false;
  return p.desired_state === "running" ? !isUp(p) : isUp(p);
}
