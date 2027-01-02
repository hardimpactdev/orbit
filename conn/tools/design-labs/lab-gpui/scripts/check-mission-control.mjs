// Checks that Mission Control's pages are built from their one small set of parts.
//
//   npm run check:mission-control                 builds the lab for the run and serves that build
//   npm run check:mission-control -- <lab url>    uses a lab that already runs
//   npm run check:mission-control -- board 482    only the board and what has 482 in its name
//
// It opens the board, the overview, every task and pull request with every tab, menu and prompt, and
// the empty and error states, and reads what the browser drew: computed styles, and the drawn shape
// of every icon. It knows a part by its looks, not by its class name, so a new page cannot opt out.
// The parts are described in README.md, "Mission Control parts". Needs Chrome: `CHROME_PATH`, or
// `AGENT_BROWSER_EXECUTABLE_PATH`, or the usual places.
import { spawn } from "node:child_process";
import { existsSync, mkdtempSync, readdirSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { pageJobs } from "./check-mission-control-pages.mjs";

/** What may differ from the parts, and why. A new entry needs a reason that holds for the product. */
const EXCEPTIONS = [
  {
    rule: "text",
    selector: ".mark",
    reason: "A project's mark is a 16px logo drawn with a letter, not text to read.",
  },
  {
    rule: "radius",
    selector: ".mark",
    reason: "The same logo: its 4px corner belongs to the mark in every part of Conn.",
  },
  {
    rule: "two menus",
    selector: ".panel-bar-filter",
    reason: "The filters of a page's bar stand in one container with a line between them, and each says what it filters.",
  },
];

/** The words of a state and the colour each one has, on every page: of the word itself or of its icon. */
const TONES = {
  failed: "red",
  "changes requested": "red",
  changes: "red",
  closed: "red",
  stopped: "red",
  conflicts: "amber",
  "conflicts with main": "amber",
  unresolved: "amber",
  "in merge queue": "amber",
  "needs an answer": "amber",
  "waiting for your answer": "amber",
  passed: "green",
  approved: "green",
  open: "green",
  done: "green",
  running: "blue",
  working: "blue",
  "in review": "blue",
  "in progress": "blue",
  merged: "purple",
  "review required": "grey",
  draft: "grey",
  idle: "grey",
  "waiting to merge": "grey",
  "waiting for checks": "grey",
};

/** Runs in the page. `view.kind` is "list" or "detail". */
function audit(view, tones) {
  const root = document.querySelector(".mc");
  const page = root.querySelector(".mc-page");
  const STATE_GLYPHS = new Set(
    "check-circle error-circle circle-dashed-dot clock circle help remove theme-dark pull-request pull-request-draft pull-request-closed merge merge-queue check".split(" "),
  );
  const problems = [];
  const round = (n) => Math.round(n * 100) / 100;
  const nameOf = (element) => {
    const own = element.closest("[aria-label],[data-glyph]");
    const label =
      element.getAttribute("aria-label") ??
      (element.textContent.trim() ||
        element.getAttribute("placeholder") ||
        own?.getAttribute("aria-label") ||
        own?.dataset.glyph ||
        element.className);
    return String(label).replace(/\s+/g, " ").slice(0, 34);
  };
  const fail = (rule, what, element) => problems.push({ rule, what, where: nameOf(element), element });
  const probe = document.createElement("i");
  page.append(probe);
  const colour = (value) => {
    probe.style.background = value;
    return getComputedStyle(probe).backgroundColor;
  };
  const clear = (value) => value === "transparent" || /^rgba\(.*, 0\)$|\/ 0\)$/.test(value);
  const control = colour("var(--raised)");
  const fills = {
    [control]: "control",
    [colour("var(--native-messageAction)")]: "accent",
    [colour("light-dark(#c10007, #a4161a)")]: "destructive",
  };
  const line = colour("var(--line)");
  const muted = colour("var(--muted)");
  const ground0 = colour("var(--bg)");
  probe.remove();
  const visible = (element) => {
    if (!element.checkVisibility({ visibilityProperty: true })) return false;
    const box = element.getBoundingClientRect();
    // The rows over the list of pull requests are those of every page with rows, and held by their check
    return box.width > 1 && box.height > 1 && !element.closest(".board-sr, .td-sr, .mcx-recording, .mcx-findings");
  };
  const radii = (style, box) =>
    ["TopLeft", "TopRight", "BottomRight", "BottomLeft"].map((corner) => {
      const [value] = style[`border${corner}Radius`].split(" ");
      return value.endsWith("%") ? (parseFloat(value) / 100) * Math.min(box.width, box.height) : parseFloat(value);
    });
  const isPill = (style, box) => radii(style, box).every((r) => r >= Math.min(box.width, box.height) / 2 - 0.5);
  const textOf = (style) => `${parseFloat(style.fontSize)}/${parseFloat(style.lineHeight)} ${style.fontWeight}`;

  // Text: 18/24 medium, 14/20, 13/20 and 12/20, regular or medium.
  const allowed = /^(18\/24 500|(14|13|12)\/20 (400|500))$/;
  const walker = document.createTreeWalker(root, NodeFilter.SHOW_TEXT);
  const seen = new Set();
  while (walker.nextNode()) {
    const element = walker.currentNode.parentElement;
    if (!walker.currentNode.data.trim() || seen.has(element) || !visible(element)) continue;
    seen.add(element);
    const text = textOf(getComputedStyle(element));
    // A count beside a bar button's word, such as a tab's, is small print of its own. A task's title on the board is
    // as large as the words in the search over it, over two lines.
    if (!allowed.test(text) && !(element.matches(".panel-bar-button small") && text === "11/20 500") && !(element.matches(".board-card-title") && text === "13/19 400")) fail("text", text, element);
  }

  // Controls: a bar's button or tab, a Button, an Icon button, an Inline icon button, a field; or a menu item, a row
  // or a link, which are not drawn as controls.
  const controls = [...root.querySelectorAll("button, a[href], input, textarea, select, summary, [role=button]")];
  const shown = controls.filter(visible);
  for (const element of shown) {
    const style = getComputedStyle(element);
    const box = element.getBoundingClientRect();
    const size = `${round(box.width)}×${round(box.height)}`;
    const bordered = parseFloat(style.borderTopWidth) > 0 && !clear(style.borderTopColor);
    // An open menu keeps its button's hover fill, which is no fill of its own.
    const filled = !clear(style.backgroundColor) && (bordered || element.ariaExpanded !== "true");
    const words = element.innerText?.trim();
    const icons = [...element.querySelectorAll("svg")].filter(visible);
    const inMenu = element.closest("[popover]:not([role=dialog])");
    if (element.matches("input[type=checkbox], input[type=radio], select")) {
      if (style.appearance !== "none") fail("control", `native ${element.type}`, element);
      continue;
    }
    if (element.matches("input, textarea")) {
      const field = bordered ? element : (element.closest("label") ?? element);
      const inBar = element.closest(".panel-bar-field");
      const outer = getComputedStyle(field);
      const area = field.getBoundingClientRect();
      const want = element.matches("textarea")
        ? { text: "14/20 400", shape: radii(outer, area).every((r) => r === 12) }
        : inBar
          ? { text: "13/20 400", shape: radii(outer, area).every((r) => r === 10) && round(area.height) === 28 }
          : { text: "13/20 400", shape: isPill(outer, area) && round(area.height) === 32 };
      if (
        !want.shape ||
        parseFloat(outer.borderTopWidth) !== 1 ||
        outer.backgroundColor !== control ||
        textOf(style) !== want.text
      )
        fail(
          "control",
          `field ${round(area.height)}px high, ${round(radii(outer, area)[0])}px radius, ${outer.borderTopWidth} border, ${fills[outer.backgroundColor] ?? "no control"} fill, ${textOf(style)}`,
          element,
        );
      continue;
    }
    if (inMenu) {
      if (round(box.height) !== 28 || radii(style, box).some((r) => r !== 8) || bordered || !textOf(style).startsWith("13/20 400"))
        fail("menu", `item ${round(box.height)}px high, ${round(radii(style, box)[0])}px radius, ${textOf(style)}`, element);
      continue;
    }
    // An underlined tab: as high as its row, without corners or a fill, and the chosen one has its 2px line.
    if (element.matches(".panel-bar-tabs[data-underline] > .panel-bar-button")) {
      const line = getComputedStyle(element, "::after");
      const chosen = element.ariaSelected === "true";
      if (
        bordered ||
        (filled && !element.matches(":hover")) ||
        round(box.height) !== 37 ||
        radii(style, box).some((r) => r !== 0) ||
        textOf(style) !== "13/20 500" ||
        (chosen ? line.height !== "2px" || line.content === "none" : line.content !== "none")
      )
        fail("control", `underlined tab ${size}, ${textOf(style)}, ${chosen ? "chosen" : "at rest"}`, element);
      continue;
    }
    // A bar's button: 24px in a container, 28px on the bar itself, without a line or a fill until it is
    // pressed, open or chosen. Only the main action is filled at rest; on hold it looks like a container.
    if (element.matches(".panel-bar-button")) {
      const main = element.hasAttribute("data-primary");
      const high = !main && element.closest(".panel-bar-group, .panel-bar-field") ? 24 : 28;
      const off = element.ariaDisabled === "true";
      const on = element.matches("[aria-pressed=true], [aria-expanded=true], [aria-selected=true], [data-on=true], :hover");
      const icon = icons[0]?.getBoundingClientRect().width;
      const look = main
        ? fills[style.backgroundColor] === (off ? "control" : "accent")
        : !bordered && (on || !filled) && (element.ariaSelected !== "true" || filled);
      if (
        !look ||
        round(box.height) !== high ||
        radii(style, box).some((r) => r !== (high === 24 ? 8 : 10)) ||
        (!words && !main && round(box.width) !== high) ||
        (words && textOf(style) !== "13/20 500") ||
        (icon && icon !== 16)
      )
        fail(
          "control",
          `${element.role === "tab" ? "tab" : main ? "main action" : "bar button"} ${size}, ${round(radii(style, box)[0])}px radius, ${textOf(style)}, ${fills[style.backgroundColor] ?? (filled ? "a" : "no")} fill${icon ? `, ${icon}px icon` : ""}`,
          element,
        );
      continue;
    }
    // Below 720px the section menu's button stands in a container of its own.
    if (element.closest(".mc-bar-sections")) {
      if (size !== "24×24" || radii(style, box).some((r) => r !== 8) || bordered || icons[0]?.getBoundingClientRect().width !== 16)
        fail("control", `section menu button ${size}`, element);
      continue;
    }
    if (element.closest("nav[aria-label='Mission Control']")) {
      if (round(box.height) !== 32 || radii(style, box).some((r) => r !== 10)) fail("control", `navigation row ${size}`, element);
      continue;
    }
    // A row fills its list, or it is a card; its words start at the left. A card's own button fills all of its inside.
    const parent = element.parentElement;
    const room = parent.getBoundingClientRect().width;
    const isCard = element.matches(".board-card-open") && !bordered && !filled && Math.abs(room - 2 * parseFloat(getComputedStyle(parent).paddingLeft) - box.width) < 1;
    const isRow =
      isCard ||
      (!element.closest("dd, nav[aria-label=Breadcrumb]") &&
        !bordered &&
        ["left", "start"].includes(style.textAlign) &&
        ((box.width >= 160 && box.width >= room * 0.9) || box.height >= 100));
    if (isRow) {
      if (radii(style, box).some((r) => r !== 0 && r !== 10)) fail("control", `row with a ${round(radii(style, box)[0])}px radius`, element);
      continue;
    }
    if (bordered || filled) {
      const icon = icons[0]?.getBoundingClientRect().width;
      const facts = `${words ? round(box.height) + "px high" : size}, ${isPill(style, box) ? "pill" : round(radii(style, box)[0]) + "px radius"}, ${style.borderTopWidth} border, ${fills[style.backgroundColor] ?? "other"} fill`;
      const fill = fills[style.backgroundColor];
      const edge = fill === "control" ? style.borderTopColor === line : clear(style.borderTopColor);
      // A Button is a 32px pill. On a detail page and in a bar it is as high as the containers there,
      // with their corners.
      // What a popover holds is not part of the bar it opens from.
      const inBar = element.closest(".panel-bar, .mc-crumbs, .mc-bar") && !element.closest("[popover]");
      const corner = inBar || element.closest(".mc-detail, .mcx") ? 10 : 0;
      const tall = corner ? 28 : 32;
      const shaped = corner ? radii(style, box).every((r) => r === corner) : isPill(style, box);
      const frame = shaped && parseFloat(style.borderTopWidth) === 1 && fill && edge;
      if (words) {
        if (!frame || round(box.height) !== tall || textOf(style) !== "13/20 500" || (icon && icon !== 14))
          fail("control", `text button ${facts}, ${textOf(style)}${icon ? `, ${icon}px icon` : ""}`, element);
      } else if (!frame || size !== `${tall}×${tall}` || (icon && icon !== 16) || fill !== "control")
        fail("control", `icon button ${facts}${icon ? `, ${icon}px icon` : ""}`, element);
      continue;
    }
    // A stage of the delivery line drops its word when the line is narrow, never its icon.
    if (element.matches("[role=checkbox]")) {
      if (size !== "24×24" || !isPill(style, box)) fail("control", `checkbox ${size}`, element);
      continue;
    }
    if (!words && !element.closest("[aria-label=Delivery]")) {
      const icon = icons[0]?.getBoundingClientRect().width;
      if (size !== "24×24" || !isPill(style, box) || icon !== 14 || (element.ariaExpanded !== "true" && getComputedStyle(icons[0]).color !== muted))
        fail("control", `bare icon ${size}, ${icon}px icon: neither an Icon button nor an Inline icon button`, element);
      continue;
    }
    // What is left is a link: words without a box.
    const high = element.closest("nav[aria-label=Breadcrumb]") ? 28 : 24;
    if (box.height > high && !element.closest("[data-prose]")) fail("control", `text button without a border or a fill, ${round(box.height)}px high`, element);
  }

  // A bar's containers: a group of controls, a selector or a search.
  for (const element of root.querySelectorAll(".panel-bar-group, .panel-bar-field, .mc-bar-sections")) {
    if (!visible(element) || element.closest("[popover]")) continue;
    const style = getComputedStyle(element);
    const box = element.getBoundingClientRect();
    if (
      round(box.height) !== 28 ||
      radii(style, box).some((r) => r !== 10) ||
      style.borderTopWidth !== "1px" ||
      style.borderTopColor !== line ||
      style.backgroundColor !== control
    )
      fail("control", `container ${round(box.height)}px high, ${round(radii(style, box)[0])}px radius, ${style.borderTopWidth} border`, element);
  }

  // Every page's top bar is a panel's bar with its line, so nothing jumps from page to page: what it holds is
  // 28px high and stands 4px from its edges. A narrow list has two rows, 4px from each other, and so has a board
  // where its search would be less than 160px wide beside the filters. A breadcrumb's
  // link reaches 4px past its word, which starts 12px in.
  for (const bar of root.querySelectorAll(".mc-bar, .mc-crumbs, .task-board > .panel-bar, .pr-list-tools")) {
    if (!visible(bar)) continue;
    const box = bar.getBoundingClientRect();
    const beside = bar.querySelector(".board-filters");
    const rows = bar.matches(".pr-list-tools") ? (root.querySelector(".pr-list").clientWidth < 520 ? 2 : 1) : beside && beside.getBoundingClientRect().width + 172 > box.width ? 2 : 1;
    if (beside && bar.querySelector(".panel-bar-field").getBoundingClientRect().width < 160) fail("toolbar", "the search is less than 160px wide", bar);
    if (round(box.height) !== 5 + rows * 32) fail("toolbar", `the page's bar is ${round(box.height)}px high, not ${5 + rows * 32}px`, bar);
    const held = [...bar.querySelectorAll(".panel-bar-group, .panel-bar-field, .mc-bar-sections, .mc-connection > button, .mc-trail > a")]
      .filter((element) => visible(element) && !element.closest("[popover]"));
    if (!held.length) fail("toolbar", "the page's bar holds nothing", bar);
    for (const element of held) {
      const { top, height } = element.getBoundingClientRect();
      if (round(height) !== 28 || round(top - box.top - 4) % 32 !== 0) fail("toolbar", `${round(height)}px high, ${round(top - box.top)}px under the top of the page's bar`, element);
    }
    const start = round(Math.min(...held.map((element) => element.getBoundingClientRect().left)) - box.left);
    if (start !== (bar.matches(".mc-crumbs") ? 8 : 4)) fail("toolbar", `the page's bar starts ${start}px in`, bar);
    const end = round(box.right - Math.max(...held.map((element) => element.getBoundingClientRect().right)));
    if (bar.matches(".panel-bar") && end !== 4) fail("toolbar", `the page's bar ends ${end}px before the edge`, bar);
  }

  // Being live is normal, so nothing says it. Not being live shows once.
  for (const element of root.querySelectorAll("*"))
    if ((/^live( updates)?$/i.test(element.ariaLabel ?? "") || (!element.children.length && /^live$/i.test(element.textContent.trim()))) && visible(element))
      fail("live", "says that it is live", element);
  const states = [...root.querySelectorAll("[role=status] > button")].filter(visible).map((button) => button.innerText.trim());
  const expected = { reconnecting: "Reconnecting", offline: "Offline · 2m old" }[view.connection] ?? "";
  if (states.join() !== expected) fail("live", `connection says "${states.join()}", not "${expected}"`, page);

  // The words of a state on its solid colour can be read.
  const canvas = new OffscreenCanvas(1, 1).getContext("2d", { willReadFrequently: true });
  const light = (value) => {
    canvas.fillStyle = value;
    canvas.fillRect(0, 0, 1, 1);
    const [r, g, b] = [...canvas.getImageData(0, 0, 1, 1).data].map((c) => (c / 255 <= 0.04045 ? c / 255 / 12.92 : ((c / 255 + 0.055) / 1.055) ** 2.4));
    return 0.2126 * r + 0.7152 * g + 0.0722 * b;
  };
  /** A colour that lets some of the page through, as it looks on the page. */
  const over = (value) => {
    light(ground0);
    return light(value);
  };
  const ground = light(ground0);
  for (const element of root.querySelectorAll("dd span")) {
    const { backgroundColor, color } = getComputedStyle(element);
    if (clear(backgroundColor) || backgroundColor === control || !visible(element)) continue;
    const [a, b] = [over(backgroundColor), light(color)].sort((x, y) => y - x);
    if ((a + 0.05) / (b + 0.05) < 4.5) fail("contrast", `${round((a + 0.05) / (b + 0.05))}:1`, element);
  }

  // A fill without a border must be seen on the page behind it.
  for (const element of page.querySelectorAll("dd span, code")) {
    const style = getComputedStyle(element);
    if (clear(style.backgroundColor) || parseFloat(style.borderTopWidth) || !visible(element)) continue;
    const fill = over(style.backgroundColor);
    const ratio = (Math.max(fill, ground) + 0.05) / (Math.min(fill, ground) + 0.05);
    if (ratio < 1.08) fail("contrast", `a fill that is hardly there (${round(ratio)}:1)`, element);
  }
  // A quiet word is cut to something, or it is gone: never to its dot.
  for (const element of page.querySelectorAll("dd span"))
    if (visible(element) && !element.children.length && element.textContent.trim().startsWith("·") && element.getBoundingClientRect().y < element.parentElement.getBoundingClientRect().bottom && element.scrollWidth > element.clientWidth + 1 && element.clientWidth < 32)
      fail("cut", `"${element.textContent.trim().slice(0, 20)}" is cut to ${element.clientWidth}px`, element);
  // Every line of a row's title starts where the first one does.
  for (const title of page.querySelectorAll(".mc-row-title")) {
    if (!visible(title)) continue;
    const range = document.createRange();
    range.selectNodeContents(title);
    const start = title.getBoundingClientRect().x;
    const lines = [];
    for (const rect of [...range.getClientRects()].filter((rect) => rect.width > 1)) {
      const middle = rect.y + rect.height / 2;
      const line = lines.find((other) => Math.abs(other.middle - middle) < 8);
      if (line) line.x = Math.min(line.x, rect.x);
      else lines.push({ middle, x: rect.x });
    }
    for (const { x } of lines) if (x - start > 1) fail("column", `a line of a title starts ${round(x - start)}px in`, title);
  }

  // The words of a state, each with the colour it says it in: its own, its pill's, or its icon's.
  const family = (value) => {
    canvas.fillStyle = value;
    canvas.fillRect(0, 0, 1, 1);
    const [r, g, b] = canvas.getImageData(0, 0, 1, 1).data;
    const [high, low] = [Math.max(r, g, b), Math.min(r, g, b)];
    if (high - low < 40) return "grey";
    const hue = ((high === r ? (g - b) / (high - low) : high === g ? 2 + (b - r) / (high - low) : 4 + (r - g) / (high - low)) * 60 + 360) % 360;
    return hue < 12 || hue > 330 ? "red" : hue < 70 ? "amber" : hue < 180 ? "green" : hue < 245 ? "blue" : "purple";
  };
  const said = [];
  const words = document.createTreeWalker(page, NodeFilter.SHOW_TEXT);
  while (words.nextNode()) {
    const [heard] = words.currentNode.data.trim().toLowerCase().replace(/^[\d/]+ /, "").split(" · ");
    // The overview's word for the same state.
    const word = heard === "failures" ? "failed" : heard;
    const element = words.currentNode.parentElement;
    if (!(word in tones) || !visible(element) || element.closest("header, h2, [role=tab], [popover], [data-prose], .mc-crumbs, .board-card-open")) continue;
    const own = getComputedStyle(element);
    const row = element.closest("li, dd");
    if (!row || element.closest("button")?.matches(".lab-button")) continue;
    const icon = [...row.querySelectorAll("[data-glyph] svg")]
      .filter((svg) => svg.compareDocumentPosition(words.currentNode) & Node.DOCUMENT_POSITION_FOLLOWING && STATE_GLYPHS.has(svg.closest("[data-glyph]").dataset.glyph))
      .at(-1);
    // On a list the mark's badge is the pull request's state, not its review's.
    const badge = icon?.closest("[aria-label]")?.ariaLabel?.toLowerCase();
    const speaks = icon && (view.kind === "detail" || badge === word);
    const solid = !clear(own.backgroundColor) && own.backgroundColor !== control;
    const tone = family(own.color) !== "grey" ? family(own.color) : solid ? family(own.backgroundColor) : speaks ? family(getComputedStyle(icon).fill) : "grey";
    said.push([word, tone, nameOf(element)]);
    // An icon that belongs to the word has its colour.
    const beside = element.querySelector(":scope > [data-glyph] svg");
    if (beside && getComputedStyle(beside).color !== own.color) fail("state colour", `the icon before "${heard}" has another colour`, element);
  }

  // Beside the title: Open in browser, the one thing to do now, "⋯". Nothing else, in that order.
  const heading = page.querySelector("h2");
  if (view.main !== undefined && heading) {
    const beside = [...heading.parentElement.querySelectorAll("button")].filter((button) => visible(button) && !button.closest("[popover]"));
    const names = beside.map((button) => button.ariaLabel ?? button.innerText.trim());
    const wide = page.clientWidth >= 560;
    if (view.page === "pull-requests") {
      const [open] = beside;
      if (names[0] !== "Open in browser" || !!open.innerText.trim() !== wide || (!wide && !open.dataset.tip))
        fail("actions", `first action is "${names[0]}"${wide ? " without its word" : ""}`, heading);
      names.shift();
      beside.shift();
    }
    const [main] = beside;
    if (view.main) {
      if (!names[0]?.startsWith(view.main)) fail("actions", `main action is "${names[0]}", not "${view.main}"`, heading);
      else {
        const off = main.ariaDisabled === "true";
        const fill = fills[getComputedStyle(main).backgroundColor];
        if (fill !== (off ? "control" : "accent")) fail("actions", `main action has ${fill ?? "another"} fill`, main);
        if (off && !main.dataset.tip) fail("actions", "main action is off and does not say why", main);
      }
      names.shift();
    }
    if (names.length > 1 || (names[0] && !names[0].endsWith(" actions"))) fail("actions", `also beside the title: ${names.join(", ")}`, heading);
  }
  for (const item of root.querySelectorAll("[role=menu][aria-label='Pull request actions']:popover-open button"))
    if (!/^(Remove from queue|Convert to draft|Turn (on|off) auto-merge|Request reviewers|Add labels|Close pull request|Revert…|Delete branch)$/.test(item.innerText.trim()))
      fail("actions", `"${item.innerText.trim()}" is in the menu`, item);

  // Focus: one line, on the control that shows its shape.
  const focused = document.activeElement;
  if (focused?.matches("label > input") && root.contains(focused) && getComputedStyle(focused).outlineStyle !== "none")
    fail("control", "field with a second focus line inside it", focused);

  // Menus: one look, and never two beside each other.
  for (const menu of root.querySelectorAll("[popover]:popover-open:has(button), [role=menu]:not([popover])")) {
    if (!visible(menu)) continue;
    const style = getComputedStyle(menu);
    const box = menu.getBoundingClientRect();
    if (radii(style, box).some((r) => r !== 12) || style.borderTopWidth !== "1px" || !menu.matches("[popover]"))
      fail("menu", `menu with a ${round(radii(style, box)[0])}px radius${menu.matches("[popover]") ? "" : ", not a popover"}`, menu);
  }
  const openers = shown.filter((element) => element.matches("[aria-haspopup=menu], [popovertarget]:not([aria-haspopup=dialog])") && !element.closest("[popover]"));
  for (const first of openers)
    for (const second of openers) {
      const a = first.getBoundingClientRect();
      const b = second.getBoundingClientRect();
      if (first !== second && Math.abs(a.y - b.y) < 6 && b.left >= a.left && b.left - a.right <= 16)
        fail("two menus", `beside "${nameOf(second)}"`, first);
    }

  // The board's lanes stand as the containers of the bar do: 4px from the statistics, the edges and each other.
  const board = root.querySelector(".board-lanes");
  if (board && visible(board)) {
    const edge = board.getBoundingClientRect();
    const lanes = [...board.querySelectorAll("section")].map((lane) => lane.getBoundingClientRect());
    const gaps = [lanes[0].left - edge.left + board.scrollLeft, lanes[0].top - edge.top, edge.bottom - lanes[0].bottom, ...lanes.slice(1).map((lane, i) => lane.left - lanes[i].right)];
    if (gaps.some((gap) => round(gap) !== 4)) fail("board", `gaps around the lanes: ${gaps.map(round).join(", ")}px, not 4px`, board);
    // One left line per column: the project's marks, the lane's title and its tasks', and the insights' over them. In
    // the first it is the drawn edge of the magnifier in the bar, 2/16 into its box. With as many insights in a row as
    // there are lanes, and room for all lanes, they follow in every column; otherwise in the first.
    // A letter is drawn about 0.055em into its box, so the box starts that much before the line.
    const start = (element) => {
      const words = document.createRange();
      words.selectNodeContents(element);
      return words.getBoundingClientRect().left + 0.055 * parseFloat(getComputedStyle(element.parentElement ?? element).fontSize);
    };
    const magnifier = root.querySelector(".task-board .panel-bar-field > .icon").getBoundingClientRect();
    const cells = [...root.querySelectorAll(".board-insights-grid > button")];
    const inRow = cells.filter((cell) => cell.offsetTop === cells[0].offsetTop).length;
    const all = inRow === lanes.length && board.scrollWidth <= board.clientWidth;
    for (const [i, lane] of [...board.querySelectorAll("section")].entries()) {
      const card = lane.querySelector(".board-card");
      const line = card ? card.querySelector(".mark").getBoundingClientRect().left : lanes[i].left + 12;
      if (i === 0 && Math.abs(line - magnifier.left - magnifier.width / 8) > 0.5) fail("board", `the first column starts ${round(line - magnifier.left - magnifier.width / 8)}px from the search's icon`, lane);
      const over = i === 0 || all ? cells.filter((_, at) => at % inRow === i).flatMap((cell) => [cell.querySelector(".board-metric-label"), cell.querySelector("strong")]) : [];
      const size = getComputedStyle(root.querySelector(".task-board .panel-bar-field input")).fontSize;
      for (const name of [lane.querySelector("header"), ...lane.querySelectorAll(".board-card-title"), ...(i === 0 ? root.querySelectorAll(".board-metric-label") : [])])
        if (getComputedStyle(name).fontSize !== size) fail("board", `a name of ${getComputedStyle(name).fontSize}, not ${size} as the search`, name);
      const own = [lane.querySelector("header").firstChild, ...[...lane.querySelectorAll(".board-card-title, .board-card-meta")].map((words) => words.firstChild)];
      for (const words of [...own, ...over.map((element) => element.firstChild)])
        if (words && visible(words.parentElement) && Math.abs(start(words) - line) > 0.5) fail("board", `starts ${round(start(words) - line)}px from its column's line`, words.parentElement);
    }
  }

  // Radii: pills and circles, 8px, 12px; 10px for a bar's containers, what is as high as they are, rows,
  // links, a detail page's buttons and the board's lanes, which run parallel to the panel's corners, with the cards
  // that fill them.
  const tens =
    ".panel-bar-group, .panel-bar-field, .mc-bar-sections, .panel-bar-button, .mc-connection > .lab-button, .mc-detail .lab-button, .mc-detail .lab-icon-button, .mcx .lab-button, .mc-row, .mc-nav-group button, .mc-trail > a, .mc-property-link, .board-lanes > section, .board-card";
  for (const element of root.querySelectorAll("*")) {
    if (element instanceof SVGElement) continue;
    const style = getComputedStyle(element);
    if ((style.borderTopLeftRadius === "0px" && style.borderBottomRightRadius === "0px") || !visible(element)) continue;
    const box = element.getBoundingClientRect();
    if (!isPill(style, box) && radii(style, box).some((r) => r !== 0 && r !== 8 && r !== 12 && !(r === 10 && element.matches(tens))))
      fail("radius", `${round(Math.max(...radii(style, box)))}px`, element);
  }

  // Icons. The drawn shape is the bounds of the path itself, put through the matrix that draws it.
  const STATE = STATE_GLYPHS;
  const paths = (window.__shapes ??= new Map());
  const shapeOf = (svg, glyph) => {
    if (!paths.has(glyph)) {
      const points = [];
      for (const path of svg.querySelectorAll("path, circle, rect")) {
        const length = path.getTotalLength();
        for (let i = 0; i <= 1500; i++) {
          const { x, y } = path.getPointAtLength((length * i) / 1500);
          points.push([x, y]);
        }
      }
      // Only the outermost point in each direction can touch the bounds, however far it is turned.
      const outer = Array.from({ length: 720 }, (_, i) => {
        const [dx, dy] = [Math.cos((i * Math.PI) / 360), Math.sin((i * Math.PI) / 360)];
        return points.reduce((best, point) => (point[0] * dx + point[1] * dy > best[0] * dx + best[1] * dy ? point : best));
      });
      paths.set(glyph, [...new Set(outer)]);
    }
    return paths.get(glyph);
  };
  const drawn = (svg, glyph) => {
    const m = svg.getScreenCTM();
    const turn = new DOMMatrix([m.a, m.b, m.c, m.d, m.e, m.f]);
    let [left, top, right, bottom] = [Infinity, Infinity, -Infinity, -Infinity];
    for (const [x, y] of shapeOf(svg, glyph)) {
      const px = turn.a * x + turn.c * y + turn.e;
      const py = turn.b * x + turn.d * y + turn.f;
      left = Math.min(left, px);
      right = Math.max(right, px);
      top = Math.min(top, py);
      bottom = Math.max(bottom, py);
    }
    return { side: Math.max(right - left, bottom - top), x: (left + right) / 2, y: (top + bottom) / 2 };
  };
  const columns = new Map();
  const place = (key, axis, at, element) => {
    if (!columns.has(key)) columns.set(key, []);
    columns.get(key).push({ axis, at, element });
  };
  const counts = { state: 0, label: 0, running: 0 };
  const table = {};
  const starts = new Set();
  for (const svg of page.querySelectorAll("[data-glyph] svg")) {
    if (!visible(svg)) continue;
    const { glyph } = svg.closest("[data-glyph]").dataset;
    const owner = svg.closest("button, a");
    const ownerStyle = owner && getComputedStyle(owner);
    const boxed =
      owner && (!clear(ownerStyle.backgroundColor) || (parseFloat(ownerStyle.borderTopWidth) > 0 && !clear(ownerStyle.borderTopColor)));
    // An icon of a button, a menu, a field or an empty page is not a state.
    const inRow = owner && owner.getBoundingClientRect().width >= 160;
    if (svg.closest("[popover], [role=menu], label, .lab-empty, .panel-bar") || (boxed && !inRow) || (owner && !owner.innerText.trim())) continue;
    const isLabel = svg.closest("dt") !== null;
    if (!isLabel && !STATE.has(glyph)) continue;
    const animations = svg.closest("[data-glyph]").getAnimations({ subtree: true });
    const running = glyph === "circle-dashed-dot";
    // Measured at rest: a turning shape is as large as at its start.
    const saved = animations.map((animation) => animation.startTime);
    for (const animation of animations) animation.currentTime = 0;
    const shape = drawn(svg, glyph);
    let wobble = 0;
    // They all turn by one rule, so one of them is watched through its turn.
    if (running && !counts.running)
      for (const at of [1000, 2500, 4000, 6700]) {
        for (const animation of animations) animation.currentTime = at;
        const turned = drawn(svg, glyph);
        wobble = Math.max(wobble, Math.hypot(turned.x - shape.x, turned.y - shape.y));
      }
    animations.forEach((animation, i) => (animation.startTime = saved[i]));
    const want = view.kind === "list" ? 9 : 12;
    const what = isLabel ? "label icon" : "state icon";
    counts[isLabel ? "label" : "state"]++;
    table[`${glyph}${isLabel ? " (label)" : ""}`] = round(shape.side);
    if (!isLabel && glyph === "check") fail("icon", "bare check: passed is the check-circle", svg.closest("[data-glyph]"));
    if (Math.abs(shape.side - want) > 0.1) fail("icon size", `${what} ${glyph} is ${round(shape.side)}px, not ${want}px`, svg.closest("[data-glyph]"));
    const turning = animations.filter((animation) => animation.animationName === "working-turn");
    if (running) {
      counts.running++;
      const [turn] = turning;
      const timing = turn?.effect.getComputedTiming();
      if (view.still ? turning.length : !turn || turn.playState !== "running" || timing.duration !== 8000 || timing.iterations !== Infinity)
        fail("motion", view.still ? "running icon turns under reduced motion" : "running icon stands still", svg.closest("[data-glyph]"));
      if (turn) starts.add(Math.round(turn.startTime ?? -1));
      if (wobble > 0.1) fail("motion", `running icon wobbles by ${round(wobble)}px`, svg.closest("[data-glyph]"));
    } else if (animations.length) fail("motion", `${glyph} moves`, svg.closest("[data-glyph]"));
    // Columns: everything that starts a row stands on one line with the property icons.
    const list = svg.closest("ul, ol");
    const content = page.querySelector("[role=tablist]")?.getBoundingClientRect();
    if (view.kind === "list") {
      const card = svg.closest(".board-card, li");
      if (card && svg.closest(".mark-wrap, [class*=mark]")) {
        const box = card.getBoundingClientRect();
        place("badges", "x", shape.x - box.x, svg);
      }
    } else if (isLabel) place("first column", "x", shape.x, svg);
    else if (svg.closest("dd")) {
      if (svg.closest("dd").querySelector("svg") === svg) place("values", "x", shape.x, svg);
    } else if (svg.closest("[aria-label=Delivery]")) {
      place(`delivery line ${[...root.querySelectorAll("[aria-label=Delivery] ol")].indexOf(list)}`, "y", shape.y, svg);
      if (list.querySelector("svg") === svg) place("first column", "x", shape.x, svg);
    } else if (list && content) {
      // Icons at a row's end stand before their words, which end on one line instead.
      if (shape.x - content.x < 60) place("first column", "x", shape.x, svg);
    }
  }
  if (starts.size > 1) fail("motion", "running icons are not in step", page);
  for (const [key, icons] of columns) {
    const middle = icons.map((icon) => icon.at).sort((a, b) => a - b)[Math.floor(icons.length / 2)];
    for (const icon of icons)
      if (Math.abs(icon.at - middle) > 0.25)
        fail("column", `${key}: ${round(icon.at - middle)}px off`, icon.element.closest("[data-glyph]"));
  }

  // Detail pages: toolbars, right edge, rows and counters.
  const facts = {};
  const tabs = page.querySelector("[role=tablist]");
  if (view.kind === "detail" && tabs) {
    const strip = tabs.getBoundingClientRect();
    const detail = page.querySelector(".mc-detail");
    const edges = detail.getBoundingClientRect();
    // Words end 12px from the page's edge, containers 4px, as in every bar.
    const right = edges.right - 12;
    const content = page.querySelector(".mc-detail-content");
    const tool = [...content.querySelectorAll("button")].find((button) => /^(filter|show changed file)/i.test(button.ariaLabel ?? "") && visible(button));
    if (tool) {
      const box = tool.getBoundingClientRect();
      const texts = document.createTreeWalker(content, NodeFilter.SHOW_TEXT);
      texts.nextNode();
      const range = document.createRange();
      range.selectNodeContents(texts.currentNode.parentElement);
      const text = range.getBoundingClientRect();
      facts.toolbar = `button ${round(box.y - strip.bottom)}px below the tabs, ${round(box.height)}px high; text ${round(text.x - strip.x)}px in, ${round(text.y - strip.bottom)}px down`;
      facts.toolbarAt = nameOf(tool);
      // All of a tab's buttons stand in that one row; only a form has its own.
      const middle = box.y + box.height / 2;
      for (const button of content.querySelectorAll("button")) {
        const { y, height } = button.getBoundingClientRect();
        if (visible(button) && parseFloat(getComputedStyle(button).borderTopWidth) && !button.closest("form, [popover]") && Math.abs(y + height / 2 - middle) > 0.5)
          fail("toolbar", `button ${round(y + height / 2 - middle)}px under the tab's toolbar`, button);
      }
    }
    // The open file's head names it once more, as a diff's does.
    const paths = [...content.querySelectorAll("[data-tip]")].filter((element) => visible(element) && element.dataset.tip.includes("/") && element.textContent === element.dataset.tip && !element.closest(".mc-file-head"));
    for (const path of paths)
      if (paths.find((other) => other.dataset.tip === path.dataset.tip) !== path) fail("twice", "a file's name stands twice on the tab", path);
    const ends = [page.querySelector("button[aria-label$=' actions']"), tool, ...content.querySelectorAll("time, .mc-row-end")];
    for (const end of ends) {
      if (!end || !visible(end)) continue;
      // The words themselves: a box can reach the edge while its words do not.
      const words = document.createRange();
      words.selectNodeContents(end);
      // A button in a container ends where its container does.
      const shape = end.closest(".panel-bar-group") ?? (end.matches("button") ? end : words);
      const off = shape.getBoundingClientRect().right - (shape === words ? right : edges.right - 4);
      if (Math.abs(off) > 0.5 && Math.abs(off) < 48) fail("right edge", `${round(off)}px from where ${shape === words ? "words" : "containers"} end`, end);
    }
    // One left line: the breadcrumb, the title, the properties' icons, the tabs' words and a toolbar's, 12px in.
    const starts = [page.querySelector(".mc-crumbs a"), page.querySelector("h2"), ...page.querySelectorAll("dl dt [data-glyph]"), tabs.querySelector("[role=tab]"), content.querySelector("[role=toolbar] .panel-bar-text")];
    for (const start of starts) {
      if (!start || !visible(start)) continue;
      // The letters: a title that can be edited has a box around them. An icon has none, and a wider box.
      const words = document.createRange();
      words.selectNodeContents(document.createTreeWalker(start, NodeFilter.SHOW_TEXT).nextNode() ?? start);
      const at = start.matches("[data-glyph]") ? start.getBoundingClientRect().left + (start.getBoundingClientRect().width - 12) / 2 : words.getBoundingClientRect().left;
      if (Math.abs(at - edges.left - 12) > 0.75) fail("left edge", `starts ${round(at - edges.left)}px from the page's edge, not 12px`, start);
    }
    // Words that do not fit end in an ellipsis on the inset, they do not run past it.
    for (const element of page.querySelectorAll("dd span, .mc-row span, [aria-label=Delivery] li")) {
      if (element.getBoundingClientRect().right <= right + 0.5 || element.closest("[popover]") || !visible(element)) continue;
      let cut = element.parentElement;
      while (cut !== page && (getComputedStyle(cut).overflowX === "visible" || cut.getBoundingClientRect().right > right + 0.5)) cut = cut.parentElement;
      if (cut === page) fail("right edge", "words run past the page's inset", element);
    }
    // A row with one line of text is 44px high, whatever it lists.
    for (const item of content.querySelectorAll("li, nav > button")) {
      const icon = item.querySelector("svg, img");
      if (!icon || !visible(item) || item.closest("[data-prose]") || item.closest("[popover], [role=menu]")) continue;
      const { height } = item.getBoundingClientRect();
      // The changed files are rows as in the Diff panel.
      const want = item.closest(".mc-code nav") ? 28 : 44;
      if (height < 56 && Math.abs(height - want) > 0.5) fail("row", `${round(height)}px high, not ${want}px`, item);
    }
    facts.tabs = [...tabs.querySelectorAll("[role=tab]")].map((tab) => {
      const count = tab.querySelector("small");
      const style = count && getComputedStyle(count);
      const number = document.createRange();
      if (count) number.selectNodeContents(count);
      const words = document.createRange();
      words.selectNodeContents(tab.firstChild);
      return {
        label: tab.firstChild.textContent.trim(),
        count: count?.innerText.trim() ?? "",
        style: count && [style.color === muted ? "muted" : style.color, textOf(style), style.fontVariantNumeric, `${Math.round(number.getBoundingClientRect().x - words.getBoundingClientRect().right)}px gap`].join(", "),
      };
    });
    const values = Object.fromEntries(
      [...page.querySelectorAll("dl > div")].map((row) => [row.querySelector("dt").textContent.trim(), row.querySelector("dd")]),
    );
    facts.checks = values.Checks?.querySelector("[data-tip]")?.dataset.tip.match(/^(\d+) of (\d+)/)?.slice(1).join("/") ?? "";
    facts.files = values.Changes?.textContent.match(/(\d+) files?/)?.[1] ?? "";
    facts.summary = content.innerText.split("\n")[0];
    facts.rows = content.querySelectorAll(".mc-row").length;
    facts.overflow = tabs.scrollWidth - tabs.clientWidth;
    const chosen = tabs.querySelector("[aria-selected=true]").getBoundingClientRect();
    facts.chosenInView = chosen.left >= strip.left - 0.5 && chosen.right <= strip.right + 0.5;
    facts.scrolls = getComputedStyle(tabs).overflowX;
    // Each tab is its words with 8px at each side, 8px from the next.
    const boxes = [...tabs.querySelectorAll("[role=tab]")].map((tab) => {
      // The letters, not the boxes around them.
      const letters = [];
      const texts = document.createTreeWalker(tab, NodeFilter.SHOW_TEXT);
      while (texts.nextNode()) {
        const range = document.createRange();
        range.selectNodeContents(texts.currentNode);
        letters.push(range.getBoundingClientRect());
      }
      return { tab, words: { x: letters[0].x, right: letters.at(-1).right }, box: tab.getBoundingClientRect() };
    });
    boxes.slice(1).forEach((next, k) => {
      const gap = next.box.x - boxes[k].box.right;
      if (Math.abs(gap - 8) > 0.5) fail("tabs", `${round(gap)}px after it, not 8px`, boxes[k].tab);
    });
    for (const { tab, words, box } of boxes)
      if (Math.abs(words.x - box.x - 8) > 0.5 || Math.abs(box.right - words.right - 8) > 0.5)
        fail("tabs", `${round(words.x - box.x)}px before its words and ${round(box.right - words.right)}px after, not 8px`, tab);
  }
  if (root.scrollWidth > root.clientWidth || page.scrollWidth > page.clientWidth) fail("overflow", "the page is wider than its panel", page);
  return { problems: problems.map(({ element, ...rest }) => rest), counts, table, facts, said, matched: problems.map((p) => p.element) };
}

