import { readFileSync } from "node:fs";
import { join } from "node:path";
import { claude401Difference } from "./claude-401.mjs";

function readEvidence(file, validate) {
  try {
    return validate(JSON.parse(readFileSync(file, "utf8")));
  } catch (error) {
    throw new Error(`${file}: ${error.message}`, { cause: error });
  }
}

function vitestResults(report, exit) {
  if (!Array.isArray(report?.testResults) || !report.testResults.length) {
    throw new Error("no Vitest testResults");
  }
  const results = new Map();
  let passed = 0;
  let total = 0;
  let failed = 0;
  for (const file of report.testResults) {
    if (!Array.isArray(file?.assertionResults) || !file.assertionResults.length) {
      throw new Error("no Vitest assertionResults");
    }
    const priorFailures = failed;
    for (const test of file.assertionResults) {
      const title = test?.title ?? test?.fullName;
      const messages = test?.failureMessages === undefined ? [] : test.failureMessages;
      if (typeof title !== "string" || !title || !["passed", "failed", "skipped", "pending", "todo"].includes(test.status) ||
          !Array.isArray(messages) || messages.some((line) => typeof line !== "string")) {
        throw new Error("malformed Vitest assertion");
      }
      if (test.status === "passed") {
        if (messages.length) throw new Error(`Vitest reported failure messages for passed test ${title}`);
        passed++;
      }
      total++;
      if (test.status === "failed") failed++;
      const merge = /merges two sibling fork deltas into the original (\S+) thread/.exec(title);
      const variant = merge ? `thread_merge_back_siblings/${merge[1]}` : /runs (\S+\/\S+) through/.exec(title)?.[1];
      if (!variant) continue;
      if (results.has(variant)) throw new Error(`duplicate Vitest result for ${variant}`);
      results.set(variant, { status: test.status, message: messages.join("\n").split("\n")[0] });
    }
    if (file.status !== undefined && file.status !== (failed === priorFailures ? "passed" : "failed")) {
      throw new Error("inconsistent Vitest suite status");
    }
  }
  if ((report.numPassedTests !== undefined && report.numPassedTests !== passed) ||
      (report.numTotalTests !== undefined && report.numTotalTests !== total) ||
      (report.numFailedTests !== undefined && report.numFailedTests !== failed) ||
      (report.success !== undefined && report.success !== (failed === 0)) ||
      (exit === 1 && failed === 0)) {
    throw new Error(`inconsistent Vitest summary (exit ${exit}, ${total} assertions, ${failed} failed)`);
  }
  return results;
}

export function replayEvidence({ work, only, claude401, claude401Report }, run) {
  if (run.error || ![0, 1].includes(run.status)) {
    throw new Error(`Vitest did not finish: ${run.error?.message ?? run.signal ?? "exit " + run.status}`);
  }
  const results = readEvidence(join(work, "report.json"), (report) => vitestResults(report, run.status));
  const variants = readEvidence(join(work, "variants.json"), (list) => {
    if (!Array.isArray(list) || list.some((name) => typeof name !== "string" || !/^\S+\/[^/\s]+$/.test(name)) ||
        new Set(list).size !== list.length) {
      throw new Error("expected unique fixture/driver names");
    }
    return list;
  });
  const matches = (name) => only === null || only === name || only === `*/${name.split("/").at(-1)}`;
  if (matches(claude401) && !variants.includes(claude401)) throw new Error(`missing ${claude401}`);
  const selected = variants.filter(matches);
  if (!selected.length) throw new Error(`no fixture variants match --only ${only} (case-sensitive)`);

  let difference = null;
  for (const variant of selected) {
    const status = results.get(variant)?.status;
    if (status !== "passed" && status !== "failed") {
      throw new Error(`${variant}: ${status ?? "no test result"} in Vitest report.json`);
    }
    // A real assertion failure can prevent the comparison from being written.
    if (variant === claude401 && status === "passed") {
      difference = readEvidence(claude401Report, claude401Difference);
    }
  }
  return { variants, selected, results, difference };
}
