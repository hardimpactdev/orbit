// The lab's one action button: a full pill, or a circle for an icon alone.
import type { ButtonHTMLAttributes, ReactNode } from "react";
import "./PillButton.css";

export interface PillLook {
  /** `danger` cannot be undone; `ghost` shows its shape only while it is used. */
  readonly variant?: "primary" | "danger" | "ghost";
  /** 32px, `small` 28px, `mini` 24px high. */
  readonly size?: "small" | "mini";
  /** An icon alone. */
  readonly round?: boolean;
}

export function PillButton({
  variant,
  size,
  round,
  className,
  ...props
}: ButtonHTMLAttributes<HTMLButtonElement> & PillLook) {
  return (
    <button
      type="button"
      className={className ? `lab-pill ${className}` : "lab-pill"}
      data-variant={variant}
      data-size={size}
      data-round={round || undefined}
      {...props}
    />
  );
}

/** Buttons that are one control: a single pill, split by hairlines. */
export function PillGroup({ children }: { children: ReactNode }) {
  return <div className="lab-pill-group">{children}</div>;
}