/** Runs in the page: `audit` with the exceptions taken out. */
function run(view, exceptions, tones) {
  const { matched, problems, ...rest } = audit(view, tones);
  const excused = {};
  return JSON.stringify({
    ...rest,
    excused,
    problems: problems.filter((problem, i) => {
      const index = exceptions.findIndex((entry) => entry.rule === problem.rule && matched[i].closest(entry.selector));
      if (index >= 0) excused[index] = (excused[index] ?? 0) + 1;
      return index < 0;
    }),
  });
}

// ---- The browser -------------------------------------------------------------------------------

const chrome = [
  process.env.CHROME_PATH,
  process.env.AGENT_BROWSER_EXECUTABLE_PATH,
  "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
  "/usr/bin/google-chrome",
  "/usr/bin/chromium",
].find((path) => path && existsSync(path));
if (!chrome) {
  console.error("No Chrome found. Set CHROME_PATH.");
  process.exit(2);
}
const scratch = mkdtempSync(join(tmpdir(), "check-mission-control-"));
let server;
const [url, ...rest] = process.argv.slice(2);
let base = url?.startsWith("http") ? url : undefined;
const only = base || !url ? rest : [url, ...rest];
const configFile = fileURLToPath(new URL("../vite.config.ts", import.meta.url));
// A build of its own: nothing reloads under the run when a file changes, and no lab beside it is disturbed.
if (!base) {
  const { build, preview, createLogger } = await import("vite");
  const options = { configFile, base: "/", logLevel: "error", customLogger: createLogger("error"), build: { outDir: join(scratch, "dist"), chunkSizeWarningLimit: 100_000 } };
  await build(options);
  server = await preview({ ...options, preview: { host: "127.0.0.1", port: 0, strictPort: false } });
  base = `http://127.0.0.1:${server.httpServer.address().port}/`;
}
/** A fixture of the lab, loaded here rather than through the page, which a build does not allow. */
const fixture = async (name) => {
  const { runnerImport } = await import("vite");
  return (await runnerImport(fileURLToPath(new URL(`../src/mock/${name}.ts`, import.meta.url)))).module;
};
const browser = spawn(
  chrome,
  // Chrome ignores the address changes of a page beyond 200 in 10 seconds, and a quick run makes more: the last
  // item would stay and be checked as the next one.
  ["--headless", "--no-sandbox", "--disable-gpu", "--disable-ipc-flooding-protection", "--no-proxy-server", "--remote-debugging-port=0", `--user-data-dir=${join(scratch, "chrome")}`, "about:blank"],
  { stdio: ["ignore", "ignore", "pipe"] },
);
const socket = new WebSocket(
  await new Promise((resolve) => {
    let log = "";
    browser.stderr.on("data", (data) => {
      log += data;
      const found = /ws:\/\/\S+/.exec(log);
      if (found) resolve(found[0]);
    });
  }),
);
await new Promise((resolve) => (socket.onopen = resolve));
const waiting = new Map();
const crashes = [];
let lastId = 0;
socket.onmessage = ({ data }) => {
  const message = JSON.parse(data);
  if (message.id) {
    waiting.get(message.id)?.(message);
    waiting.delete(message.id);
  } else if (message.method === "Runtime.exceptionThrown")
    crashes.push(message.params.exceptionDetails.exception?.description ?? message.params.exceptionDetails.text);
  else if (message.method === "Runtime.consoleAPICalled" && message.params.type === "error")
    crashes.push(message.params.args.map((arg) => arg.value ?? arg.description).join(" "));
};
const send = (method, params = {}, sessionId) =>
  new Promise((resolve, reject) => {
    const id = ++lastId;
    waiting.set(id, (message) => (message.error ? reject(new Error(`${method}: ${message.error.message}`)) : resolve(message.result)));
    socket.send(JSON.stringify({ id, method, params, sessionId }));
  });
