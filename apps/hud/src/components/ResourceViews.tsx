import { useEffect, useMemo, useState, type ReactNode } from "react";
import { GitBranch, Lock, Unlock } from "lucide-react";
import { Badge, EmptyState, StatusBadge, StatusDot, toneForStatus } from "@/components/Badges";
import { cn, formatDurationMs, formatRelativeTime, formatSeconds, secondsSince } from "@/lib/format";
import { isMismatched } from "@/lib/process";
import { useHudStore } from "@/store/hudStore";
import type { InspectorTarget, OrbitOperation } from "@/types";

export function matchesQuery(query: string, ...fields: Array<string | number | null | undefined>): boolean {
  const q = query.trim().toLowerCase();
  if (!q) return true;
  return fields.some((f) => f !== null && f !== undefined && String(f).toLowerCase().includes(q));
}

function sameNode(filter: string | null, node: string | null | undefined): boolean {
  return !filter || (node ?? "").toLowerCase() === filter.toLowerCase();
}

function sameStatus(filter: string | null, ...values: Array<string | null | undefined>): boolean {
  return !filter || values.some((v) => (v ?? "").toLowerCase() === filter.toLowerCase());
}

/** A clock that ticks every `ms`, for "seen N s ago" computed in the client (a heartbeat sends no event). */
export function useNow(ms = 1000): number {
  const [now, setNow] = useState(() => Date.now());
  useEffect(() => {
    const t = window.setInterval(() => setNow(Date.now()), ms);
    return () => window.clearInterval(t);
  }, [ms]);
  return now;
}

function Row({ target, children }: { target: InspectorTarget; children: ReactNode }) {
  const inspector = useHudStore((s) => s.inspector);
  const openInspector = useHudStore((s) => s.openInspector);
  return (
    <div
      onClick={() => openInspector(target)}
      role="button"
      tabIndex={0}
      data-record-row
      data-selected={inspector?.kind === target.kind && inspector.id === target.id}
      data-record-id={`${target.kind}:${target.id}`}
      className="group flex cursor-pointer items-center justify-between gap-2 rounded-lg px-2 py-1.5 outline-none transition-colors hover:bg-foreground/4 focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-inset data-[selected=true]:bg-foreground/6"
    >
      {children}
    </div>
  );
}

function Meta({ children }: { children: ReactNode }) {
  return <div className="mt-0.5 flex flex-wrap items-center gap-1.5 text-xs text-muted-foreground">{children}</div>;
}

const Dot = () => <span>·</span>;

function List({ empty, children }: { empty: boolean; children: ReactNode }) {
  if (empty) return <EmptyState title="Nothing matches" detail="Clear the search or filters." />;
  return <div className="flex flex-col gap-0.5 p-1">{children}</div>;
}

export function NodesView() {
  const nodes = useHudStore((s) => s.nodes);
  const query = useHudStore((s) => s.query);
  const statusFilter = useHudStore((s) => s.statusFilter);
  const now = useNow();
  const rows = useMemo(
    () =>
      nodes
        .filter((n) => sameStatus(statusFilter, n.online ? "online" : "offline", n.health))
        .filter((n) => matchesQuery(query, n.name, n.host, n.platform, n.roles.map((r) => r.role).join(" ")))
        .sort((a, b) => a.name.localeCompare(b.name)),
    [nodes, query, statusFilter],
  );
  return (
    <List empty={rows.length === 0}>
      {rows.map((node) => {
        const seen = secondsSince(node.last_seen, now);
        return (
          <Row key={node.name} target={{ kind: "node", id: node.name }}>
            <div className="min-w-0 flex-1">
              <div className="flex flex-wrap items-center gap-1.5">
                <StatusDot tone={node.online ? "success" : "danger"} />
                <span className="font-medium text-foreground">{node.name}</span>
                <Badge tone={node.online ? "success" : "danger"}>{node.online ? "online" : "offline"}</Badge>
                {node.health !== "healthy" && node.health !== "offline" && (
                  <Badge tone={toneForStatus(node.health)}>{node.health}</Badge>
                )}
                {node.reboot_required && <Badge tone="warning">Reboot required</Badge>}
              </div>
              <Meta>
                <span className="font-mono">{node.host}</span>
                <Dot />
                <span>{node.platform}</span>
                {node.version && (
                  <>
                    <Dot />
                    <span className="font-mono">{node.version}</span>
                  </>
                )}
                <Dot />
                <span data-testid="last-seen">{seen === null ? "never seen" : `seen ${formatSeconds(seen)} ago`}</span>
              </Meta>
              {node.roles.length > 0 && (
                <div className="mt-1.5 flex flex-wrap gap-1">
                  {node.roles.map((r) => (
                    <Badge key={r.role} mono tone={r.status === "active" ? "neutral" : toneForStatus(r.status)}>
                      {r.role}
                      {r.status !== "active" && <span className="opacity-75">· {r.status}</span>}
                    </Badge>
                  ))}
                </div>
              )}
            </div>
          </Row>
        );
      })}
    </List>
  );
}

