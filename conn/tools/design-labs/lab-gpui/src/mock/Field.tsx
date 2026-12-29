// The lab's fields: a search in a pill like a button's, written text in a box, and a checkbox.
import type { TextareaHTMLAttributes } from "react";
import { Icon } from "./Icon";
import { StateIcon } from "./StateIcon";
import "./Button.css";
import "./Field.css";

/** Filters what stands under it. Escape empties it. */
export function SearchField({
  label,
  value,
  onChange,
  placeholder = label,
}: {
  label: string;
  value: string;
  onChange: (value: string) => void;
  /** Where the field says less than its name, such as a list's "Tables". */
  placeholder?: string;
}) {
  return (
    <label className="lab-field">
      <Icon name="search" />
      <input
        type="search"
        aria-label={label}
        placeholder={placeholder}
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

/** A task's box in written text, drawn as the state it is, as the Objectives tab draws it. */
export function StateToggle({ checked, onChange, label }: { checked: boolean; onChange: (box: HTMLElement) => void; label: string }) {
  return (
    <button
      type="button"
      role="checkbox"
      aria-checked={checked}
      aria-label={label}
      className="lab-inline-button"
      onClick={(event) => onChange(event.currentTarget)}
    >
      <StateIcon state={checked ? "passed" : "waiting"} />
    </button>
  );
}

export function TextArea({ label, ...props }: TextareaHTMLAttributes<HTMLTextAreaElement> & { label: string }) {
  return <textarea className="lab-text-area" aria-label={label} {...props} />;
}
