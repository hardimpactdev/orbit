import { Children, Fragment, useEffect, useLayoutEffect, useRef, useState, type ReactNode } from "react";
import { HeroIcon, type HeroIconName } from "../HeroIcon";

// Browser stand-ins for the DesignKit pieces Operator's menu-bar panel is built from:
// KitToolbarGroup, KitToolbarButton, KitToolbarMenu, KitGlassSegmented, KitFlyoutSection and
// full-width KitFlyoutRows. Sizes follow Tokens.swift (toolbar group 30, columnMargin 12,
// rowInset 12, controlWidth 32).

/* Header controls ------------------------------------------------------------------------ */

/** KitToolbarGroup: one glass capsule, 2 pt padding, short hairlines between items. */
export function ToolbarGroup({
  children,
  className = "",
  height = 30,
}: {
  children: ReactNode;
  className?: string;
  height?: number;
}) {
  const items = Children.toArray(children);
  return (
    <div className={`kit-glass flex items-center rounded-full p-[2px] ${className}`} style={{ height }}>
      {items.map((child, i) => (
        <Fragment key={i}>
          {i > 0 && <span className="h-[14px] w-[0.5px] shrink-0 bg-kit-separator" />}
          {child}
        </Fragment>
      ))}
    </div>
  );
}

/** KitToolbarButton with an icon: a 26 pt circle, so a lone icon makes a round group. */
export function ToolbarButton({
  icon,
  help,
  onClick,
  disabled = false,
  children,
}: {
  icon?: HeroIconName;
  help: string;
  onClick?: () => void;
  disabled?: boolean;
  children?: ReactNode;
}) {
  return (
    <button
      type="button"
      title={help}
      aria-label={help}
      disabled={disabled}
      onClick={onClick}
      className="grid size-[26px] shrink-0 place-items-center rounded-full text-kit-primary transition-colors hover:bg-kit-hover disabled:pointer-events-none disabled:opacity-35"
    >
      {children ?? (icon && <HeroIcon name={icon} size={13} />)}
    </button>
  );
}

export type MenuItem =
  | { label: string; shortcut?: string; checked?: boolean; disabled?: boolean; onSelect?: () => void }
  | { header: string }
  | "divider";

/** KitToolbarMenu: the "…" button with a native pull-down menu. */
export function ToolbarMenu({ items }: { items: MenuItem[] }) {
  const [open, setOpen] = useState(false);
  const ref = useRef<HTMLDivElement>(null);
  // Close on a click anywhere else, like a native menu.
  useEffect(() => {
    if (!open) return;
    const close = (e: MouseEvent) => {
      if (!ref.current?.contains(e.target as Node)) setOpen(false);
    };
    document.addEventListener("mousedown", close);
    return () => document.removeEventListener("mousedown", close);
  }, [open]);
  return (
    <div ref={ref} className="relative">
      <ToolbarButton icon="ellipsis-horizontal" help="More" onClick={() => setOpen((o) => !o)} />
      {open && (
        <>
          <div
            role="menu"
            className="kit-menu kit-settle absolute top-[34px] right-[-4px] z-50 w-[224px] rounded-[11px] p-[5px] text-[13px] text-kit-primary"
          >
            {items.map((item, i) =>
              item === "divider" ? (
                <div key={i} className="mx-2.5 my-[5px] h-px bg-kit-separator" />
              ) : "header" in item ? (
                // A menu section header, as macOS draws them: small, bold, secondary.
                <p key={i} className="flex h-[22px] items-center pl-[22px] text-[11px] font-semibold text-kit-secondary">
                  {item.header}
                </p>
              ) : (
                <button
                  key={i}
                  type="button"
                  role="menuitem"
                  disabled={item.disabled}
                  onClick={() => {
                    item.onSelect?.();
                    setOpen(false);
                  }}
                  className="flex h-[22px] w-full items-center rounded-[5px] pr-2.5 text-left enabled:hover:bg-kit-accent enabled:hover:text-white disabled:text-kit-tertiary"
                >
                  <span className="flex w-[22px] shrink-0 justify-center">
                    {item.checked && <HeroIcon name="check" size={10} />}
                  </span>
                  <span className="flex-1 truncate">{item.label}</span>
                  {item.shortcut && <span className="pl-3 opacity-50">{item.shortcut}</span>}
                </button>
              ),
            )}
          </div>
        </>
      )}
    </div>
  );
}

/** A permanent search field in its own glass group (KitHeaderSearchField). Escape clears it. */
export function HeaderSearch({
  value,
  onChange,
  placeholder,
}: {
  value: string;
  onChange: (value: string) => void;
  placeholder: string;
}) {
  return (
    <ToolbarGroup className="min-w-0 flex-1">
      <label className="flex h-[26px] min-w-0 flex-1 items-center gap-2 pr-[3px] pl-[9px]">
        <HeroIcon name="magnifying-glass" size={12} className="text-kit-secondary" />
        <input
          value={value}
          onChange={(e) => onChange(e.target.value)}
          onKeyDown={(e) => e.key === "Escape" && onChange("")}
          placeholder={placeholder}
          className="min-w-0 flex-1 bg-transparent text-[13px] text-kit-primary outline-none placeholder:text-kit-tertiary"
        />
        {value && (
          <button
            type="button"
            aria-label="Clear search"
            onClick={() => onChange("")}
            className="grid size-[22px] place-items-center rounded-full text-kit-secondary hover:bg-kit-hover"
          >
            <HeroIcon name="x-mark" size={11} />
          </button>
        )}
      </label>
    </ToolbarGroup>
  );
}

