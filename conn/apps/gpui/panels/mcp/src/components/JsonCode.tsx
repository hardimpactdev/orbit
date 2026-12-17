import { useMemo, type ReactNode } from "react";

// Strings (a key when a colon follows), numbers and literals, in the lab's highlight.js classes.
const TOKEN =
  /("(?:[^"\\\n]|\\.)*")(\s*:)?|(-?\d+(?:\.\d+)?(?:[eE][+-]?\d+)?)|\b(true|false|null)\b/g;

/** JSON text with keys, strings, numbers and literals colored like the lab's `HighlightedCode`. */
export function JsonCode({ code }: { code: string }) {
  return useMemo(() => {
    const parts: ReactNode[] = [];
    let last = 0;
    for (const m of code.matchAll(TOKEN)) {
      const at = m.index;
      if (at > last) parts.push(code.slice(last, at));
      const [whole, string, colon, number, literal] = m;
      if (string !== undefined) {
        parts.push(
          <span key={at} className={colon ? "tok-attr" : "tok-string"}>
            {string}
          </span>,
        );
        if (colon) parts.push(colon);
      } else {
        parts.push(
          <span key={at} className={number !== undefined ? "tok-number" : "tok-literal"}>
            {number ?? literal}
          </span>,
        );
      }
      last = at + whole.length;
    }
    if (last < code.length) parts.push(code.slice(last));
    return <>{parts}</>;
  }, [code]);
}
