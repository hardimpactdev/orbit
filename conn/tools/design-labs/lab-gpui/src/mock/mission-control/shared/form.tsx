// A form: each value under its label. Text is `TextLine` or `TextBox`; a choice is `Select`.
import type { ReactNode } from "react";
import { Icon } from "../../Icon";
import { Menu } from "../../Menu";
import "./shared.css";

export const Field = ({ label, hint, error, children }: { label: string; hint?: string; error?: string; children: ReactNode }) => (
  <div className="mcx-field" role="group" aria-label={label}>
    <span>{label}</span>
    {children}
    {error ? <small data-error>{error}</small> : hint && <small>{hint}</small>}
  </div>
);

export function Select({
  label,
  value,
  options,
  onChange,
  placeholder = "Choose…",
}: {
  label: string;
  value: string;
  options: readonly string[];
  onChange: (value: string) => void;
  placeholder?: string;
}) {
  return (
    <Menu
      label={label}
      align="start"
      entries={options.map((option) => ({ label: option, checked: option === value, run: () => onChange(option) }))}
    >
      {(opener) => (
        <button type="button" className="mcx-select" aria-label={`${label}: ${value || placeholder}`} {...opener}>
          <span>{value || placeholder}</span>
          <Icon name="chevron-down" />
        </button>
      )}
    </Menu>
  );
}

/** A setting that is on or off at once. It alone is round. */
export const Switch = ({ label, checked, onChange, disabled }: { label: string; checked: boolean; onChange: (checked: boolean) => void; disabled?: boolean }) => (
  <button
    type="button"
    role="switch"
    className="mcx-switch"
    aria-label={label}
    aria-checked={checked}
    disabled={disabled}
    onClick={() => onChange(!checked)}
  >
    <i />
  </button>
);
