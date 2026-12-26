// Narrow-viewport and touch layout for Conn for iPhone (`6F-3`), and the desktop layout it must
// leave alone. CSS is checked structurally: mobile rules live only under a narrow or coarse-pointer
// media query, and the desktop rules they override keep their lab values at the top level.
import { afterEach, describe, expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { DetailView } from "../src/components/DetailView";
import { InboxView } from "../src/components/InboxView";
import { detailProps } from "./fixtures";

const ROOT = resolve(import.meta.dir, "..");
const CSS = readFileSync(resolve(ROOT, "src/index.css"), "utf8");
const HTML = readFileSync(resolve(ROOT, "index.html"), "utf8");

const NARROW = "(max-width: 640px)";
const TOUCH = "(hover: none) and (pointer: coarse)";

interface Rule {
  media: string | null;
  selectors: string[];
  decls: Record<string, string>;
}

/** Flat list of style rules, each tagged with its enclosing `@media` prelude (one level). */
function parseCss(source: string): Rule[] {
  const text = source.replace(/\/\*[\s\S]*?\*\//g, "");
  const rules: Rule[] = [];
  const walk = (body: string, media: string | null) => {
    let i = 0;
    while (i < body.length) {
      const open = body.indexOf("{", i);
      if (open < 0) break;
      const prelude = body.slice(i, open).trim();
      let depth = 1;
      let j = open + 1;
      while (j < body.length && depth > 0) {
        if (body[j] === "{") depth += 1;
        else if (body[j] === "}") depth -= 1;
        j += 1;
      }
      const inner = body.slice(open + 1, j - 1);
      if (prelude.startsWith("@media")) {
        walk(inner, prelude.slice("@media".length).trim());
      } else if (!prelude.startsWith("@")) {
        const decls: Record<string, string> = {};
        for (const part of inner.split(";")) {
          const colon = part.indexOf(":");
          if (colon < 0) continue;
          decls[part.slice(0, colon).trim()] = part.slice(colon + 1).trim().replace(/\s+/g, " ");
        }
        rules.push({
          media,
          selectors: prelude.split(",").map((s) => s.trim().replace(/\s+/g, " ")),
          decls,
        });
      }
      i = j;
    }
  };
  walk(text, null);
  return rules;
}

const RULES = parseCss(CSS);

/** The merged declarations for `selector` under `media` (null = top level), in source order. */
function style(selector: string, media: string | null): Record<string, string> {
  const out: Record<string, string> = {};
  for (const rule of RULES) {
    if (rule.media === media && rule.selectors.includes(selector)) Object.assign(out, rule.decls);
  }
  return out;
}

describe("mobile viewport and safe areas", () => {
  test("the page opts into the full screen so safe-area insets apply", () => {
    expect(HTML).toMatch(/name="viewport"[^>]*width=device-width/);
    expect(HTML).toMatch(/name="viewport"[^>]*viewport-fit=cover/);
  });

  test("the root pads by the left and right safe-area insets; sticky headers clear the top inset", () => {
    expect(style("#root", null).padding).toBe(
      "0 env(safe-area-inset-right) 0 env(safe-area-inset-left)",
    );
    expect(style(".pr-list-tools", NARROW)["padding-top"]).toBe("max(8px, env(safe-area-inset-top))");
    expect(style(".pr-detail-nav", NARROW)["padding-top"]).toBe("max(8px, env(safe-area-inset-top))");
    expect(style(".pr-list-footer", null)["padding-bottom"]).toContain("env(safe-area-inset-bottom)");
  });

  test("safe-area insets appear at the top level only where env() resolves to 0 on desktop", () => {
    const topLevel = RULES.filter(
      (r) => r.media === null && Object.values(r.decls).some((v) => v.includes("safe-area-inset")),
    ).flatMap((r) => r.selectors);
    expect(topLevel.sort()).toEqual(["#root", ".pr-list-footer", ".pr-list-more"]);
  });
});

describe("narrow layout", () => {
  test("the panel scrolls vertically only; the diff scrolls sideways inside its own box", () => {
    expect(style(".pr-scroll", NARROW)["overflow-x"]).toBe("hidden");
    const patch = style(".pr-detail-patch", NARROW);
    expect(patch["overflow-x"]).toBe("auto");
    expect(patch["max-width"]).toBe("100%");
    expect(patch["overscroll-behavior-x"]).toBe("contain");
    const file = style(".pr-detail-file", NARROW);
    expect(file["min-width"]).toBe("0");
    expect(file.overflow).toBe("hidden");
    expect(style(".pr-markdown pre", NARROW)["overflow-x"]).toBe("auto");
  });

  test("file navigation stacks above the diff and scrolls on its own", () => {
    expect(style(".pr-detail-code", NARROW)["flex-direction"]).toBe("column");
    const files = style(".pr-detail-files", NARROW);
    expect(files.flex).toBe("none");
    expect(files.overflow).toBe("auto");
    expect(files["border-right"]).toBe("0");
    expect(files["max-height"]).toBe("40vh");
  });

  test("metadata stacks instead of a fixed 112px label column, and titles wrap", () => {
    expect(style(".pr-detail .pr-detail-meta > div", NARROW)["flex-direction"]).toBe("column");
    expect(style(".pr-detail .pr-detail-meta dt", NARROW).flex).toBe("none");
    expect(style(".pr-detail .pr-detail-title h2", NARROW)["white-space"]).toBe("normal");
    expect(style(".pr-detail-nav", NARROW)["flex-wrap"]).toBe("wrap");
    expect(style(".pr-detail-toolbar", NARROW)["flex-wrap"]).toBe("wrap");
  });

  test("hover menus become bottom sheets inside the safe area", () => {
    for (const sel of [".pr-menu", ".pr-check-filter", '.pr-menu[data-align="start"]']) {
      const sheet = style(sel, NARROW);
      expect(sheet.position).toBe("fixed");
      expect(sheet.top).toBe("auto");
      expect(sheet.bottom).toBe("max(8px, env(safe-area-inset-bottom))");
      expect(sheet.left).toBe("max(8px, env(safe-area-inset-left))");
      expect(sheet.right).toBe("max(8px, env(safe-area-inset-right))");
      expect(sheet["overflow-y"]).toBe("auto");
    }
  });
});

describe("touch targets", () => {
  test("tools, filters, menu items and files are large enough to tap", () => {
    expect(style(".tool", TOUCH).width).toBe("36px");
    expect(style(".tool", TOUCH).height).toBe("36px");
    expect(style(".pr-list-filter", TOUCH).height).toBe("40px");
    expect(style(".pr-list-tools .search", TOUCH).height).toBe("40px");
    expect(style(".pr-menu button", TOUCH)["min-height"]).toBe("44px");
    expect(style(".pr-detail-files > button", TOUCH)["min-height"]).toBe("44px");
  });

  test("inputs use 16px text so iOS does not zoom on focus", () => {
    expect(style(".search input", TOUCH)["font-size"]).toBe("16px");
    expect(style("textarea", TOUCH)["font-size"]).toBe("16px");
  });
});

describe("desktop layout regression", () => {
  test("the desktop lab geometry keeps its values at the top level", () => {
    expect(style(".tool", null).width).toBe("28px");
    expect(style(".pr-scroll", null).overflow).toBe("auto");
    expect(style(".pr-scroll", null)["overflow-x"]).toBeUndefined();
    expect(style(".pr-menu", null).position).toBe("absolute");
    expect(style(".pr-detail .pr-detail-meta dt", null).flex).toBe("0 0 112px");
    expect(style(".pr-detail-files", null).flex).toBe("0 0 min(36%, 224px)");
    expect(style(".pr-detail .pr-detail-title h2", null)["white-space"]).toBe("nowrap");
    expect(style(".pr-detail-patch", null)["overflow-x"]).toBe("auto");
    expect(style(".pr-detail", null)["--pr-detail-pad-x"]).toBe("20px");
  });

  test("every mobile override sits under a narrow or touch media query", () => {
    const mobileMedia = RULES.filter((r) => r.media === NARROW || r.media === TOUCH);
    expect(mobileMedia.length).toBeGreaterThan(20);
    const allowed = new Set([
      NARROW,
      TOUCH,
      "(prefers-reduced-motion: reduce)",
      "(max-width: 540px)",
      null,
    ]);
    for (const rule of RULES) expect(allowed.has(rule.media)).toBe(true);
  });
});

describe("mobile markup", () => {
  afterEach(() => {
    delete (globalThis as { window?: unknown }).window;
  });

  test("the inbox renders search, filter and tappable rows from cached Hub entries", () => {
    const cached = [
      {
        provider: "github",
        projectId: "proj-1",
        projectSlug: "hauzer",
        projectTitle: "Hauzer",
        repository: "hardimpactdev/hauzer",
        number: 140,
        title: "Add price changes",
        url: "https://github.com/hardimpactdev/hauzer/pull/140",
        state: "open",
        isDraft: false,
        mergeability: "mergeable",
        additions: 3,
        deletions: 1,
        changedFiles: 1,
        updatedAt: "2026-12-02T00:00:00Z",
        author: { login: "dev" },
      },
    ];
    (globalThis as { window?: unknown }).window = {
      localStorage: {
        getItem: (key: string) => (key.endsWith(":open") ? JSON.stringify(cached) : null),
        setItem: () => {},
      },
    };
    const html = renderToStaticMarkup(
      createElement(InboxView, {
        bridge: { url: "", token: "", transport: "webkit" },
        context: null,
        refreshNonce: 0,
        onOpenPullRequest: () => {},
      }),
    );
    expect(html).toContain('aria-label="Search pull requests"');
    expect(html).toContain('aria-label="Filter pull requests"');
    expect(html).toContain("Add price changes");
    expect(html).toMatch(/<button[^>]*class="pr-list-open"/);
  });

  test("the mobile detail keeps every section tab, including the web Code tab (6F-6)", () => {
    const html = renderToStaticMarkup(
      createElement(DetailView, detailProps("description", { connServerExtras: false, canSendPrompt: false })),
    );
    for (const tab of ["Description", "Checks", "Timeline", "Code"]) {
      expect(html).toContain(`>${tab}<`);
    }
    // Direct link to the PR on its host stays available.
    expect(html).toContain('aria-label="Open in browser"');
  });
});
