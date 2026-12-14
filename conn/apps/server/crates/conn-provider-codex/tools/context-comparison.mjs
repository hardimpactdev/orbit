// Reviewed by hand for the simple MCP and device turns at T3 318b6bcd5274.
// A string is shared. A pair is [T3, Conn], including deliberate one-sided
// clauses. Consume both inputs in order, even when the two captures agree.
import reviewed from "../testdata/mcp-context.json" with { type: "json" };

const reasons = {
  orchestration_01: "Conn filing, requested children beyond native slots, thread names and polling limits",
  orchestration_02: "Orbit grants and destination threads, no link creation, handoff, MCP editing, theme or sidebar routing",
  orchestration_03: "Conn visual wording, image limits and multi-step browser guidance",
  runtime: "Conn identity, timer limits and listed PR tools without a forge exception",
  tools: "Conn browser, compact snapshots and intentional submit",
};

export const contextKeys = Object.keys(reasons);

export function reviewInstruction(key, ts, rust, device) {
  const withDevice = key === "tools" && device;
  const parts = withDevice ? [...reviewed.tools, ...reviewed.device] : reviewed[key];
  let left = 0;
  let right = 0;
  for (const [index, part] of parts.entries()) {
    const [a, b] = typeof part === "string" ? [part, part] : part;
    if (!ts.startsWith(a, left) || !rust.startsWith(b, right)) {
      return { mismatch: index + 1 };
    }
    left += a.length;
    right += b.length;
  }
  if (left !== ts.length || right !== rust.length) return { mismatch: parts.length + 1 };
  return { reason: reasons[key] + (withDevice ? ", explicit device IDs and main-thread operation only" : "") };
}
