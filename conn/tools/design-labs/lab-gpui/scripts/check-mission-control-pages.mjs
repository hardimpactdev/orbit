// The part of `check-mission-control.mjs` for the pages in `src/mock/mission-control/`. It opens every page wide,
// narrow and at 360px, a detail of each, and its loading, error and empty states, and holds them to what they
// share: they draw without errors, nothing scrolls sideways, the bar has its measures, words start on one line,
// a state's word has one colour, the sidebar's dot says the worst state on its page, and a column or property is
// written one way. What each page shows is its own.

/** A page, what its states are chosen by, the addresses of more of it than the list and a first detail, and its
 *  states where they are not those of a list. */
const LIST_STATES = ["loading", "error", "empty"];
const PAGES = [
  [
    "dashboard",
    "dashboardState",
    ["section=hub", "section=critical", "section=warnings"],
    ["one warning", "all clear", "all safe", "gap", "new", "15 machines", "real amounts", "lookup failed", "one part failed", "loading", "error"],
  ],
  [
    "nodes",
    "dashboardState",
    ["item=node-1", "item=node-3&section=firewall", "item=node-2&section=tools", "item=new"],
    ["all safe", "gap", "new", "15 machines", "real amounts", "one part failed", "loading", "error"],
  ],
  ["routes", "routesState", ["item=ledger-dev", "item=orbit-reverb"]],
  ["firewall", "firewallState", ["item=rule-10", "item=rule-7"]],
  [
    "runners",
    "runnersState",
    ["section=workflows", "item=mac-1", "item=mac-3", "item=mac-4", "item=builder-1", "item=relay-tests", "item=orbit-checks", "item=nobody"],
    ["all idle", "GitHub refused", "no runners", "nothing yet", "no access", "loading", "error"],
  ],
  ["projects", "projectsState", ["item=orbit", "item=lumen", "item=orbit&section=dependencies", "item=orbit&section=documents"]],
  ["instances", "instancesState", ["item=orbit-production", "item=harbor-dev", "item=orbit-instance-filters", "item=orbit-instance-filters&state.mission-control.eachInstance=not%20measured", "item=orbit-production&section=dependencies", "item=orbit-production&section=deployment&sub=4131"]],
  ["processes", "processesState", ["item=node-1-caddy&section=overview", "item=harbor-production-queue", "item=ledger-dev-queue", "item=orbit-production-horizon&section=details"]],
  ["schedules", "schedulesState", ["item=node-1-dump-databases", "item=node-1-dump-databases&section=log"]],
  ["databases", "databasesState", ["item=ledger", "item=kite", "item=postgres-main&section=server", "item=postgres-dev&section=server"], [...LIST_STATES, "no servers"]],
  ["operations", "operationsState", ["item=8838", "item=8838&section=log", "item=8835&state.mission-control.operationsState=takes%20longer"], [...LIST_STATES, "takes longer"]],
  ["activity", "activityState", ["item=48231", "item=48222"], [...LIST_STATES, "many errors", "older failed"]],
  ["ai-router", "aiRouterState", ["item=claude", "item=kimi"]],
  [
    "pull-requests",
    "pullRequestsState",
    ["section=stuck", "section=closed", "state.mission-control.pullRequestsOverview=by%20station"],
    ["nothing open", "many open", "nothing yet", "one project", "GitHub refused", "no access", "loading", "error"],
  ],
];

/** The words that have one colour wherever a page says them. Others are a page's own judgement. */
const WORD_TONES = {
  bad: /^(failed|failure|error|offline|interrupted|stopped)$|wanted running$/,
  warning: /^(drift|drifted|missing|no report|unverified|unverifiable)$|wanted stopped$/,
  busy: /^(busy|creating|in progress|pending|removing|starting|updating)$/,
  none: /^(active|succeeded|success|online|healthy|queued|disabled|cancelled|idle|installed|ok|never)$/,
};

/** Runs in the page. Says what is wrong with it, and what it shows that the other pages must agree with. */
const look = () => {
  const root = document.querySelector(".mc-page");
  const P = root.getBoundingClientRect();
  const problems = [];
  const fail = (rule, what, element) =>
    problems.push({ rule, what, where: (element?.getAttribute?.("aria-label") || element?.className?.toString() || element?.tagName || "").slice(0, 60) });
  const visible = (element) => element.checkVisibility({ visibilityProperty: true }) && element.getBoundingClientRect().width > 1;
  if (!root.querySelector(".mcx")) fail("page", "nothing of the page is drawn", root);

  for (const element of [root, ...root.querySelectorAll("*")]) {
    if (element.closest("pre, [role=tablist], .panel-bar-tabs, [popover], dialog")) continue;
    const overflow = getComputedStyle(element).overflowX;
    if ((overflow === "auto" || overflow === "scroll") && element.scrollWidth > element.clientWidth + 1)
      fail("sideways", `scrolls ${element.scrollWidth - element.clientWidth}px sideways`, element);
  }
  for (const element of root.querySelectorAll("table, .mcx-group, .panel-bar, .mc-properties"))
    if (visible(element) && element.getBoundingClientRect().right > P.right + 1)
      fail("sideways", `ends ${Math.round(element.getBoundingClientRect().right - P.right)}px past the page`, element);

  // The bars on top: the shell's in a narrow panel, the page's own or a detail's breadcrumbs.
  for (const bar of document.querySelectorAll(".mc-bar, .mc-page .mc-crumbs, .mc-page .mcx > .panel-bar")) {
    if (!visible(bar)) continue;
    const box = bar.getBoundingClientRect();
    // A bar has a line under it, but for one that is one surface with its table's headings.
    const want = bar.matches(".mcx > .panel-bar:not([data-line])") ? 36 : 37;
    if (Math.abs(box.height - want) > 0.5) fail("bar", `${box.height}px high, not ${want}`, bar);
    const held = [...bar.querySelectorAll(".panel-bar-group, .panel-bar-field, .mc-bar-sections")]
      .filter((element) => visible(element) && !element.parentElement.closest(".panel-bar-group, .panel-bar-field"))
      .map((element) => element.getBoundingClientRect())
      .sort((a, b) => a.left - b.left);
    for (const [index, part] of held.entries()) {
      if (Math.abs(part.height - 28) > 0.5) fail("bar", `a container ${part.height}px high, not 28`, bar);
      if (Math.abs(part.top - box.top - 4) > 0.6) fail("bar", `a container ${part.top - box.top}px from the top, not 4`, bar);
      if (part.left - box.left < 3.5 || box.right - part.right < 3.5) fail("bar", "a container nearer than 4px to a side", bar);
      if (index && part.left - held[index - 1].right < 3.5) fail("bar", "containers nearer than 4px to each other", bar);
    }
  }

  // A button that is words alone has the same room at both sides of them: chosen, it is filled.
  for (const button of root.querySelectorAll(".panel-bar-button[data-text]:not(:has(svg, img))")) {
    const { paddingLeft, paddingRight } = getComputedStyle(button);
    if (visible(button) && paddingLeft !== paddingRight) fail("bar", `${paddingLeft} before its words and ${paddingRight} after them`, button);
  }

  // Words and icons start on one line: 12px from the page's edge, or where a table's words do.
  const drawn = (element) => {
    const found = [];
    const walker = document.createTreeWalker(element, NodeFilter.SHOW_TEXT);
    let node;
    while ((node = walker.nextNode())) {
      const parent = node.parentElement;
      if (!node.data.trim() || !visible(parent) || parent.closest("pre, .mcx-sr, [popover], dialog, .panel-bar")) continue;
      const range = document.createRange();
      range.selectNodeContents(node);
      const box = range.getBoundingClientRect();
      if (box.width > 1) found.push([box.left, node.data.trim()]);
    }
    for (const mark of element.querySelectorAll("svg path, i:empty, .mcx-meter > i, .mcx-switch")) {
      const box = mark.getBoundingClientRect();
      // A turning icon's box grows and shrinks as it turns.
      if (box.width > 1 && !mark.closest("[popover], dialog, .panel-bar, .mcx-sr, [data-turns]")) found.push([box.left, "an icon"]);
    }
    // Its shape is drawn 2px into its box, which does not turn with it.
    for (const icon of element.querySelectorAll(".state-icon[data-turns]"))
      if (visible(icon)) found.push([icon.getBoundingClientRect().left + 2, "an icon"]);
    return found;
  };
  const starts = (selector, edge, want) => {
    for (const element of root.querySelectorAll(selector)) {
      if (!visible(element)) continue;
      const [first] = drawn(element).sort((a, b) => a[0] - b[0]);
      if (!first) continue;
      const from = first[0] - (edge === "page" ? P.left : element.getBoundingClientRect().left);
      const wanted = typeof want === "function" ? want(element) : want;
      if (Math.abs(from - wanted) > 1.6) fail("left line", `"${first[1].slice(0, 24)}" starts ${from.toFixed(1)}px in, not ${wanted}`, element);
    }
  };
  // A table's words, and what is said under it, stand under the search's drawn icon instead, and so do the
  // Dashboard's, as the Tasks page's statistics.
  const line = root.querySelector(".mcx-table") ? 16 : 12;
  // A list's groups have their words on that line too, and so have their titles; an item's page has its title's.
  starts(".mcx-card, .mcx-group-head", "own", (element) => (element.closest(".mc-detail") ? 12 : 16));
  starts(".mcx-recording-what, .mcx-dashboard-verdict", "page", (element) => (element.closest(".mc-detail") ? 12 : 16));
  starts(".mcx-table:not(.mcx-card .mcx-table)", "page", (element) => (element.closest(".mc-detail") ? 12 : 16));
  starts(".mc-properties:not(.mcx-card .mc-properties, dialog .mc-properties)", "page", 12);
  starts(".mc-detail-head h2, .mc-detail-notice, .mcx-cards > p, .mc-detail-content > p, .mc-rows:not(.mcx-card .mc-rows)", "page", 12);
  starts(".mcx-body > p", "page", line);

  // Every item's page has one order: title, facts, tabs, rows, then its cards. Nothing stands over the tabs but them.
  const detail = root.querySelector(".mcx > .mc-detail");
  if (detail) {
    const order = ["h2", ".mcx-facts", ".mc-detail-tabs", ".mcx-recording", ".mcx-recording-ahead", ".mcx-cards"].flatMap((selector) => detail.querySelector(selector) ?? []).filter(visible);
    const tops = order.map((part) => part.getBoundingClientRect().top);
    if (tops.some((top, at) => at && top < tops[at - 1])) fail("order", `${order.map((part) => part.className || part.tagName).join(", ")} stand at ${tops.map(Math.round).join(", ")}px`, detail);
    for (const fact of detail.querySelectorAll(".mcx-facts > span"))
      if (fact.getBoundingClientRect().height !== 20) fail("order", `a fact makes its line ${fact.getBoundingClientRect().height}px high, not 20`, fact);
    if (detail.querySelector(":scope > .mc-properties")) fail("order", "properties stand over the tabs, not in a card", detail);
    // While it scrolls the axis stops under what stays on top.
    const axis = detail.querySelector(".mcx-recording-axis");
    const top = () => Math.max(0, ...[".mc-crumbs", ".mc-detail-tabs"].flatMap((selector) => detail.querySelector(`:scope > ${selector}`) ?? []).filter(visible).map((part) => part.getBoundingClientRect().bottom));
    if (axis) {
      detail.scrollTop = axis.getBoundingClientRect().top - top() + 40;
      if (detail.scrollTop && axis.getBoundingClientRect().top < top() - 1) fail("order", `the axis sticks ${Math.round(top() - axis.getBoundingClientRect().top)}px over what stays on top`, axis);
      detail.scrollTop = 0;
    }
    // The days of a row stand beside its number, not under it
    for (const row of detail.querySelectorAll(".mcx-recording-track")) {
      const [what, when] = row.children;
      if (P.width > 620 && when.getBoundingClientRect().top > what.getBoundingClientRect().top + 1) fail("order", "a row's chart stands under its number", row);
    }
  }

  // Every table has one style, in a group or not, and touches both sides of its page or column.
  for (const cell of root.querySelectorAll(".mcx-table :is(th, tbody tr:first-child td)")) {
    const [style, box] = [getComputedStyle(cell), cell.getBoundingClientRect()];
    if (!visible(cell) || style.visibility === "collapse" || box.height < 2) continue;
    const head = cell.tagName === "TH";
    if (style.fontSize !== (head ? "11px" : "13px") && !cell.dataset.mono) fail("table", `${head ? "a heading" : "a cell"} of ${style.fontSize}`, cell.closest("table"));
    if (head && style.textTransform !== "uppercase") fail("table", "a heading not in capitals", cell.closest("table"));
    // 9px over and under the words: 29px for headings, or 28px right under a bar, and 31px for a row, or more with a second line.
    if (head ? box.height < 27.5 || box.height > 29.5 : box.height < 30.9) fail("table", `${head ? "headings" : "a row"} ${box.height}px high`, cell.closest("table"));
  }

  // The words of every row stand in its middle, on one line, whatever stands beside them: 19px under the row's top.
  for (const cell of root.querySelectorAll(".mcx-table tbody td")) {
    if (!visible(cell)) continue;
    const walker = document.createTreeWalker(cell, NodeFilter.SHOW_TEXT);
    let words = walker.nextNode();
    while (words && (!words.data.trim() || !visible(words.parentElement) || words.parentElement.closest(".mcx-sr"))) words = walker.nextNode();
    if (!words) continue;
    const [line, foot] = [document.createElement("span"), document.createElement("i")];
    foot.style.cssText = "display: inline-block; width: 0; height: 0";
    words.replaceWith(line);
    line.append(words, foot);
    const at = foot.getBoundingClientRect().bottom - cell.getBoundingClientRect().top;
    line.replaceWith(words);
    if (Math.abs(at - 19) > 0.3) fail("table", `"${words.data.trim().slice(0, 24)}" stands ${at.toFixed(1)}px under its row's top, not 19`, cell.closest("table"));
  }
  // What stands beside them has its middle on theirs, 15px under the row's top.
  for (const part of root.querySelectorAll(".mcx-table tbody td :is(.icon, .state-icon, .lab-inline-button, .mcx-switch, .mcx-meter > i)")) {
    if (!visible(part) || part.closest(".mcx-row-detail")) continue;
    const [box, cell] = [part.getBoundingClientRect(), part.closest("td")];
    const at = box.top + box.height / 2 - cell.getBoundingClientRect().top;
    if (Math.abs(at - 15) > 0.6) fail("table", `the middle of ${part.className} is ${at.toFixed(1)}px under its row's top, not 15`, cell.closest("table"));
  }
  // Deployments and jobs end with a whole row: the seventh, or the fifth of those with a second line.
  for (const list of root.querySelectorAll(".mcx-instances-scroll")) {
    const rows = [...list.querySelectorAll("tbody tr")];
    const end = list.getBoundingClientRect().bottom;
    const whole = rows.filter((row) => row.getBoundingClientRect().bottom < end + 0.5).length;
    const want = Math.min(list.querySelector(".mcx-row-detail") ? 5 : 7, rows.length);
    if (visible(list) && whole !== want) fail("table", `${whole} of ${rows.length} rows are in view, not ${want}`, list);
  }

  // What says a state, and with which colour.
  const said = [...root.querySelectorAll(".mcx-status")]
    .filter(visible)
    .map((element) => [element.textContent.trim().toLowerCase(), element.querySelector(".state-icon")?.dataset.stateTone ?? "none"]);
  const toned = [...root.querySelectorAll(".state-icon, .mcx-meter[data-tone], .mc-alarm, .mc-warn")]
    .filter(visible)
    .map((element) => element.dataset.stateTone ?? element.dataset.tone ?? (element.classList.contains("mc-alarm") ? "bad" : "warning"));
  const worst = toned.includes("bad") ? 2 : toned.includes("warning") ? 1 : 0;
  const dot = document.querySelector(".mc-nav [aria-current] .mc-nav-count i")?.dataset.tone;
  // What an operation was given and gave has its own names, written as code.
  const names = [...root.querySelectorAll(".mcx-table th, .mc-properties dt:not(.mcx-operations-data dt)")].filter(visible).map((element) => element.textContent.trim()).filter(Boolean);
  return { problems, said, worst, dot: dot === "error" ? 2 : dot === "warning" ? 1 : 0, shellDot: !!document.querySelector(".mc-nav")?.checkVisibility(), names };
};

