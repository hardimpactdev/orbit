import { ChevronLeft, FileText, RefreshCw } from "lucide-react";
import type { ReactNode } from "react";
import { Badge, StatusBadge, toneForStatus } from "@/components/Badges";
import { OperationProgress, useNow } from "@/components/ResourceViews";
import { cn, formatRelativeTime, formatSeconds, secondsSince } from "@/lib/format";
import { SECTION_TITLES, sectionForRecord, type PanelRoute } from "@/lib/panelRoute";
import { useHudStore } from "@/store/hudStore";

function Field({ label, children, mono = false }: { label: string; children: ReactNode; mono?: boolean }) {
  return (
    <div className="min-w-0">
      <dt className="text-xs text-muted-foreground">{label}</dt>
      <dd className={cn("m-0 truncate text-foreground", mono && "font-mono")}>{children ?? "—"}</dd>
    </div>
  );
}

export function InspectorDrawer({ navigate }: { navigate: (route: PanelRoute) => void }) {
  const inspector = useHudStore((s) => s.inspector);
  const nodes = useHudStore((s) => s.nodes);
  const instances = useHudStore((s) => s.instances);
  const routes = useHudStore((s) => s.routes);
  const processes = useHudStore((s) => s.processes);
  const operations = useHudStore((s) => s.operations);
  const logsText = useHudStore((s) => s.logsText);
  const logsLoading = useHudStore((s) => s.logsLoading);
  const logsError = useHudStore((s) => s.logsError);
  const openInspector = useHudStore((s) => s.openInspector);
  const loadInspectorLogs = useHudStore((s) => s.loadInspectorLogs);
  const now = useNow();

  if (!inspector) return null;

  const node = inspector.kind === "node" ? nodes.find((n) => n.name === inspector.id) : undefined;
  const instance = inspector.kind === "instance" ? instances.find((i) => i.id === inspector.id) : undefined;
  const route = inspector.kind === "route" ? routes.find((r) => r.id === inspector.id) : undefined;
  const process = inspector.kind === "process" ? processes.find((p) => p.id === inspector.id) : undefined;
  const op = inspector.kind === "operation" ? operations.find((o) => o.id === inspector.id) : undefined;
  const found = Boolean(node ?? instance ?? route ?? process ?? op);
  const section = sectionForRecord(inspector.kind);

  const title =
    node?.name ??
    (instance ? `${instance.project}/${instance.name}` : undefined) ??
    route?.domain ??
    process?.name ??
    op?.kind ??
    `${inspector.kind} ${inspector.id}`;
  const status = node ? (node.online ? "online" : "offline") : (instance?.status ?? route?.status ?? process?.runtime_status ?? process?.status ?? op?.status);

  const nodeLink = (name: string) => (
    <button type="button" className="font-mono text-info-foreground hover:underline" onClick={() => navigate({ tab: "nodes", record: { kind: "node", id: name } })}>
      {name}
    </button>
  );
  const instanceLink = (id: number | null) => {
    if (id === null) return null;
    const i = instances.find((x) => x.id === id);
    return (
      <button type="button" className="text-info-foreground hover:underline" onClick={() => navigate({ tab: "instances", record: { kind: "instance", id } })}>
        {i ? `${i.project}/${i.name}` : `#${id}`}
      </button>
    );
  };

  return (
    <section aria-label={`${inspector.kind} record`} data-testid="record-pane" className="flex min-h-0 flex-1 flex-col bg-background">
      <nav aria-label="Record path" className="flex h-9 shrink-0 items-center gap-2 border-b border-shell-divider px-3 text-ui">
        <button
          type="button"
          aria-label="Back to list"
          title="Back (Esc)"
          onClick={() => openInspector(null)}
          className="flex shrink-0 cursor-pointer items-center rounded-sm text-muted-foreground transition-colors hover:text-foreground"
        >
          <ChevronLeft aria-hidden className="size-4 shrink-0" />
        </button>
        <button type="button" onClick={() => navigate({ tab: section, record: null })} className="text-muted-foreground hover:text-foreground">
          {SECTION_TITLES[section]}
        </button>
        <span aria-hidden className="text-muted-foreground/60">/</span>
        <span aria-current="page" className="min-w-0 truncate text-foreground/85">{title}</span>
      </nav>

      <div className="min-h-0 flex-1 overflow-y-auto">
        <div className="flex min-w-0 items-center gap-2 px-4.5 pt-4">
          <h2 className="m-0 min-w-0 truncate text-lg leading-6 font-medium text-foreground">{title}</h2>
          {status && <StatusBadge status={status} />}
        </div>
        {!found && (
          <p data-testid="record-missing" className="m-0 px-4.5 pt-2 text-ui text-muted-foreground">
            This {inspector.kind} is not in the current lists. It may have been removed, or the lists have not loaded.
          </p>
        )}

        <dl className="grid grid-cols-2 gap-x-3 gap-y-2 px-4.5 pt-3 text-ui">
          {node && (
            <>
              <Field label="Host" mono>{node.host}</Field>
              <Field label="Platform">{node.platform}</Field>
              <Field label="Health">
                <Badge tone={toneForStatus(node.health)}>{node.health}</Badge>
                {node.reboot_required && <Badge tone="warning" className="ml-1">Reboot required</Badge>}
              </Field>
              <Field label="Last seen">
                {(() => {
                  const s = secondsSince(node.last_seen, now);
                  return s === null ? "never" : `${formatSeconds(s)} ago`;
                })()}
              </Field>
              <Field label="Agent version" mono>{node.version}</Field>
              <Field label="Added">{formatRelativeTime(node.created_at)}</Field>
            </>
          )}
          {instance && (
            <>
              <Field label="Project">{instance.project}</Field>
              <Field label="Node">{nodeLink(instance.node)}</Field>
              <Field label="Branch" mono>{instance.branch}</Field>
              <Field label="Kind">{instance.kind}</Field>
              <Field label="URL" mono>{instance.url}</Field>
              <Field label="Container" mono>{instance.container}</Field>
              <Field label="Updated">{formatRelativeTime(instance.updated_at)}</Field>
            </>
          )}
          {route && (
            <>
              <Field label="Node">{nodeLink(route.node)}</Field>
              <Field label="Publication">{route.publication}</Field>
              <Field label="Instance">{instanceLink(route.instance_id)}</Field>
              <Field label="Upstream" mono>{route.upstream}</Field>
              <Field label="Targets">{route.targets.length > 0 ? route.targets.map((t) => `#${t}`).join(", ") : "—"}</Field>
            </>
          )}
          {process && (
            <>
              <Field label="Node">{nodeLink(process.node)}</Field>
              <Field label="Owner">{process.instance_id !== null ? instanceLink(process.instance_id) : "node"}</Field>
              <Field label="Runtime" mono>{process.runtime}</Field>
              <Field label="Desired">{process.desired_state}</Field>
              <Field label="Record">{process.status}</Field>
              <Field label="Unit state">{process.runtime_status}</Field>
            </>
          )}
          {op && (
            <>
              <Field label="Node">{nodeLink(op.node)}</Field>
              <Field label="Id" mono>{op.id}</Field>
              <Field label="Started">{formatRelativeTime(op.created_at)}</Field>
              <Field label="Finished">{op.finished_at ? formatRelativeTime(op.finished_at) : "—"}</Field>
            </>
          )}
        </dl>

        {node && node.roles.length > 0 && (
          <div className="px-4.5 pt-3">
            <div className="text-xs text-muted-foreground">Roles</div>
            <div className="mt-1 flex flex-wrap gap-1">
              {node.roles.map((r) => (
                <Badge key={r.role} mono tone={toneForStatus(r.status)}>
                  {r.role} · {r.status}
                </Badge>
              ))}
            </div>
          </div>
        )}

        {op && (
          <div className="px-4.5 pt-3">
            {op.error && <div className="mb-2 font-mono text-xs text-destructive-foreground">{op.error}</div>}
            <OperationProgress op={op} />
            <ol className="mt-2 flex flex-col gap-0.5 text-ui">
              {(op.progress ?? []).map((p) => (
                <li key={p.phase} className="flex items-center justify-between gap-2">
                  <span className="font-mono text-foreground/90">{p.phase}</span>
                  <span className="flex items-center gap-2 text-xs text-muted-foreground">
                    {p.seconds !== null && formatSeconds(p.seconds)}
                    <StatusBadge status={p.state} />
                  </span>
                </li>
              ))}
            </ol>
          </div>
        )}

        {process && (
          <div className="px-4.5 pt-4 pb-4">
            <div className="flex items-center justify-between">
              <span className="text-xs text-muted-foreground">Logs</span>
              <button
                type="button"
                onClick={() => void loadInspectorLogs(inspector)}
                className="inline-flex items-center gap-1 rounded-md border border-shell-divider bg-shell-control px-2 py-0.5 text-xs text-muted-foreground hover:bg-accent hover:text-foreground"
              >
                {logsLoading ? <RefreshCw className="h-3 w-3 animate-spin" /> : <FileText className="h-3 w-3" />}
                {logsText ? "Reload" : "Load logs"}
              </button>
            </div>
            {logsError && <div className="mt-1 font-mono text-xs text-destructive-foreground">{logsError}</div>}
            {logsText && (
              <pre className="mt-1 max-h-80 overflow-auto rounded-md bg-code-background p-2 font-mono text-xs leading-4 whitespace-pre-wrap text-foreground/90">
                {logsText}
              </pre>
            )}
          </div>
        )}
      </div>
    </section>
  );
}
