import {
  type ComponentProps,
  type ReactNode,
  startTransition,
  useEffect,
  useMemo,
  useState,
} from "react";

import { highlight, type Language } from "@/lib/syntax";

function pieces(nodes: ReturnType<typeof highlight>): ReactNode[] {
  return nodes.map((node, index) => {
    if (node.type === "text") return node.value;
    if (node.type !== "element") return null;
    const { className } = node.properties;
    return (
      <span key={index} className={Array.isArray(className) ? className.join(" ") : undefined}>
        {pieces(node.children as ReturnType<typeof highlight>)}
      </span>
    );
  });
}

/** `text`, coloured as `language`. */
export function CodeText({ language, text }: { language: Language | null; text: string }) {
  return useMemo(() => (language ? pieces(highlight(language, text)) : text), [language, text]);
}

/** Up to here a text is coloured with every key; a longer one when the typing pauses. */
const AT_ONCE = 8_000;

const LETTERS =
  "col-start-1 row-start-1 m-0 block min-h-16 w-full min-w-0 overflow-hidden px-[9px] py-[5px] font-mono text-xs leading-[18px] wrap-anywhere whitespace-pre-wrap";

/** Text of more than one line in a container: 3 rows high, up to 12 with its text, then it scrolls.
 * The colours lie under a plain textarea, so what is typed is never touched by them. */
export function TextBox({
  language,
  value,
  ...props
}: Omit<ComponentProps<"textarea">, "value"> & { language: Language | null; value: string }) {
  const [settled, setSettled] = useState(value);
  useEffect(() => {
    if (value.length <= AT_ONCE) return;
    const timer = setTimeout(() => startTransition(() => setSettled(value)), 300);
    return () => clearTimeout(timer);
  }, [value]);
  // Colours that are behind would show another text.
  const coloured = language !== null && (value.length <= AT_ONCE || settled === value);
  return (
    <div className="box-border flex min-h-[66px] flex-[0_1_auto] overflow-hidden rounded-[10px] border border-line bg-control outline-ring focus-within:outline-1">
      <div
        className="code-field grid max-h-[226px] flex-1 scroll-py-[5px] auto-rows-[minmax(max-content,1fr)] overflow-x-hidden overflow-y-auto"
        data-coloured={coloured || undefined}
      >
        {coloured ? (
          <pre aria-hidden className={`${LETTERS} pointer-events-none`}>
            {/* A textarea shows every line break as one "\n". */}
            <CodeText language={language} text={value.replace(/\r\n?/g, "\n")} />
            {"\u200b"}
          </pre>
        ) : null}
        <textarea
          spellCheck={false}
          value={value}
          className={`${LETTERS} relative resize-none border-0 bg-transparent caret-foreground outline-none placeholder:text-muted-foreground/70`}
          {...props}
        />
      </div>
    </div>
  );
}
