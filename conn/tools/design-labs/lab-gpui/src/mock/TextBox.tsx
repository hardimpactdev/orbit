import type { ComponentProps, InputHTMLAttributes } from "react";
import { CodeField } from "./CodeField";
import "./TextBox.css";

/** Text of more than one line in a container of its own, as wide as its place: a body, a JSON object. */
export const TextBox = (props: ComponentProps<typeof CodeField>) => (
  <div className="text-box">
    <CodeField {...props} />
  </div>
);

/** One line of text in a container of its own, under its label in a form. */
export const TextLine = (props: InputHTMLAttributes<HTMLInputElement>) => (
  <input type="text" autoComplete="off" spellCheck={false} {...props} className="text-line" />
);