/**
 * Runs in the page. The Dashboard is one recording: a period changes no row's place, the same moment is one line
 * through every chart, each number becomes that moment's, and the keyboard reaches and reads all of it.
 */
const dashboard = async () => {
  const problems = [];
  const fail = (rule, what, where = "") => problems.push({ rule, what, where });
  const settle = () => new Promise((done) => setTimeout(() => requestAnimationFrame(() => setTimeout(done, 50)), 50));
  const all = (selector) => [...document.querySelectorAll(`.mc-page ${selector}`)];
  const places = {};
  const ORDER = "tasks operations cpu memory disk vulnerabilities updates visitors deployments tokens";
  for (const period of ["24h", "7d", "30d"]) {
    await go(`panel=mission-control&view=dashboard&state.mission-control.dashboardPeriod=${period}`);
    await settle();
    const tracks = all(".mcx-recording-track");
    places[period] = tracks.map((track) => Math.round(track.getBoundingClientRect().top)).join();
    const order = tracks.flatMap((track) => track.dataset.track ?? []).join(" ");
    if (order !== ORDER || tracks.length !== 11) fail("recording", `the rows are ${order}, and ${tracks.length} in all`, period);
    if (places[period] !== places["24h"]) fail("recording", "a row moves when the period changes", period);

    const slider = document.querySelector(".mcx-recording-axis [role=slider]");
    const numbers = () => all(".mcx-recording-what strong").map((number) => number.textContent);
    const press = async (key) => {
      slider.dispatchEvent(new KeyboardEvent("keydown", { key, bubbles: true, cancelable: true }));
      await settle();
    };
    const before = numbers();
    slider.focus();
    await press("End");
    await press("ArrowLeft");
    const lines = all(".mcx-recording-times > b").map((line) => line.getBoundingClientRect().left);
    if (lines.length !== 10) fail("moment", `a line in ${lines.length} charts, not 10`, period);
    if (Math.max(...lines) - Math.min(...lines) > 0.1) fail("moment", "not one line through all charts", period);
    const now = numbers();
    if (now.slice(0, 10).join() === before.slice(0, 10).join()) fail("moment", "the numbers stay the period's", period);
    const spoken = slider.getAttribute("aria-valuetext");
    for (const [index, name] of all(".mcx-recording-what .board-metric-label").slice(0, 10).entries())
      if (!spoken.includes(`${name.textContent} ${now[index]}`)) fail("moment", `"${name.textContent}" is not read out as ${now[index]}`, period);
    // A row speaks of one thing: the figure at the peak is the highest of what its number counts, and a line is only
    // drawn where something was measured.
    await press("Escape");
    const column = (name) => {
      const at = all(".mcx-recording-values thead th").findIndex((head) => head.textContent === name);
      return all(".mcx-recording-values tbody tr").map((row) => row.children[at].textContent);
    };
    const ran = column("Operations").map((words) => parseInt(words));
    const row = document.querySelector('[data-track="operations"]');
    const [number, peak, failed] = ["strong", ".mcx-recording-peak", ".mcx-recording-second b"].map((selector) => Number(row.querySelector(selector).textContent.replace(",", "")));
    if (number !== ran.reduce((sum, count) => sum + count, 0) || peak !== Math.max(...ran)) fail("one count", `${number} operations with ${peak} at the peak, but ${ran.join(" ")} ran`, period);
    if (failed !== column("Operations").reduce((sum, words) => sum + Number(/(\d+) failed/.exec(words)?.[1] ?? 0), 0)) fail("one count", `${failed} failed, but the moments say otherwise`, period);
    const rows = all(".mcx-recording-values tbody tr").length;
    if (rows !== { "24h": 24, "7d": 56, "30d": 30 }[period]) fail("recording", `${rows} moments in the table for screen readers`, period);
    for (const chart of all(".mcx-recording-chart"))
      if ((chart.getAttribute("aria-label") ?? "").length < 30) fail("recording", "a chart without a summary in words", chart.closest("section").getAttribute("aria-label"));
  }
  // Whatever the state, the verdict says something about safety, and the two rows agree with their own names: as many
  // as need a person are named or counted there in red, and what is behind adds up.
  for (const state of ["ready", "one warning", "all clear", "all safe", "gap", "new", "15 machines", "real amounts", "lookup failed", "one part failed"]) {
    await go(`panel=mission-control&view=dashboard&state.mission-control.dashboardState=${encodeURIComponent(state)}`);
    await settle();
    if (!/vulnerab|known by then/i.test(document.querySelector(".mcx-dashboard-verdict").textContent)) fail("safety", "the verdict says nothing about it", state);
    const second = (id) => parseInt(document.querySelector(`[data-track="${id}"] .mcx-recording-second b`)?.textContent.replace(",", "") ?? "0");
    const said = all('[data-track="vulnerabilities"] [data-standing="urgent"]').map((value) => parseInt(value.textContent) || 1);
    if (said.reduce((sum, count) => sum + count, 0) !== second("vulnerabilities")) fail("safety", `${second("vulnerabilities")} need a person, but ${said.length} are named`, state);
    const late = all('[data-track="updates"] .mcx-recording-entry').map((entry) => {
      const words = entry.querySelector(".mcx-recording-note")?.textContent ?? entry.querySelector(".mcx-recording-value").textContent;
      if (!/behind$/.test(words)) fail("safety", `"${words}" does not say that it is behind`, state);
      return parseInt(words) || 0;
    });
    // Both lines of the verdict start on one line, beside the icon or where the page's words do.
    const [title, under] = all(".mcx-dashboard-verdict > :is(h3, p)").map((line) => line.getBoundingClientRect().left);
    if (title !== under) fail("left line", `the verdict's second line starts ${under - title}px from its first`, state);
    if (late.reduce((sum, count) => sum + count, 0) !== second("updates")) fail("safety", `${second("updates")} behind, but ${late.join(" + ")}`, state);
    // A line is only drawn where it was looked up.
    const known = [...document.querySelectorAll(".mcx-recording-values tbody tr")].map((row) => row.children[6].textContent !== "–");
    const stretches = known.filter((is, at) => is && !known[at - 1]).length;
    const drawn = all('[data-track="vulnerabilities"] .mcx-recording-level[data-kind="all"]').length;
    if (state !== "new" && drawn !== stretches) fail("gap", `vulnerabilities in ${drawn} parts, known in ${stretches}`, state);
    if (state === "lookup failed" && known.at(-1)) fail("gap", "vulnerabilities go on after the last lookup", state);
  }

  // The picture as a whole says that all is well, and the next page has its dots again.
  const dots = () => document.querySelectorAll(".mc-nav .mc-nav-count i").length;
  for (const [state, view, want] of [["all clear", "dashboard", false], ["all safe", "dashboard", false], ["new", "dashboard", false], ["ready", "dashboard", true], ["all clear", "nodes", true]]) {
    await go(`panel=mission-control&view=${view}&state.mission-control.dashboardState=${encodeURIComponent(state)}`);
    await settle();
    if (!!dots() !== want) fail("sidebar", `${dots()} dots while the Dashboard is "${state}"`, view);
  }
  return problems;
};

