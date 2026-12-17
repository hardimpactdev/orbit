import { useEffect, useRef, useState, type ReactNode, type KeyboardEvent } from "react";
import { Icon, type Glyph } from "./Icon";

/** The lab's icon button (`Tool`): a ghost glyph with its label as tooltip and accessible name. */
export function Tool({
  icon,
  label,
  onClick,
  disabled,
  expanded,
  pressed,
  busy,
  className,
}: {
  icon: Glyph;
  label: string;
  onClick: () => void;
  disabled?: boolean;
  expanded?: boolean;
  pressed?: boolean;
  busy?: boolean;
  className?: string;
}) {
  return (
    <button
      type="button"
      className={className ? "tool " + className : "tool"}
      data-tip={label}
      aria-label={label}
      aria-expanded={expanded}
      aria-pressed={pressed}
      aria-busy={busy || undefined}
      disabled={disabled}
      onClick={onClick}
    >
      <Icon name={icon} />
    </button>
  );
}

/**
 * One tooltip for every `[data-tip]` element inside `root`, as the lab's desktop tooltip: shown
 * under its anchor on hover or keyboard focus and hidden on press, typing, scroll or resize.
 */
export function Tooltip() {
  const ref = useRef<HTMLDivElement>(null);
  useEffect(() => {
    const tip = ref.current;
    const root = tip?.parentElement;
    if (!tip || !root) return;
    const anchorOf = (target: EventTarget | null) =>
      target instanceof Element ? target.closest<HTMLElement>("[data-tip]") : null;
    const hide = () => {
      tip.hidden = true;
    };
    function show(event: Event) {
      const anchor = anchorOf(event.target);
      if (!tip || !anchor?.dataset.tip || anchor.getAttribute("aria-expanded") === "true") return;
      tip.textContent = anchor.dataset.tip;
      tip.hidden = false;
      const rect = anchor.getBoundingClientRect();
      const box = tip.getBoundingClientRect();
      const left = rect.left + (rect.width - box.width) / 2;
      tip.style.left = Math.max(4, Math.min(left, window.innerWidth - box.width - 4)) + "px";
      tip.style.top =
        (rect.bottom + box.height + 8 <= window.innerHeight
          ? rect.bottom + 4
          : Math.max(4, rect.top - box.height - 4)) + "px";
    }
    function leave(event: PointerEvent | FocusEvent) {
      if (anchorOf(event.target) !== anchorOf(event.relatedTarget)) hide();
    }
    root.addEventListener("pointerover", show);
    root.addEventListener("pointerout", leave);
    root.addEventListener("focusin", show);
    root.addEventListener("focusout", leave);
    root.addEventListener("pointerdown", hide);
    root.addEventListener("keydown", hide);
    window.addEventListener("scroll", hide, true);
    window.addEventListener("resize", hide);
    return () => {
      root.removeEventListener("pointerover", show);
      root.removeEventListener("pointerout", leave);
      root.removeEventListener("focusin", show);
      root.removeEventListener("focusout", leave);
      root.removeEventListener("pointerdown", hide);
      root.removeEventListener("keydown", hide);
      window.removeEventListener("scroll", hide, true);
      window.removeEventListener("resize", hide);
    };
  }, []);
  return <div className="mcp-tooltip" ref={ref} role="tooltip" hidden />;
}

function navigate(e: KeyboardEvent, selector: string, horizontal: boolean) {
  const keys = horizontal ? ["ArrowLeft", "ArrowRight"] : ["ArrowUp", "ArrowDown"];
  if (![...keys, "Home", "End"].includes(e.key)) return;
  const items = Array.from(e.currentTarget.querySelectorAll<HTMLButtonElement>(selector));
  const index = items.indexOf(document.activeElement as HTMLButtonElement);
  if (index < 0) return;
  e.preventDefault();
  const next =
    e.key === "Home"
      ? 0
      : e.key === "End"
        ? items.length - 1
        : (index + (e.key === keys[0] ? -1 : 1) + items.length) % items.length;
  items[next].focus();
  if (horizontal) items[next].click();
}
export function Tabs<T extends string>({
  label,
  items,
  active,
  onSelect,
  trailing,
}: {
  label: string;
  items: readonly { id: T; count?: number }[];
  active: T;
  onSelect: (tab: T) => void;
  trailing?: ReactNode;
}) {
  return (
    <div className="mcp-tabs">
      <div role="tablist" aria-label={label} onKeyDown={(e) => navigate(e, "button", true)}>
        {items.map(({ id, count }) => (
          <button
            type="button"
            role="tab"
            key={id}
            aria-selected={id === active}
            tabIndex={id === active ? 0 : -1}
            onClick={() => onSelect(id)}
          >
            {id}
            {count !== undefined && <span>{count}</span>}
          </button>
        ))}
      </div>
      {trailing}
    </div>
  );
}

