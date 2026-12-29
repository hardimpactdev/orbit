import type { TextareaHTMLAttributes } from "react";
import "./TextBox.css";

/** Text of more than one line in a container of its own, as wide as its place: a body, a JSON object. It is 3
 *  rows high and grows with its text. */
export const TextBox = (props: TextareaHTMLAttributes<HTMLTextAreaElement>) => (
  <div className="text-box">
    <textarea className="panel-bar-scroller" spellCheck={false} {...props} />
  </div>
);
