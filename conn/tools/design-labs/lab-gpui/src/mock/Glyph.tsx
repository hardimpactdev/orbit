// An icon sized by its drawn shape. The library's glyphs fill their 16-unit box differently: a
// check-circle takes 14 units of it, a circle 10.5. An icon that sets a box size inherits that.
import { iconSource } from "./Icon";
import "./Glyph.css";

/** The part of its slot that a glyph's longest side takes: 12px of 16px, 9px of 12px. */
const SHARE = 3 / 4;
const fitted = new Map<string, string>();

/** The SVG with a view box around its real bounds: the shape is centred, and every glyph is as large. */
function fit(name: string) {
  const known = fitted.get(name);
  if (known !== undefined) return known;
  const probe = document.createElement("div");
  probe.style.cssText = "position: absolute; visibility: hidden";
  probe.innerHTML = iconSource(name);
  document.body.append(probe);
  const { x, y, width, height } = probe.querySelector("svg")!.getBBox();
  probe.remove();
  const side = Math.max(width, height) / SHARE;
  const box = [x + (width - side) / 2, y + (height - side) / 2, side, side].join(" ");
  const svg = iconSource(name).replace(/viewBox="[^"]*"/, `viewBox="${box}"`);
  fitted.set(name, svg);
  return svg;
}

/** A 16px slot with a 12px shape, or a 12px slot with a 9px shape. */
export function Glyph({ name, small = false }: { name: string; small?: boolean }) {
  return (
    <span
      aria-hidden="true"
      className="glyph"
      data-glyph={name}
      data-small={small || undefined}
      dangerouslySetInnerHTML={{ __html: fit(name) }}
    />
  );
}
