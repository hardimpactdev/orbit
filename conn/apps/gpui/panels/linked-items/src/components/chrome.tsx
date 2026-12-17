// Conn chrome for the Linked items panel, ported from the sibling Tasks and API panels and the
// desktop design lab: ghost and toolbar icon buttons, pill buttons, status pills and glyphs, the
// unified empty state (`conn-ui/src/empty_state.rs`), notices and tooltips.

import {
  type ButtonHTMLAttributes,
  type ReactElement,
  type ReactNode,
  cloneElement,
  forwardRef,
  useCallback,
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
} from "react";
import { createPortal } from "react-dom";
import type { IconName, PillSpec, StatusGlyph, Tone } from "@/lib/presentation";
import { Icon } from "./Icon";

/** The ink of each status tone, for glyphs. */
export const TONE_COLOR: Record<Tone, string> = {
  success: "var(--status-success)",
  info: "var(--status-info)",
  error: "var(--status-error)",
  muted: "var(--status-muted)",
  warning: "var(--status-warning)",
};

/** The readable text ink of each tone, for pill labels. */
const TONE_TEXT: Record<Tone, string> = {
  success: "var(--success-foreground)",
  info: "var(--info-foreground)",
  error: "var(--destructive-foreground)",
  muted: "var(--muted-foreground)",
  warning: "var(--warning-foreground)",
};

/** A pill's tint: its tone at 14%, a neutral wash for muted. */
const TONE_FILL: Record<Tone, string> = {
  success: "color-mix(in srgb, var(--status-success) 14%, transparent)",
  info: "color-mix(in srgb, var(--status-info) 14%, transparent)",
  error: "color-mix(in srgb, var(--status-error) 14%, transparent)",
  muted: "color-mix(in srgb, var(--foreground) 7%, transparent)",
  warning: "color-mix(in srgb, var(--status-warning) 14%, transparent)",
};

/** A 16px status glyph in its tone, named by its tooltip and accessible label. */
export function StatusMark({ status, size = 16 }: { status: StatusGlyph; size?: number }) {
  return (
    <span
      role="img"
      aria-label={status.label}
      data-tone={status.tone}
      className="inline-flex shrink-0 items-center justify-center"
    >
      <Icon
        name={status.icon}
        size={size}
        className={status.turns ? "li-turn" : undefined}
        style={{ color: TONE_COLOR[status.tone] }}
      />
    </span>
  );
}

/** A rounded-full status pill: 18px tall, 12/16 text, tinted by tone. */
export function Pill({ spec }: { spec: PillSpec }) {
  return (
    <span
      data-tone={spec.tone}
      className="inline-flex h-[18px] shrink-0 items-center gap-1 rounded-full px-[7px] text-xs leading-4 whitespace-nowrap"
      style={{ background: TONE_FILL[spec.tone], color: TONE_TEXT[spec.tone] }}
    >
      {spec.icon ? <Icon name={spec.icon} size={12} /> : null}
      {spec.label}
    </span>
  );
}

type IconButtonProps = Omit<ButtonHTMLAttributes<HTMLButtonElement>, "children"> & {
  icon: IconName;
  label: string;
  /** The 32px bordered toolbar circle instead of the 24px ghost circle. */
  toolbar?: boolean;
  iconClassName?: string;
};

/**
 * `chrome::icon_button`: a 24px ghost circle with a 14px muted glyph and a pill hover. `toolbar`
 * makes it the 32px bordered `shell-control` circle with a 16px glyph that Conn's toolbars use.
 */
export const IconButton = forwardRef<HTMLButtonElement, IconButtonProps>(function IconButton(
  { icon, label, toolbar = false, className, iconClassName, ...props },
  ref,
) {
  return (
    <Tooltip text={label}>
      <button
        ref={ref}
        type="button"
        aria-label={label}
        className={`flex shrink-0 cursor-pointer items-center justify-center rounded-full text-muted-foreground hover:bg-shell-highlight hover:text-foreground disabled:cursor-default disabled:opacity-60 aria-expanded:bg-shell-highlight aria-expanded:text-foreground ${
          toolbar ? "size-8 border border-shell-divider-header bg-shell-control" : "size-6"
        } ${className ?? ""}`}
        {...props}
      >
        <Icon name={icon} size={toolbar ? 16 : 14} className={iconClassName} />
      </button>
    </Tooltip>
  );
});