function stop(code) {
  socket.close();
  browser.once("exit", async () => {
    await server?.close();
    rmSync(scratch, { recursive: true, force: true, maxRetries: 5 });
    process.exit(code);
  });
  browser.kill();
}

/** One page of the lab that walks through views without loading again. */
async function openPage() {
  const { targetId } = await send("Target.createTarget", { url: "about:blank" });
  const { sessionId } = await send("Target.attachToTarget", { targetId, flatten: true });
  const call = (method, params) => send(method, params, sessionId);
  await call("Page.enable");
  await call("Runtime.enable");
  await call("Emulation.setFocusEmulationEnabled", { enabled: true });
  const evaluate = async (expression) => {
    const { result, exceptionDetails } = await call("Runtime.evaluate", { expression, awaitPromise: true, returnByValue: true });
    if (exceptionDetails) throw new Error(exceptionDetails.exception?.description ?? exceptionDetails.text);
    return result.value;
  };
  await call("Page.navigate", { url: `${base}?panel=mission-control` });
  for (let i = 0; i < 400 && !(await evaluate(`!!document.querySelector(".mc-page > *")`)); i++) await new Promise((r) => setTimeout(r, 100));
  await evaluate(`${audit}; ${run}; window.audit = audit; window.run = run;
    // React has rendered, and the size observers have answered.
    // Without the Mac's font Chrome may fall back to a monospace one; Arial has the usual widths.
    if (!navigator.platform.startsWith("Mac")) document.body.style.fontFamily = "'Liberation Sans', Arial, sans-serif";
    window.settle = () => new Promise((done) => setTimeout(() => requestAnimationFrame(() => setTimeout(done, 0)), 0));
    window.go = async (query) => {
      // Through the page of an unknown item, so nothing of the last view stays.
      for (const search of ["panel=mission-control&view=tasks&item=0", query]) {
        const target = new URL("?" + search, location.href).href;
        history.pushState(null, "", target);
        if (location.href !== target) throw new Error("the browser did not take the address ?" + search);
        dispatchEvent(new PopStateEvent("popstate"));
        await new Promise((done) => setTimeout(done, 0));
      }
      await settle();
    };
    window.press = async (label) => {
      const button = [...document.querySelectorAll(".mc-page button, .mc-bar button")].filter((b) => b.checkVisibility())
        // A tab also answers to its word without its count.
        .find((b) => b.ariaLabel === label || b.ariaLabel?.startsWith(label + ",") || b.innerText.trim() === label || (b.role === "tab" && b.firstChild.textContent.trim() === label));
      if (button) { button.click(); await settle(); }
      return !!button;
    }; 0`);
  return {
    evaluate,
    call,
    /** The width of the panel, not of the window around it. */
    async size(width) {
      await call("Emulation.setDeviceMetricsOverride", { width, height: 900, deviceScaleFactor: 1, mobile: false });
      await evaluate(`{
        const panel = document.querySelector(".desktop > .panel");
        panel.style.cssText = "position: fixed; inset: 0; z-index: 99; width: ${width}px; margin: 0";
        // The thread behind the panel takes no part in this.
        for (const other of panel.parentElement.children) if (other !== panel) other.style.display = "none";
        settle();
      }`);
    },
  };
}