/** What a list opens with, how it is searched, what it can be shown with at most, and its first name's row. */
const OPENS = {
  nodes: { rows: ["cpu", "memory", "disk"], search: "node-3", state: "15 machines" },
  projects: { rows: ["deployments"], search: "harbor", state: "ready" },
  instances: { rows: ["visitors", "deployments"], search: "harbor-dev", state: "ready" },
  // Its names are the kinds that failed, for how long all took has a row of its own here
  operations: { rows: ["operations"], names: false, own: ["operations", "duration"], search: "8838", state: "ready" },
  "ai-router": { rows: ["tokens"], search: "codex", state: "ready", least: 5 },
  routes: { own: ["requests", "failures"], search: "harbor", state: "ready" },
  firewall: { own: ["blocked", "rules"], search: "node-3", state: "ready" },
  processes: { own: ["restarts", "cpu", "memory"], search: "horizon", state: "ready" },
  schedules: { own: ["runs", "longest"], search: "backup", state: "ready" },
  databases: { own: ["connections", "slow"], search: "ledger", state: "ready" },
  activity: { own: ["failed", "commands", "duration"], search: "instance:wake", state: "ready" },
};
/**
 * Runs in the page. The rows that a list opens with are the Dashboard's: the same numbers in every state and period.
 * They stand still while the list is searched, and a name in them and its line in the list point at each other. What
 * is inside a thing comes to its number, and says the same on its own page. Rows that only one page has (`own`) agree
 * with themselves: see `own` below.
 */
const opened = async (OPENS) => {
  const problems = [];
  const fail = (rule, what, where = "") => problems.push({ rule, what, where });
  const settle = () => new Promise((done) => setTimeout(() => requestAnimationFrame(() => setTimeout(done, 50)), 50));
  const all = (selector) => [...document.querySelectorAll(`.mc-page ${selector}`)];
  const show = async (address, state = "ready", period = "7d") => {
    await go(`panel=mission-control&${address}&state.mission-control.dashboardState=${encodeURIComponent(state)}&state.mission-control.dashboardPeriod=${period}`);
    // A page is loaded on demand.
    for (let i = 0; i < 100 && !all(".mcx-recording-chart").length; i++) await settle();
    await settle();
  };
  const row = (id, names) => all(`[data-track="${id}"] :is(strong, .mcx-recording-words, .mcx-recording-${names ? "entry" : "second"})`).map((part) => part.textContent).join(" ");
  const number = (id) => parseInt(document.querySelector(`.mc-page [data-track="${id}"] strong`).textContent.replace(",", ""));
  for (const [state, period] of [["ready", "24h"], ["ready", "7d"], ["ready", "30d"], ["all safe", "7d"], ["gap", "7d"], ["new", "24h"], ["15 machines", "7d"]]) {
    await show("view=dashboard", state, period);
    const said = Object.fromEntries(Object.values(OPENS).flatMap(({ rows = [], names = true }) => rows.map((id) => [id, row(id, names)])));
    const vulnerable = state === "new" ? undefined : number("vulnerabilities");
    for (const [view, { rows, names = true }] of Object.entries(OPENS)) {
      if (!rows) continue;
      await show(`view=${view}`, state, period);
      for (const id of rows) if (row(id, names) !== said[id]) fail("agree", `${id}: the Dashboard says "${said[id]}", this page "${row(id, names)}"`, `${view}, ${state}, ${period}`);
      if (view !== "projects" || vulnerable === undefined) continue;
      const elsewhere = parseInt(all('[data-track="vulnerabilities"] .mcx-recording-entry').at(-1)?.textContent.match(/^On machines([\d,]+)$/)?.[1] ?? "0");
      if (number("vulnerabilities") + elsewhere !== vulnerable) fail("agree", `${number("vulnerabilities")} vulnerabilities in projects and ${elsewhere} on machines, but ${vulnerable} on the Dashboard`, state);
    }
  }

  const over = (element, type = "pointerover") => {
    element.dispatchEvent(new PointerEvent(type, { bubbles: true, relatedTarget: document.body }));
    if (type === "pointerover") element.dispatchEvent(new PointerEvent("pointermove", { bubbles: true }));
    return settle();
  };
  for (const [view, { search, state, least = 6 }] of Object.entries(OPENS)) {
    await show(`view=${view}`, state);
    const body = document.querySelector(".mc-page .mcx-body").getBoundingClientRect().bottom;
    const lines = () => all(".mcx-table tbody tr");
    const shown = lines().filter((line) => line.getBoundingClientRect().bottom <= body).length;
    if (shown < least) fail("list", `${shown} lines in view under the rows, not ${least}`, view);
    // Each points at the other
    const name = all('.mcx-recording-entry').find((entry) => entry.matches("a, button"));
    await over(name);
    const marked = all(".mcx-table tr[data-marked]");
    if (!marked.length) fail("list", `"${name.textContent}" in the rows marks no line of the list`, view);
    await over(name, "pointerout");
    if (marked[0]) {
      await over(marked[0]);
      if (!all(".mcx-recording-entry[data-pointed]").length) fail("list", "a line of the list does not mark its name in the rows", view);
      await over(marked[0], "pointerout");
    }
    const places = () => all(":is(.mcx-recording-track, .mcx-list-bar)").map((part) => Math.round(part.getBoundingClientRect().top)).join();
    const [before, many] = [places(), lines().length];
    const field = document.querySelector(".mc-page .mcx-list-bar input");
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value").set.call(field, search);
    field.dispatchEvent(new Event("input", { bubbles: true }));
    await settle();
    if (lines().length >= many) fail("list", "the search does not narrow the list", view);
    if (places() !== before) fail("list", "the rows move while the list is searched", view);
  }

  // What is inside a thing comes to its number, and an instance says of itself what its node says of it.
  const parts = {};
  for (const address of ["view=nodes&item=node-1", "view=nodes&item=node-3", "view=nodes&item=node-2&state.mission-control.eachInstance=not%20measured", "view=instances&item=orbit-instance-filters", "view=databases&item=postgres-main&section=server"]) {
    await show(address, "ready", "24h");
    for (const track of all('.mcx-recording-track[data-form="lines"]')) {
      const values = [...track.querySelectorAll(".mcx-recording-value")].map((value) => parseInt(value.textContent) || 0);
      const whole = parseInt(track.querySelector("strong").textContent);
      if (values.reduce((sum, part) => sum + part, 0) !== whole) fail("one count", `${values.join(" + ")} is not ${whole}`, `${address}, ${track.getAttribute("aria-label")}`);
    }
    const heads = all(".mcx-recording-values thead th").map((head) => head.textContent);
    const column = (name) => all(".mcx-recording-values tbody tr").map((line) => parseInt(line.children[heads.indexOf(name)].textContent));
    parts[address] = address.includes("node-3") ? column("orbit/instance-filters, cpu") : address.includes("orbit-instance") ? column("CPU") : [];
  }
  const [there, here] = [parts["view=nodes&item=node-3"], parts["view=instances&item=orbit-instance-filters"]];
  if (!there.length || there.some((value, at) => Math.abs(value - here[at]) > 1)) fail("agree", `node-3 says ${there.join(" ")} of the instance, itself ${here.join(" ")}`);
  return problems;
};

/**
 * Runs in the page. A row that only one page has says one thing: its number is what its moments come to, or the highest
 * of them, its names are parts of it, and what went wrong is counted once. In every period and state of the fleet.
 */
const own = async (OPENS) => {
  const problems = [];
  const fail = (rule, what, where = "") => problems.push({ rule, what, where });
  const settle = () => new Promise((done) => setTimeout(() => requestAnimationFrame(() => setTimeout(done, 30)), 30));
  const all = (selector) => [...document.querySelectorAll(`.mc-page ${selector}`)];
  const text = (part) => part?.textContent.trim() ?? "";
  /** Nothing where it is written short, as "64.9K": that does not add up to the last digit. */
  const exact = (words) => (/^[\d,]+$/.test(words) ? Number(words.replaceAll(",", "")) : undefined);
  const sum = (values) => values.reduce((total, value) => total + value, 0);
  for (const [view, { own, fresh = own }] of Object.entries(OPENS)) {
    if (!own) continue;
    for (const [state, period] of [["ready", "24h"], ["ready", "7d"], ["ready", "30d"], ["all clear", "7d"], ["new", "24h"], ["real amounts", "7d"]]) {
      await go(`panel=mission-control&view=${view}&state.mission-control.dashboardState=${encodeURIComponent(state)}&state.mission-control.dashboardPeriod=${period}`);
      for (let i = 0; i < 100 && !all(".mcx-recording-chart").length; i++) await settle();
      await settle();
      const where = `${view}, ${state}, ${period}`;
      const tracks = all(".mcx-recording-track");
      const ids = tracks.map((track) => track.dataset.track ?? "ahead").join();
      const want = (state === "new" ? fresh : own).join();
      if (ids !== want) fail("own rows", `the rows are ${ids}, not ${want}`, where);
      const heads = all(".mcx-recording-values thead th").map(text);
      for (const track of tracks) {
        const label = track.getAttribute("aria-label");
        const column = heads.indexOf(label);
        const moments = all(".mcx-recording-values tbody tr").map((line) => text(line.children[column]));
        const number = exact(text(track.querySelector("strong")));
        const entries = [...track.querySelectorAll(".mcx-recording-entry")];
        if ((track.querySelector(".mcx-recording-chart")?.getAttribute("aria-label") ?? "").length < 30) fail("own rows", "a chart without a summary in words", `${where}, ${label}`);
        const wrong = (words) => Number(/([\d,]+) (?:failed|crashed|after a crash)/.exec(words)?.[1]?.replaceAll(",", "") ?? 0);
        if (track.dataset.form === "columns" && number !== undefined) {
          const values = moments.map((words) => exact(words.split(",")[0]) ?? parseInt(words.replaceAll(",", "")));
          const counted = sum(moments.map((words) => Number(/^[\d,]+/.exec(words.replace(/(\d),(\d{3})/g, "$1$2"))?.[0].replaceAll(",", "") ?? 0)));
          if (counted !== number) fail("one count", `${number}, but its ${values.length} moments come to ${counted}`, `${where}, ${label}`);
          const second = wrong(text(track.querySelector(".mcx-recording-second")));
          const failed = sum(moments.map(wrong));
          if (second !== failed) fail("one count", `${second} went wrong, but the moments say ${failed}`, `${where}, ${label}`);
          // Where a name says how many went wrong, that stands in place of its count
          const parts = entries.map((entry) => text(entry.querySelector(".mcx-recording-value")));
          if (parts.every((part) => exact(part) !== undefined) && parts.length && sum(parts.map(exact)) !== number) fail("one count", `${parts.join(" + ")} is not ${number}`, `${where}, ${label}`);
          // One list has one measure: how many went wrong, or how many there were
          const measures = new Set(parts.map((part) => /failed|crashed/.test(part)));
          if (measures.size > 1) fail("one measure", parts.join(", "), `${where}, ${label}`);
          if (sum(parts.map(wrong)) !== second && second) fail("one count", `${second} went wrong, but the names say ${sum(parts.map(wrong))}`, `${where}, ${label}`);
        }
        if (track.dataset.form === "lines" && entries[0] && state !== "new") {
          const [whose, first, value] = [track.querySelector(".mcx-recording-whose"), entries[0].querySelector(".mcx-recording-name"), entries[0].querySelector(".mcx-recording-value")].map(text);
          if (!whose.startsWith(text(entries[0].querySelector(".mcx-recording-name"))) || text(track.querySelector("strong")) !== value) fail("one count", `${text(track.querySelector("strong"))} of ${whose}, but the first name is ${first} with ${value}`, `${where}, ${label}`);
        }
        // What the row counts is what the list under it says
        if (track.dataset.track === "rules" && period === "7d") {
          const listed = all(".mcx-table tbody tr td:last-child").map((cell) => text(cell).toLowerCase());
          const off = listed.filter((state) => /^(failed|drift|missing)$/.test(state)).length;
          if (off !== number) fail("agree", `${number} rules not in place, but the list has ${off}`, where);
        }
        if (track.dataset.track === "restarts") {
          const listed = all(".mcx-table tbody tr").filter((line) => /failed|wanted running/i.test(text(line))).length;
          const down = parseInt(text(track.querySelector(".mcx-recording-words"))) || 0;
          if (down !== listed) fail("agree", `${down} are down, but the list has ${listed}`, where);
        }
        // The list opens in the order in which its lines run next
        if (track.dataset.track === "runs" && state === "ready" && period === "7d") {
          const next = all(".mcx-table tbody tr td:last-child").map(text);
          const rank = next.map((words) => ["Not scheduled", "In", "Today", "Tonight"].findIndex((start) => words.startsWith(start))).map((at) => (at < 0 ? 4 : at));
          if (!next.length || rank.some((at, index) => index && at < rank[index - 1])) fail("agree", `the list runs next: ${next.join(", ")}`, where);
        }
        // Whatever is named leads to its own page
        for (const entry of entries) if (!entry.matches("a, button") && !/others|not measured/.test(text(entry))) fail("own rows", `"${text(entry)}" leads nowhere`, `${where}, ${label}`);
      }
    }
  }
  // A process says of itself what the list's rows say of it.
  const rows = async (address) => {
    await go(`panel=mission-control&view=processes${address}&state.mission-control.dashboardPeriod=7d`);
    for (let i = 0; i < 100 && !all(".mcx-recording-chart").length; i++) await settle();
    await settle();
    return Object.fromEntries(all('.mcx-recording-track[data-form="lines"]').map((track) => [track.dataset.track, [track.querySelector("strong"), track.querySelector(".mcx-recording-words")].map(text)]));
  };
  const list = await rows("");
  for (const id of ["cpu", "memory"]) {
    const [, item] = /item=([^&]+)/.exec(document.querySelector(`.mc-page [data-track="${id}"] a.mcx-recording-what`).href);
    const page = await rows(`&item=${item}&section=overview`);
    if (page[id][0] !== list[id][0] || !list[id][1].toLowerCase().endsWith(page[id][1].toLowerCase())) fail("agree", `${id}: the list says ${list[id].join(", ")}, ${item} ${page[id].join(", ")}`);
    await rows("");
  }
  return problems;
};

