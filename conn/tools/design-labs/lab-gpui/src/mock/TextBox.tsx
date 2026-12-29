import { useLayoutEffect, useRef, type InputHTMLAttributes, type ReactNode, type TextareaHTMLAttributes } from "react";
import "./TextBox.css";

/** Text of more than one line in a container of its own, as wide as its place: a body, a JSON object, a
 *  query. It is 3 rows high and grows with its text. `highlight` is that text in its colours. */
export function TextBox({
  highlight,
  onScroll,
  ...props
}: TextareaHTMLAttributes<HTMLTextAreaElement> & { highlight?: ReactNode }) {
  const field = useRef<HTMLTextAreaElement>(null);
  const colours = useRef<HTMLPreElement>(null);
  // The colours stay with the text they lie under
  const follow = () => {
    if (colours.current) colours.current.scrollTop = field.current!.scrollTop;
  };
  useLayoutEffect(follow);
  return (
    <div className="text-box" data-highlighted={highlight ? true : undefined}>
      {highlight && (
        <pre ref={colours} aria-hidden="true">
          {highlight}
          {"\u200b"}
        </pre>
      )}
      <textarea
        ref={field}
        className="panel-bar-scroller"
        spellCheck={false}
        {...props}
        onScroll={(event) => {
          follow();
          onScroll?.(event);
        }}
      />
    </div>
  );
}

/** One line of text in a container of its own, under its label in a form. */
export const TextLine = (props: InputHTMLAttributes<HTMLInputElement>) => (
  <input type="text" autoComplete="off" spellCheck={false} {...props} className="text-line" />
);