export function InstancesView() {
  const instances = useHudStore((s) => s.instances);
  const query = useHudStore((s) => s.query);
  const nodeFilter = useHudStore((s) => s.nodeFilter);
  const statusFilter = useHudStore((s) => s.statusFilter);
  const rows = useMemo(
    () =>
      instances
        .filter((i) => sameNode(nodeFilter, i.node) && sameStatus(statusFilter, i.status))
        .filter((i) => matchesQuery(query, i.name, i.project, i.node, i.branch, i.domain, i.status))
        .sort((a, b) => a.project.localeCompare(b.project) || a.name.localeCompare(b.name)),
    [instances, query, nodeFilter, statusFilter],
  );
  return (
    <List empty={rows.length === 0}>
      {rows.map((inst) => (
        <Row key={inst.id} target={{ kind: "instance", id: inst.id }}>
          <div className="min-w-0 flex-1">
            <div className="flex flex-wrap items-center gap-1.5">
              <StatusDot tone={toneForStatus(inst.status)} pulse={inst.status === "creating" || inst.status === "destroying"} />
              <span className="truncate font-medium text-foreground">
                {inst.project}/{inst.name}
              </span>
              <Badge mono>{inst.node}</Badge>
              {inst.kind === "production" && <Badge tone="info">production</Badge>}
              {inst.branch && (
                <Badge mono>
                  <GitBranch className="h-2.5 w-2.5" />
                  {inst.branch}
                </Badge>
              )}
            </div>
            <Meta>
              {inst.url ? (
                <span className="truncate font-mono text-info-foreground">{inst.url}</span>
              ) : (
                <span>No route</span>
              )}
              <Dot />
              <span>updated {formatRelativeTime(inst.updated_at)}</span>
            </Meta>
          </div>
          <StatusBadge status={inst.status} />
        </Row>
      ))}
    </List>
  );
}

export function RoutesView() {
  const routes = useHudStore((s) => s.routes);
  const query = useHudStore((s) => s.query);
  const nodeFilter = useHudStore((s) => s.nodeFilter);
  const statusFilter = useHudStore((s) => s.statusFilter);
  const rows = useMemo(
    () =>
      routes
        .filter((r) => sameNode(nodeFilter, r.node) && sameStatus(statusFilter, r.status, r.publication))
        .filter((r) => matchesQuery(query, r.domain, r.node, r.upstream, r.publication, r.instance_id)),
    [routes, query, nodeFilter, statusFilter],
  );
  return (
    <List empty={rows.length === 0}>
      {rows.map((route) => (
        <Row key={route.id} target={{ kind: "route", id: route.id }}>
          <div className="min-w-0 flex-1">
            <div className="flex flex-wrap items-center gap-1.5">
              <StatusDot tone={toneForStatus(route.status)} />
              <span className="truncate font-mono font-medium text-foreground">{route.domain}</span>
              <Badge tone={route.publication === "public" ? "info" : "neutral"}>
                {route.publication === "public" ? <Unlock className="h-2.5 w-2.5" /> : <Lock className="h-2.5 w-2.5" />}
                {route.publication}
              </Badge>
            </div>
            <Meta>
              <span className="font-mono">{route.node}</span>
              <Dot />
              <span className="truncate font-mono">
                {route.instance_id !== null ? `instance #${route.instance_id}` : (route.upstream ?? "no upstream")}
              </span>
              {route.targets.length > 0 && (
                <>
                  <Dot />
                  <span>{route.targets.length} targets</span>
                </>
              )}
            </Meta>
          </div>
          <StatusBadge status={route.status} />
        </Row>
      ))}
    </List>
  );
}