/**
 * Runs in the page. A process opens on its log, which fills the page and stands at its newest line; the period is only
 * where it means something, and a process keeps the tab that was chosen for it.
 */
const processes = async () => {
  const problems = [];
  const fail = (rule, what, where = "") => problems.push({ rule, what, where });
  const settle = () => new Promise((done) => setTimeout(() => requestAnimationFrame(() => setTimeout(done, 50)), 50));
  const one = (selector) => document.querySelector(`.mc-page ${selector}`);
  const show = async (address) => {
    await go(`panel=mission-control&${address}`);
    for (let i = 0; i < 100 && !one("h2, .mcx-table"); i++) await settle();
    await settle();
  };
  const open = () => one("[role=tab][aria-selected=true]")?.textContent;
  const period = () => !!one('[aria-label^="Period"]');
  await show("view=processes&item=orbit-production-horizon");
  const tabs = [...document.querySelectorAll(".mc-page [role=tab]")].map((tab) => tab.textContent).join();
  if (tabs !== "Log,Overview" || open() !== "Log") fail("tabs", `${tabs}, with ${open()} open`);
  if (period()) fail("tabs", "a period over the log");
  const [log, page] = [one(".mcx-log pre"), document.querySelector(".mc-page").getBoundingClientRect()];
  if (log.scrollHeight - log.scrollTop - log.clientHeight > 1) fail("log", "it does not stand at its newest line");
  const under = page.bottom - log.getBoundingClientRect().bottom;
  if (under > 40) fail("log", `${Math.round(under)}px of the page are left under it`);
  one("[role=tab] + [role=tab]").click();
  await settle();
  if (open() !== "Overview" || !period() || !one(".mcx-recording")) fail("tabs", "the overview has no rows with their period");
  await show("view=nodes");
  await show("view=processes&item=orbit-production-horizon");
  if (open() !== "Overview") fail("tabs", "a process forgets the tab that was chosen for it");
  await show("view=processes&item=lumen-production-horizon");
  if (open() !== "Log") fail("tabs", "another process has the tab of the first");
  await show("view=processes&item=lumen-production-horizon&section=overview");
  if (open() !== "Overview") fail("tabs", "an address does not open its tab");
  for (const [item, want] of [["harbor-production-queue", "Inactive, wanted running"], ["ledger-dev-queue", "Failed·at start, process.exited"], ["relay-dev-queue", "Not observed·node-4 is offline"], ["kite-production-queue", "Not observed·kite/production is asleep"]]) {
    await show(`view=processes&item=${item}`);
    const said = [...document.querySelectorAll(".mc-page .mcx-facts > span")].map((fact) => fact.textContent.trim()).join("·");
    if (said !== want) fail("facts", `"${said}", not "${want}"`, item);
  }
  return problems;
};

/**
 * Runs in the page. What was groups is one table: per node with a column that says and sorts it, in time with a day in
 * every row that is older than an hour. Narrow, both are in the row's second line.
 */
const lists = async () => {
  const problems = [];
  const fail = (rule, what, where = "") => problems.push({ rule, what, where });
  const settle = () => new Promise((done) => setTimeout(() => requestAnimationFrame(() => setTimeout(done, 50)), 50));
  const all = (selector) => [...document.querySelectorAll(`.mc-page ${selector}`)];
  const show = async (view, state = "ready") => {
    await go(`panel=mission-control&view=${view}&state.mission-control.dashboardState=${encodeURIComponent(state)}`);
    for (let i = 0; i < 100 && !all(".mcx-table tbody tr").length; i++) await settle();
    await settle();
    if (all(".mcx-table").length !== 1 || all(".mcx-group").length) fail("one table", `${all(".mcx-table").length} tables in ${all(".mcx-group").length} groups`, view);
  };
  const heads = () => all(".mcx-table th").map((head) => head.textContent.trim());
  const column = (name) => all(`.mcx-table tbody td:nth-child(${heads().indexOf(name) + 1})`).map((cell) => cell.textContent.trim());
  const narrow = innerWidth < 600;
  for (const view of ["processes", "schedules", "databases"])
    for (const state of ["ready", "real amounts"]) {
      await show(view, state);
      if (narrow) {
        if (heads().includes("Node")) fail("one table", "a Node column in a narrow page", view);
        const without = all(".mcx-table tbody tr").filter((line) => !/node-\d+/.test(line.querySelector(".mcx-row-detail")?.textContent ?? ""));
        if (without.length) fail("one table", `${without.length} lines do not say their node`, view);
        continue;
      }
      if (!heads().includes("Node")) {
        fail("one table", "no Node column", view);
        continue;
      }
      if (state === "real amounts" && column("Node").length < 50) fail("one table", `only ${column("Node").length} lines in a large fleet`, view);
      for (const turn of [1, -1]) {
        all(".mcx-table th button").find((button) => button.textContent.trim() === "Node").click();
        await settle();
        const numbers = column("Node").map((name) => Number(name.slice(5)));
        if (numbers.some((number, at) => at && (number - numbers[at - 1]) * turn < 0)) fail("one table", `sorted by node: ${numbers.join(" ")}`, view);
      }
    }
  const MOMENT = /(?:^|· )?(Just now|\d+[sm] ago|(?:Today|Yesterday|Mon|Tue|Wed|Thu|Fri|Sat|Sun|\d{1,2} [A-Z][a-z]{2}) \d{2}:\d{2})/;
  for (const [view, head] of [["operations", "Started"], ["activity", "Time"]]) {
    await show(view);
    const said = narrow ? all(".mcx-table tbody .mcx-row-detail").map((line) => line.textContent.trim()) : column(head);
    const lost = said.filter((words) => !MOMENT.test(words));
    if (!said.length || lost.length) fail("when", `"${lost[0]}" does not say when`, view);
    if (view === "operations" && !said.some((words) => /^(Yesterday|Sun) /.test(words))) fail("when", "the days before today are not named", view);
  }
  return problems;
};

/**
 * Runs in the page. A limit says how much of it is used, wherever it stands: the row over the list and the list have the
 * same providers in the same order with the same number, and nothing says what is left.
 */
const limits = async () => {
  const problems = [];
  const fail = (rule, what, where = "") => problems.push({ rule, what, where });
  const settle = () => new Promise((done) => setTimeout(() => requestAnimationFrame(() => setTimeout(done, 50)), 50));
  const all = (selector) => [...document.querySelectorAll(`.mc-page ${selector}`)];
  for (const address of ["", "&item=codex", "&item=claude"])
    for (const state of ["ready", "all clear"]) {
      await go(`panel=mission-control&view=ai-router${address}&state.mission-control.dashboardState=${encodeURIComponent(state)}`);
      for (let i = 0; i < 100 && !all(".mcx-table tbody tr").length; i++) await settle();
      await settle();
      const where = `${address || "the list"}, ${state}`;
      const heads = all(".mcx-table th").map((head) => head.textContent.trim());
      const said = all(".mcx-table tbody tr").map((line) => `${line.children[0].textContent.trim()} ${line.children[heads.indexOf("Long limit used")].textContent.trim()}`);
      const over = all(".mcx-recording-ahead .mcx-recording-entry").map((entry) => `${entry.querySelector(".mcx-recording-name").textContent} ${entry.querySelector(".mcx-recording-value").textContent.replace(" ", "")}`);
      const missing = over.filter((words) => !said.includes(words));
      if (!over.length || missing.length) fail("agree", `"${missing[0]}" over the list, which has ${said.join(", ")}`, where);
      if (!address && over.join() !== said.slice(0, over.length).join()) fail("agree", `the list has another order: ${said.join(", ")}`, where);
      if (/remaining|\bleft\b/i.test(document.querySelector(".mc-page").textContent)) fail("used", "says what is left", where);
    }
  return problems;
};

/**
 * Runs in the page. On Activity a name, a number, a moment and what stands out narrow the list: to as many records as the
 * number says, of exactly that, and the list says so. A second press shows all again.
 */