// ---- The views ---------------------------------------------------------------------------------

const results = [];
const excused = {};
const explored = {};
const stuck = [];
const look = async (page, view) => {
  const result = JSON.parse(await page.evaluate(`run(${JSON.stringify(view)}, ${JSON.stringify(EXCEPTIONS)}, ${JSON.stringify(TONES)})`));
  for (const [index, count] of Object.entries(result.excused)) excused[index] = (excused[index] ?? 0) + count;
  results.push({ ...view, ...result });
  return result;
};
const query = (view, rest = "") => `panel=mission-control&view=${view}${rest}`;

/** A list page with its menus and with every notice it can show. */
async function visitList(page, { view, name, states, menus, searches }) {
  for (const [width, theme] of [[1500, ""], [500, "&theme=light"], [380, ""]]) {
    await page.size(width);
    for (const rest of states) {
      await page.evaluate(`go(${JSON.stringify(query(view, rest + theme))})`);
      await look(page, { kind: "list", name: `${name}${rest && ` ${rest.slice(1)}`}`, width });
    }
    await page.evaluate(`go(${JSON.stringify(query(view, theme))})`);
    for (const menu of menus)
      if (await page.evaluate(`press(${JSON.stringify(menu)})`)) {
        await look(page, { kind: "list", name: `${name}, "${menu}" open`, width });
        await page.evaluate(`document.querySelectorAll(":popover-open").forEach((menu) => menu.hidePopover()); press("Close insight")`);
      }
    // Typing: a filter in use, then nothing found.
    for (const text of searches) {
      await page.evaluate(`(async () => {
        const field = document.querySelector(".mc-page input");
        Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value").set.call(field, ${JSON.stringify(text)});
        field.dispatchEvent(new Event("input", { bubbles: true }));
        await settle();
      })()`);
      await look(page, { kind: "list", name: `${name}, searching "${text}"`, width });
    }
  }
}