export function ProcessesView() {
  const processes = useHudStore((s) => s.processes);
  const instances = useHudStore((s) => s.instances);
  const query = useHudStore((s) => s.query);
  const nodeFilter = useHudStore((s) => s.nodeFilter);
  const statusFilter = useHudStore((s) => s.statusFilter);
  const owners = useMemo(() => new Map(instances.map((i) => [i.id, `${i.project}/${i.name}`])), [instances]);
  const rows = useMemo(
    () =>
      processes
        .filter((p) => sameNode(nodeFilter, p.node) && sameStatus(statusFilter, p.status, p.runtime_status, p.desired_state))
        .filter((p) => matchesQuery(query, p.name, p.node, p.runtime_status, p.status, owners.get(p.instance_id ?? -1)))
        .sort((a, b) => a.node.localeCompare(b.node) || a.name.localeCompare(b.name)),
    [processes, owners, query, nodeFilter, statusFilter],
  );
  return (
    <List empty={rows.length === 0}>
      {rows.map((p) => {
        const mismatch = isMismatched(p);
        return (
          <Row key={p.id} target={{ kind: "process", id: p.id }}>
            <div className="min-w-0 flex-1">
              <div className="flex flex-wrap items-center gap-1.5">
                <StatusDot tone={toneForStatus(p.runtime_status ?? p.status)} pulse={p.status === "creating"} />
                <span className="truncate font-medium text-foreground">{p.name}</span>
                <Badge mono>{p.node}</Badge>
                {mismatch && <Badge tone="warning">wants {p.desired_state}</Badge>}
              </div>
              <Meta>
                <span>{p.instance_id !== null ? (owners.get(p.instance_id) ?? `instance #${p.instance_id}`) : "node"}</span>
                <Dot />
                <span className="font-mono">{p.runtime}</span>
                <Dot />
                <span>record {p.status}</span>
              </Meta>
            </div>
            <StatusBadge status={p.runtime_status ?? p.status} />
          </Row>
        );
      })}
    </List>
  );
}

/** An Operation's phases as a compact bar of steps. */
export function OperationProgress({ op, compact = false }: { op: OrbitOperation; compact?: boolean }) {
  const phases = op.progress ?? [];
  if (phases.length === 0) return null;
  const done = phases.filter((p) => p.state === "done" || p.state === "skipped").length;
  const current = phases.find((p) => p.state === "running" || p.state === "failed");
  return (
    <div className="flex flex-col gap-1" data-testid="operation-progress">
      <div className="flex gap-0.5">
        {phases.map((p) => (
          <span
            key={p.phase}
            title={`${p.phase}: ${p.state}${p.seconds !== null ? ` (${formatSeconds(p.seconds)})` : ""}`}
            className={cn(
              "h-1 flex-1 rounded-full",
              p.state === "done" && "bg-success",
              p.state === "skipped" && "bg-muted-foreground/40",
              p.state === "running" && "animate-pulse bg-info",
              p.state === "failed" && "bg-destructive",
            )}
          />
        ))}
      </div>
      {!compact || current ? (
        <div className="text-xs text-muted-foreground">
          {done}/{phases.length} phases{current ? ` · ${current.phase} ${current.state}` : ""}
        </div>
      ) : null}
    </div>
  );
}

