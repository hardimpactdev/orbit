import type { ReactNode } from "react";
import { cn } from "@/lib/format";

export type Tone = "neutral" | "success" | "warning" | "danger" | "info";

export function toneForStatus(status: string | null | undefined): Tone {
  const s = (status ?? "").toLowerCase();
  if (["online", "active", "running", "succeeded", "ok", "done", "healthy", "connected"].includes(s)) {
    return "success";
  }
  if (["pending", "creating", "removing", "destroying", "activating", "deactivating", "reloading"].includes(s)) {
    return "info";
  }
  if (["stopped", "inactive", "skipped", "drifted", "unverified", "stopping"].includes(s)) {
    return "warning";
  }
  if (["failed", "offline", "disconnected"].includes(s)) {
    return "danger";
  }
  return "neutral";
}

const DOT_STYLES: Record<Tone, string> = {
  neutral: "bg-muted-foreground/60",
  success: "bg-success",
  warning: "bg-warning",
  danger: "bg-destructive",
  info: "bg-info",
};

const PILL_STYLES: Record<Tone, string> = {
  neutral: "bg-secondary/80 text-muted-foreground border-shell-divider",
  success: "bg-success/12 text-success-foreground border-success/25",
  warning: "bg-warning/12 text-warning-foreground border-warning/25",
  danger: "bg-destructive/14 text-destructive-foreground border-destructive/30",
  info: "bg-info/14 text-info-foreground border-info/30",
};

export function StatusDot({
  tone,
  pulse = false,
  className,
}: {
  tone: Tone;
  pulse?: boolean;
  className?: string;
}) {
  return (
    <span className={cn("relative inline-flex h-2 w-2 shrink-0", className)}>
      {pulse && (
        <span
          className={cn(
            "absolute inline-flex h-full w-full animate-ping rounded-full opacity-60",
            DOT_STYLES[tone],
          )}
        />
      )}
      <span className={cn("relative inline-flex h-2 w-2 rounded-full", DOT_STYLES[tone])} />
    </span>
  );
}

export function Badge({
  children,
  tone = "neutral",
  mono = false,
  className,
}: {
  children: ReactNode;
  tone?: Tone;
  mono?: boolean;
  className?: string;
}) {
  return (
    <span
      className={cn(
        "inline-flex items-center gap-1 rounded-[5px] border px-1.5 py-0.5 text-xs leading-[14px] font-medium whitespace-nowrap",
        PILL_STYLES[tone],
        mono && "font-mono text-xs",
        className,
      )}
    >
      {children}
    </span>
  );
}

export function StatusBadge({ status, pulse }: { status: string | null | undefined; pulse?: boolean }) {
  const label = status || "unknown";
  const tone = toneForStatus(label);
  return (
    <Badge tone={tone}>
      <StatusDot tone={tone} pulse={pulse ?? (tone === "info" || label.toLowerCase() === "running")} />
      {label}
    </Badge>
  );
}

export function SectionCard({
  title,
  subtitle,
  action,
  children,
  className,
}: {
  title: string;
  subtitle?: string;
  action?: ReactNode;
  children: ReactNode;
  className?: string;
}) {
  return (
    <section
      className={cn(
        "rounded-lg border border-shell-divider bg-card/85 overflow-hidden",
        className,
      )}
    >
      <div className="flex items-center justify-between gap-2 border-b border-shell-divider/70 px-3 py-2">
        <div className="min-w-0">
          <h2 className="text-ui font-semibold tracking-tight text-foreground truncate">
            {title}
          </h2>
          {subtitle && (
            <p className="text-xs text-muted-foreground truncate">{subtitle}</p>
          )}
        </div>
        {action && <div className="shrink-0">{action}</div>}
      </div>
      <div>{children}</div>
    </section>
  );
}

export function EmptyState({
  title,
  detail,
  action,
}: {
  title: string;
  detail?: string;
  action?: ReactNode;
}) {
  return (
    <div className="flex flex-col items-center justify-center px-6 py-10 text-center">
      <p className="text-ui font-medium text-foreground">{title}</p>
      {detail && <p className="mt-1 max-w-xs text-ui text-muted-foreground">{detail}</p>}
      {action && <div className="mt-3">{action}</div>}
    </div>
  );
}
