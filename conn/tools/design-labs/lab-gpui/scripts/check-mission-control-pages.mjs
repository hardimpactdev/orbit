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
  ["nodes", "", ["item=node-1", "item=node-3&section=firewall", "item=node-2&section=tools", "item=new"]],
  ["routes", "routesState", []],
  ["firewall", "firewallState", ["item=rule-10"]],
  ["runners", "runnersState", []],
  ["projects", "projectsState", ["item=orbit", "item=orbit&section=dependencies", "item=orbit&section=documents"]],
  ["instances", "instancesState", ["item=orbit-production", "item=harbor-dev", "item=orbit-production&section=dependencies"]],
  ["processes", "processesState", ["item=node-1-caddy&section=details", "item=harbor-production-queue"]],
  ["schedules", "schedulesState", ["item=node-1-dump-databases&section=details"]],
  ["databases", "databasesState", ["item=ledger"]],
  ["operations", "operationsState", ["item=8838"]],
  ["activity", "activityState", ["item=48231"]],
  ["ai-router", "aiRouterState", ["item=claude"]],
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
    // A bar has a line under it, but for the one that is one surface with its table's headings.
    const want = bar.matches('.mcx[aria-label="Routes"] > .panel-bar') ? 36 : 37;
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

  // Words and icons start on one line: 12px from the page's edge, or where a roomy table's words do.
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
  // A roomy table's words, and what is said under it, stand under the search's drawn icon instead, and so do the
  // Dashboard's, as the Tasks page's statistics.
  const line = root.querySelector(".mcx-table[data-roomy]") ? 16 : 12;
  starts(".mcx-card, .mcx-group-head", "own", 8);
  starts(".statistic-cell, .mcx-dashboard-verdict", "page", 16);
  starts(".mcx-table:not(.mcx-card .mcx-table)", "page", (element) => (element.dataset.roomy ? 16 : 12));
  starts(".mc-properties:not(.mcx-card .mc-properties, dialog .mc-properties)", "page", 12);
  starts(".mc-detail-head h2, .mc-detail-notice, .mcx-cards > p, .mc-detail-content > p, .mc-rows", "page", 12);
  starts(".mcx-body > p", "page", line);

  // What says a state, and with which colour.
  const said = [...root.querySelectorAll(".mcx-status")]
    .filter(visible)
    .map((element) => [element.textContent.trim().toLowerCase(), element.querySelector(".state-icon")?.dataset.stateTone ?? "none"]);
  const toned = [...root.querySelectorAll(".state-icon, .mcx-meter[data-tone], .mc-alarm, .mc-warn")]
    .filter(visible)
    .map((element) => element.dataset.stateTone ?? element.dataset.tone ?? (element.classList.contains("mc-alarm") ? "bad" : "warning"));
  const worst = toned.includes("bad") ? 2 : toned.includes("warning") ? 1 : 0;
  const dot = document.querySelector(".mc-nav [aria-current] .mc-nav-count i")?.dataset.tone;
  const names = [...root.querySelectorAll(".mcx-table th, .mc-properties dt")].filter(visible).map((element) => element.textContent.trim()).filter(Boolean);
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
    const tracks = all(".mcx-dashboard-track");
    places[period] = tracks.map((track) => Math.round(track.getBoundingClientRect().top)).join();
    const order = tracks.flatMap((track) => track.dataset.track ?? []).join(" ");
    if (order !== ORDER || tracks.length !== 11) fail("recording", `the rows are ${order}, and ${tracks.length} in all`, period);
    if (places[period] !== places["24h"]) fail("recording", "a row moves when the period changes", period);

    const slider = document.querySelector(".mcx-dashboard-axis [role=slider]");
    const numbers = () => all(".mcx-dashboard-what strong").map((number) => number.textContent);
    const press = async (key) => {
      slider.dispatchEvent(new KeyboardEvent("keydown", { key, bubbles: true, cancelable: true }));
      await settle();
    };
    const before = numbers();
    slider.focus();
    await press("End");
    await press("ArrowLeft");
    const lines = all(".mcx-dashboard-times > b").map((line) => line.getBoundingClientRect().left);
    if (lines.length !== 10) fail("moment", `a line in ${lines.length} charts, not 10`, period);
    if (Math.max(...lines) - Math.min(...lines) > 0.1) fail("moment", "not one line through all charts", period);
    const now = numbers();
    if (now.slice(0, 10).join() === before.slice(0, 10).join()) fail("moment", "the numbers stay the period's", period);
    const spoken = slider.getAttribute("aria-valuetext");
    for (const [index, name] of all(".mcx-dashboard-what .board-metric-label").slice(0, 10).entries())
      if (!spoken.includes(`${name.textContent} ${now[index]}`)) fail("moment", `"${name.textContent}" is not read out as ${now[index]}`, period);
    // A row speaks of one thing: the figure at the peak is the highest of what its number counts, and a line is only
    // drawn where something was measured.
    await press("Escape");
    const column = (name) => {
      const at = all(".mcx-dashboard-values thead th").findIndex((head) => head.textContent === name);
      return all(".mcx-dashboard-values tbody tr").map((row) => row.children[at].textContent);
    };
    const ran = column("Operations").map((words) => parseInt(words));
    const row = document.querySelector('[data-track="operations"]');
    const [number, peak, failed] = ["strong", ".mcx-dashboard-peak", ".mcx-dashboard-second b"].map((selector) => Number(row.querySelector(selector).textContent.replace(",", "")));
    if (number !== ran.reduce((sum, count) => sum + count, 0) || peak !== Math.max(...ran)) fail("one count", `${number} operations with ${peak} at the peak, but ${ran.join(" ")} ran`, period);
    if (failed !== column("Operations").reduce((sum, words) => sum + Number(/(\d+) failed/.exec(words)?.[1] ?? 0), 0)) fail("one count", `${failed} failed, but the moments say otherwise`, period);
    const rows = all(".mcx-dashboard-values tbody tr").length;
    if (rows !== { "24h": 24, "7d": 56, "30d": 30 }[period]) fail("recording", `${rows} moments in the table for screen readers`, period);
    for (const chart of all(".mcx-dashboard-chart"))
      if ((chart.getAttribute("aria-label") ?? "").length < 30) fail("recording", "a chart without a summary in words", chart.closest("section").getAttribute("aria-label"));
  }
  // Whatever the state, the verdict says something about safety, and the two rows agree with their own names: as many
  // as need a person are named or counted there in red, and what is behind adds up.
  for (const state of ["ready", "one warning", "all clear", "all safe", "gap", "new", "15 machines", "real amounts", "lookup failed", "one part failed"]) {
    await go(`panel=mission-control&view=dashboard&state.mission-control.dashboardState=${encodeURIComponent(state)}`);
    await settle();
    if (!/vulnerab|known by then/i.test(document.querySelector(".mcx-dashboard-verdict").textContent)) fail("safety", "the verdict says nothing about it", state);
    const second = (id) => parseInt(document.querySelector(`[data-track="${id}"] .mcx-dashboard-second b`)?.textContent.replace(",", "") ?? "0");
    const said = all('[data-track="vulnerabilities"] [data-standing="urgent"]').map((value) => parseInt(value.textContent) || 1);
    if (said.reduce((sum, count) => sum + count, 0) !== second("vulnerabilities")) fail("safety", `${second("vulnerabilities")} need a person, but ${said.length} are named`, state);
    const late = all('[data-track="updates"] .mcx-dashboard-entry').map((entry) => {
      const words = entry.querySelector(".mcx-dashboard-note")?.textContent ?? entry.querySelector(".mcx-dashboard-value").textContent;
      if (!/behind$/.test(words)) fail("safety", `"${words}" does not say that it is behind`, state);
      return parseInt(words) || 0;
    });
    // Both lines of the verdict start on one line, beside the icon or where the page's words do.
    const [title, under] = all(".mcx-dashboard-verdict > :is(h3, p)").map((line) => line.getBoundingClientRect().left);
    if (title !== under) fail("left line", `the verdict's second line starts ${under - title}px from its first`, state);
    if (late.reduce((sum, count) => sum + count, 0) !== second("updates")) fail("safety", `${second("updates")} behind, but ${late.join(" + ")}`, state);
    // A line is only drawn where it was looked up.
    const known = [...document.querySelectorAll(".mcx-dashboard-values tbody tr")].map((row) => row.children[6].textContent !== "–");
    const stretches = known.filter((is, at) => is && !known[at - 1]).length;
    const drawn = all('[data-track="vulnerabilities"] .mcx-dashboard-level[data-kind="all"]').length;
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
    if (list && found.shellDot && list !== "activity") {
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

  /** What only the Dashboard promises: see `dashboard` below. */
  const recording = async (page) => {
    await page.size(1500);
    const problems = JSON.parse(await page.evaluate(`(${dashboard})().then(JSON.stringify)`));
    results.push({ kind: "page", name: "dashboard, one moment", width: 1500, problems, excused: {}, table: {}, facts: {}, counts: { state: 0, running: 0, label: 0 } });
  };

  return Object.fromEntries(
    PAGES.map(([view, state, more, states = LIST_STATES]) => [
      `page ${view}`,
      async (page) => {
        for (const [width, theme] of [[1500, ""], [700, "&theme=light"], [360, ""]]) {
          await page.size(width);
          await visit(page, view, width, `view=${view}${theme}`, width === 1500 ? view : "");
          // The detail that a click on the first row opens.
          const opened = await page.evaluate(`(async () => {
            const row = document.querySelector(".mc-page .mcx-open");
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
        if (view === "dashboard") await recording(page);
      },
    ]),
  );
}