export function OperationsView() {
  const operations = useHudStore((s) => s.operations);
  const query = useHudStore((s) => s.query);
  const nodeFilter = useHudStore((s) => s.nodeFilter);
  const statusFilter = useHudStore((s) => s.statusFilter);
  const rows = useMemo(
    () =>
      operations
        .filter((o) => sameNode(nodeFilter, o.node) && sameStatus(statusFilter, o.status))
        .filter((o) => matchesQuery(query, o.kind, o.node, o.status, o.id, o.error)),
    [operations, query, nodeFilter, statusFilter],
  );
  return (
    <List empty={rows.length === 0}>
      {rows.map((op) => (
        <Row key={op.id} target={{ kind: "operation", id: op.id }}>
          <div className="min-w-0 flex-1">
            <div className="flex flex-wrap items-center gap-1.5">
              <StatusDot tone={toneForStatus(op.status)} pulse={op.status === "running"} />
              <span className="truncate font-mono font-medium text-foreground">{op.kind}</span>
              <Badge mono>{op.node}</Badge>
            </div>
            <Meta>
              <span className="font-mono">{op.id.slice(0, 8)}</span>
              <Dot />
              <span>{formatRelativeTime(op.created_at)}</span>
              {op.finished_at && (
                <>
                  <Dot />
                  <span>took {formatDurationMs(Date.parse(op.finished_at) - Date.parse(op.created_at))}</span>
                </>
              )}
            </Meta>
            {op.error && <div className="mt-0.5 truncate font-mono text-xs text-destructive-foreground">{op.error}</div>}
            {op.status === "running" && (
              <div className="mt-1">
                <OperationProgress op={op} compact />
              </div>
            )}
          </div>
          <StatusBadge status={op.status} />
        </Row>
      ))}
    </List>
  );
}

export function ActivityView() {
  const activities = useHudStore((s) => s.activities);
  const query = useHudStore((s) => s.query);
  const nodeFilter = useHudStore((s) => s.nodeFilter);
  const statusFilter = useHudStore((s) => s.statusFilter);
  const openInspector = useHudStore((s) => s.openInspector);
  const rows = useMemo(
    () =>
      activities
        .filter((a) => (!nodeFilter || sameNode(nodeFilter, a.target_node) || sameNode(nodeFilter, a.caller_node)) && sameStatus(statusFilter, a.status))
        .filter((a) => matchesQuery(query, a.command, a.caller_node, a.target_node, a.target_type, a.target_id, a.error_code, a.message)),
    [activities, query, nodeFilter, statusFilter],
  );
  return (
    <List empty={rows.length === 0}>
      {rows.map((a) => (
        <div
          key={a.id}
          data-activity-row
          className="flex items-center justify-between gap-2 rounded-lg px-2 py-1.5 hover:bg-foreground/4"
        >
          <div className="min-w-0 flex-1">
            <div className="flex flex-wrap items-center gap-1.5">
              <StatusDot tone={toneForStatus(a.status)} />
              <span className="truncate font-mono font-medium text-foreground">{a.command}</span>
              {a.target_type && a.target_id && (
                <Badge mono>
                  {a.target_type}:{a.target_id}
                </Badge>
              )}
            </div>
            <Meta>
              <span>{a.caller_node ? `by ${a.caller_node}` : "by API token"}</span>
              {a.target_node && (
                <>
                  <Dot />
                  <span>on {a.target_node}</span>
                </>
              )}
              <Dot />
              <span>{formatRelativeTime(a.created_at)}</span>
              {a.duration_ms !== null && (
                <>
                  <Dot />
                  <span>{formatDurationMs(a.duration_ms)}</span>
                </>
              )}
              {a.operation_id && (
                <>
                  <Dot />
                  <button
                    type="button"
                    className="font-mono text-info-foreground hover:underline"
                    onClick={() => openInspector({ kind: "operation", id: a.operation_id! })}
                  >
                    op {a.operation_id.slice(0, 8)}
                  </button>
                </>
              )}
            </Meta>
            {(a.error_code || a.message) && a.status === "failed" && (
              <div className="mt-0.5 truncate font-mono text-xs text-destructive-foreground">
                {a.error_code}
                {a.message ? `: ${a.message}` : ""}
              </div>
            )}
          </div>
          <StatusBadge status={a.status} />
        </div>
      ))}
    </List>
  );
}