/** An item with every tab, wide and narrow; then every menu, and every entry of its "⋯" menu. */
async function visitItem(page, { view, item, tabs, main }) {
  const at = (rest, theme = "") => `go(${JSON.stringify(query(view, `&item=${encodeURIComponent(item)}${rest}${theme}`))})`;
  const name = view === "tasks" ? `task ${item}` : item;
  for (const [width, theme] of [[1200, ""], [500, "&theme=light"], [360, ""]]) {
    await page.size(width);
    for (const tab of tabs) {
      await page.evaluate(at(`&section=${tab}`, theme));
      await page.evaluate(`document.querySelectorAll(".mc-page details").forEach((details) => (details.open = true)); settle()`);
      await look(page, { kind: "detail", page: view, item, tab, main, name: `${name}, ${tab}`, width });
      if (tab !== "code") continue;
      if (width === 1200 && (await page.evaluate(`press("Mark as viewed")`))) await look(page, { kind: "detail", page: view, item, tab, main, name: `${name}, ${tab}, viewed`, width });
      if (await page.evaluate(`press("Show changed file list")`)) await look(page, { kind: "detail", page: view, item, tab, main, name: `${name}, ${tab}, list closed`, width });
    }
  }
  await page.size(1200);
  for (const [tab, menus] of Object.entries({
    [tabs[0]]: ["Request reviewers", "Edit labels", "Add reaction", "Merge method"],
    checks: ["Filter checks"],
    timeline: ["Filter timeline", "Add reaction"],
  })) {
    if (!tabs.includes(tab)) continue;
    await page.evaluate(at(`&section=${tab}`));
    for (const menu of menus)
      if (await page.evaluate(`press(${JSON.stringify(menu)})`)) {
        await look(page, { kind: "detail", name: `${name}, "${menu}" open`, width: 1200 });
        await page.evaluate(`document.querySelectorAll(":popover-open").forEach((menu) => menu.hidePopover()); document.body.dispatchEvent(new PointerEvent("pointerdown", { bubbles: true })); settle()`);
      }
  }
  const actions = view === "tasks" ? "Task actions" : "Pull request actions";
  const entry = `[...document.querySelectorAll(".mc-page :popover-open button")]`;
  await page.evaluate(at(""));
  if (await page.evaluate(`press("${actions}")`)) await look(page, { kind: "detail", name: `${name}, "⋯" open`, width: 1200 });
  const entries = await page.evaluate(`${entry}.map((button) => button.querySelector("span")?.innerText ?? button.innerText)`);
  const steps = [
    ...entries.map((label) => [label, `press("${actions}").then(() => ${entry}.find((b) => (b.querySelector("span")?.innerText ?? b.innerText) === ${JSON.stringify(label)}).click()).then(settle)`]),
    ...(main ? [[main, `press(${JSON.stringify(main)})`]] : []),
  ];
  for (const [label, step] of steps) {
    // The same entry opens the same prompt on every item: two of each are enough.
    const seen = (explored[`${view} ${label}`] ??= []);
    if (seen.length === 2) continue;
    seen.push(item);
    await page.evaluate(at(""));
    await page.evaluate(step);
    await look(page, { kind: "detail", name: `${name}, ${label}`, width: 1200 });
    // A prompt: fill it in, look, confirm it, and look at what it says then.
    const confirmed = await page.evaluate(`(async () => {
      const prompt = document.querySelector(".mc-page [role=dialog]");
      if (!prompt) return false;
      const field = prompt.querySelector("textarea");
      if (field) {
        Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, "value").set.call(field, "Say why.");
        field.dispatchEvent(new Event("input", { bubbles: true }));
        await settle();
      }
      prompt.querySelector("[type=submit]").click();
      await settle();
      return true;
    })()`);
    // A prompt's own menu stays inside of it.
    if (confirmed) await look(page, { kind: "detail", name: `${name}, ${label}, confirmed`, width: 1200 });
  }
}

