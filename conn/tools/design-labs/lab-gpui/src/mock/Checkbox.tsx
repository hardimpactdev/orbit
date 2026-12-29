import type { InputHTMLAttributes } from "react";
import { Icon } from "./Icon";
import "./Checkbox.css";

/** On or off for something in a list or a form: a real checkbox, drawn as a 14px box. A setting is a switch. */
export const Checkbox = ({ className, ...props }: Omit<InputHTMLAttributes<HTMLInputElement>, "type">) => (
  <span className={className ? `lab-checkbox ${className}` : "lab-checkbox"}>
    <input type="checkbox" {...props} />
    <Icon name="check" />
  </span>
);
