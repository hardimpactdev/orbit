// The lab's buttons. There are three, and they differ in nothing but what is written here.
import type { ButtonHTMLAttributes } from "react";
import { Icon } from "./Icon";
import "./Button.css";

type Props = Omit<ButtonHTMLAttributes<HTMLButtonElement>, "className">;

/** Words, with an icon before them if it helps: a 32px pill. A variant changes its colours only. */
export function Button({
  variant,
  icon,
  opens = false,
  active,
  children,
  ...props
}: Props & {
  variant?: "primary" | "destructive" | undefined;
  icon?: string | undefined;
  /** Opens a menu: a chevron after the words. */
  opens?: boolean;
  /** For a choice that is on or off. */
  active?: boolean | undefined;
}) {
  return (
    <button type="button" className="lab-button" data-variant={variant} data-active={active} {...props}>
      {icon && <Icon name={icon} />}
      {children}
      {opens && <Icon name="chevron-down" />}
    </button>
  );
}

/** An action with only an icon: a 32px circle that looks like a button at rest. */
export function IconButton({
  icon,
  label,
  active,
  ...props
}: Props & {
  icon: string;
  label: string;
  /** For a choice that is on or off. */
  active?: boolean | undefined;
}) {
  return (
    <button type="button" className="lab-icon-button" data-active={active} aria-label={label} data-tip={label} {...props}>
      <Icon name={icon} />
    </button>
  );
}

/** A Button that is an Icon button below 560px of page width. */
export function ShrinkingButton({
  icon,
  label,
  active,
  onClick,
}: {
  icon: string;
  label: string;
  active?: boolean | undefined;
  onClick?: () => void;
}) {
  return (
    <>
      <span className="lab-if-wide">
        <Button icon={icon} active={active} onClick={onClick}>
          {label}
        </Button>
      </span>
      <span className="lab-if-narrow">
        <IconButton icon={icon} label={label} active={active} onClick={onClick} />
      </span>
    </>
  );
}

/** Edits, copies or adds to the value directly before it: a 24px circle without a border. */
export function InlineIconButton({ icon, label, ...props }: Props & { icon: string; label: string }) {
  return (
    <button type="button" className="lab-inline-button" aria-label={label} data-tip={label} {...props}>
      <Icon name={icon} />
    </button>
  );
}
