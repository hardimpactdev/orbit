import type { ButtonHTMLAttributes, CSSProperties } from "react";
import { SUPERHERO_ICONS, type SuperheroIconName } from "@/lib/icons";

/**
 * A bundled superheroicons 16/solid glyph, as the design lab's `Icon` draws it: a `.icon` span
 * (16px unless CSS says otherwise) painting the SVG in `currentColor`.
 */
export function Icon({
  name,
  className,
  style,
}: {
  name: SuperheroIconName;
  className?: string;
  style?: CSSProperties;
}) {
  return (
    <span
      aria-hidden="true"
      className={className ? `icon ${className}` : "icon"}
      data-glyph={name}
      style={style}
      // Trusted, bundled superhero/16/solid SVG markup.
      dangerouslySetInnerHTML={{ __html: SUPERHERO_ICONS[name] }}
    />
  );
}

/** The lab's 28px icon button (`Tool` in `lab-gpui/src/mock/Icon.tsx`). */
export function Tool({
  icon,
  label,
  className,
  ...props
}: ButtonHTMLAttributes<HTMLButtonElement> & { icon: SuperheroIconName; label: string }) {
  return (
    <button
      type="button"
      className={className ? `tool ${className}` : "tool"}
      title={label}
      aria-label={label}
      {...props}
    >
      <Icon name={icon} />
    </button>
  );
}
