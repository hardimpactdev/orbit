// Directional substitutions for the two Codex MCP fixtures. Keep them local to
// one entry. Every other byte, including the model and effort, must still match.
const orbitFiling = "In a top-level General thread, when the conversation first identifies one Orbit project, file the thread before answering. Use the ID and slug resolved in Orbit with `conn_thread_organize` (file_project). Host maintenance belongs to the machine project. App work belongs to the app project. Leave an ambiguous thread in General.";
const orbitRouting = "- Orbit instance or linked machine: `conn_environment_links` lists both. Pass its `environmentId` to Conn tools (`target.environmentId` for `delegate_task`). Conn opens Orbit sessions and Orbit handles node grants: never fetch, print or log a session token, and never ask the user to approve a connection card. Report errors. No card or host fallback.";
const linked = "- Another machine: `t3_environment_links` lists linked ones. Pass its `environmentId` and that machine's `threadId` to T3 tools.";
const unlinked = '- Unlinked ("delegate this to my vps"): `t3_environment_link` with a `hint` from the user\'s words, never a pairing code in chat.';

const substitutions = {
  orchestration_01: [
    ["## T3 Code orchestration", "## Conn orchestration"],
    ["Ordinary coding tasks need no T3 tools.", `Ordinary coding tasks need no Conn tools.\n\n${orbitFiling}`],
    ["`t3_thread_send`", "`conn_thread_send`"],
    ["`t3_thread_interrupt`", "`conn_thread_interrupt`"],
    ["Monitor, ScheduleWakeup).", "Monitor, ScheduleWakeup, or native `schedule`/timer/cron tools)."],
  ],
  orchestration_02: [
    ["`t3_thread_launch`", "`conn_thread_launch`"],
    ["`t3_thread_read`", "`conn_thread_read`"],
    ["`t3_thread_organize`", "`conn_thread_organize`"],
    // Orbit owns grants and sessions. Neither T3's handoff nor its link creation
    // flow applies. Match the exact pair of lines at the pin or the checkpoint.
    [`${linked} Continuing this thread there: \`t3_thread_handoff\`, not a delegate.\n${unlinked}\n`, orbitRouting + "\n"],
    [`${linked}\n${unlinked} No link tools: say to enable Settings → Labs → Linked environments.\n`, orbitRouting + "\n"],
    ["- T3 tools may load late.", "- Conn tools may load late."],
  ],
  orchestration_03: [
    ["or names a page or tab. Don't repeat", "or names a page or tab. For multi-step browsing, searching, filtering, or form flows, prefer `preview_run` first (pass `url` and known text in `inputs`); fall back to `preview_snapshot` (`compact: true`) and `preview_act` when inspecting specific elements or if `preview_run` is unconfigured. Don't repeat"],
  ],
  runtime: [
    ["running in T3 Code through the Codex harness", "running in Conn through the Codex harness"],
    ["in T3 Code's files viewer.", "in Conn's files viewer."],
    ["Call watch_pull_request when asked", "Call watch_pull_request (or mcp_conn_watch_pull_request) when asked"],
    ["gh --watch, Monitor or ScheduleWakeup.", "gh --watch, Monitor, ScheduleWakeup, or native schedule/timer/cron tools."],
  ],
  tools: [
    ["## T3 Code browser", "## Conn browser"],
    ["## T3 Code devices", "## Conn devices"],
    ["share with the user: `preview_status` first", "share with the user: for multi-step goals (searching, filtering, navigating, form flows), prefer `preview_run` first (pass `url` and known text values in `inputs`); otherwise `preview_status` first"],
    ["Prefer snapshot locators over coordinates.", "Prefer `preview_snapshot` (`compact: true`) and snapshot locators over coordinates (and `submit: true` on `preview_act` type)."],
  ],
};

export const contextKeys = Object.keys(substitutions);

export function matchesInstruction(key, ts, rust, device) {
  if (key === "tools") {
    if (!ts.includes("## T3 Code browser") || ts.includes("## T3 Code devices") !== device) return false;
  }
  let expected = ts;
  for (const [from, to] of substitutions[key]) {
    // A copied Conn instruction on the T3 side is not evidence of parity.
    // Repeated occurrences would need their own review.
    if (ts.includes(to) || ts.indexOf(from) !== ts.lastIndexOf(from)) return false;
    expected = expected.replace(from, () => to);
  }
  return expected === rust;
}