const presses = async () => {
  const problems = [];
  const fail = (rule, what, where = "") => problems.push({ rule, what, where });
  const settle = () => new Promise((done) => setTimeout(() => requestAnimationFrame(() => setTimeout(done, 40)), 40));
  const all = (selector) => [...document.querySelectorAll(`.mc-page ${selector}`)];
  const one = (selector) => all(selector)[0];
  const text = (part) => part?.textContent.replace(/\s+/g, " ").trim() ?? "";
  const number = (words) => Number(words.replaceAll(",", ""));
  const show = async (state = "") => {
    await go(`panel=mission-control&view=activity${state}`);
    for (let i = 0; i < 100 && !all(".mcx-table tbody tr").length; i++) await settle();
    await settle();
  };
  /** How many the list says it shows, of how many, and where it says so there is something to read. */
  const said = () => {
    const words = all(".mcx-narrowed-count, .mcx-narrowed-to > span").find((part) => part.checkVisibility());
    const [, shown, of] = /^([\d,]+) of ([\d,]+)/.exec(text(words)) ?? [];
    return shown ? { shown: number(shown), of: number(of) } : undefined;
  };
  const row = (id) => `.mcx-recording-track[data-track="${id}"]`;
  const heads = () => all(".mcx-table th").map(text);
  const lines = () => all(".mcx-table tbody tr").map((line) => text(line));
  const press = async (part) => {
    part.click();
    await settle();
  };
  await show();
  const whole = number(text(one(`${row("commands")} strong`)));
  const letGo = async (part, where) => {
    await press(part());
    if (said()) fail("press", `a second one still shows ${said().shown}`, where);
  };
  for (const by of ["By command", "By caller"]) {
    await press(all(".mcx-page-bar button").find((button) => text(button) === by));
    for (const id of ["failed", "commands", "duration"])
      for (const index of [0, 1]) {
        const entry = () => all(`${row(id)} button.mcx-recording-entry`)[index];
        const [name, value] = [".mcx-recording-name", ".mcx-recording-value"].map((part) => text(entry().querySelector(part)));
        const where = `${by}, ${id}, ${name}`;
        await press(entry());
        if (entry().getAttribute("aria-pressed") !== "true") fail("press", "the name does not say that it is chosen", where);
        const now = said();
        if (!now) fail("press", "the list does not say that it is narrowed", where);
        else if (id !== "duration" && now.shown !== number(value)) fail("press", `${value} up there, ${now.shown} in the list`, where);
        else if (now.of !== whole) fail("press", `of ${now.of}, but there are ${whole} commands`, where);
        const word = name === "Orbit itself" ? "Orbit" : name;
        const others = lines().filter((line) => !line.includes(word) || (id === "failed" && !line.includes("Failed")));
        if (others.length || !lines().length) fail("press", `${others.length} of ${lines().length} lines are of something else: ${others[0]}`, where);
        await letGo(entry, where);
      }
  }
  await press(all(".mcx-page-bar button").find((button) => text(button) === "By command"));
  // A number: all that failed, and the slowest five of a hundred, the slowest first
  const failed = () => one(`${row("failed")} button.mcx-recording-what`);
  await press(failed());
  if (said()?.shown !== number(text(failed().querySelector("strong")))) fail("press", `${text(failed().querySelector("strong"))} failed, ${said()?.shown} in the list`, "the number of failed ones");
  await letGo(failed, "the number of failed ones");
  const slow = () => one(`${row("duration")} button.mcx-recording-what`);
  await press(slow());
  const share = said() && said().shown / said().of;
  if (!(share > 0.04 && share < 0.065)) fail("press", `the slowest 5% are ${(share * 100).toFixed(1)}%`, "the number of the duration");
  const ms = (words) => words.split(" ").reduce((sum, part) => sum + parseFloat(part) * (part.endsWith("ms") ? 1 : part.endsWith("m") ? 60_000 : 1000), 0);
  if (heads().includes("Duration")) {
    const times = all(`.mcx-table tbody td:nth-child(${heads().indexOf("Duration") + 1})`).map((cell) => ms(text(cell)));
    if (times.some((time, at) => at && time > times[at - 1])) fail("press", `not the slowest first: ${times.slice(0, 8).join(" ")}`, "the number of the duration");
  }
  await letGo(slow, "the number of the duration");
  // A moment, by key and by pointer
  const slider = one(".mcx-recording-axis [role=slider]");
  const key = async (name) => {
    slider.dispatchEvent(new KeyboardEvent("keydown", { key: name, bubbles: true, cancelable: true }));
    await settle();
  };
  slider.focus();
  for (const name of ["End", "ArrowLeft", "ArrowLeft", "Enter"]) await key(name);
  slider.blur();
  await settle();
  const then = number(text(one(`${row("commands")} strong`)));
  if (said()?.shown !== then || then >= whole) fail("press", `${then} commands at the moment, ${said()?.shown} in the list`, "a moment, by key");
  if (!one(".mcx-recording-axis output[data-chosen]")) fail("press", "the moment does not stay", "a moment, by key");
  slider.focus();
  await key("Escape");
  slider.blur();
  await settle();
  if (said()) fail("press", "Escape does not let go", "a moment, by key");
  const chart = one('[data-time="failed"]');
  const box = chart.getBoundingClientRect();
  const click = () => chart.dispatchEvent(new MouseEvent("click", { bubbles: true, clientX: box.left + box.width * 0.55, clientY: box.top + 20 }));
  click();
  await settle();
  const at = number(text(one(`${row("commands")} strong`)));
  if (said()?.shown !== at) fail("press", `${at} commands at the moment, ${said()?.shown} in the list`, "a moment, by pointer");
  // What was behind a moment is named first
  const names = all(`${row("failed")} .mcx-recording-value`).map((value) => number(text(value)));
  if (names.length > 2 && names[0] < names[1]) fail("press", `the names of the moment are not in order: ${names.join(" ")}`, "a moment, by pointer");
  click();
  await settle();
  if (said()) fail("press", "a second one still shows some", "a moment, by pointer");
  // What stands out, and that nothing does
  const finding = () => one(".mcx-findings button");
  if (!finding()) fail("stands out", "nothing, though much fails");
  else {
    await press(finding());
    if (!said() || lines().some((line) => !line.includes(text(finding())))) fail("press", "the list has something else", `what stands out: ${text(finding())}`);
    await letGo(finding, "what stands out");
  }
  // It is about commands, not about the jobs of Operations: they have no number in common
  const own = ["failed", "commands"].map((id) => text(one(`${row(id)} strong`)));
  for (const [state, want] of [["&state.mission-control.dashboardState=all%20clear", /^Nothing stands out/], ["&state.mission-control.dashboardState=new", /^There is nothing to compare/], ["&state.mission-control.activityState=many%20errors", /fails since/]]) {
    await show(state);
    if (!want.test(text(one(".mcx-findings")))) fail("stands out", `"${text(one(".mcx-findings"))}"`, state);
  }
  await go("panel=mission-control&view=operations");
  for (let i = 0; i < 100 && !one(row("operations")); i++) await settle();
  await settle();
  const jobs = [text(one(`${row("operations")} strong`)), text(one(`${row("operations")} .mcx-recording-second b`))];
  if (jobs.some((job) => own.includes(job))) fail("apart", `Operations says ${jobs.join(" and ")}, Activity ${own.join(" and ")}`);
  return problems;
};

/**
 * Runs in the page. How long something takes is read without an explanation: every column stands on the floor, a taller
 * one is a slower moment, the light line of what is usual lies in it, and the word "usually" has that line before it.
 * On Operations twice as high is twice as long. Only Activity, from milliseconds to seconds, has heights with a name.
 */
const standing = async (view) => {
  const problems = [];
  const settle = () => new Promise((done) => setTimeout(() => requestAnimationFrame(() => setTimeout(done, 40)), 40));
  const row = '.mc-page [data-track="duration"]';
  const time = (words) => words.split(" ").reduce((sum, part) => sum + parseFloat(part) * (part.endsWith("ms") ? 0.001 : part.endsWith("h") ? 3600 : part.endsWith("m") ? 60 : 1), 0);
  for (const state of ["dashboardPeriod=24h", "dashboardPeriod=7d", "dashboardPeriod=30d", view === "activity" ? "activityState=many%20errors" : "operationsState=takes%20longer"]) {
    const fail = (what) => problems.push({ rule: "stands", what, where: `${view}, ${state}` });
    await go(`panel=mission-control&view=${view}&state.mission-control.${state}`);
    for (let i = 0; i < 100 && !document.querySelector(`${row} svg .mcx-recording-range`); i++) await settle();
    await settle();
    const heads = [...document.querySelectorAll(".mc-page .mcx-recording-values thead th")].map((head) => head.textContent);
    const said = [...document.querySelectorAll(".mc-page .mcx-recording-values tbody tr")].map((line) => line.children[heads.indexOf("Duration")].textContent);
    const floor = document.querySelector(`${row} .mcx-recording-chart > svg`).getBoundingClientRect().bottom - 4;
    const columns = [...document.querySelectorAll(`${row} .mcx-recording-chart > svg > g`)].map((moment, at) => {
      const own = moment.querySelector(".mcx-recording-range");
      const slow = /over (.+)$/.exec(said[at] ?? "")?.[1];
      if (!own || !slow) return own || slow ? fail(`"${said[at]}", but ${own ? "a" : "no"} column`) : undefined;
      const [column, line] = [own.firstElementChild, own.lastElementChild].map((part) => part.getBoundingClientRect());
      if (Math.abs(column.bottom - floor) > 0.6) fail(`the column of "${said[at]}" ends ${(floor - column.bottom).toFixed(1)}px over the floor`);
      if (line.top < column.top - 0.6 || line.bottom > floor + 0.6) fail(`what is usual lies outside the column of "${said[at]}"`);
      const usual = /^(.+?), usually/.exec(said[at])[1];
      if (usual === slow && Math.abs(line.top - column.top) > 0.6) fail(`"${said[at]}" is one value, but two heights`);
      return { slow: time(slow), height: column.height, said: said[at] };
    }).filter(Boolean);
    if (columns.length < 5) fail(`only ${columns.length} columns`);
    const sorted = [...columns].sort((a, b) => a.slow - b.slow);
    const wrong = sorted.find((column) => sorted.some((other) => other.slow < column.slow && other.height > column.height + 1));
    if (wrong) fail(`"${wrong.said}" is lower than a faster moment`);
    const top = sorted.at(-1);
    // The words are rounded, to a minute from ten on
    if (view === "operations") for (const { slow, height, said } of columns) if (Math.abs(height - Math.max(2, (slow / top.slow) * top.height)) > 3.5) fail(`"${said}" is ${height.toFixed(1)}px high beside ${top.height.toFixed(1)}px for "${top.said}"`);
    const names = document.querySelectorAll(`${row} .mcx-recording-scale-name`).length;
    if (!!names !== (view === "activity")) fail(`${names} heights have a name`);
    const mark = getComputedStyle(document.querySelector(`${row} .mcx-recording-whose`), "::before");
    const light = getComputedStyle(document.querySelector(`${row} .mcx-recording-range > :last-child`)).fill;
    if (mark.backgroundColor !== light || parseFloat(mark.width) < 8) fail(`"usually" has a mark of ${mark.width} in ${mark.backgroundColor}, the line is ${light}`);
  }
  return problems;
};

/**
 * Runs in the page. On Operations a name, a number and a moment narrow the list to as many operations as they say, in every
 * period, and a second press shows all again. How long they took is said twice and is the same. What takes far longer than
 * it usually does stands over the rows, in its row and in the list, and only then.
 */
