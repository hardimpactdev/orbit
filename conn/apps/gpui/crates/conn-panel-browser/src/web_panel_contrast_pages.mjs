// The pages `web_panel_contrast.test.mjs` compares: each panel on its own development fixture, and
// beside it the components and states that no fixture shows, mounted from the panel's sources.

const REACT = `
import { createElement as h } from "react";
import { createRoot } from "react-dom/client";
const place = (parent, ...children) => {
  const element = document.createElement("div");
  element.style.cssText = "position:relative;height:auto;overflow:visible";
  parent.prepend(element);
  document.body.style.overflow = "auto";
  createRoot(element).render(h("div", null, ...children));
  window.__mounted = element;
};
const no = () => {};
`;

const LINKED_ITEMS = `${REACT}
import { PullRequestRow } from "/src/components/PullRequestRow.tsx";
import { EmptyState, IconButton, Notice, Pill, PillButton, StatusMark } from "/src/components/chrome.tsx";
import { RowShell, SectionLabel } from "/src/components/rows.tsx";
import { LinkPullRequestDialog } from "/src/components/LinkPullRequestDialog.tsx";
const at = new Date().toISOString();
const row = (number, snapshot, props) => h(PullRequestRow, {
  key: number, index: number, nowMs: Date.now(), projectRepository: null, canWatch: true, canUnlink: true, menuOpen: false, copied: false,
  breakdownOpen: false, onOpen: no, onToggleWatch: no, onToggleMenu: no, onCloseMenu: no, onOpenExternal: no, onCopyUrl: no, onUnlink: no, onToggleBreakdown: no,
  line: { depth: 0, stack: { size: 3 }, link: { repository: "a/b", number, linkedAt: at, watch: { mode: "all" }, source: "manual", snapshot: {
    title: "Title", state: "open", additions: 12, deletions: 7, headBranch: "x", baseBranch: "main", updatedAt: at, checksState: "failing",
    reviewDecision: "changes_requested", mergeability: "conflicting", ...snapshot } } }, ...props });
const slice = { additions: 3, deletions: 2 };
const ready = { kind: "ready", data: { code: slice, tests: slice, mocks: slice, generated: slice, docs: slice } };
const dialog = (key, props) => h("div", { key, style: { position: "relative", height: 260 } }, h(LinkPullRequestDialog, {
  input: "https://github.com/a/b/pull/1", dirty: true, pending: false, error: null, repository: "a/b", onInputChange: no, onAttempt: no, onCancel: no, onSubmit: no,
  resolution: { kind: "resolved", parsed: { repository: "a/b", number: 1 } }, ...props }));
const tones = ["success", "info", "error", "muted", "warning"];
place(document.body,
  h(IconButton, { toolbar: true, icon: "refresh", label: "Refresh" }), h(IconButton, { icon: "close", label: "Close" }),
  h(PillButton, { icon: "add" }, "Link PR"), h(PillButton, { variant: "primary" }, "Primary"),
  h("ul", null,
    row(1, { reviewDecision: "approved", checksState: "passing" }, { copied: true }), row(2, {}, { breakdownOpen: true, breakdown: { kind: "error", message: "It failed" } }),
    row(3, { state: "merged" }, { breakdownOpen: true, breakdown: { kind: "loading" } }), row(4, { state: "closed" }, { menuOpen: true }),
    row(5, {}, { breakdownOpen: true, breakdown: ready }),
    h(RowShell, { id: "r", active: false, openLabel: "o", openTooltip: "o", onOpen: no, title: "Row", meta: "meta",
      lead: tones.map((tone) => h(StatusMark, { key: tone, status: { tone, icon: "check", label: tone } })),
      pills: tones.map((tone) => h(Pill, { key: tone, spec: { tone, label: tone, icon: "check" } })) })),
  tones.map((tone) => h(Pill, { key: tone, spec: { tone, label: tone } })),
  h(Notice, { onDismiss: no }, "Notice"), h(SectionLabel, { id: "s", label: "Section", count: 2 }),
  h(EmptyState, { icon: "link", title: "Empty", description: "Text", actions: [{ label: "Do", onClick: no }] }),
  dialog("resolved", {}), dialog("error", { resolution: { kind: "error", message: "Not a link" } }), dialog("failed", { error: "It failed" }), dialog("empty", { input: "", dirty: false, resolution: { kind: "empty" } }));
`;

const API = `${REACT}
import * as C from "/src/components/chrome.tsx";
const tones = ["success", "info", "warning", "error"];
place(document.body,
  h(C.WarningNotice, null, "Notice"), h(C.EmptyNote, null, "Empty"),
  h(C.BarGroup, null, h(C.BarButton, { label: "Button" }, "Button"), h(C.BarDivider), h(C.BarButton, { label: "On", on: true }, "On")),
  h(C.PlayButton, { running: false, off: false, "aria-label": "Send" }), h(C.Checkbox, { "aria-label": "On", defaultChecked: true }), h(C.Checkbox, { "aria-label": "Off" }),
  h(C.TextLine, { placeholder: "Placeholder", defaultValue: "Value" }), h(C.BarFigures, null, ["200", "3 ms"]),
  tones.map((variant) => h(C.SectionTabs, { key: variant, label: variant, value: "a", onChange: no, tabs: [{ id: "a", label: "Body", count: 2, status: { text: variant, variant } }, { id: "b", label: "Headers", status: { text: variant, variant } }] })));
`;