/** The outer shell around the panels: seen between them in both themes, and what stands on it can be read. */
async function visitShell(page) {
  const expect = expectations("shell");
  await page.size(1200);
  for (const [name, state, least] of [["light", "&theme=light", 1.1], ["dark", "", 1.1], ["today's light", "&theme=light&state.shell.panels=current", 1]]) {
    await page.evaluate(`go(${JSON.stringify(query("tasks", `${state}&state.shell.panel=normal`))})`);
    const [edge, worst] = await page.evaluate(`(async () => {
      const shell = document.querySelector(".desktop");
      const panel = shell.querySelector(":scope > .panel");
      const kept = [panel.style.cssText, ...[...shell.children].map((child) => child.style.display)];
      panel.style.cssText = "";
      for (const child of shell.children) child.style.display = "";
      await settle();
      const canvas = new OffscreenCanvas(1, 1).getContext("2d", { willReadFrequently: true });
      const light = (...layers) => {
        for (const colour of layers) { canvas.fillStyle = colour; canvas.fillRect(0, 0, 1, 1); }
        const [r, g, b] = [...canvas.getImageData(0, 0, 1, 1).data].map((c) => (c / 255 <= 0.04045 ? c / 255 / 12.92 : ((c / 255 + 0.055) / 1.055) ** 2.4));
        return 0.2126 * r + 0.7152 * g + 0.0722 * b;
      };
      const contrast = (a, b) => (Math.max(a, b) + 0.05) / (Math.min(a, b) + 0.05);
      const ground = getComputedStyle(shell).backgroundColor;
      const read = [];
      for (const bar of shell.querySelectorAll(".rail, .sidebar > header, .conversation > header, .panel > header"))
        for (const element of bar.querySelectorAll("*")) {
          const words = [...element.childNodes].some((node) => node.nodeType === 3 && node.data.trim());
          if ((!words && element.tagName !== "svg") || !element.checkVisibility({ visibilityProperty: true, opacityProperty: true })) continue;
          const layers = [ground];
          for (let around = element; around !== bar; around = around.parentElement) layers.splice(1, 0, getComputedStyle(around).backgroundColor);
          const behind = light(...layers);
          read.push(contrast(behind, light(...layers, getComputedStyle(element).color)));
        }
      const card = light(getComputedStyle(shell.querySelector(".panel-body")).backgroundColor);
      const result = [contrast(light(ground), card), Math.min(...read)];
      panel.style.cssText = kept[0];
      [...shell.children].forEach((child, i) => (child.style.display = kept[i + 1]));
      return result;
    })()`);
    expect(`${name}: the shell is seen beside a panel`, edge >= least || edge, true);
    expect(`${name}: words and icons on the shell`, worst >= 4.5 || worst, true);
  }
}

/** Not live, on every page, wide and narrow. */
async function visitConnections(page) {
  for (const width of [1200, 500])
    for (const connection of ["live", "reconnecting", "offline"])
      for (const [name, rest] of [["board", "&view=tasks"], ["overview", "&view=pull-requests"], ["task", "&view=tasks&item=503"], ["pull request", "&view=pull-requests&item=4879"]]) {
        await page.size(width);
        await page.evaluate(`go("panel=mission-control${rest}&state.mission-control.connection=${connection}")`);
        const view = { kind: rest.includes("item") ? "detail" : "list", connection, width };
        await look(page, { ...view, name: `${name}, ${connection}` });
        if (connection !== "live" && (await page.evaluate(`press("${connection === "offline" ? "Offline · 2m old" : "Reconnecting"}")`)))
          await look(page, { ...view, name: `${name}, ${connection}, details open` });
      }
}

/** Compares what a page says or does with what it should. */
function expectations(rule) {
  const problems = [];
  const view = { name: rule, width: 1200, problems, made: 0, counts: { state: 0, label: 0, running: 0 }, table: {}, facts: {} };
  results.push(view);
  return (what, is, should) => {
    view.made++;
    if (JSON.stringify(is) !== JSON.stringify(should)) problems.push({ rule, what: `${what}: ${JSON.stringify(is)}, not ${JSON.stringify(should)}`, where: "" });
  };
}

/** A queued pull request says so, with its own icon, wherever it shows. */
async function visitQueue(page) {
  await page.size(1200);
  const expect = expectations("queue");
  const open = (rest) => page.evaluate(`go("panel=mission-control${rest}")`);
  // What stands around the queue's icon: `where` is the part of the page that holds it.
  const around = (where, words = where) => page.evaluate(`(() => {
    const part = [...document.querySelectorAll(${JSON.stringify(where)})].find((part) => part.checkVisibility() && part.querySelector("[data-glyph=merge-queue]"));
    return part ? (part.closest(${JSON.stringify(words)}) ?? part).innerText.replace(/\\s+/g, " ").trim() : "no icon";
  })()`);
  const has = (text, ...words) => words.filter((word) => !text.includes(word));
  await open("&view=pull-requests&section=queued");
  expect("the overview lists both", await page.evaluate(`document.querySelectorAll(".mc-page .pr-list-rows li").length`), 2);
  expect("an overview row has the icon and its place", has(await around(".mc-page .pr-list-rows li"), "In merge queue · 2nd"), []);
  await open("&view=pull-requests");
  await page.evaluate(`press("Open")`);
  expect("the Open menu counts them", await page.evaluate(`[...document.querySelectorAll(":popover-open button")].map((b) => b.innerText.replace(/\\s+/g, " ").trim()).filter((t) => /queue|All/.test(t))`), ["All open 20", "In merge queue 2"]);
  await open("&view=pull-requests&item=4887");
  const status = `[...document.querySelectorAll("dl > div")].find((row) => row.innerText.startsWith("Status")).querySelector("dd").innerText.replace(/\\s+/g, " ").trim()`;
  expect("the pull request's status", await page.evaluate(status), "In merge queue 2nd in line");
  await page.evaluate(`press("Pull request actions")`);
  expect("its menu", await page.evaluate(`[...document.querySelectorAll(":popover-open button")].map((b) => b.innerText.trim())`), ["Remove from queue", "Close pull request"]);
  await open("&view=tasks&item=494");
  expect("the task's pull request", await page.evaluate(`[...document.querySelectorAll("dl > div")].filter((row) => row.querySelector("dd [data-glyph=merge-queue]")).map((row) => row.innerText.replace(/\\s+/g, " ").trim())`), ["Status In merge queue", "Pull request #4887 In merge queue · 2nd"]);
  expect("the delivery line's Queue stage", await around("[aria-label=Delivery] li"), "Queue 2nd in line");
  await open("&view=tasks");
  expect("the board card", has(await around(".board-card"), "ORB-297", "4887"), []);
}

/** The board's search is always there, beside its filter, and the two combine. */
async function visitSearch(page) {
  await page.size(1200);
  const expect = expectations("search");
  const field = `document.querySelector(".mc-page input")`;
  const state = `(() => {
    const lanes = [...document.querySelectorAll(".board-lanes section")];
    const cards = [...document.querySelectorAll(".board-card")].filter((card) => card.checkVisibility());
    return { text: ${field}.value, clear: !!document.querySelector(".mc-page [aria-label='Clear search']"), lanes: lanes.map((lane) => lane.querySelector("header").firstChild.data), others: cards.filter((card) => !card.innerText.includes("ORB-28")).length, any: cards.length > 0 };
  })()`;
  const type = async (text) => {
    await page.evaluate(`${field}.focus()`);
    await page.call("Input.insertText", { text });
    await page.evaluate("settle()");
  };
  const toggle = async (entry) => {
    await page.evaluate(`press("Lanes")`);
    await page.evaluate(`[...document.querySelectorAll(":popover-open button")].find((button) => button.innerText.trim() === "${entry}").click()`);
    await page.evaluate(`document.querySelectorAll(":popover-open").forEach((menu) => menu.hidePopover()); settle()`);
  };
  await page.evaluate(`go("panel=mission-control&view=tasks")`);
  const all = await page.evaluate(state);
  expect("a heading names the page", await page.evaluate(`[...document.querySelectorAll(".mc-page h2")].map((h) => h.textContent)[0]`), "Tasks");
  expect("the search is there from the start", await page.evaluate(`${field}.checkVisibility() && ${field}.ariaLabel`), "Search tasks");
  expect("an empty search has nothing to clear", [all.text, all.clear, all.others > 0], ["", false, true]);
  await type("ORB-28");
  const found = await page.evaluate(state);
  expect("it leaves what matches, in every lane", found, { ...all, text: "ORB-28", clear: true, others: 0 });
  await toggle("Backlog");
  const both = await page.evaluate(state);
  await toggle("Backlog");
  expect("the filter hides a lane and the search stays", both, { ...found, lanes: all.lanes.filter((lane) => lane !== "Backlog") });
  await page.evaluate(`press("Clear search")`);
  expect("its X clears it and leaves the cursor in it", [await page.evaluate(state), await page.evaluate(`document.activeElement === ${field}`)], [all, true]);
  await type("ORB-28");
  for (const event of ["keyDown", "keyUp"]) await page.call("Input.dispatchKeyEvent", { type: event, key: "Escape", code: "Escape", windowsVirtualKeyCode: 27 });
  await page.evaluate("settle()");
  expect("Escape clears it", await page.evaluate(state), all);
}

/** The board's three filters: what each holds, says and leaves out, and that it is remembered. */
async function visitFilters(page) {
  await page.size(1200);
  const expect = expectations("filters");
  const button = (name) => `[...document.querySelectorAll(".mc-page .panel-bar-filter")].find((b) => b.ariaLabel.startsWith("${name},"))`;
  const open = () => page.evaluate(`go("panel=mission-control&view=tasks")`);
  const menu = () => page.evaluate(`[...document.querySelectorAll("[role=menu]:popover-open button")].map((b) => (b.ariaChecked === "true" ? "✓" : "") + b.querySelector("span").innerText.trim())`);
  const pick = (entry) => page.evaluate(`(async () => { [...document.querySelectorAll("[role=menu]:popover-open button")].find((b) => b.innerText.trim() === "${entry}").click(); await settle(); })()`);
  const close = () => page.evaluate(`document.querySelectorAll(":popover-open").forEach((menu) => menu.hidePopover()); settle()`);
  const says = () => page.evaluate(`[...document.querySelectorAll(".mc-page .panel-bar-filter")].map((b) => [...b.querySelectorAll(":scope > :is(span, small):not(.icon)")].filter((word) => word.checkVisibility()).map((word) => word.innerText.trim()).join(" ") + (b.dataset.on === "true" ? " used" : ""))`);
  const board = () => page.evaluate(`[[...document.querySelectorAll(".board-lanes section > header")].map((lane) => lane.firstChild.data), document.querySelectorAll(".board-scroll > :first-child [aria-label*=' · Last ']").length]`);
  const lanes = ["Backlog", "To do", "In progress", "Done"];
  const insights = ["Tasks completed", "Tokens spent", "Tokens per task", "Wasted tokens", "Delivery time", "PR first pass", "Merge wait", "Review rounds"];
  const periods = ["Last hour", "Last 3 hours", "Last 6 hours", "Last 12 hours", "Last 24 hours", "Last 7 days", "Last 30 days"];
  const all = (list) => list.map((entry) => "✓" + entry);
  await open();
  expect("each says what it shows", await says(), ["Lanes 4", "Insights 8", "Last 30 days"]);
  expect("the board shows all of it", await board(), [lanes, 8]);
  await page.evaluate(`press("Lanes")`);
  expect("the lanes' menu", await menu(), all(lanes));
  const under = await page.evaluate(`(() => { const b = (${button("Lanes")}).getBoundingClientRect(), m = document.querySelector("[role=menu]:popover-open").getBoundingClientRect(); return [Math.round(m.top - b.bottom), Math.abs(m.right - b.right) < 1 || Math.abs(m.left - b.left) < 1]; })()`);
  expect("it opens under its own button", under, [4, true]);
  await pick("Backlog");
  await pick("Done");
  expect("it stays open while lanes are ticked", await menu(), ["Backlog", "✓To do", "✓In progress", "Done"]);
  await pick("To do");
  expect("one lane always stays", await page.evaluate(`[...document.querySelectorAll("[role=menu]:popover-open button")].filter((b) => b.disabled).map((b) => b.innerText.trim())`), ["In progress"]);
  await pick("To do");
  await close();
  await page.evaluate(`press("Insights")`);
  expect("the insights' menu", await menu(), all(insights));
  await pick("Merge wait");
  expect("it stays open too", (await menu()).length, 8);
  await close();
  await page.evaluate(`press("Insights period")`);
  expect("the period's menu", await menu(), [...periods.slice(0, -1), "✓Last 30 days"]);
  await pick("Last hour");
  expect("one period is chosen, so its menu closes", await menu(), []);
  const changed = [["Lanes 2 used", "Insights 7", "Last hour"], [["To do", "In progress"], 7]];
  expect("only a hidden lane tints its filter", [await says(), await board()], changed);
  await open();
  expect("the choices are remembered", [await says(), await board()], changed);
  await page.size(500);
  expect("in a narrow bar the words go first", await says(), ["2 used", "7", "1h"]);
  await page.size(1200);
  for (const [name, entries] of [["Lanes", ["Backlog", "Done"]], ["Insights", ["Merge wait"]], ["Insights period", ["Last 30 days"]]]) {
    await page.evaluate(`press("${name}")`);
    for (const entry of entries) await pick(entry);
    await close();
  }
  expect("everything comes back", [await says(), await board()], [["Lanes 4", "Insights 8", "Last 30 days"], [lanes, 8]]);
}