/**
 * A 32px pill button. `secondary` is the bordered `shell-control` pill of Conn's empty states and
 * toolbars; `primary` is the filled call to action.
 */
export function PillButton({
  icon,
  variant = "secondary",
  className,
  children,
  ...props
}: ButtonHTMLAttributes<HTMLButtonElement> & {
  icon?: IconName;
  variant?: "primary" | "secondary";
}) {
  const shape = icon ? "gap-1.5 pr-3.5 pl-[11px]" : "px-3.5";
  const look =
    variant === "primary"
      ? "bg-primary font-medium text-primary-foreground hover:bg-primary/90 disabled:hover:bg-primary"
      : "border border-shell-divider-header bg-shell-control text-foreground hover:bg-shell-highlight disabled:hover:bg-shell-control";
  return (
    <button
      type="button"
      className={`flex h-8 shrink-0 cursor-pointer items-center justify-center rounded-full text-ui whitespace-nowrap disabled:cursor-default disabled:opacity-50 ${shape} ${look} ${className ?? ""}`}
      {...props}
    >
      {icon ? <Icon name={icon} size={14} /> : null}
      {children}
    </button>
  );
}

export interface EmptyAction {
  label: string;
  icon?: IconName;
  onClick: () => void;
}

/**
 * Conn's shared empty state: a 40px raised mark with a 10px radius and a 16px glyph, a 14px
 * medium title, a muted description up to 380px wide, and 32px pill actions. The top inset
 * follows the viewport (8%, at least 32px).
 */
export function EmptyState({
  icon,
  title,
  description,
  actions = [],
  label = "Linked items",
}: {
  icon: IconName;
  title: string;
  description: ReactNode;
  actions?: EmptyAction[];
  label?: string;
}) {
  return (
    <section
      aria-label={label}
      className="flex min-h-0 w-full flex-1 flex-col items-center overflow-y-auto px-6 pb-6 text-center"
      style={{ paddingTop: "max(32px, 8vh)" }}
    >
      <div className="mb-3.5 flex size-10 items-center justify-center rounded-[10px] border border-shell-divider-header bg-shell-control text-muted-foreground">
        <Icon name={icon} size={16} />
      </div>
      <h2 className="mb-1.5 text-sm font-medium text-foreground">{title}</h2>
      <p className="mb-4 max-w-[380px] text-ui leading-[19px] text-balance break-words text-muted-foreground">
        {description}
      </p>
      {actions.length > 0 ? (
        <div className="flex flex-wrap justify-center gap-2">
          {actions.map((action) => (
            <PillButton key={action.label} icon={action.icon} onClick={action.onClick}>
              {action.label}
            </PillButton>
          ))}
        </div>
      ) : null}
    </section>
  );
}

/** The centred 18px spinner Conn's panels show while a list loads. */
export function LoadingState({ label }: { label: string }) {
  return (
    <div
      role="status"
      aria-label={label}
      className="flex min-h-0 w-full flex-1 items-center justify-center text-muted-foreground"
    >
      <Icon name="spinner" size={18} className="li-spin" />
    </div>
  );
}

/** `chrome::warning_notice` in the error ink, with a dismiss button. */
export function Notice({ children, onDismiss }: { children: ReactNode; onDismiss: () => void }) {
  return (
    <div
      role="alert"
      className="mx-2 mt-2 flex shrink-0 items-center gap-2 rounded-xl py-2 pr-2 pl-3 text-ui"
      style={{ background: TONE_FILL.error, color: TONE_TEXT.error }}
    >
      <Icon name="error-circle" size={16} />
      <div className="min-w-0 flex-1 break-words">{children}</div>
      <IconButton
        icon="close"
        label="Dismiss"
        onClick={onDismiss}
        className="text-current hover:text-current"
      />
    </div>
  );
}

