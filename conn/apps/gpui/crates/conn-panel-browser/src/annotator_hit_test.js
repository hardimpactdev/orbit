// Runtime.evaluate locates the node. Runtime.callFunctionOn checks it is still the hit
// while CDP inspects the same node for a closed shadow root (hidden from page JS).
function hitTest(localX, localY, describe) {
  try {
    let doc = document;
    let x = localX, y = localY;
    let offsetX = 0, offsetY = 0, scaleX = 1, scaleY = 1;
    let el;
    const frames = [];
    const visited = new Set();
    for (;;) {
      if (visited.has(doc)) return null;
      visited.add(doc);
      let hit = doc.elementFromPoint(x, y);
      if (!hit) break;
      while (hit.shadowRoot) {
        if (visited.has(hit)) return null;
        visited.add(hit);
        const inner = hit.shadowRoot.elementFromPoint(x, y);
        if (!inner || inner === hit) break;
        hit = inner;
      }
      el = hit;
      if (el.localName !== "iframe" && el.localName !== "frame") break;
      const child = el.contentDocument;
      if (!child || !el.offsetWidth || !el.offsetHeight) break;
      const rect = el.getBoundingClientRect();
      const sx = rect.width / el.offsetWidth, sy = rect.height / el.offsetHeight;
      if (!(sx > 0 && sy > 0)) break;
      const style = doc.defaultView.getComputedStyle(el);
      const dx = rect.x + (el.clientLeft + parseFloat(style.paddingLeft)) * sx;
      const dy = rect.y + (el.clientTop + parseFloat(style.paddingTop)) * sy;
      x = (x - dx) / sx;
      y = (y - dy) / sy;
      if (!child.elementFromPoint(x, y)) break;
      offsetX += dx * scaleX;
      offsetY += dy * scaleY;
      scaleX *= sx;
      scaleY *= sy;
      frames.push(el);
      doc = child;
    }
    if (!describe) return el;
    if (!el || el !== this) return null;
    const rect = el.getBoundingClientRect();
    if (!(rect.width > 0 && rect.height > 0)) return null;
    const box = {
      x: offsetX + rect.x * scaleX, y: offsetY + rect.y * scaleY,
      width: rect.width * scaleX, height: rect.height * scaleY,
    };

    function unique(root, selector, node) {
      try {
        const matches = root.querySelectorAll(selector);
        return matches.length === 1 && matches[0] === node;
      } catch {
        return false;
      }
    }

    // Retain a readable DOM selector even if the full path cannot be replayed.
    function localSelector(node) {
      const root = node.getRootNode();
      const parts = [];
      for (let cur = node; cur; cur = cur.parentElement) {
        const testId = cur.getAttribute("data-testid");
        const stable = [
          cur.id && "#" + CSS.escape(cur.id),
          testId && '[data-testid="' + CSS.escape(testId) + '"]',
        ].find(key => key && unique(root, key, cur));
        if (stable) {
          parts.unshift(stable);
          break;
        }
        const siblings = Array.from((cur.parentElement || root).children)
          .filter(child => child.localName === cur.localName);
        const position = siblings.length > 1 ? ":nth-of-type(" + (siblings.indexOf(cur) + 1) + ")" : "";
        parts.unshift(CSS.escape(cur.localName) + position);
      }
      return parts.join(" > ");
    }

    const selector = localSelector(el);
    function shadowHost(root) {
      // A named element can supply document.host, even in a same-origin frame.
      const host = root?.nodeType === 11 ? root.host : null;
      return host?.nodeType === 1 ? host : null;
    }
    function path(node) {
      const parts = [];
      for (;;) {
        const root = node.getRootNode();
        const part = node === el ? selector : localSelector(node);
        if (!unique(root, part, node)) return;
        parts.unshift(part);
        if (root === node.ownerDocument) return parts;
        const host = shadowHost(root);
        if (!host || host.shadowRoot !== root) return;
        node = host;
      }
    }
    function ancestor(node, matches) {
      for (; node; node = node.assignedSlot || node.parentElement || shadowHost(node.getRootNode()))
        if (matches(node)) return true;
      return false;
    }
    function anchor() {
      if (!location.pathname.startsWith("/") || !innerWidth || !innerHeight ||
          el.localName === "iframe" || el.localName === "frame") return;
      const shadowPath = path(el);
      if (!shadowPath) return;
      shadowPath.pop();
      const framePath = [];
      for (const frame of frames) {
        const parts = path(frame);
        if (!parts || frame.localName !== "iframe") return;
        framePath.push(parts.join(" >>> "));
      }
      const fraction = n => Math.round(Math.min(1, Math.max(0, n)) * 10000) / 10000;
      const fx = fraction((localX - box.x) / box.width);
      const fy = fraction((localY - box.y) / box.height);
      const isFixed = ancestor(frames[0] || el, node =>
        ["fixed", "sticky"].includes(getComputedStyle(node).position));
      const modal = [...frames, el].some(node => ancestor(node, parent =>
        parent.matches('dialog, [popover], [aria-modal="true"], [role="dialog"], [role="alertdialog"]')));
      const positional = [...framePath, ...shadowPath, selector].some(part => /:nth-(of-type|child)\(/.test(part));
      return {
        version: 1, pathname: location.pathname, selector, tag: el.localName,
        shadowPath: shadowPath.length ? shadowPath : undefined,
        framePath: framePath.length ? framePath : undefined,
        boundingBox: box, x: Math.min(100, Math.max(0, 100 * localX / innerWidth)),
        y: localY + scrollY, fx, fy, scrollX, scrollY,
        viewportWidth: innerWidth, viewportHeight: innerHeight, isFixed,
        modal: modal || undefined,
        text: positional ? (el.textContent || "").trim().replace(/\s+/g, " ").slice(0, 80) : undefined,
      };
    }

    function findFiber(node) {
      for (let cur = node, d = 0; cur && d < 6; cur = cur.parentElement, d++) {
        const keys = Object.keys(cur);
        for (let i = 0; i < keys.length; i++) {
          const k = keys[i];
          if (k.startsWith("__reactFiber$") || k.startsWith("__reactInternalInstance$")) {
            return cur[k];
          }
        }
      }
      return null;
    }

    function fiberName(f) {
      const t = f && f.type;
      if (!t || typeof t === "string") return null;
      if (typeof t === "function") return t.displayName || t.name || null;
      if (typeof t === "object") {
        return t.displayName
          || (t.render && (t.render.displayName || t.render.name))
          || (t.type && (t.type.displayName || t.type.name))
          || null;
      }
      return null;
    }

    let component = undefined;
    let file = undefined;
    let line = undefined;
    const startFiber = findFiber(el);
    if (startFiber) {
      let cur = startFiber;
      for (let step = 0; cur && step < 40; step++) {
        if (!file && cur._debugSource && typeof cur._debugSource.fileName === "string") {
          file = cur._debugSource.fileName;
          if (typeof cur._debugSource.lineNumber === "number" && cur._debugSource.lineNumber > 0) {
            line = Math.floor(cur._debugSource.lineNumber);
          }
        }
        if (!component) {
          const name = fiberName(cur);
          if (name && name !== "Anonymous") {
            component = name;
          }
        }
        if (component && file) break;
        cur = cur._debugOwner || cur.return;
      }
      if (!component) {
        let curRet = startFiber.return;
        for (let step = 0; curRet && step < 40; step++) {
          const name = fiberName(curRet);
          if (name && name !== "Anonymous") {
            component = name;
            break;
          }
          curRet = curRet.return;
        }
      }
    }

    const tag = el.tagName.toLowerCase();
    const id = (typeof el.id === "string" && el.id.trim()) ? el.id.trim() : undefined;
    const classList = el.classList ? Array.from(el.classList).filter(Boolean).slice(0, 12) : [];
    const classes = classList.length ? classList : undefined;
    const rawText = (el.innerText || el.textContent || "").replace(/\s+/g, " ").trim();
    const text = rawText ? rawText.slice(0, 120) : undefined;
    const rawA11y = el.getAttribute("data-a11y-id") || el.getAttribute("aria-label") || "";
    const a11yId = rawA11y.trim() ? rawA11y.trim().slice(0, 120) : undefined;
    const pageUrl = (window.location && typeof window.location.href === "string" && window.location.href)
      ? window.location.href
      : undefined;

    return {
      tag,
      selector,
      webAnchor: anchor(),
      id,
      classes,
      text,
      a11yId,
      component,
      file,
      line,
      url: pageUrl,
      frameUrls: frames.map(frame => frame.contentDocument.URL),
      frameCoordinateSpace: "surface",
      frame: box,
    };
  } catch (_) {
    return null;
  }
}
