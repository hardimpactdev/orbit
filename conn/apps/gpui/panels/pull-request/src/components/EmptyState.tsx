import type { ReactNode } from "react";
import { Icon } from "@/components/Icon";
import type { SuperheroIconName } from "@/lib/icons";

export interface EmptyStateAction {
  label: string;
  icon?: SuperheroIconName;
  onClick: () => void;
}

/**
 * The panels' empty and error state (`lab-gpui/src/mock/EmptyState.tsx`): a glyph tile, a title,
 * a description of at most two lines and optional actions.
 */
export function EmptyState({
  icon,
  title,
  children,
  actions = [],
}: {
  icon: SuperheroIconName;
  title: string;
  children: ReactNode;
  actions?: EmptyStateAction[];
}) {
  return (
    <div className="lab-empty">
      <div className="lab-empty-mark">
        <Icon name={icon} />
      </div>
      <h3>{title}</h3>
      <p>{children}</p>
      {actions.length > 0 && (
        <div className="lab-empty-actions">
          {actions.map((action) => (
            <button
              key={action.label}
              type="button"
              className="lab-empty-action"
              onClick={action.onClick}
            >
              {action.icon && <Icon name={action.icon} />}
              {action.label}
            </button>
          ))}
        </div>
      )}
    </div>
  );
}

/** A centered muted loading row with the superhero spinner. */
export function LoadingRow({ label, full = false }: { label: string; full?: boolean }) {
  return (
    <div className={full ? "pr-loading pr-loading-full" : "pr-loading"} role="status">
      <Icon name="spinner" className="pr-spin" />
      <span>{label}</span>
    </div>
  );
}
