import {
  startTransition,
  useEffect,
  useMemo,
  useState,
  type ReactNode,
  type TextareaHTMLAttributes,
} from "react";

// Strings (a key when a colon follows, and to the line's end while it is typed), numbers and
// literals, in the lab's highlight.js classes.
const TOKEN =
  /("(?:[^"\\\n]|\\.)*"?)(\s*:)?|(-?\d+(?:\.\d+)?(?:[eE][+-]?\d+)?)|\b(true|false|null)\b/g;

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

/** Up to here a text is coloured with every key; a longer one when the typing pauses. */
const AT_ONCE = 8_000;

/** JSON that is typed: 3 to 12 rows high with its text, coloured under a textarea with clear letters. */
export function TextBox({
  value,
  ...props
}: Omit<TextareaHTMLAttributes<HTMLTextAreaElement>, "value"> & { value: string }) {
  const [settled, setSettled] = useState(value);
  useEffect(() => {
    if (value.length <= AT_ONCE) return;
    const timer = setTimeout(() => startTransition(() => setSettled(value)), 300);
    return () => clearTimeout(timer);
  }, [value]);
  // Colours that are behind would show another text
  const coloured = value.length <= AT_ONCE || settled === value;
  return (
    <div className="text-box">
      <div className="code-field panel-bar-scroller" data-coloured={coloured || undefined}>
        {coloured && (
          <pre aria-hidden="true">
            <JsonCode code={value} />
            {"\u200b"}
          </pre>
        )}
        <textarea spellCheck={false} {...props} value={value} />
      </div>
    </div>
  );
}