const jobs = async () => {
  const problems = [];
  const fail = (rule, what, where = "") => problems.push({ rule, what, where });
  const settle = () => new Promise((done) => setTimeout(() => requestAnimationFrame(() => setTimeout(done, 40)), 40));
  const all = (selector) => [...document.querySelectorAll(`.mc-page ${selector}`)];
  const one = (selector) => all(selector)[0];
  const text = (part) => part?.textContent.replace(/\s+/g, " ").trim() ?? "";
  const number = (words) => Number(/[\d,]+/.exec(words)?.[0].replaceAll(",", "") ?? NaN);
  const show = async (address = "") => {
    await go(`panel=mission-control&view=operations${address}`);
    for (let i = 0; i < 100 && !all(".mcx-table tbody tr").length; i++) await settle();
    await settle();
  };
  const said = () => {
    const [, shown, of] = /^([\d,]+) of ([\d,]+)/.exec(text(all(".mcx-narrowed-count, .mcx-narrowed-to > span").find((part) => part.checkVisibility()))) ?? [];
    return shown ? { shown: number(shown), of: number(of) } : undefined;
  };
  const row = (id) => `.mcx-recording-track[data-track="${id}"]`;
  const lines = () => all(".mcx-table tbody tr").map(text);
  const column = (head) => {
    const at = all(".mcx-table th").findIndex((cell) => text(cell) === head);
    return at < 0 ? [] : all(`.mcx-table tbody td:nth-child(${at + 1})`).map(text);
  };
  const took = (words) => words.split(" ").reduce((sum, part) => sum + parseFloat(part) * (part.endsWith("h") ? 3600 : part.endsWith("m") ? 60 : 1), 0);
  const press = async (part) => {
    part.click();
    await settle();
  };
  const letGo = async (part, where) => {
    await press(part());
    if (said()) fail("press", `a second one still shows ${said().shown}`, where);
  };
  /** The slowest first, as far as the list has that column. */
  const slowestFirst = (where) => {
    const times = column("Duration").map(took);
    if (times.some((time, at) => at && time > times[at - 1])) fail("press", `not the slowest first: ${times.slice(0, 8).join(" ")}`, where);
  };
  for (const period of ["24h", "7d", "30d"]) {
    await show(`&state.mission-control.dashboardPeriod=${period}`);
    const whole = number(text(one(`${row("operations")} strong`)));
    const ids = all(".mcx-table .mcx-open").map((id) => number(text(id)));
    if (ids.some((id, at) => at && id >= ids[at - 1])) fail("list", "a newer operation has a lower number", period);
    for (const id of ["operations", "duration"])
      for (const index of [0, 1, 2]) {
        const entry = () => all(`${row(id)} button.mcx-recording-entry`)[index];
        const [name, value] = [".mcx-recording-name", ".mcx-recording-value"].map((part) => text(entry().querySelector(part)));
        const where = `${period}, ${id}, ${name}`;
        await press(entry());
        const now = said();
        if (entry().getAttribute("aria-pressed") !== "true") fail("press", "the name does not say that it is chosen", where);
        if (!now) fail("press", "the list does not say that it is narrowed", where);
        else if (id === "operations" && now.shown !== number(value)) fail("press", `${value} up there, ${now.shown} in the list`, where);
        else if (now.of !== whole) fail("press", `of ${now.of}, but there are ${whole} operations`, where);
        const others = lines().filter((line) => !line.includes(name) || (id === "operations" && /failed/.test(value) && !/Failed|Interrupted/.test(line)));
        if (others.length || !lines().length) fail("press", `${others.length} of ${lines().length} lines are of something else: ${others[0]}`, where);
        if (id === "duration") slowestFirst(where);
        await letGo(entry, where);
      }
    // Its numbers: all that failed, and the slowest five of a hundred
    const failed = () => one(`${row("operations")} button.mcx-recording-what`);
    const wrong = number(text(one(`${row("operations")} .mcx-recording-second b`)));
    await press(failed());
    if (said()?.shown !== wrong) fail("press", `${wrong} failed, ${said()?.shown} in the list`, period);
    await letGo(failed, `${period}, the number of failed ones`);
    const slow = () => one(`${row("duration")} button.mcx-recording-what`);
    await press(slow());
    // Of a few one is much, and what still runs and has taken as long already is among them
    if (!(said()?.shown >= 1 && said().shown <= 0.05 * said().of + 3)) fail("press", `the slowest 5% are ${said()?.shown} of ${said()?.of}`, period);
    slowestFirst(`${period}, the number of the duration`);
    await letGo(slow, `${period}, the number of the duration`);
    // Who looks for an average finds it
    if (!/The average is \d+[smh]/.test(slow().dataset.tip)) fail("average", `"${slow().dataset.tip}"`, period);
    // A moment, by pointer
    const chart = one('[data-time="duration"]');
    const box = chart.getBoundingClientRect();
    const click = () => chart.dispatchEvent(new MouseEvent("click", { bubbles: true, clientX: box.left + box.width - 8, clientY: box.top + 20 }));
    click();
    await settle();
    const at = number(text(one(`${row("operations")} strong`)));
    if (said()?.shown !== at || at >= whole) fail("press", `${at} operations at the moment, ${said()?.shown} in the list`, period);
    click();
    await settle();
    if (said()) fail("press", "a second one still shows some", `${period}, a moment`);
    if (one(".mcx-findings")) fail("stands out", `"${text(one(".mcx-findings"))}", though nothing runs too long`, period);
    // Where none of the others ran they took no time at all, not at most none
    for (let part = 0.05; part < 1; part += 0.07) {
      chart.dispatchEvent(new PointerEvent("pointermove", { bubbles: true, clientX: box.left + part * box.width, clientY: box.top + 20 }));
      await settle();
      const none = all(`${row("duration")} .mcx-recording-value`).map(text).find((value) => /^(≤ )?0/.test(value));
      if (none) fail("nothing", `"${none}" where nothing ran`, period);
    }
  }
  // From the Dashboard one comes to the failed ones, and all of them say so
  await show("&section=failed&state.mission-control.dashboardPeriod=7d");
  if (one(`${row("operations")} button.mcx-recording-what`).getAttribute("aria-pressed") !== "true" || said()?.shown !== number(text(one(`${row("operations")} .mcx-recording-second b`)))) fail("press", "the failed ones are listed, but the row does not say so");
  // The next ones load near the end, and what was before the period after that
  await show("&state.mission-control.dashboardPeriod=7d");
  const body = one(".mcx-body");
  const whole = number(text(one(`${row("operations")} strong`)));
  for (let i = 0; i < 6 && lines().length < whole; i++) {
    body.scrollTop = body.scrollHeight;
    await new Promise((done) => setTimeout(done, 850));
  }
  if (lines().length !== whole || !/End of the last 7 days/.test(text(one(".mcx-list-end")))) fail("list", `${lines().length} of ${whole} load, then "${text(one(".mcx-list-end"))}"`);
  await press(one(".mcx-list-end button"));
  body.scrollTop = body.scrollHeight;
  await new Promise((done) => setTimeout(done, 850));
  if (/End of the last 7 days/.test(text(one(".mcx-list-end")))) fail("list", "nothing from before the period");

  await show("&state.mission-control.operationsState=takes%20longer&state.mission-control.dashboardPeriod=7d");
  const [, kind, target, ran, usual] = /^(\S+) on (.+?) still runs after (.+?), usually it takes (.+?)\.$/.exec(text(one(".mcx-findings"))) ?? [];
  if (!kind) fail("stands out", `"${text(one(".mcx-findings"))}"`);
  else {
    if (took(ran) < 3 * took(usual)) fail("stands out", `${ran} is not far beyond ${usual}`);
    const line = lines().find((words) => words.includes(kind) && words.includes(target) && words.includes("Running"));
    if (!line) fail("agree", `the list has no ${kind} on ${target} that runs`);
    if (!all(".mcx-table .mc-warn").length && column("Duration").length) fail("agree", "the list does not mark it");
    const words = one(`${row("duration")} .mcx-recording-words`);
    if (!text(words).startsWith(kind) || words.querySelector(".state-icon")?.dataset.stateTone !== "warning") fail("agree", `the row says "${text(one(`${row("duration")} .mcx-recording-words`))}"`);
    await press(one(".mcx-findings button"));
    if (!/item=\d+/.test(location.search) || !text(one(".mcx-facts")).includes(`Usually ${usual}`)) fail("stands out", `it leads to "${text(one(".mcx-facts"))}"`);
  }
  return problems;
};

/**
 * Runs in the page. The sentence, what waits, the runners and the rows over them say the same: who is offline stands on
 * top, what the runners and GitHub ran comes to the number of jobs, and the longest wait is the one that still goes on.
 * A runner says of itself what the list says of it, and its page has a column for each day.
 */
const runners = async () => {
  const problems = [];
  const fail = (rule, what, where = "") => problems.push({ rule, what, where });
  const settle = () => new Promise((done) => setTimeout(() => requestAnimationFrame(() => setTimeout(done, 30)), 30));
  const all = (selector) => [...document.querySelectorAll(`.mc-page ${selector}`)];
  const text = (part) => part?.textContent.replace(/\s+/g, " ").trim() ?? "";
  const number = (words) => Number(/[\d,]+/.exec(words)?.[0].replaceAll(",", "") ?? NaN);
  const show = async (address, state = "ready", period = "7d") => {
    // Without a connection the clock stands still, and what is compared is one moment
    await go(`panel=mission-control&view=runners&state.mission-control.connection=reconnecting&state.mission-control.dashboardState=${encodeURIComponent(state)}&state.mission-control.dashboardPeriod=${period}${address}`);
    for (let i = 0; i < 100 && !all(":is(.mcx-recording-chart, h2, .lab-empty)").length; i++) await settle();
    await settle();
  };
  const own = (name) => `&state.mission-control.runnersState=${encodeURIComponent(name)}`;
  const table = (label) => all(".mcx-table table").find((element) => element.getAttribute("aria-label") === label);
  const lines = (label) => [...(table(label)?.querySelectorAll("tbody tr") ?? [])];
  const heads = (label) => [...(table(label)?.querySelectorAll("th") ?? [])].map(text);
  const cell = (line, label, head) => text(line.children[heads(label).findIndex((name) => name.startsWith(head))]);
  const row = (id, part) => text(document.querySelector(`.mc-page [data-track="${id}"] ${part}`));

  for (const [state, period, address] of [["ready", "24h", ""], ["ready", "7d", ""], ["all clear", "7d", ""], ["15 machines", "7d", ""], ["ready", "7d", own("all idle")], ["ready", "7d", own("GitHub refused")]]) {
    await show(address, state, period);
    const where = `${state}, ${period}${address && `, ${address.split("=")[1]}`}`;
    const list = lines("Runners");
    const said = list.map((line) => line.querySelector(".mcx-status")?.dataset.stateTone ?? "");
    const rank = said.map((tone) => ["bad", "warning"].indexOf(tone)).map((at) => (at < 0 ? 2 : at));
    if (!list.length || rank.some((at, index) => index && at < rank[index - 1])) fail("order", `the runners say ${said.join(", ")}`, where);
    const ran = list.reduce((sum, line) => sum + number(cell(line, "Runners", "Jobs")), 0) + number(/ran ([\d,]+)/.exec(text(all(".mcx-runners-end").at(-1)))?.[1] ?? "");
    if (ran !== number(row("jobs", "strong"))) fail("one count", `${row("jobs", "strong")} jobs, but the runners and GitHub ran ${ran}`, where);
    const waiting = lines("Waiting now");
    const longest = Math.max(0, ...waiting.map((line) => parseInt(cell(line, "Waiting now", "Waited"))));
    if (row("wait", ".mcx-recording-words") === "Still waiting" && `${longest}m` !== row("wait", "strong")) fail("agree", `the longest wait is ${row("wait", "strong")} and goes on, but the list has ${longest}m`, where);
    // What the sentence says cannot start is the first that waits, and the runner that it needs the first in the list
    const [, job, missing] = /^(.+?) cannot start while (\S+) is offline/.exec(text(all(".mcx-runners-verdict h3")[0])) ?? [];
    if (missing && (!text(waiting[0]).startsWith(job) || !text(waiting[0]).includes(missing) || !text(lines("Runners").find((line) => text(line).startsWith(missing))).includes("Offline"))) fail("agree", `${job} needs ${missing}, but the list says "${text(waiting[0])}"`, where);
    if ((state !== "all clear" && !address) !== !!missing && !address.includes("refused")) fail("agree", `the sentence is "${text(all(".mcx-runners-verdict h3")[0])}"`, where);
    if (address.includes("idle") && (waiting.length || list.some((line) => cell(line, "Runners", "Now") !== "Idle"))) fail("agree", "something runs or waits while all is idle", where);
    if (address.includes("refused") && !heads("Runners").some((head) => /^At \d\d:\d\d$/.test(head))) fail("agree", "the list does not say that it is old", where);
  }

  // What waits and the runners are two things, 12px from each other, and one plain list while nothing waits. Only the
  // headings of the table that one is in stay on top.
  const reached = new Set();
  for (const [state, address, groups] of [["ready", "", 2], ["all clear", "", 2], ["15 machines", "", 2], ["ready", own("all idle"), 0]]) {
    await show(address, state);
    const where = address ? "all idle" : state;
    const found = all(".mcx-runners-group");
    if (found.length !== groups) fail("two groups", `${found.length} groups, not ${groups}`, where);
    if (!groups) continue;
    const [first, second] = found.map((group) => group.getBoundingClientRect());
    if (Math.abs(second.top - first.bottom - 12) > 0.5) fail("two groups", `${second.top - first.bottom}px between them, not 12`, where);
    const [body, bar] = [document.querySelector(".mc-page .mcx-body"), document.querySelector(".mc-page .mcx-list-bar")];
    // As in a low window, so that both are long enough to scroll
    body.style.cssText = "flex: none; height: 400px";
    // Where the bar ends once it stays on top itself
    const edge = body.getBoundingClientRect().top + bar.getBoundingClientRect().height;
    const onTop = () => found.filter((group) => Math.abs(group.querySelector("th").getBoundingClientRect().top - edge) < 1).map((group) => group.getAttribute("aria-label")).join();
    // Into the middle of each
    for (const group of found) {
      const row = group.querySelector("tbody tr:nth-child(2)") ?? group.querySelector("tbody tr");
      const [before, want] = [body.scrollTop, row.getBoundingClientRect().top - edge - 16];
      body.scrollTop += want;
      await settle();
      if (body.scrollTop - before < want - 1) continue;
      reached.add(group.getAttribute("aria-label"));
      if (onTop() !== group.getAttribute("aria-label")) fail("headings", `in "${group.getAttribute("aria-label")}" the headings on top are of "${onTop()}"`, where);
    }
    body.scrollTop = 0;
    body.style.cssText = "";
  }
  if (reached.size !== 2) fail("headings", `only "${[...reached].join()}" was long enough to scroll`);

  // A line shows its part of the rows, and a name narrows the list until it is pressed again
  await show("");
  const line = lines("Runners").find((entry) => text(entry).startsWith("mac-1"));
  line.dispatchEvent(new PointerEvent("pointerover", { bubbles: true, relatedTarget: document.body }));
  await settle();
  if (!text(all(".mcx-recording-entry[data-pointed]")[0]).startsWith("For a Mac") || all('.mcx-recording-column[data-kind="own"]').length < 20) fail("list", "a runner does not show its part of the rows");
  line.dispatchEvent(new PointerEvent("pointerout", { bubbles: true, relatedTarget: document.body }));
  const places = () => all(":is(.mcx-recording-track, .mcx-list-bar)").map((part) => Math.round(part.getBoundingClientRect().top)).join();
  const [still, many] = [places(), lines("Runners").length];
  const narrow = () => all('[data-track="wait"] button.mcx-recording-entry')[0];
  narrow().click();
  await settle();
  if (lines("Runners").length >= many || lines("Runners").some((entry) => !text(entry).startsWith("mac-"))) fail("list", "a name does not narrow the list to its runners");
  narrow().click();
  await settle();
  if (lines("Runners").length !== many) fail("list", "a second press does not show all runners again");
  const field = document.querySelector(".mc-page .mcx-list-bar input");
  Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value").set.call(field, "node-4");
  field.dispatchEvent(new Event("input", { bubbles: true }));
  await settle();
  if (lines("Runners").length !== 1 || places() !== still) fail("list", `"node-4" finds ${lines("Runners").length} runners, or moves the rows`);

  // The workflows are the same list's other side, what keeps failing first
  await show("&section=workflows");
  const streak = /failed (\d+) times in a row/.exec(text(all(".mcx-runners-verdict h3")[0]))?.[1];
  if (all(".mcx-table").length !== 1 || !text(lines("Workflows")[0]).includes(`Last ${streak} failed`)) fail("agree", `failed ${streak} times, but the list begins with "${text(lines("Workflows")[0])}"`);
  await show("&item=relay-tests");
  const [failed, red] = [number(text(all(".mcx-runners-passes .mcx-recording-words")[0])), all('.mcx-runners-passes .mcx-runners-bar[data-tone="failed"]').length];
  if (failed !== red) fail("agree", `${failed} failed, but ${red} are red`, "relay-tests");

  // Of itself a runner says what the list says of it in the same thirty days, a column for each
  for (const name of ["mac-1", "linux-2"]) {
    await show("", "ready", "30d");
    const listed = lines("Runners").find((entry) => text(entry).startsWith(name));
    const want = [cell(listed, "Runners", "In use"), cell(listed, "Runners", "Jobs"), cell(listed, "Runners", "Failed")].join(", ");
    await show(`&item=${name}`);
    const has = [row("used", "strong"), row("jobs", "strong"), row("jobs", ".mcx-recording-second b")].join(", ");
    if (has !== want) fail("agree", `the list says ${want}, its page ${has}`, name);
    if (all(".mcx-recording-values tbody tr").length !== 30) fail("days", `${all(".mcx-recording-values tbody tr").length} columns for 30 days`, name);
    const parts = all('[data-track="used"] .mcx-recording-value').reduce((sum, value) => sum + parseInt(text(value)), 0);
    if (parts !== parseInt(row("used", "strong"))) fail("one count", `${row("used", "strong")} in use, but its workflows come to ${parts}%`, name);
  }
  return problems;
};

