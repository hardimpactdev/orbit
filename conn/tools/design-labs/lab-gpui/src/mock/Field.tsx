// The lab's fields: one line in a pill like a button's, or more lines in a box.
import type { InputHTMLAttributes, TextareaHTMLAttributes } from "react";
import { Icon } from "./Icon";
import "./Field.css";

/** Filters what stands under it. Escape empties it. */
export function SearchField({
  label,
  value,
  onChange,
}: {
  label: string;
  value: string;
  onChange: (value: string) => void;
}) {
  return (
    <label className="lab-field">
      <Icon name="search" />
      <input
        type="search"
        aria-label={label}
        placeholder={label}
        value={value}
        onChange={(event) => onChange(event.target.value)}
        onKeyDown={(event) => {
          if (event.key !== "Escape" || !value) return;
          event.stopPropagation();
          event.preventDefault();
          onChange("");
        }}
      />
    </label>
  );
}

export function TextField({ label, ...props }: InputHTMLAttributes<HTMLInputElement> & { label: string }) {
  return (
    <label className="lab-field">
      <input aria-label={label} {...props} />
    </label>
  );
}

export function TextArea({ label, ...props }: TextareaHTMLAttributes<HTMLTextAreaElement> & { label: string }) {
  return <textarea className="lab-text-area" aria-label={label} {...props} />;
}
