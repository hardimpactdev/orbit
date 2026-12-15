// The default Claude replay has no custom config directory or API key. Station supports
// CLI login and checking the instance's credentials. Orbit owns provider accounts.
const actions = "run `claude auth login` on this environment's machine, then start a new thread. For API-key authentication, check this instance's configured credentials.";
const station = "Claude could not authenticate. For subscription login, " + actions;
const settings = "Claude could not authenticate. Sign in to Claude Code in this provider's settings, or " + actions;

export function assertClaude401Frames(host, entries, instanceEnv) {
  if (host?.done !== true || host.mismatch !== null ||
      host.cursor !== entries.length || host.total !== entries.length) {
    throw new Error("Claude 401 replay needs a complete, matching SDK host report");
  }
  const frames = entries.filter((entry) => entry.type === "emit_inbound").map((entry) => entry.frame);
  const init = frames.find((frame) => frame.type === "system" && frame.subtype === "init");
  const first = frames.find((frame) => frame.type === "result");
  if (Object.hasOwn(instanceEnv, "CLAUDE_CONFIG_DIR") || init?.apiKeySource !== "none" ||
      first?.is_error !== true || first.api_error_status !== 401) {
    throw new Error("Expected the default Claude login path and a recorded 401");
  }
}

// Let T3 judge the untouched result first. Only the exact settings-login assertion
// can be retried. Run the entire assertion again on a copy so checks after the
// message (including the recovered reply) still run. Never edit the raw capture.
export function compareClaude401(result, assertOutput) {
  let expected;
  try {
    assertOutput(result);
  } catch (error) {
    if (error?.name !== "AssertionError" || error.actual !== station || error.expected !== settings) {
      throw error;
    }
    expected = error.expected;
  }

  if (result.projections.size !== 1) throw new Error("Expected one Claude 401 projection");
  const [[id, projection]] = result.projections;
  const first = projection.runs.find((run) => run.ordinal === 1);
  const errors = projection.turnItems.filter((item) => item.type === "error");
  const [item] = errors;
  if (first?.status !== "failed" || errors.length !== 1 ||
      item.runId !== first.id || item.failure.code !== "api_error_401" ||
      item.failure.class !== "provider_error" || item.failure.message !== station) {
    throw new Error("Expected one Claude 401 with CLI login and API-key guidance on the first run");
  }

  const checkMessage = (message) => {
    const turnItems = projection.turnItems.map((row) =>
      row === item ? { ...row, failure: { ...row.failure, message } } : row,
    );
    assertOutput({ ...result, projections: new Map([[id, { ...projection, turnItems }]]) });
  };
  if (expected === settings) {
    checkMessage(expected);
  } else {
    // At the historical checkpoint the strings agree. Confirm T3 still checks the
    // field before claiming an exact match, even if a future fixture drops it.
    try {
      checkMessage("");
    } catch (error) {
      if (error?.name !== "AssertionError" || error.actual !== "" || error.expected !== station) throw error;
      expected = error.expected;
    }
    if (expected === undefined) throw new Error("Missing T3 assertion for Claude 401 guidance");
  }
  return { actual: item.failure.message, expected };
}

export function claude401Difference(report) {
  if (report?.actual !== station || ![station, settings].includes(report.expected)) {
    throw new Error("Missing or unexpected Claude 401 comparison evidence");
  }
  if (report.actual === report.expected) return null;
  return `T3: ${report.expected}\n  Station: ${report.actual}`;
}