/**
 * Runs in the page. Over the pull requests each name and number is as many as the list then has, in both designs: what holds
 * the open ones adds up to them, what was merged is counted once, and a second press shows all open ones again.
 */
const pulls = async () => {
  const problems = [];
  const fail = (rule, what, where = "") => problems.push({ rule, what, where });
  const settle = () => new Promise((done) => setTimeout(() => requestAnimationFrame(() => setTimeout(done, 40)), 40));
  const all = (selector) => [...document.querySelectorAll(`.mc-page ${selector}`)];
  const one = (selector) => all(selector)[0];
  const text = (part) => part?.textContent.replace(/\s+/g, " ").trim() ?? "";
  const number = (words) => Number(/[\d,]+/.exec(words)?.[0].replaceAll(",", "") ?? NaN);
  const show = async (state = "", rest = "") => {
    await go(`panel=mission-control&view=pull-requests${state && `&state.mission-control.pullRequestsState=${encodeURIComponent(state)}`}${rest}`);
    for (let i = 0; i < 100 && !one(".mcx-recording-chart svg"); i++) await settle();
    await settle();
  };
  const row = (id) => `.mcx-recording-track[data-track="${id}"]`;
  const big = (id) => number(text(one(`${row(id)} strong`)));
  const names = (id) => all(`${row(id)} .mcx-recording-entry`);
  const valueOf = (entry) => text(entry.querySelector(".mcx-recording-value"));
  const lines = () => all(".pr-list-rows > li").length;
  /** How many the bar says there are: in the pill of the open ones, or beside the filters. */
  const said = () => {
    const narrowed = all(".mcx-narrowed-count, .mcx-narrowed-to > span").find((part) => part.checkVisibility());
    return narrowed ? number(text(narrowed)) : number(text(one(".pr-list-views small")));
  };
  const press = async (part) => {
    part.click();
    await settle();
  };
  /** Presses what `part` finds, compares the list with what it says, and lets go. */
  const narrows = async (part, want, where) => {
    const whole = said();
    await press(part());
    if (part().getAttribute("aria-pressed") !== "true") fail("press", "it does not say that it is chosen", where);
    if (said() !== want || lines() !== Math.min(50, want)) fail("press", `${want} up there, the bar says ${said()} and the list has ${lines()}`, where);
    await press(part());
    if (said() !== whole || one(".mcx-narrowed-count")) fail("press", `a second one shows ${said()}, not ${whole}`, where);
  };
  for (const state of ["ready", "many open", "one project", "nothing open"])
    for (const period of state === "ready" ? ["24h", "7d", "30d"] : ["7d"]) {
      const where = `${state}, ${period}`;
      await show(state, `&state.mission-control.dashboardPeriod=${period}`);
      const ids = all(".mcx-recording-track").map((track) => track.dataset.track).join();
      if (ids !== "open,merged,time") fail("rows", `the rows are ${ids}`, where);
      // What holds them is all of them, and what is red there is what is stuck
      const open = big("open");
      if (names("open").reduce((sum, entry) => sum + number(valueOf(entry)), 0) !== open) fail("one count", `${open} are open, but by name ${names("open").map(valueOf).join(" + ")}`, where);
      const stuck = number(text(one(`${row("open")} .mcx-recording-second b`))) || 0;
      const red = names("open").filter((entry) => /^(Checks failed|Conflicts)/.test(text(entry))).reduce((sum, entry) => sum + number(valueOf(entry)), 0);
      if (stuck !== red) fail("one count", `${stuck} are stuck, but by name ${red}`, where);
      if (said() !== open) fail("one count", `${open} are open, and the bar says ${said()}`, where);
      for (const [at, entry] of names("open").entries()) await narrows(() => names("open")[at], number(valueOf(entry)), `${where}, ${text(entry)}`);
      if (stuck) await narrows(() => one(`${row("open")} button.mcx-recording-what`), stuck, `${where}, the stuck ones`);
      const merged = big("merged");
      const heads = all(".mcx-recording-values thead th").map(text);
      const moments = all(".mcx-recording-values tbody tr").map((line) => number(text(line.children[heads.indexOf("Merged")])) || 0);
      if (moments.reduce((sum, many) => sum + many, 0) !== merged) fail("one count", `${merged} were merged, but the moments come to ${moments.reduce((sum, many) => sum + many, 0)}`, where);
      await narrows(() => one(`${row("merged")} button.mcx-recording-what`), merged, `${where}, the merged ones`);
      for (const at of [0, 1]) await narrows(() => names("merged")[at], number(valueOf(names("merged")[at])), `${where}, ${text(names("merged")[at])}`);
      if ((state === "one project") !== names("merged").some((entry) => /^(orbit-agent|dev-)/.test(text(entry)))) fail("rows", `merged by ${names("merged").map(text).join(", ")}`, where);
      // The slowest five of a hundred, and each says how long it took
      const slow = () => one(`${row("time")} button.mcx-recording-what`);
      await press(slow());
      if (!(said() >= 1 && said() <= 0.05 * merged + 2)) fail("press", `the slowest 5% are ${said()} of ${merged}`, where);
      if (!all(".pr-list-rows > li").every((line) => /Merged after \d/.test(text(line)))) fail("press", "a slow one does not say how long it took", where);
      await press(slow());
      // Where the time went leads to who is there now
      for (const [at, entry] of names("time").entries()) {
        const now = /(\d+) now/.exec(text(entry))?.[1];
        if (now && entry.matches("button")) await narrows(() => names("time")[at], Number(now), `${where}, ${text(entry)}`);
      }
      // A moment shows what was merged in it
      const chart = one('[data-time="merged"]');
      const box = chart.getBoundingClientRect();
      const at = moments.lastIndexOf(Math.max(...moments));
      const click = () => chart.dispatchEvent(new MouseEvent("click", { bubbles: true, clientX: box.left + 4 + ((at + 0.5) * (box.width - 8)) / moments.length, clientY: box.top + 30 }));
      click();
      await settle();
      if (said() !== moments[at] || big("merged") !== moments[at]) fail("press", `${moments[at]} were merged then, the row says ${big("merged")} and the list ${said()}`, where);
      if (at < moments.length - 1 && names("open").some((entry) => valueOf(entry) !== "–")) fail("moment", "it says what held them then, which nobody knows", where);
      click();
      await settle();
      if (said() !== open) fail("press", "a second press on the moment does not show the open ones again", where);
    }
  await show("many open");
  one(".mcx-body").scrollTop = one(".mcx-body").scrollHeight;
  await new Promise((done) => setTimeout(done, 900));
  if (lines() !== 100) fail("list", `${lines()} after the next ones should have loaded`, "many open");
  await show("nothing yet");
  if (["merged", "time"].some((id) => text(one(`${row(id)} strong`)) !== "–" || !/from now on/.test(text(one(`${row(id)} .mcx-recording-words`))))) fail("unknown", "it says something of the time before Orbit looked", "nothing yet");
  await show("GitHub refused");
  if (!/refuses Orbit until .+ how it was at/.test(text(one(".mcx-findings")))) fail("refused", `"${text(one(".mcx-findings"))}"`);
  await show("ready");
  if (one(".mcx-findings")) fail("refused", "it says so when all is well");

  // The alternative: each station has its own, each name is a pull request and leads to it
  const other = "&state.mission-control.pullRequestsOverview=by%20station";
  for (const state of ["ready", "many open"]) {
    await show(state, other);
    const where = `by station, ${state}`;
    const ids = all(".mcx-recording-track").map((track) => track.dataset.track);
    if (ids.join() !== "checks,reviews,merging") fail("rows", `the rows are ${ids.join()}`, where);
    let sum = 0;
    for (const id of ids) {
      if (names(id).some((entry) => !/ #\d+/.test(text(entry)) && !/^\d+ others/.test(text(entry)))) fail("rows", `${id} names ${names(id).map(text).join(", ")}`, where);
      if (names(id).some((entry) => / #\d+/.test(text(entry)) && !/item=/.test(entry.getAttribute("href") ?? ""))) fail("rows", `a name of ${id} leads nowhere`, where);
      await press(one(`${row(id)} button.mcx-recording-what`));
      sum += said();
      await press(one(`${row(id)} button.mcx-recording-what`));
    }
    const drafts = (await (async () => { await go(`panel=mission-control&view=pull-requests&section=draft&state.mission-control.pullRequestsState=${encodeURIComponent(state)}${other}`); await settle(); return said(); })());
    await show(state, other);
    if (sum + drafts !== said()) fail("one count", `${sum} at the stations and ${drafts} drafts, but ${said()} are open`, where);
  }
  return problems;
};

/** The page's widths, from a phone to a large window. Columns drop out in between, and each time a row can change. */
const WIDTHS = [2100, 1700, 1500, 1300, 1180, 1100, 1000, 900, 800, 700, 560, 440, 360];
/** Every page whose list is a table. */
const LISTS = "nodes routes firewall projects instances processes schedules databases operations activity ai-router".split(" ");

/** Runs in the page. All rows of a list are as high: 31px, or 48px with a second line, which then has words. */
const heights = async (view) => {
  const problems = [];
  await go(`panel=mission-control&view=${view}`);
  for (let i = 0; i < 100 && !document.querySelector(".mc-page .mcx-table tbody tr"); i++) await new Promise((done) => setTimeout(done, 20));
  await settle();
  const rows = [...document.querySelectorAll(".mc-page .mcx-table tbody tr")];
  if (!rows.length) problems.push({ rule: "row height", what: "no rows", where: view });
  for (const row of rows) {
    const line = row.querySelector(".mcx-row-detail");
    const height = row.getBoundingClientRect().height;
    // The last one has no line under it, which shows where its words make it higher
    const want = !line ? 31 : row === row.parentElement.lastElementChild ? 47 : 48;
    if (line && !line.textContent.trim()) problems.push({ rule: "row height", what: "room for a second line that has no words", where: view });
    else if (Math.abs(height - want) > 0.1) problems.push({ rule: "row height", what: `a row ${height}px high, not ${want}`, where: `${view}: ${row.textContent.slice(0, 40)}` });
  }
  return problems;
};

/**
 * Runs in the page. In the names of a row no number is cut: it is there as a whole or not at all. Beside a name and at its
 * end that holds in a font that is wider than the check's own, too. A domain and an instance's name may be cut.
 */
const numbers = async (view) => {
  const problems = [];
  const font = document.body.style.fontFamily;
  await go(`panel=mission-control&view=${view}`);
  for (let i = 0; i < 100 && !document.querySelector(".mc-page .mcx-recording-entry"); i++) await new Promise((done) => setTimeout(done, 20));
  for (const [name, family] of [["", font], [", wide letters", "'Liberation Mono', 'DejaVu Sans Mono', monospace"]]) {
    document.body.style.fontFamily = family;
    await settle();
    const parts = [...document.querySelectorAll(".mc-page .mcx-recording-which :is(.mcx-recording-name, .mcx-recording-note, .mcx-recording-value)")];
    if (!parts.length) problems.push({ rule: "cut number", what: "no names", where: view });
    for (const part of parts) {
      const words = part.textContent;
      if (!/\d/.test(words) || words.includes("/") || (part.matches(".mcx-recording-name") && (name || view === "routes"))) continue;
      if (part.scrollWidth > part.clientWidth && part.clientWidth) problems.push({ rule: "cut number", what: `"${words}" is cut`, where: view + name });
    }
  }
  document.body.style.fontFamily = font;
  return problems;
};

/** Runs in the page. The rows and the bar of the list stand where they stand once all is loaded. */
const still = async (view) => {
  const problems = [];
  const places = {};
  for (const state of ["loading", "ready"]) {
    await go(`panel=mission-control&view=${view}&state.mission-control.dashboardState=${state}`);
    for (let i = 0; i < 100 && !document.querySelector(`.mc-page ${state === "ready" ? ".mcx-recording-entry" : ".mcx-recording-axis"}`); i++) await new Promise((done) => setTimeout(done, 20));
    await settle();
    const parts = document.querySelectorAll(`.mc-page :is(.mcx-recording-axis, .mcx-recording-track, .mcx-list-bar)`);
    places[state] = [...parts].map((part) => Math.round(part.getBoundingClientRect().top)).join(" ");
  }
  if (!places.ready || places.ready !== places.loading) problems.push({ rule: "stands still", what: `at ${places.loading} while it loads, then at ${places.ready}`, where: view });
  return problems;
};

/**
 * One job for each page. `look` is the main script's own way to add a view to its results, `crashes` what the
 * browser threw or logged.
 */
export function pageJobs({ results, crashes }) {
  const spellings = new Map();
  const visit = async (page, name, width, address, list) => {
    const before = crashes.length;
    await page.evaluate(`(async () => {
      await go(${JSON.stringify(`panel=mission-control&${address}`)});
      // A page is loaded on demand.
      for (let i = 0; i < 100 && !document.querySelector(".mc-page .mcx"); i++) await new Promise((done) => setTimeout(done, 50));
      await settle();
    })()`);
    const found = JSON.parse(await page.evaluate(`JSON.stringify((${look})())`));
    const problems = [...found.problems];
    const complain = (rule, what, where = "") => problems.push({ rule, what, where });
    for (const crash of crashes.slice(before)) complain("error", crash.split("\n")[0].slice(0, 160));
    for (const [word, tone] of found.said) {
      const want = Object.keys(WORD_TONES).find((key) => WORD_TONES[key].test(word));
      if (want && want !== tone) complain("state colour", `"${word}" is ${tone}, not ${want}`);
    }
    // Activity lists what has happened: a call that failed is nothing to put right, so its section has no dot.
    // One that is stuck is for whoever works on it, and nothing of Orbit that is broken.
    if (list && found.shellDot && !["activity", "pull-requests"].includes(list)) {
      if (found.worst > found.dot) complain("sidebar", `the page shows ${["", "amber", "red"][found.worst]}, the dot of "${list}" does not`);
      if (!found.worst && found.dot) complain("sidebar", `"${list}" has a dot, but its page shows no problem`);
    }
    for (const written of found.names) {
      const key = written.toLowerCase();
      const first = spellings.get(key) ?? spellings.set(key, written).get(key);
      if (first !== written) complain("spelling", `"${written}" here, "${first}" elsewhere`);
    }
    results.push({ kind: "page", name, width, problems, excused: {}, table: {}, facts: {}, counts: { state: 0, running: 0, label: 0 } });
  };

  /** What only some pages promise: see `dashboard` and `opened` above. */
  const promised = async (page, name, promise, given = "", width = 1500) => {
    await page.size(width);
    const problems = JSON.parse(await page.evaluate(`(${promise})(${given}).then(JSON.stringify)`));
    results.push({ kind: "page", name, width, problems, excused: {}, table: {}, facts: {}, counts: { state: 0, running: 0, label: 0 } });
  };

  /** The same promise of several pages, at every width. */
  const everywhere = async (page, name, promise, views, widths = WIDTHS) => {
    for (const width of widths) {
      await page.size(width);
      const problems = JSON.parse(await page.evaluate(`(async () => { const found = []; for (const view of ${JSON.stringify(views)}) found.push(...(await (${promise})(view))); return JSON.stringify(found); })()`));
      results.push({ kind: "page", name, width, problems, excused: {}, table: {}, facts: {}, counts: { state: 0, running: 0, label: 0 } });
    }
  };

  return {
    "runners whole numbers": (page) => everywhere(page, "runners, whole numbers", numbers, ["runners", "runners&item=mac-3"]),
    "runners row height": (page) => everywhere(page, "runners, one row height", heights, ["runners", "runners&section=workflows"]),
    "runners still": (page) => everywhere(page, "runners stand still", still, ["runners"], [2100, 1500, 1180, 1000, 700, 440]),
    "runners own rows": (page) => promised(page, "runners, rows of one page", own, JSON.stringify({ runners: { own: ["jobs", "wait"], fresh: ["jobs"] } })),
    "page row height": (page) => everywhere(page, "one row height", heights, LISTS),
    "page whole numbers": (page) => everywhere(page, "whole numbers", numbers, ["dashboard", ...Object.keys(OPENS)]),
    "page still": (page) => everywhere(page, "stands still", still, Object.keys(OPENS), [2100, 1500, 1180, 1000, 700, 440]),
    "page rows": (page) => promised(page, "rows, list and thing", opened, JSON.stringify(OPENS)),
    "page one table": async (page) => {
      await promised(page, "one table", lists);
      await promised(page, "one table, narrow", lists, "", 400);
    },
    "page own rows": (page) => promised(page, "rows of one page", own, JSON.stringify(OPENS)),
    ...Object.fromEntries(
      PAGES.map(([view, state, more, states = LIST_STATES]) => [
        `page ${view}`,
        async (page) => {
          for (const [width, theme] of [[1500, ""], [700, "&theme=light"], [360, ""]]) {
            await page.size(width);
            await visit(page, view, width, `view=${view}${theme}`, width === 1500 ? view : "");
            // The detail that a click on the first row opens.
            const opened = await page.evaluate(`(async () => {
              // Over the runners stands what waits, which leads to another page
              const row = document.querySelector('.mc-page table[aria-label="Runners"] .mcx-open') ?? document.querySelector(".mc-page .mcx-open");
              row?.click();
              await settle();
              return row ? location.search.slice(1) : "";
            })()`);
            if (opened) await visit(page, `${view}, first detail`, width, opened.replace("panel=mission-control&", "") + theme);
            for (const rest of more) await visit(page, `${view} ${rest}`, width, `view=${view}&${rest}${theme}`);
          }
          await page.size(700);
          for (const value of state ? states : [])
            await visit(page, `${view}, ${value}`, 700, `view=${view}&state.mission-control.${state}=${encodeURIComponent(value)}`);
          // The state of the whole fleet, on the pages that open with its rows
          for (const value of OPENS[view] && state !== "dashboardState" ? ["all safe", "new", "one part failed", "loading", "error"] : [])
            await visit(page, `${view}, fleet ${value}`, 700, `view=${view}&state.mission-control.dashboardState=${encodeURIComponent(value)}`);
          if (view === "dashboard") await promised(page, "dashboard, one moment", dashboard);
        if (view === "activity") for (const width of [1500, 700]) await promised(page, "activity, a press narrows the list", presses, "", width);
        if (view === "pull-requests") {
          await promised(page, "pull requests, a press narrows the list", pulls);
          await promised(page, "pull requests, narrow", pulls, "", 420);
          await everywhere(page, "pull requests, whole numbers", numbers, ["pull-requests", "pull-requests&state.mission-control.pullRequestsOverview=by%20station"], [1900, 1180, 800, 420]);
          await everywhere(page, "pull requests stand still", still, ["pull-requests"], [1900, 1180, 800, 420]);
        }
        if (view === "operations") for (const width of [1500, 700]) await promised(page, "operations, a press narrows the list", jobs, "", width);
        if (view === "operations" || view === "activity") await everywhere(page, `${view}, the columns of a duration`, standing, [view], [2100, 1500, 800]);
        if (view === "ai-router") await promised(page, "ai-router, how much is used", limits);
        if (view === "processes") await promised(page, "processes, log first", processes);
        if (view === "runners") await promised(page, "runners, one story", runners);
        },
      ]),
    ),
  };
}
