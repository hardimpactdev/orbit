import type { InputHTMLAttributes, TextareaHTMLAttributes } from "react";
import "./TextBox.css";

/** Text of more than one line in a container of its own, as wide as its place: a body, a JSON object. It is 3
 *  rows high and grows with its text. */
export const TextBox = (props: TextareaHTMLAttributes<HTMLTextAreaElement>) => (
  <div className="text-box">
    <textarea className="panel-bar-scroller" spellCheck={false} {...props} />
  </div>
);

/** One line of text in a container of its own, under its label in a form. */
export const TextLine = (props: InputHTMLAttributes<HTMLInputElement>) => (
  <input type="text" autoComplete="off" spellCheck={false} {...props} className="text-line" />
);
