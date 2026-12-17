import { describe, expect, test } from "bun:test";
import {
  checksLabel,
  conflictPill,
  issueStatus,
  pullRequestStatus,
  reviewPill,
  watchLabel,
} from "../src/lib/presentation";
import type { IssueDetailSummary, ThreadPullRequestSnapshot } from "../src/types";

function snapshot(extra: Partial<ThreadPullRequestSnapshot> = {}): ThreadPullRequestSnapshot {
  return { state: "open", title: "Title", headBranch: "feat/a", baseBranch: "main", ...extra };
}

function issue(state: IssueDetailSummary["state"]): IssueDetailSummary {
  return { title: "Issue", state };
}

describe("pullRequestStatus", () => {
  test("uses Conn's native pull request glyphs and inks", () => {
    const cases: Array<[Partial<ThreadPullRequestSnapshot>, string, string, boolean]> = [
      [{}, "pull-request", "success", false],
      [{ checksState: "passing" }, "pull-request", "success", false],
      [{ checksState: "pending" }, "circle-dashed-dot", "info", true],
      [{ checksState: "failing" }, "error-circle", "error", false],
      [{ isDraft: true, checksState: "failing" }, "pull-request-draft", "muted", false],
      [{ state: "merged", checksState: "pending" }, "merge", "info", false],
      [{ state: "closed", isDraft: true }, "pull-request-closed", "error", false],
    ];
    for (const [extra, icon, tone, turns] of cases) {
      const status = pullRequestStatus(snapshot(extra));
      expect([status.icon, status.tone, status.turns]).toEqual([icon, tone, turns]);
    }
  });

  test("names the combined state in plain words", () => {
    expect(pullRequestStatus(snapshot({ checksState: "pending" })).label).toBe("Open · Checks running");
    expect(pullRequestStatus(snapshot({ checksState: "passing" })).label).toBe("Open · Checks passed");
    expect(pullRequestStatus(snapshot()).label).toBe("Open");
  });

  test("shows a muted pull request before the first sync", () => {
    expect(pullRequestStatus(null)).toEqual({
      icon: "pull-request",
      tone: "muted",
      turns: false,
      label: "Pull request",
    });
  });
});

describe("row metadata", () => {
  test("checks summary", () => {
    expect(checksLabel("passing")).toBe("Checks passed");
    expect(checksLabel("pending")).toBe("Checks running");
    expect(checksLabel("failing")).toBe("Checks failed");
    expect(checksLabel(null)).toBeNull();
  });

  test("review pills", () => {
    expect(reviewPill("approved")).toEqual({ label: "Approved", tone: "success", icon: "check" });
    expect(reviewPill("changes-requested")?.tone).toBe("error");
    expect(reviewPill("review-required")?.tone).toBe("muted");
    expect(reviewPill(undefined)).toBeNull();
  });

  test("conflict pill only for open, ready pull requests", () => {
    expect(conflictPill(snapshot({ mergeability: "conflicting" }))?.label).toBe("Conflicts");
    expect(conflictPill(snapshot({ rebaseRequired: true }))?.label).toBe("Needs rebase");
    expect(conflictPill(snapshot({ mergeability: "conflicting", isDraft: true }))).toBeNull();
    expect(conflictPill(snapshot({ mergeability: "conflicting", state: "closed" }))).toBeNull();
    expect(conflictPill(snapshot({ mergeability: "mergeable" }))).toBeNull();
  });

  test("watch label", () => {
    expect(watchLabel({ watching: true, until: "checks" })).toBe("Watching checks");
    expect(watchLabel({ watching: true, until: "merged" })).toBe("Watching");
    expect(watchLabel({ watching: true })).toBe("Watching");
  });
});

describe("issueStatus", () => {
  test("follows GPUI's issue chip: open green, completed merged ink, otherwise blocked grey", () => {
    expect(issueStatus(issue({ category: "open", name: "In Progress" }))).toEqual({
      icon: "circle-dot",
      tone: "success",
      turns: false,
      label: "In Progress",
    });
    const done = issueStatus(issue({ category: "closed", name: "Done", closeReason: "completed" }));
    expect([done.icon, done.tone]).toEqual(["check-circle", "info"]);
    const noReason = issueStatus(issue({ category: "closed", name: "Closed" }));
    expect([noReason.icon, noReason.tone]).toEqual(["check-circle", "info"]);
    const notPlanned = issueStatus(
      issue({ category: "closed", name: "Closed", closeReason: "NOT_PLANNED" }),
    );
    expect([notPlanned.icon, notPlanned.tone, notPlanned.label]).toEqual(["blocked", "muted", "Closed"]);
  });

  test("shows a muted dot before details load", () => {
    expect(issueStatus(undefined)).toMatchObject({ icon: "circle-dot", tone: "muted" });
  });
});
