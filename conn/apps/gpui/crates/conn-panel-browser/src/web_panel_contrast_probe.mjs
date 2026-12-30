// Runs in a panel's page (`web_panel_contrast.test.mjs`): sends it one theme after another and
// compares the contrast of all it shows. It is passed as source text, so it uses nothing of this module.

/** Prepares the page: `:hover` and the focus states become classes, and nothing moves or fades. */
export function installProbe() {
  for (const style of document.querySelectorAll("style")) {
    style.textContent = style.textContent
      .replace(/@media \(hover:\s*hover\)/g, "@media all")
      .replace(/:(hover|active)(?![\w-])/g, ".on-hover")
      .replace(/:(focus-visible|focus-within|focus)(?![\w-])/g, ".on-focus");
  }
  const still = document.createElement("style");
  still.textContent = "*,*::before,*::after{transition:none!important;animation:none!important}";
  document.head.append(still);

  // ----- colours, as CSS Color 4 has them
  const linear = (c) => (c <= 0.04045 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4);
  const gamma = (l) => {
    const c = Math.min(1, Math.max(0, l));
    return c <= 0.0031308 ? 12.92 * c : 1.055 * c ** (1 / 2.4) - 0.055;
  };
  const parsed = new Map();
  const parse = (text) => {
    if (parsed.has(text)) return parsed.get(text);
    const n = (text.match(/-?[\d.]+(?:e-?\d+)?/g) ?? []).map(Number);
    let colour;
    if (text === "transparent") colour = [0, 0, 0, 0];
    else if (text.startsWith("rgb")) colour = [n[0] / 255, n[1] / 255, n[2] / 255, n[3] ?? 1];
    else if (text.startsWith("color(srgb")) colour = [n[0], n[1], n[2], n[3] ?? 1];
    else if (text.startsWith("okl")) {
      const angle = (n[2] * Math.PI) / 180;
      const [L, a, b] = text.startsWith("oklch") ? [n[0], n[1] * Math.cos(angle), n[1] * Math.sin(angle)] : n;
      const l = (L + 0.3963377774 * a + 0.2158037573 * b) ** 3;
      const m = (L - 0.1055613458 * a - 0.0638541728 * b) ** 3;
      const s = (L - 0.0894841775 * a - 1.291485548 * b) ** 3;
      colour = [
        gamma(4.0767416621 * l - 3.3077115913 * m + 0.2309699292 * s),
        gamma(-1.2684380046 * l + 2.6097574011 * m - 0.3413193965 * s),
        gamma(-0.0041960863 * l - 0.7034186147 * m + 1.707614701 * s),
        n[3] ?? 1,
      ];
    } else throw new Error(`a colour this test cannot read: ${text}`);
    parsed.set(text, colour);
    return colour;
  };
  const over = (top, under) => [0, 1, 2].map((i) => top[i] * top[3] + under[i] * (1 - top[3]));
  const luminance = (c) => 0.2126 * linear(c[0]) + 0.7152 * linear(c[1]) + 0.0722 * linear(c[2]);
  const ratio = (a, b) => {
    const [x, y] = [luminance(a), luminance(b)];
    return (Math.max(x, y) + 0.05) / (Math.min(x, y) + 0.05);
  };
  const rounded = (c) => c.map((x) => Math.round(Math.min(1, Math.max(0, x)) * 255) / 255);
  const hex = (c) => `#${rounded(c.slice(0, 3)).map((x) => Math.round(x * 255).toString(16).padStart(2, "0")).join("")}`;

  // ----- what the page shows
  const CLEAR = "rgba(0, 0, 0, 0)";
  const FOCUSABLE = "button, a[href], input, textarea, summary, [tabindex]";
  const name = (element) => {
    const path = [];
    for (let e = element; e && e !== document.body && path.length < 3; e = e.parentElement) {
      const classes = [...e.classList].filter((c) => !c.startsWith("on-")).slice(0, 2);
      path.unshift([e.tagName.toLowerCase(), ...classes].join("."));
    }
    const said = (element.getAttribute("aria-label") ?? element.textContent ?? "").trim().slice(0, 16);
    return `${path.join(">")}${said ? ` '${said}'` : ""}`;
  };
  const shown = () => {
    const all = [];
    const walk = (element, under, visible) => {
      if (["STYLE", "SCRIPT", "OPTION"].includes(element.tagName)) return;
      const style = getComputedStyle(element);
      // What is switched off or hidden needs no contrast.
      const seen = visible && style.opacity === "1" && style.visibility !== "hidden" && !element.matches(":disabled");
      const fill = style.backgroundColor === CLEAR ? under : over(parse(style.backgroundColor), under);
      if (seen && element.getClientRects().length) {
        const add = (kind, colour, ground, base = ground) => {
          const c = parse(colour);
          if (c[3] > 0) all.push({ element, kind, colour, ink: over(c, base), ground });
        };
        const says = [...element.childNodes].some((node) => node.nodeType === 3 && node.data.trim());
        const field = element.matches("input:not([type=checkbox]), textarea");
        // The tick of a checkbox lies on the box beside it.
        const box = element.tagName === "svg" ? element.parentElement?.previousElementSibling : null;
        const ticked = box?.matches("input[type=checkbox]") ? over(parse(getComputedStyle(box).backgroundColor), under) : fill;
        if (says || field || element.tagName === "svg") add(element.tagName === "svg" ? "icon" : "text", style.color, ticked);
        for (const side of ["Top", "Right", "Bottom", "Left"]) {
          if (parseFloat(style[`border${side}Width`]) > 0 && style[`border${side}Style`] !== "none") {
            // CSS paints the fill under the line as well.
            add(`border ${side} inside`, style[`border${side}Color`], fill);
            add(`border ${side} outside`, style[`border${side}Color`], under, fill);
          }
        }
        if (element.matches(FOCUSABLE) && parseFloat(style.outlineWidth) > 0 && style.outlineStyle !== "none") {
          const inside = parseFloat(style.outlineOffset) < 0;
          add(inside ? "focus line inside" : "focus line around", style.outlineColor, inside ? fill : under);
        }
        const size = element.getBoundingClientRect();
        const thin = (w, h) => Math.min(w, h) <= 2.5 && w * h > 4;
        if (thin(size.width, size.height) && style.backgroundColor !== CLEAR) add("separator", style.backgroundColor, under);
        for (const pseudo of ["::before", "::after"]) {
          const p = getComputedStyle(element, pseudo);
          if (p.content !== "none" && p.backgroundColor !== CLEAR && thin(parseFloat(p.width), parseFloat(p.height))) {
            add(`separator ${pseudo}`, p.backgroundColor, fill);
          }
        }
      }
      for (const child of element.children) walk(child, fill, seen);
    };
    walk(document.body, [1, 1, 1], true);
    return all;
  };

  // The panels' own way in; the pull request preview has none, so it gets the same variables.
  const send = (payload) => {
    if (window.__connPanel) return window.__connPanel.setTheme(payload);
    const root = document.documentElement;
    root.dataset.appearance = payload.appearance;
    root.style.colorScheme = payload.appearance;
    for (const [key, value] of Object.entries(payload.vars)) root.style.setProperty(key, value);
  };
  const look = (payload) => {
    // Nothing of the payload before stays behind.
    document.documentElement.removeAttribute("style");
    send(payload);
    return shown().map((item) => ({
      ...item,
      exact: ratio(item.ink, item.ground),
      screen: ratio(rounded(item.ink), rounded(item.ground)),
    }));
  };

  window.__probe = ({ themes, state, on }) => {
    const toggles = ["aria-pressed", "aria-expanded"];
    for (const element of document.querySelectorAll("body, body *")) {
      element.classList.toggle("on-hover", state.includes("hover"));
      element.classList.toggle("on-focus", state.includes("focus"));
      for (const name of toggles) {
        if (!element.matches("button") || !element.hasAttribute(name)) continue;
        if (!element.hasAttribute(`data-was-${name}`)) element.setAttribute(`data-was-${name}`, element.getAttribute(name));
        element.setAttribute(name, on ? "true" : element.getAttribute(`data-was-${name}`));
      }
    }
    const lost = new Map();
    const limit = new Map();
    let compared = 0;
    const with_ = (payload, vars) => ({ ...payload, vars: { ...payload.vars, ...vars } });
    for (const [id, { before, now }] of Object.entries(themes)) {
      const sent = new Set(Object.values(before.vars).filter((v) => /^(#|rgb)/.test(v)).map((v) => computed(v)));
      const was = look(before);
      const is = look(now);
      // The old payload with nothing new but the card's colour and main text at the end of its scale:
      // more than that nothing on the page alone can have.
      const dark = before.appearance === "dark";
      const end = dark ? "#ffffff" : "#000000";
      const main = { "--foreground": end, "--popover-foreground": end };
      const red = readableRed(css(before.vars["--destructive"]), css(now.vars["--background"]), dark);
      const bound = look(with_(before, { "--background": now.vars["--background"], ...main, ...red }));
      // The same with every other colour that Conn sends replaced: what differs here could be helped.
      const others = Object.fromEntries(
        Object.entries(before.vars).filter(([name, value]) => /^(#|rgb)/.test(value) && name !== "--background" && !(name in main)).map(([name]) => [name, "#7f3f5f"]),
      );
      const odd = look(with_(before, { "--background": now.vars["--background"], ...main, ...others }));
      const all = Object.fromEntries(Object.keys({ ...others, ...main }).map((name) => [name, "#20e080"]));
      const odder = look(with_(before, { "--background": now.vars["--background"], ...all }));
      const [mainWas, mainIs] = [before, now].map(({ vars }) => ratio(css(vars["--foreground"]), css(vars["--background"])));
      // Below 1 only where white itself has less on the card's colour than main text had on the old page.
      const share = Math.min(1, mainIs / mainWas);
      was.forEach((old, i) => {
        const item = is[i];
        if (item?.element !== old.element || item.kind !== old.kind) throw new Error(`${id}: the page changed at ${name(old.element)}`);
        compared++;
        const worst = Math.min(item.exact / old.exact, item.screen / old.screen);
        if (worst >= 1 - 1e-9) return;
        const [, , , alpha] = parse(item.colour);
        const white = share < 1 && dark && alpha === 1 && hex(parse(item.colour)) === end && item.colour !== old.colour;
        // Where main text cannot keep its contrast on the page, it cannot on what lies on the page either:
        // it may have less there by that share for the page and once more for the surface, on which lines
        // come first. Lines and other text may have less by nothing.
        const away = item.ground.map((c, n) => Math.min(1, Math.max(0, c + (luminance(item.ink) > luminance(item.ground) ? -1 : 1) / 255)));
        const stepped = { exact: ratio(item.ink, away), screen: ratio(rounded(item.ink), rounded(away)) };
        const button = item.element.matches("[data-primary], .bg-primary, [data-variant=primary]");
        const kept = (kind) => Math.max(item[kind], stepped[kind]) >= Math.min(old[kind], bound[i][kind]) * share * share;
        let kind = null;
        // Fixed in the panel's stylesheet, or mixed there with no more than a fifth of what is sent.
        const [here, ...there] = [bound, odd, odder].map((look) => parse(look[i].colour));
        const mostlyOwn = there.every((colour) => colour.every((c, n) => Math.abs(c - here[n]) < 0.2));
        if (mostlyOwn && !sent.has(item.colour)) kind = "a colour of the panel's own";
        else if (white && kept("exact") && kept("screen")) kind = "white main text";
        else if (Math.min(bound[i].exact / old.exact, bound[i].screen / old.screen) < 1 && same(odd[i], bound[i])) kind = "nothing but the page and main text";
        // Colours are sent in 8-bit steps, and three that hold each other in place do not always fit
        // exactly: with its ground one step a channel away the item has what it had.
        if (!kind && stepped.exact >= old.exact && stepped.screen >= old.screen) kind = "within one 8-bit step";
        if (!kind && main_(item) && ["exact", "screen"].every((of) => stepped[of] >= Math.min(old[of], bound[i][of]))) kind = "main text on the least red that is text";
        // Inside a button whose text is white already: lighter for the line, that would fall below 4.5:1.
        const text = ratio(css(now.vars["--primary-foreground"]), css(now.vars["--primary"]));
        const white_ = hex(css(before.vars["--primary-foreground"])) === end;
        if (!kind && button && item.kind.startsWith("focus") && white_ && (text * item.exact) / old.exact < 4.5) kind = "a button whose white text comes first";
        const key = `${id} | ${state}${on ? " on" : ""} | ${item.kind} | ${name(item.element)}`;
        const of = item.exact / old.exact < item.screen / old.screen ? "exact" : "screen";
        const says = `${old[of].toFixed(4)} -> ${item[of].toFixed(4)} (${hex(old.ink)} on ${hex(old.ground)}, now ${hex(item.ink)} on ${hex(item.ground)})`;
        if (!kind) lost.set(key, { share: worst, text: says });
        else {
          if (!limit.has(kind) || limit.get(kind).share > worst) limit.set(kind, { share: worst, text: `${key}: ${says}` });
        }
      });
    }
    return { compared, lost: [...lost], limit: [...limit] };
  };
  const main_ = (item) => hex(parse(item.colour)) === "#ffffff";
  /** For a red too faint for text: the one of its hue that is text and tints the page the least. */
  const readableRed = (own, page, dark) => {
    if (!dark || ratio(own, page) >= 4.5) return {};
    const hue = own[1] - own[2];
    let best = null;
    for (let r = 150; r <= 255; r += 5) {
      for (let b = 0; b <= r / 2; b += 5) {
        for (let g = b - 24; g <= b + 24; g += 5) {
          const red = [r / 255, Math.max(0, g / 255 + hue), b / 255, 1];
          if (ratio(red, page) < 4.5) continue;
          const tint = luminance(over([...red.slice(0, 3), 0.14], page));
          if (!best || tint < best.tint) best = { tint, red };
        }
      }
    }
    return best ? { "--destructive": hex(best.red) } : {};
  };
  const same = (a, b) => Math.abs(a.exact - b.exact) < 1e-3 && Math.abs(a.screen - b.screen) < 1e-3;
  const computed = (text) => {
    const probe = document.createElement("i");
    probe.style.color = text;
    document.body.append(probe);
    const colour = getComputedStyle(probe).color;
    probe.remove();
    return colour;
  };
  const css = (text) => parse(computed(text));
}
