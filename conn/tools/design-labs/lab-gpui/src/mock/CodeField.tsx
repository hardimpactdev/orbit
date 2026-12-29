import { startTransition, useEffect, useState, type TextareaHTMLAttributes } from "react";
import HighlightedCode from "../../../lab-ios/src/components/HighlightedCode";
import "./CodeField.css";

/** Up to here a text is coloured with every key; a longer one when the typing pauses. */
const AT_ONCE = 8_000;

/** Text of more than one line: a query as a block of its panel, or what is in a `TextBox`. It is 3 rows high and
 *  grows with its text, and then scrolls. `language` colours it as it is typed; without one it is plain. */
export function CodeField({
  language,
  value,
  ...props
}: Omit<TextareaHTMLAttributes<HTMLTextAreaElement>, "value"> & { language?: string; value: string }) {
  const [settled, setSettled] = useState(value);
  useEffect(() => {
    if (value.length <= AT_ONCE) return;
    const timer = setTimeout(() => startTransition(() => setSettled(value)), 300);
    return () => clearTimeout(timer);
  }, [value]);
  // Colours that are behind would show another text
  const coloured = !!language && (value.length <= AT_ONCE || settled === value);
  return (
    <div className="code-field panel-bar-scroller" data-coloured={coloured || undefined}>
      {coloured && (
        <pre aria-hidden="true">
          <HighlightedCode language={language} code={value} />
          {"\u200b"}
        </pre>
      )}
      <textarea spellCheck={false} {...props} value={value} />
    </div>
  );
}
