// The dev-only status fixture draws every display state through the real Board and detail view.
import { describe, expect, test } from "bun:test";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { DISPLAY_STATES, DISPLAY_STYLE } from "../src/lib/status";

async function render(search: string): Promise<string> {
  const g = globalThis as unknown as Record<string, unknown>;
  g.window ??= { location: { search } };
  const { StatusFixture } = await import("../src/dev/StatusFixture");
  return renderToStaticMarkup(createElement(StatusFixture));
}

describe("status fixture", () => {
  test("shows every display state, named; only Working turns", async () => {
    const html = await render("?fixture=status");
    const shown = new Set([...html.matchAll(/data-status="([a-z_]+)"/g)].map((m) => m[1]));
    for (const state of DISPLAY_STATES) expect([state, shown.has(state)]).toEqual([state, true]);
    for (const label of ["Pull request open", "Needs answer", "Needs approval", "Needs attention: checks failed", "Waiting to start", "Cancelled"]) {
      expect(html).toContain(`aria-label="${label}"`);
    }
    expect(html).toContain(DISPLAY_STYLE.pr_open.color);
    // Hub's blockers and evidence on the cards.
    for (const text of [
      "Blocked: review limit reached",
      "Review limit reached: Changes requested three times",
      "Waiting: node offline",
      "Not ready: The brief has no Problem section.",
      "Merge refused: required check lint is failing",
      "Unknown state: paused",
      "Waiting for a free node (#2 in queue)",
    ]) {
      expect([text, html.includes(text)]).toEqual([text, true]);
    }
    expect(html).toMatch(/data-card-blocker=""[^>]*>Asleep</);
    // Read-only: no lifecycle buttons, even where Hub offers wake.
    expect(html).not.toMatch(/>\s*(Wake|Start|Cancel|Complete)\s*</);
    expect(html).not.toMatch(/tasks-spin|animate-/);
    const turning = [...html.matchAll(/data-status="([a-z_]+)"[^>]*>(?:(?!data-status).)*?tasks-turn/gs)].map((m) => m[1]);
    expect(turning.length).toBeGreaterThan(0);
    expect(new Set(turning)).toEqual(new Set(["working"]));
  });
});