/** Open and Closed are a switch: a press on the other one only switches, and Open's menu needs one more. */
async function visitSwitch(page) {
  await page.size(1200);
  const expect = expectations("switch");
  const group = `document.querySelector(".mc-page [role=group][aria-label='Pull request state']")`;
  const state = `(() => {
    const [open, closed] = ${group}.querySelectorAll(":scope > button");
    return { open: open.ariaPressed, closed: closed.ariaPressed, menu: !!document.querySelector("[role=menu]:popover-open"), width: ${group}.getBoundingClientRect().width, search: document.querySelector(".mc-page input").getBoundingClientRect().x, name: open.ariaLabel };
  })()`;
  // `end` is how far from the button's right edge the mouse is.
  const click = async (index, end = 60) => {
    const [x, y] = await page.evaluate(`(() => { const r = ${group}.querySelectorAll(":scope > button")[${index}].getBoundingClientRect(); return [r.right - ${end}, r.y + r.height / 2]; })()`);
    for (const type of ["mousePressed", "mouseReleased"]) await page.call("Input.dispatchMouseEvent", { type, x, y, button: "left", clickCount: 1 });
    await page.evaluate("settle()");
  };
  const close = () => page.evaluate(`document.querySelectorAll(":popover-open").forEach((menu) => menu.hidePopover()); settle()`);
  for (const [section, name] of [["", "Open, "], ["&section=checks-failed", "Checks failed, "]]) {
    await page.evaluate(`go("panel=mission-control&view=pull-requests${section}")`);
    const open = await page.evaluate(state);
    expect(`${name}is chosen and says so`, [open.open, open.closed, open.menu, open.name.startsWith(name)], ["true", "false", false, true]);
    await click(1, 20);
    const closed = { ...open, open: "false", closed: "true" };
    expect(`${name}closed: a press switches, and nothing moves`, await page.evaluate(state), closed);
    await click(0, 12);
    expect(`${name}closed: the chevron opens the menu and does not switch`, await page.evaluate(state), { ...closed, menu: true });
    await close();
    await click(0);
    expect(`${name}closed: a press on Open only switches back`, await page.evaluate(state), open);
    await click(0);
    expect(`${name}another one opens the menu`, await page.evaluate(state), { ...open, menu: true });
    await close();
  }
  // The words go before the icons, first that of the state that is not chosen.
  const words = `[...${group}.querySelectorAll(":scope > button")].map((button) => [button.querySelector(":scope > span:not(.icon)").checkVisibility(), button.querySelector(".icon").checkVisibility(), button.dataset.tip ?? ""])`;
  for (const [width, open, closed] of [[500, [true, true, ""], [true, true, ""]], [380, [true, true, ""], [false, true, "Closed"]], [280, [false, true, "Open"], [false, true, "Closed"]]]) {
    await page.size(width);
    await page.evaluate(`go("panel=mission-control&view=pull-requests")`);
    expect(`the switch at ${width}px`, await page.evaluate(words), [open, closed]);
  }
}

/** The title and the description, edited with a real mouse and real keys. */
async function visitEditing(page) {
  await page.size(1200);
  const view = (name) => ({ kind: "detail", name: `editing: ${name}`, width: 1200 });
  const expect = expectations("editing");
  const open = (item, state = "") => page.evaluate(`go("panel=mission-control&view=pull-requests&item=${item}${state}")`);
  const settle = () => page.evaluate("settle()");
  const wait = (time) => new Promise((done) => setTimeout(done, time));
  const click = async (expression, dx = 0.5) => {
    const [x, y] = await page.evaluate(`(() => { const r = (${expression}).getBoundingClientRect(); return [r.x + r.width * ${dx}, r.y + Math.min(r.height / 2, 12)]; })()`);
    for (const type of ["mousePressed", "mouseReleased"]) await page.call("Input.dispatchMouseEvent", { type, x, y, button: "left", clickCount: 1 });
    await settle();
  };
  const key = async (name, modifiers = 0) => {
    const windowsVirtualKeyCode = { Enter: 13, Escape: 27, Tab: 9 }[name];
    for (const type of ["keyDown", "keyUp"]) await page.call("Input.dispatchKeyEvent", { type, key: name, code: name, windowsVirtualKeyCode, modifiers });
    await settle();
  };
  const type = async (text) => {
    await page.call("Input.insertText", { text });
    await settle();
  };
  const title = `document.querySelector("h2 [role=textbox]")`;
  const words = `document.querySelector("h2").innerText`;
  // Where everything stands: the title's letters, what is under it, and how they are drawn.
  const places = `(() => {
    const range = document.createRange();
    range.selectNodeContents(document.querySelector("h2"));
    const letters = range.getBoundingClientRect();
    const style = getComputedStyle(${title});
    return [letters.x, letters.y, document.querySelector("dl").getBoundingClientRect().y, style.fontSize, style.lineHeight, style.fontWeight];
  })()`;
  const area = `document.querySelector(".mc-page textarea")`;
  const prose = `document.querySelector("[data-prose]")`;

  await open(4867);
  const before = await page.evaluate(places);
  const old = await page.evaluate(words);
  await click(title);
  expect("a click on the title edits it", await page.evaluate(`document.activeElement === ${title}`), true);
  expect("the title keeps its place and its letters while it is edited", await page.evaluate(places), before);
  await look(page, view("title"));
  await type("X");
  await key("Escape");
  expect("Escape brings the title back", await page.evaluate(words), old);
  expect("Escape leaves the title", await page.evaluate(`document.activeElement === document.body`), true);
  await click(title);
  await page.evaluate(`getSelection().selectAllChildren(${title})`);
  await type("Second title");
  await key("Enter");
  expect("Enter saves the title", await page.evaluate(words), "Second title");
  await click(title);
  await page.evaluate(`getSelection().selectAllChildren(${title})`);
  await type("Third title");
  await click(`document.querySelector("dl")`, 0.9);
  expect("a click outside saves the title", await page.evaluate(words), "Third title");

  const source = (await fixture("pullRequestFixture")).findPullRequest("4867").body;
  await click(`${prose}.querySelector("[role=checkbox]:not([aria-checked=true])")`);
  expect("a checkbox does not start editing", await page.evaluate(`!!${area}`), false);
  expect("a checkbox turns", await page.evaluate(`${prose}.querySelectorAll("[role=checkbox][aria-checked=true]").length`), 3);
  await page.evaluate(`${prose}.querySelector("a").addEventListener("click", (event) => { event.preventDefault(); window.followed = true; })`);
  await click(`${prose}.querySelector("a")`);
  expect("a link is followed and does not start editing", await page.evaluate(`[window.followed, !!${area}]`), [true, false]);
  await page.evaluate(`getSelection().selectAllChildren(${prose}.querySelector("p"))`);
  await page.evaluate(`${prose}.click()`);
  expect("a selection does not start editing", await page.evaluate(`!!${area}`), false);
  await page.evaluate(`getSelection().removeAllRanges()`);
  const first = await page.evaluate(`(() => { const r = ${prose}.getBoundingClientRect(); return [r.x, r.y]; })()`);
  await click(`${prose}.querySelector("p")`, 0.2);
  expect("a click on the description edits its source", await page.evaluate(`${area}?.value`), source.replace("[ ]", "[x]"));
  expect("the description keeps its place", await page.evaluate(`(() => { const r = ${area}.getBoundingClientRect(), s = getComputedStyle(${area}); return [r.x + parseFloat(s.paddingLeft) + 1, r.y + parseFloat(s.paddingTop) + 1]; })()`), first);
  await look(page, view("description"));
  await page.evaluate(`${area}.select()`);
  await type("A new text.");
  await click(`document.querySelector("dl")`, 0.9);
  expect("a click outside keeps the draft", await page.evaluate(`${area}?.value`), "A new text.");
  await page.evaluate(`press("Checks").then(() => press("Description"))`);
  expect("another tab keeps the draft", await page.evaluate(`${area}?.value`), "A new text.");
  await page.evaluate(`${area}.focus()`);
  await key("Escape");
  expect("Escape leaves the description as it was", await page.evaluate(`[!!${area}, ${prose}.innerText.startsWith("Receipts report")]`), [false, true]);
  await page.evaluate(`document.querySelector("[role=group][tabindex]").focus()`);
  await key("Enter");
  await page.evaluate(`${area}.select()`);
  await type("Saved by key.");
  await key("Enter", 4);
  expect("⌘Enter saves the description", await page.evaluate(`[!!${area}, ${prose}.innerText.trim()]`), [false, "Saved by key."]);

  await open(4867, "&state.mission-control.saving=slow");
  await click(title);
  await page.evaluate(`getSelection().selectAllChildren(${title})`);
  await type("Slow title");
  await key("Enter");
  expect("the new title shows while it is saved", await page.evaluate(words), "Slow title");
  await open(4867, "&state.mission-control.saving=fails");
  await click(title);
  await page.evaluate(`getSelection().selectAllChildren(${title})`);
  await type("Lost title");
  await key("Enter");
  await wait(250);
  expect("a title that could not be saved stays, with an error", await page.evaluate(`[${words}, document.querySelector(".mc-page").innerText.includes("Not saved.")]`), ["Lost title", true]);
  await look(page, view("title not saved"));
  await click(`${prose}.querySelector("p")`, 0.2);
  await page.evaluate(`${area}.select()`);
  await type("Lost text.");
  await page.evaluate(`press("Save")`);
  await wait(250);
  expect("a description that could not be saved is a draft again", await page.evaluate(`${area}?.value`), "Lost text.");
  await look(page, view("description not saved"));

  await open(233);
  expect("an empty description asks for one", await page.evaluate(`document.querySelector("[role=group][tabindex]").innerText.trim()`), "Add a description");
  for (const width of [1200, 360]) {
    await page.size(width);
    await open(4879, "&state.mission-control.access=read only");
    expect("without permission nothing can be edited", await page.evaluate(`document.querySelectorAll(".mc-page [contenteditable], .mc-page [role=group][tabindex], .mc-page [aria-label='Edit labels'], .mc-page [aria-label='Pull request actions']").length`), 0);
    await look(page, { ...view("read only"), page: "pull-requests", main: "Merge", width });
  }
}

