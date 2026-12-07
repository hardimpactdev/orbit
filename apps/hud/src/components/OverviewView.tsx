import { Activity, Box, CheckCircle2, Cpu, Globe, Server, Zap } from "lucide-react";
import { Badge, SectionCard, StatusBadge, StatusDot } from "@/components/Badges";
import { OperationProgress } from "@/components/ResourceViews";
import { cn, formatRelativeTime, formatSeconds } from "@/lib/format";
import { useHudStore } from "@/store/hudStore";
import type { HudTab } from "@/types";

export function OverviewView() {
  const status = useHudStore((s) => s.status);
  const nodes = useHudStore((s) => s.nodes);
  const instances = useHudStore((s) => s.instances);
  const routes = useHudStore((s) => s.routes);
  const processes = useHudStore((s) => s.processes);
  const operations = useHudStore((s) => s.operations);
  const activities = useHudStore((s) => s.activities);
  const setTab = useHudStore((s) => s.setTab);
  const openInspector = useHudStore((s) => s.openInspector);

  const onlineNodes = nodes.filter((n) => n.online).length;
  const runningProcesses = processes.filter((p) => p.runtime_status === "running").length;
  const mismatched = processes.filter(
    (p) => p.desired_state === "running" && p.runtime_status !== null && p.runtime_status !== "running",
  ).length;
  const activeInstances = instances.filter((i) => i.status === "active").length;
  const activeRoutes = routes.filter((r) => r.status === "active").length;
  const runningOps = operations.filter((o) => o.status === "running");
  const failedOps = operations.filter((o) => o.status === "failed").length;

  const kpis: Array<{ label: string; value: string; sub: string; tab: HudTab; icon: typeof Server; alert?: boolean }> = [
    {
      label: "Nodes",
      value: `${onlineNodes}/${nodes.length}`,
      sub: nodes.length > onlineNodes ? `${nodes.length - onlineNodes} offline` : "all online",
      tab: "nodes",
      icon: Server,
      alert: nodes.length > 0 && onlineNodes < nodes.length,
    },
    {
      label: "Instances",
      value: `${activeInstances}/${instances.length}`,
      sub: `${activeRoutes} active routes`,
      tab: "instances",
      icon: Box,
    },
    {
      label: "Processes",
      value: `${runningProcesses}/${processes.length}`,
      sub: mismatched > 0 ? `${mismatched} not as desired` : "all as desired",
      tab: "processes",
      icon: Cpu,
      alert: mismatched > 0,
    },
    {
      label: "Operations",
      value: String(runningOps.length),
      sub: failedOps > 0 ? `${failedOps} failed recently` : "running",
      tab: "operations",
      icon: Zap,
      alert: failedOps > 0,
    },
  ];

  return (
    <div className="space-y-3 p-3" data-testid="overview">
      <div className="grid grid-cols-2 gap-2 @min-[480px]:grid-cols-4">
        {kpis.map((item) => {
          const Icon = item.icon;
          return (
            <button
              key={item.label}
              type="button"
              data-kpi={item.label.toLowerCase()}
              onClick={() => setTab(item.tab)}
              className={cn(
                "group flex flex-col gap-1 rounded-lg border border-shell-divider bg-card/85 p-2.5 text-left transition-colors hover:border-primary/40 hover:bg-muted/70",
                item.alert && "border-warning/35",
              )}
            >
              <div className="flex items-center justify-between text-muted-foreground">
                <span className="text-xs font-medium">{item.label}</span>
                <Icon className="h-3.5 w-3.5 opacity-70 group-hover:text-foreground" />
              </div>
              <div className="text-[17px] leading-tight font-semibold tracking-tight text-foreground tabular-nums">
                {item.value}
              </div>
              <div className={cn("truncate text-xs", item.alert ? "text-warning-foreground" : "text-muted-foreground")}>
                {item.sub}
              </div>
            </button>
          );
        })}
      </div>

      {runningOps.length > 0 && (
        <SectionCard
          title="Running Operations"
          subtitle={`${runningOps.length} running`}
          action={
            <button type="button" onClick={() => setTab("operations")} className="text-xs text-muted-foreground hover:text-foreground">
              View all
            </button>
          }
        >
          <div className="divide-y divide-shell-divider/60">
            {runningOps.slice(0, 5).map((op) => (
              <button
                key={op.id}
                type="button"
                onClick={() => openInspector({ kind: "operation", id: op.id })}
                className="flex w-full flex-col gap-1 px-3 py-2 text-left hover:bg-muted/55"
              >
                <div className="flex items-center gap-1.5">
                  <StatusDot tone="info" pulse />
                  <span className="truncate font-mono font-medium text-foreground">{op.kind}</span>
                  <Badge mono>{op.node}</Badge>
                  <span className="ml-auto text-xs text-muted-foreground">{formatRelativeTime(op.created_at)}</span>
                </div>
                <OperationProgress op={op} compact />
              </button>
            ))}
          </div>
        </SectionCard>
      )}

      <SectionCard
        title="Recent activity"
        subtitle="Changes and failures"
        action={
          <button type="button" onClick={() => setTab("activity")} className="text-xs text-muted-foreground hover:text-foreground">
            View all
          </button>
        }
      >
        <div className="divide-y divide-shell-divider/60">
          {activities.slice(0, 6).map((a) => (
            <div key={a.id} className="flex items-center justify-between gap-2 px-3 py-1.5">
              <div className="flex min-w-0 items-center gap-1.5">
                <StatusDot tone={a.status === "failed" ? "danger" : a.status === "running" ? "info" : "success"} />
                <span className="truncate font-mono text-foreground">{a.command}</span>
                {a.target_node && <Badge mono>{a.target_node}</Badge>}
              </div>
              <span className="shrink-0 text-xs text-muted-foreground">{formatRelativeTime(a.created_at)}</span>
            </div>
          ))}
          {activities.length === 0 && <div className="px-3 py-2.5 text-ui text-muted-foreground">No activity yet</div>}
        </div>
      </SectionCard>

      <SectionCard
        title="Gateway"
        subtitle={status ? `Up ${formatSeconds(status.uptime_secs)}` : "Awaiting status"}
        action={
          status && (
            <Badge tone={status.nats_connected && status.database_ok ? "success" : "warning"}>
              {status.nats_connected && status.database_ok ? <CheckCircle2 className="h-3 w-3" /> : <Activity className="h-3 w-3" />}
              {status.nats_connected && status.database_ok ? "ok" : "degraded"}
            </Badge>
          )
        }
      >
        <dl className="grid grid-cols-2 gap-x-3 gap-y-1.5 px-3 py-2.5 text-ui">
          <div>
            <dt className="text-xs text-muted-foreground">Version</dt>
            <dd className="font-mono text-foreground">{status?.version ?? "—"}</dd>
          </div>
          <div>
            <dt className="text-xs text-muted-foreground">NATS</dt>
            <dd className="text-foreground">{status ? <StatusBadge status={status.nats_connected ? "connected" : "disconnected"} /> : "—"}</dd>
          </div>
          <div>
            <dt className="text-xs text-muted-foreground">Database</dt>
            <dd className="text-foreground">{status ? <StatusBadge status={status.database_ok ? "ok" : "failed"} /> : "—"}</dd>
          </div>
          <div>
            <dt className="text-xs text-muted-foreground">Routes</dt>
            <dd className="inline-flex items-center gap-1 text-foreground tabular-nums">
              <Globe className="h-3 w-3 opacity-70" />
              {routes.length}
            </dd>
          </div>
        </dl>
      </SectionCard>
    </div>
  );
}