export function Empty({ children }: { children: ReactNode }) {
  return (
    <div className="mcp-empty" role="status">
      {children}
    </div>
  );
}
export function Rail({
  kind,
  items,
  selected,
  select,
  error,
  loading,
  templates,
}: {
  kind: string;
  items: readonly { id: string; label: string; detail?: string }[];
  selected?: string | null;
  select: (id: string) => void;
  error?: string;
  loading?: boolean;
  templates?: string;
}) {
  const [filter, setFilter] = useState("");
  const needle = filter.trim().toLowerCase();
  const shown = items.filter((i) =>
    (i.label + " " + (i.detail ?? "")).toLowerCase().includes(needle),
  );
  return (
    <aside className="mcp-items">
      <div className="mcp-search-bar">
        <label className="mcp-search">
          <Icon name="search" />
          <input
            type="search"
            aria-label={"Filter " + kind.toLowerCase()}
            placeholder={kind}
            value={filter}
            onChange={(e) => setFilter(e.target.value)}
          />
        </label>
      </div>
      <div
        className="mcp-items-list"
        role="group"
        aria-label={kind}
        onKeyDown={(e) => navigate(e, "button", false)}
      >
        {error && (
          <p className="mcp-items-error" role="alert">
            <Icon name="error-circle" />
            <span>{error}</span>
          </p>
        )}
        {shown.map((i) => (
          <div key={i.id}>
            {!needle && i.id === templates && <small>Templates</small>}
            <button type="button" aria-pressed={i.id === selected} onClick={() => select(i.id)}>
              {i.label}
            </button>
          </div>
        ))}
        {!shown.length && (
          <p>{loading ? "Loading…" : needle ? "No matches" : "No " + kind.toLowerCase()}</p>
        )}
      </div>
    </aside>
  );
}

/** The Overview's Input list, as the lab's `FieldsList`; tools and prompts share it. */
export function FieldsList({
  fields,
}: {
  fields: readonly {
    name: string;
    type: string;
    required?: boolean;
    description?: string | null;
    options?: readonly string[];
    examples?: readonly string[];
  }[];
}) {
  return (
    <section className="mcp-fields-list" aria-label="Input">
      <p>Input</p>
      <div>
        {fields.map((f) => (
          <div key={f.name}>
            <span className="mcp-field-name">
              <code>{f.name}</code>
              <span>{f.type}</span>
              {f.required && <span>required</span>}
            </span>
            {f.description && <span>{f.description}</span>}
            {!!f.options?.length && <code>{f.options.join(" | ")}</code>}
            {!!f.examples?.length && (
              <span className="mcp-field-examples">
                {f.examples.length === 1 ? "Example" : "Examples"}{" "}
                <code>{f.examples.join(", ")}</code>
              </span>
            )}
          </div>
        ))}
      </div>
    </section>
  );
}

/** A form field's label column, as the lab's: name, required mark and type; the description is its tooltip. */
export function FieldLabel({
  name,
  type,
  required,
  description,
  descriptionId,
}: {
  name: string;
  type: string;
  required?: boolean;
  description?: string | null;
  descriptionId: string;
}) {
  return (
    <span className="mcp-field-label">
      <span className="mcp-field-name" data-tip={description || undefined}>
        <code>{name}</code>
        {required && <span className="mcp-required">*</span>}
      </span>
      <span>{type}</span>
      {description && (
        <span id={descriptionId} className="mcp-sr-only">
          {description}
        </span>
      )}
    </span>
  );
}