/**
 * KitGlassSegmented: segments with a translucent capsule that slides to the chosen one.
 * Equal segments share the full width; `fit` sizes each segment to its own label.
 */
export function GlassSegmented<T extends string>({
  value,
  options,
  onChange,
  bare = false,
  fit = false,
}: {
  value: T;
  options: { value: T; label: ReactNode }[];
  onChange: (value: T) => void;
  /** Plain words with no group around them; the sliding indicator is the only glass. */
  bare?: boolean;
  /** Each segment as wide as its label, instead of equal widths. */
  fit?: boolean;
}) {
  const index = options.findIndex((o) => o.value === value);
  const count = options.length;
  const buttons = useRef<(HTMLButtonElement | null)[]>([]);
  const [pill, setPill] = useState<{ left: number; width: number } | null>(null);

  // With fitted segments the pill follows the chosen button's measured box.
  useLayoutEffect(() => {
    if (!fit) return;
    const el = buttons.current[index];
    if (el) setPill({ left: el.offsetLeft, width: el.offsetWidth });
  }, [fit, index, options.length]);

  const pillStyle = fit
    ? { width: pill?.width ?? 0, transform: `translateX(${pill?.left ?? 0}px)`, opacity: index < 0 ? 0 : 1 }
    : {
        width: `calc((100% - ${2 * (count - 1)}px) / ${count})`,
        transform: `translateX(calc(${index} * (100% + 2px)))`,
      };

  return (
    <div
      className={`relative h-full gap-[2px] ${fit ? "flex" : "grid flex-1 auto-cols-fr grid-flow-col"}`}
    >
      <span
        aria-hidden="true"
        className={`absolute inset-y-0 left-0 rounded-full ${
          bare ? "kit-glass" : "border-[0.5px] border-kit-separator bg-kit-raised/80 shadow-[0_0.5px_1px_var(--kit-raised-shadow)]"
        } transition-[transform,width] duration-[180ms] ease-[cubic-bezier(0.23,1,0.32,1)] motion-reduce:transition-none`}
        style={pillStyle}
      />
      {options.map((option, i) => {
        const chosen = option.value === value;
        return (
          <button
            key={option.value}
            ref={(el) => {
              buttons.current[i] = el;
            }}
            type="button"
            aria-pressed={chosen}
            onClick={() => onChange(option.value)}
            className={`relative z-10 flex items-center justify-center rounded-full font-medium whitespace-nowrap transition-colors ${
              fit ? "px-[9px]" : "px-[6px]"
            } ${bare ? "text-[13px]" : "text-[12px]"} ${
              chosen ? "text-kit-primary" : `text-kit-secondary hover:text-kit-primary ${bare ? "" : "hover:bg-kit-hover"}`
            }`}
          >
            {option.label}
          </button>
        );
      })}
    </div>
  );
}

/* List ----------------------------------------------------------------------------------- */

/** KitFlyoutSection: a section label above full-width rows. */
export function SectionLabel({ title, first = false }: { title: string; first?: boolean }) {
  return (
    <p className={`pb-1 pl-[15px] text-[11px] font-semibold text-kit-secondary ${first ? "pt-3" : "pt-6"}`}>
      {title}
    </p>
  );
}

export function Hairline() {
  return <div className="h-[0.5px] bg-kit-separator" />;
}

/** Full-width rows with full-width 0.5 pt hairlines between them, as in Operator's panel. */
export function Rows({ children }: { children: ReactNode }) {
  const items = Children.toArray(children);
  return (
    <div>
      {items.map((child, i) => (
        <Fragment key={i}>
          {i > 0 && <Hairline />}
          {child}
        </Fragment>
      ))}
    </div>
  );
}

/**
 * KitFlyoutRow, full width: a 32 pt leading column with a 26 pt tile, a kitBody title, a kitDetail
 * second line and a trailing control. Rows that act show a square kitHover fill.
 */
export function Row({
  leading,
  title,
  detail,
  trailing,
  onClick,
}: {
  leading: ReactNode;
  title: ReactNode;
  detail?: ReactNode;
  trailing?: ReactNode;
  onClick?: () => void;
}) {
  const body = (
    <>
      <span className="flex w-8 shrink-0 justify-center">{leading}</span>
      <span className="min-w-0 flex-1">
        <span className="block truncate text-[13px] leading-[16px] text-kit-primary">{title}</span>
        {detail && (
          <span className="mt-1 block truncate text-[11px] leading-[14px] text-kit-secondary tabular-nums">
            {detail}
          </span>
        )}
      </span>
      {trailing && (
        <span className="flex min-w-8 shrink-0 items-center justify-center text-kit-secondary">{trailing}</span>
      )}
    </>
  );
  const className = "flex w-full items-center gap-2 px-3 py-3 text-left";
  return onClick ? (
    <div
      role="button"
      tabIndex={0}
      onClick={onClick}
      onKeyDown={(e) => (e.key === "Enter" || e.key === " ") && onClick()}
      className={`group ${className} cursor-default transition-colors hover:bg-kit-hover`}
    >
      {body}
    </div>
  ) : (
    <div className={`group ${className}`}>{body}</div>
  );
}