const MCP = `${REACT}
import { Pill } from "/src/components/Chrome.tsx";
place(document.querySelector(".mcp"),
  [undefined, "success", "warning", "error"].map((tone) => h(Pill, { key: String(tone), tone }, "pill")),
  h("p", { className: "mcp-notice" }, "Notice"), h("p", { className: "mcp-notice", "data-quiet": "" }, "Quiet"),
  h("div", { className: "mcp-held" }, "Held", h("button", { className: "mcp-action" }, "Do"), h("pre", null, "text")),
  h("div", { className: "mcp-argument", "data-invalid": "" }, h("input", { className: "text-line", defaultValue: "v" }), h("p", null, "Not valid")),
  h("div", { className: "mcp-log" }, h("details", { open: true }, h("summary", null, h("code", null, "call"), h("span", null, "tool"), h("small", null, "failed"), h("time", null, "now")), h("pre", null, "text"))));
`;

const PULL_REQUEST = `${REACT}
import { ReactionsBar } from "/src/components/ReactionsBar.tsx";
const reactions = (key) => h(ReactionsBar, { key, enabled: true, onToggle: no, reactions: [
  { content: "THUMBS_UP", count: 3, viewerHasReacted: true, actors: [] }, { content: "HEART", count: 2, viewerHasReacted: false, actors: [] }] });
const button = (className, props, ...c) => h("button", { type: "button", className, key: className + JSON.stringify(props), ...props }, ...c);
place(document.body,
  reactions("page"), h("div", { className: "pr-inline-thread" }, reactions("thread"), h("span", { className: "pr-thread-tag", "data-tone": "success" }, "Resolved")),
  h("ul", { className: "pr-list" }, h("li", { className: "pr-list-row" },
    ["success", "info", "error", "muted"].map((tone) => h("span", { key: tone, className: "pr-list-badge", "data-tone": tone }, h("span", { className: "icon" }, h("svg", { width: 10, height: 10 })))),
    button("pr-list-stat", { "aria-expanded": false }, h("span", null, "+1"), h("span", null, "-2")), h("div", { className: "pr-list-metadata" }, "meta"),
    h("ul", { className: "pr-list-changes" }, h("li", { "data-note": "" }, "note"), h("li", null, h("span", null, "path"), h("span", null, "+1"), h("span", null, "-1"))))),
  h("div", { className: "pr-menu", style: { position: "static" } }, button("", { "data-danger": "" }, "Danger"), button("", { "data-danger": "", "data-confirm": "" }, "Sure"), button("", {}, "Item"),
    h("span", { className: "pr-menu-label" }, "Label"), h("span", { className: "pr-menu-note" }, "Note")),
  h("div", { className: "pr-notice" }, "Warning", button("pr-pill", {}, "Retry"), button("tool", {}, "x")),
  h("div", { className: "pr-notice", "data-tone": "error" }, "Error", button("pr-pill", {}, "Retry"), button("tool", {}, "x")),
  ["default", "primary", "warning"].map((variant) => button("pr-pill", { "data-variant": variant }, variant)),
  h("div", { className: "pr-merge", "data-confirm": "" }, button("", {}, "Merge"), button("", {}, "v")), h("div", { className: "pr-merge" }, button("", {}, "Merge"), button("", {}, "v")),
  h("div", { className: "pr-markdown" }, h("p", null, "text ", h("a", { href: "#" }, "link"), h("code", null, "code")), h("blockquote", null, "quote"), h("pre", null, "pre")),
  h("div", { className: "pr-detail-files" }, [true, false].map((open) => button("", { "aria-pressed": open }, "file", h("span", { className: "pr-detail-file-threads" }, "2")))),
  ["error", "warning"].map((tone) => h("span", { key: tone, className: "pr-detail-merge-status", "data-tone": tone }, tone)),
  button("pr-thread-resolve", {}, "Resolve"), h("input", { className: "pr-field", defaultValue: "v" }), button("tool", { "aria-pressed": true }, "t"));
`;

const detail = (tab) => ({
  query: `?fixture=preview&view=detail&activity=full&tab=${tab}`,
  ready: [{ until: `document.querySelector(".pr-detail")` }],
  mount: PULL_REQUEST,
});

/** Panel folder → its pages: the address, what to wait for and click there, and what to mount. */
export const PAGES = {
  "linked-items": [{ query: "", ready: [{ until: "window.__connPanel" }], mount: LINKED_ITEMS }],
  api: [{ query: "", ready: [{ until: "window.__connPanel" }], mount: API }],
  mcp: [
    {
      query: "?fixture=1",
      ready: [
        { until: `window.__connPanel && document.querySelector(".mcp-connect")` },
        { run: `document.querySelector(".mcp-connect").click()` },
        { until: `[...document.querySelectorAll("button")].some((b) => b.textContent.trim() === "Playground" && b.offsetWidth)` },
        { run: `[...document.querySelectorAll("button")].find((b) => b.textContent.trim() === "Playground" && b.offsetWidth).click()` },
        { until: `[...document.querySelectorAll(".text-line")].some((e) => e.offsetWidth)` },
      ],
      mount: MCP,
    },
  ],
  "pull-request": ["description", "checks", "timeline", "code"].map(detail),
};