const started = Date.now();
try {
  const first = await openPage();
  const [tasks, prs] = await Promise.all([fixture("tasksFixture"), fixture("pullRequestFixture")]);
  // What each item needs from a person now, said here once more and not read from the page.
  const task = (t) => (t.attention ? "Answer" : t.failed_at ? "Retry" : t.lane === "To do" || t.error ? "Start" : "");
  const pr = (p) =>
    p.state === "merged" || p.queue ? "" : p.state === "closed" ? "Reopen" : p.state === "draft" ? "Ready for review" : p.workflowsWait ? "Approve workflows" : "Merge";
  const source = { tasks: tasks.BOARD_TASKS.map((t) => [String(t.id), task(t)]), prs: prs.PULL_REQUESTS.map((p) => [prs.pullRequestId(p), pr(p)]) };
  // The long visits first, so that none of them is left alone at the end.
  const all = {
    ...pageJobs({ results, crashes }),
    connections: visitConnections,
    editing: visitEditing,
    queue: visitQueue,
    // One after the other: both hide a lane, which every page of the lab then remembers.
    search: async (page) => {
      await visitSearch(page);
      await visitFilters(page);
    },
    switch: visitSwitch,
    shell: visitShell,
    board: (page) =>
      visitList(page, {
        view: "tasks",
        name: "board",
        states: ["", ...["none", "loading", "no access", "turned off", "unavailable"].map((state) => `&state.tasks.data=${state}`)],
        menus: ["Lanes", "Insights", "Insights period", "Sections"],
        searches: ["ORB-28", "nothing like it"],
      }),
    overview: (page) =>
      visitList(page, {
        view: "pull-requests",
        name: "overview",
        states: ["", "&section=closed", "&section=checks-failed", "&section=draft", "&section=queued", ...["none", "signed out", "no CLI", "no server"].map((state) => `&state.pull-requests.data=${state}`)],
        menus: ["Open", "Filter by project", "Filter by author", "Sections"],
        searches: ["bump", "nothing like it"],
      }),
    others: async (page) => {
      // A number on the board opened, an item that does not exist, and the turning under reduced motion.
      await page.size(1200);
      await page.evaluate(`go(${JSON.stringify(query("tasks"))})`);
      await page.evaluate(`(async () => { document.querySelector(".board-insights button")?.click(); await settle(); })()`);
      await look(page, { kind: "list", name: "board, a statistic open", width: 1200 });
      await page.evaluate(`(async () => {
        document.querySelector("[data-error-callout] button").focus({ focusVisible: true });
        await new Promise((done) => setTimeout(done, 300));
      })()`);
      if (!(await page.evaluate(`document.querySelector(".error-callout").matches(":popover-open")`))) throw new Error("The error callout did not open.");
      await look(page, { kind: "list", name: "board, an error's callout", width: 1200 });
      for (const view of ["tasks", "pull-requests"]) {
        await page.evaluate(`go(${JSON.stringify(query(view, "&item=1"))})`);
        await look(page, { kind: "detail", name: `${view}, unknown item`, width: 1200 });
      }
      await page.call("Emulation.setEmulatedMedia", { features: [{ name: "prefers-reduced-motion", value: "reduce" }] });
      for (const rest of ["&item=482", ""]) {
        await page.evaluate(`go(${JSON.stringify(query("tasks", rest))})`);
        await look(page, { kind: rest ? "detail" : "list", still: true, name: `reduced motion${rest}`, width: 1200 });
      }
      await page.call("Emulation.setEmulatedMedia", { features: [] });
    },
    ...Object.fromEntries(
      source.tasks.map(([item, main]) => [`task ${item}`, (page) => visitItem(page, { view: "tasks", item, main, tabs: ["brief", "objectives", "agents", "evidence"] })]),
    ),
    ...Object.fromEntries(
      source.prs.map(([item, main]) => [item, (page) => visitItem(page, { view: "pull-requests", item, main, tabs: ["description", "checks", "timeline", "code"] })]),
    ),
  };
  // A word that matches nothing would check nothing, and say OK.
  const lost = only.filter((word) => !Object.keys(all).some((name) => name.includes(word)));
  if (lost.length) {
    console.error(`FAILED: nothing is called ${lost.map((word) => `"${word}"`).join(" or ")}, so nothing was checked.\nThere is: ${Object.keys(all).join(", ")}.`);
    stop(1);
    await new Promise(() => {});
  }
  const jobs = Object.entries(all).filter(([name]) => !only.length || only.some((word) => name.includes(word)));
  const work = async (page) => {
    for (let job = jobs.shift(); job; job = jobs.shift())
      // A visit that cannot go on is a problem of the page, and the others still run.
      await job[1](page).catch((error) => stuck.push({ rule: "stuck", what: error.message.split("\n")[0], where: job[0], view: job[0] }));
  };
  await Promise.all([work(first), ...Array.from({ length: Math.min(4, jobs.length - 1) }, async () => work(await openPage()))]);
} catch (error) {
  console.error(error);
  stop(2);
  await new Promise(() => {});
}

if (!results.length) {
  console.error("FAILED: no view was visited, so nothing was checked.");
  stop(1);
  await new Promise(() => {});
}

// ---- What the views say about each other -------------------------------------------------------

const problems = results.flatMap((view) => view.problems.map((problem) => ({ ...problem, view: `${view.name} (${view.width}px)` })));
const complain = (rule, what, where, view) => problems.push({ rule, what, where, view: `${view.name} (${view.width}px)` });
const tabbed = results.filter((view) => view.tab && view.facts.tabs);
const common = (list) => [...Map.groupBy(list, (entry) => entry)].sort((a, b) => b[1].length - a[1].length)[0]?.[0];
for (const width of new Set(tabbed.map((view) => view.width))) {
  const bars = tabbed.filter((view) => view.width === width && view.facts.toolbar);
  const usual = common(bars.map((view) => view.facts.toolbar));
  for (const view of bars) if (view.facts.toolbar !== usual) complain("toolbar", `${view.facts.toolbar}; elsewhere: ${usual}`, view.facts.toolbarAt, view);
}
const spoken = results.flatMap((view) => (view.said ?? []).map(([word, tone, where]) => ({ word, tone, where, view })));
for (const { word, tone, where, view } of spoken) if (tone !== TONES[word]) complain("state colour", `"${word}" is ${tone}, not ${TONES[word]}`, where, view);
const countStyle = common(tabbed.flatMap((view) => view.facts.tabs.map((tab) => tab.style).filter(Boolean)));
for (const view of tabbed) {
  const { tabs, checks, files, summary, rows, overflow, chosenInView, scrolls } = view.facts;
  for (const tab of tabs) if (tab.style && tab.style !== countStyle) complain("tabs", `counter: ${tab.style}; elsewhere: ${countStyle}`, tab.label, view);
  const count = (label) => tabs.find((tab) => tab.label === label)?.count;
  // Only at 360px may they scroll, and then the chosen one stays in view.
  if (overflow > 0 && (view.width > 360 || !chosenInView)) complain("tabs", `the tabs are ${overflow}px too wide`, "tabs", view);
  if (scrolls !== "auto") complain("tabs", "the tabs do not scroll sideways when they must", "tabs", view);
  // A counter is the number of rows its tab shows; Objectives counts up to it.
  const counted = { objectives: "Objectives", agents: "Agents", evidence: "Evidence" }[view.tab];
  if (counted && (count(counted).split("/").at(-1) || "0") !== String(rows)) complain("tabs", `counter "${count(counted)}", but ${rows} rows`, counted, view);
  if (view.page !== "pull-requests") continue;
  if (count("Checks") !== checks) complain("tabs", `counter "${count("Checks")}", property "${checks}"`, "Checks", view);
  if (count("Code") !== files) complain("tabs", `counter "${count("Code")}", property "${files}"`, "Code", view);
  if (count("Description")) complain("tabs", "Description has a counter", "Description", view);
  const said = view.tab === "checks" ? summary.match(/^(\d+) of (\d+) passed/)?.slice(1).join("/") : view.tab === "timeline" ? (summary.match(/^(\d+) comments?/)?.[1] ?? "") : undefined;
  const label = view.tab === "checks" ? "Checks" : "Timeline";
  if (said !== undefined && count(label) !== (said === "0" ? "" : (said ?? ""))) complain("tabs", `counter "${count(label)}", the tab says "${summary}"`, label, view);
}
problems.push(...stuck);
// A Mac takes `./Documents` for `./documents` too, and of two such files the .ts: each module of the labs has its own name.
const labs = fileURLToPath(new URL("../..", import.meta.url));
const modules = ["lab-gpui/src", "lab-ios/src", "lab-shared"].flatMap((folder) => readdirSync(join(labs, folder), { recursive: true }).map((path) => `${folder}/${path}`)).filter((path) => /\.m?[jt]sx?$/.test(path));
for (const same of Map.groupBy(modules, (path) => path.replace(/\.\w+$/, "").toLowerCase()).values())
  if (same.length > 1) problems.push({ rule: "file names", what: `${same.join(" and ")} are one on a Mac`, where: "", view: "the files of the labs" });
for (const crash of new Set(crashes)) problems.push({ rule: "crash", what: crash.split("\n")[0], where: "", view: "" });

const total = (key) => results.reduce((sum, view) => sum + view.counts[key], 0);
console.log(
  `${results.length} views in ${Math.round((Date.now() - started) / 1000)}s: ${total("state")} state icons (${total("running")} running), ${total("label")} property icons, ${spoken.length} state words, ${results.reduce((sum, view) => sum + (view.made ?? 0), 0)} expectations.`,
);
const table = {};
for (const view of results) for (const [glyph, side] of Object.entries(view.table)) (table[`${glyph}${view.kind === "list" ? " (badge)" : ""}`] ??= new Set()).add(side);
console.log("\nDrawn longest side, px:");
console.log("  " + Object.entries(table).sort().map(([glyph, sides]) => `${glyph} ${[...sides].sort((a, b) => a - b).join("/")}`).join(", "));
if (Object.keys(excused).length) {
  console.log("\nExceptions used:");
  for (const [index, count] of Object.entries(excused)) console.log(`  ${count}× ${EXCEPTIONS[index].rule}: ${EXCEPTIONS[index].reason}`);
}
const groups = Map.groupBy(problems, (problem) => `${problem.rule}\u0000${problem.what}`);
if (groups.size) {
  console.log("");
  const byRule = Map.groupBy([...groups.values()], (group) => group[0].rule);
  for (const [rule, kinds] of [...byRule].sort((a, b) => b[1].length - a[1].length)) {
    console.log(`${rule}: ${kinds.reduce((sum, group) => sum + group.length, 0)} problems of ${kinds.length} kinds`);
    for (const group of kinds.sort((a, b) => b.length - a.length)) {
      const names = [...new Set(group.map((problem) => problem.where))];
      console.log(`  ${String(group.length).padStart(5)}× ${group[0].what}`);
      console.log(`         ${names.slice(0, 3).map((name) => `"${name}"`).join(", ")}${names.length > 3 ? ` and ${names.length - 3} more` : ""}; first in ${group[0].view}`);
    }
  }
  console.log(`\nFAILED: ${problems.length} problems of ${groups.size} kinds.`);
} else console.log("\nOK: every view is built from the parts.");
stop(groups.size ? 1 : 0);