/** A fact: title on the left, the value in secondary on the right. Click copies the value. */
export function FactRow({
  icon,
  title,
  value,
  copy = true,
}: {
  icon: ReactNode;
  title: string;
  value: ReactNode;
  copy?: boolean;
}) {
  const [copied, setCopied] = useState(false);
  const text = typeof value === "string" ? value : null;
  const doCopy =
    copy && text
      ? () => {
          void navigator.clipboard?.writeText(text).catch(() => {});
          setCopied(true);
          setTimeout(() => setCopied(false), 1200);
        }
      : undefined;
  return (
    <Row
      onClick={doCopy}
      leading={icon}
      title={title}
      trailing={
        <span className={`pl-2 text-[13px] leading-[16px] tabular-nums ${copied ? "text-kit-primary" : "text-kit-secondary"}`}>
          {copied ? "Copied" : value}
        </span>
      }
    />
  );
}

/* Controls ------------------------------------------------------------------------------- */

/** A trailing row control in the 32 pt column (KitIconButton). */
export function IconButton({
  icon,
  help,
  onClick,
  disabled = false,
  className = "",
}: {
  icon: HeroIconName;
  help: string;
  onClick: () => void;
  disabled?: boolean;
  className?: string;
}) {
  return (
    <button
      type="button"
      title={help}
      aria-label={help}
      disabled={disabled}
      onClick={(e) => {
        e.stopPropagation();
        onClick();
      }}
      className={`grid size-[28px] place-items-center rounded-full transition-colors hover:bg-kit-hover hover:text-kit-primary disabled:pointer-events-none disabled:opacity-35 ${className}`}
    >
      <HeroIcon name={icon} size={13} />
    </button>
  );
}

/** `.buttonStyle(.kit)`: 28 pt, radius 7, raised with a hairline border. */
export function KitButton({ children, onClick }: { children: ReactNode; onClick?: () => void }) {
  return (
    <button
      type="button"
      onClick={onClick}
      className="flex h-[28px] shrink-0 items-center rounded-[7px] border-[0.5px] border-kit-border bg-kit-raised px-3 text-[12px] font-medium text-kit-primary shadow-[0_0.5px_1.5px_var(--kit-raised-shadow)] transition hover:brightness-[1.06] active:scale-[0.97]"
    >
      {children}
    </button>
  );
}

/** KitSwitch at macOS small size, in the system accent. */
export function Switch({ checked, onChange, label }: { checked: boolean; onChange: () => void; label: string }) {
  return (
    <button
      type="button"
      role="switch"
      aria-checked={checked}
      aria-label={label}
      onClick={onChange}
      className={`relative inline-flex h-[18px] w-[32px] shrink-0 items-center rounded-full transition-colors duration-150 ${
        checked ? "bg-kit-accent" : "bg-kit-border"
      }`}
    >
      <span
        className={`inline-block size-[16px] rounded-full bg-white shadow-[0_1px_2px_rgba(0,0,0,0.3)] transition-transform duration-150 ${
          checked ? "translate-x-[15px]" : "translate-x-[1px]"
        }`}
      />
    </button>
  );
}

/** KitStatusIcon .working: a turning arc on a kitTile ring. */
export function Working({ size = 16 }: { size?: number }) {
  const r = 8;
  const circumference = 2 * Math.PI * r;
  return (
    <svg viewBox="0 0 20 20" width={size} height={size} className="animate-spin" aria-label="Working">
      <circle cx="10" cy="10" r={r} fill="none" stroke="var(--kit-tile)" strokeWidth="2.2" />
      <circle
        cx="10"
        cy="10"
        r={r}
        fill="none"
        stroke="currentColor"
        strokeWidth="2.2"
        strokeLinecap="round"
        strokeDasharray={`${circumference * 0.28} ${circumference}`}
        transform="rotate(-90 10 10)"
      />
    </svg>
  );
}

/** A 26 pt glyph tile on kitTile, like Operator's app tile without an app icon. */
export function Tile({ icon, className = "text-kit-secondary" }: { icon: HeroIconName; className?: string }) {
  return (
    <span className={`grid size-[26px] place-items-center rounded-[6px] bg-kit-tile ${className}`}>
      <HeroIcon name={icon} size={12} />
    </span>
  );
}

export function EmptyLine({ children }: { children: ReactNode }) {
  return <p className="px-6 pt-16 text-center text-[12px] text-kit-secondary">{children}</p>;
}