/** `TOOLTIP_SHOW_DELAY`: every `conn_tooltip` waits 600ms. */
const TOOLTIP_SHOW_DELAY_MS = 600;
/** The popup sits 12px clear of the pointer, as gpui-kit places it. */
const TOOLTIP_POINTER_GAP_PX = 12;

/**
 * Conn's hover tooltip (`ConnTooltip`): after 600ms, a 6px-radius popover-coloured box with the
 * theme border, 8×4 padding, 12/16.5 text up to 320px wide, 12px below and right of the pointer.
 */
export function Tooltip({
  text,
  children,
}: {
  text: string | null | undefined;
  children: ReactElement<Record<string, unknown>>;
}) {
  const [anchor, setAnchor] = useState<{ x: number; y: number } | null>(null);
  const pointer = useRef({ x: 0, y: 0 });
  const timer = useRef<ReturnType<typeof setTimeout> | null>(null);
  const bubble = useRef<HTMLDivElement | null>(null);
  const [pos, setPos] = useState<{ left: number; top: number } | null>(null);

  const clear = useCallback(() => {
    if (timer.current) clearTimeout(timer.current);
    timer.current = null;
  }, []);
  const hide = useCallback(() => {
    clear();
    setAnchor(null);
    setPos(null);
  }, [clear]);
  useEffect(() => clear, [clear]);

  useLayoutEffect(() => {
    if (!anchor || !bubble.current) return;
    const rect = bubble.current.getBoundingClientRect();
    const gap = TOOLTIP_POINTER_GAP_PX;
    let left = anchor.x + gap;
    let top = anchor.y + gap;
    if (left + rect.width > window.innerWidth - 4) left = Math.max(4, anchor.x - gap - rect.width);
    if (top + rect.height > window.innerHeight - 4) top = Math.max(4, anchor.y - gap - rect.height);
    setPos({ left, top });
  }, [anchor]);

  // The same tree with or without text, so a trigger never remounts (and loses focus) when its
  // tooltip comes and goes.
  if (!text) return <>{children}</>;
  const props = children.props as {
    onMouseEnter?: (event: React.MouseEvent<HTMLElement>) => void;
    onMouseMove?: (event: React.MouseEvent<HTMLElement>) => void;
    onMouseLeave?: (event: React.MouseEvent<HTMLElement>) => void;
    onMouseDown?: (event: React.MouseEvent<HTMLElement>) => void;
  };
  const trigger = cloneElement(children, {
    onMouseEnter: (event: React.MouseEvent<HTMLElement>) => {
      props.onMouseEnter?.(event);
      pointer.current = { x: event.clientX, y: event.clientY };
      clear();
      timer.current = setTimeout(() => setAnchor({ ...pointer.current }), TOOLTIP_SHOW_DELAY_MS);
    },
    onMouseMove: (event: React.MouseEvent<HTMLElement>) => {
      props.onMouseMove?.(event);
      pointer.current = { x: event.clientX, y: event.clientY };
    },
    onMouseLeave: (event: React.MouseEvent<HTMLElement>) => {
      props.onMouseLeave?.(event);
      hide();
    },
    onMouseDown: (event: React.MouseEvent<HTMLElement>) => {
      props.onMouseDown?.(event);
      hide();
    },
  });
  return (
    <>
      {trigger}
      {anchor
        ? createPortal(
            <div
              ref={bubble}
              role="tooltip"
              className="pointer-events-none fixed z-50 max-w-[320px] rounded-[6px] border border-border bg-popover px-[8px] py-[4px] text-[12px] leading-[16.5px] whitespace-pre-line text-popover-foreground"
              style={{
                left: pos?.left ?? -9999,
                top: pos?.top ?? -9999,
                boxShadow: "var(--tooltip-shadow)",
              }}
            >
              {text}
            </div>,
            document.body,
          )
        : null}
    </>
  );
}
