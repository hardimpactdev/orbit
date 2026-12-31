// A node's Tools tab: the packages Orbit manages on it, what else a scan found, and installing, updating,
// adopting with a version constraint and removing.
import { useState } from "react";
import {
  Card,
  Cards,
  Dialog,
  Failed,
  Field,
  InlineIconButton,
  Loading,
  PanelBar,
  PanelBarButton,
  PanelBarGroup,
  PanelBarSpacer,
  PanelBarText,
  PropertyLink,
  Status,
  Table,
  TextLine,
  useConfirm,
  useLabChoice,
} from "../shared";
import { later } from "../firewall/fixture";
import { useActionsFail } from "../firewall/RuleDialog";
import type { NodeRecord } from "./fixture";
import { InstallTool } from "./InstallTool";
import { ToolPreferences } from "./ToolPreferences";
import { addTool, displayName, NO_TOOLS, nextOperation, removeTool, setTool, TOOL_OPERATIONS, TOOL_SETS, type Found, type Tool } from "./tools";
import "./nodes.css";

/** How an action ended, for the line under the node's name. */
export type Result = { readonly ok: true; readonly text: string } | { readonly ok: false; readonly lead: string; readonly text: string };

export function NodeTools({ node, say }: { node: NodeRecord; say: (result: Result | null) => void }) {
  const set = TOOL_SETS.use()[node.id] ?? NO_TOOLS;
  const operation = TOOL_OPERATIONS.use()[node.id];
  const state = useLabChoice("Mission Control", "nodeTools", "Node tools", ["ready", "loading", "error", "empty", "scanning", "stale scan", "no scan"]);
  const fails = useActionsFail();
  const confirm = useConfirm();
  const [dialog, setDialog] = useState<"install" | "preferences" | null>(null);
  const [adopting, setAdopting] = useState<Found | null>(null);
  const [refreshing, setRefreshing] = useState(false);
  const active = node.connection === "Online";
  const scan = !active || state === "no scan" ? "none" : state === "scanning" ? "reading" : state === "stale scan" ? "stale" : "read";
  const seen = scan === "read" || scan === "stale";
  const tools = state === "empty" ? [] : set.tools;
  const found = state === "empty" ? [] : set.found;
  const locked = !active || !!operation;

  if (state === "loading") return <Loading label="Loading tools…" />;
  if (state === "error") return <Failed title="Tools not loaded" message="The Hub did not answer in time." retry={() => {}} />;

  /** Every change of a tool is an operation of the Hub on the node. */
  function start(doing: string, name: string, finish: () => Result) {
    const id = nextOperation();
    say(null);
    TOOL_OPERATIONS.change((all) => ({ ...all, [node.id]: { id, doing, name } }));
    later(() => {
      TOOL_OPERATIONS.change((all) => ({ ...all, [node.id]: undefined }));
      say(fails ? { ok: false, lead: `${doing} ${name} failed.`, text: "The package manager stopped (tool.manager_failed)." } : finish());
    }, 1800);
  }
  const update = (tool: Tool) =>
    start("Updating", displayName(tool), () => {
      const name = displayName(tool);
      if (!tool.latest) return { ok: true, text: `${name} is already current.` };
      if (tool.constraint)
        return { ok: false, lead: "Not updated.", text: `The constraint ${tool.constraint} holds ${name} back from ${tool.latest}.` };
      setTool(node.id, tool.id, ({ failure: _, latest: __, observed: ___, ...kept }) => ({ ...kept, version: tool.latest! }));
      return { ok: true, text: `Updated ${name} to ${tool.latest}.` };
    });
  const remove = (tool: Tool) =>
    confirm.ask({
      title: "Remove tool",
      body: `Uninstall ${displayName(tool)} (${tool.manager}) from ${node.name} and delete its record?`,
      confirm: "Remove tool",
      destructive: true,
      run: () =>
        start("Removing", displayName(tool), () => {
          removeTool(node.id, tool.id);
          return { ok: true, text: `Removed ${displayName(tool)}.` };
        }),
    });
  const observed = (tool: Tool) => (seen ? (tool.observed ?? tool.version) : "unavailable");

  return (
    <section aria-label="Tools">
      <PanelBar line label="Tools toolbar">
        <PanelBarText className="mcx-nodes-scan" role="status">
          {operation ? (
            <Status state="running">
              {operation.doing} {operation.name} · operation #{operation.id}
            </Status>
          ) : refreshing || scan === "reading" ? (
            <Status state="running">Reading installed packages…</Status>
          ) : scan === "none" ? (
            "Not scanned"
          ) : (
            <span data-tip={scan === "stale" ? "2026-12-29 12:26:04 UTC" : "2026-12-29 14:30:17 UTC"}>
              {scan === "stale" ? "Observed 2h ago" : "Observed 2m ago"}
            </span>
          )}
        </PanelBarText>
        <PanelBarSpacer />
        <PanelBarGroup>
          <PanelBarButton icon="add" label="Install tool" disabled={locked} onClick={() => setDialog("install")}>
            Install tool
          </PanelBarButton>
          <PanelBarButton icon="adjust" label="Manager preferences" onClick={() => setDialog("preferences")} />
          <PanelBarButton
            icon="refresh"
            label="Refresh"
            disabled={locked || refreshing || scan === "reading"}
            onClick={() => {
              setRefreshing(true);
              later(() => setRefreshing(false), 1400);
            }}
          />
        </PanelBarGroup>
      </PanelBar>
      {scan === "none" && (
        <p className="mcx-nodes-note">
          <strong>{active ? "Scan unavailable." : "Node unreachable."}</strong> {!active && "No scan was started. "}The tools below are stored
          records, unchanged. What else is installed is not known.
        </p>
      )}
      {scan === "stale" && (
        <p className="mcx-nodes-note">
          <strong>Scan failed.</strong> The node did not finish it in 30 seconds, so what was observed is stale. No tool was adopted
          or updated.
        </p>
      )}
      <Cards>
        <Card title="Tools" count={tools.length}>
          <Table
            label="Tools"
            rows={tools}
            rowId={(tool) => tool.id}
            empty="No registered tools."
            detail={(tool) =>
              [tool.failure, `observed ${observed(tool)}`, tool.manager, tool.constraint].filter(Boolean).join(" · ")
            }
            columns={[
              { key: "package", label: "Package", flex: true, cell: (tool) => <span data-tip={tool.name && tool.package}>{displayName(tool)}</span>, sort: displayName },
              { key: "manager", label: "Manager", from: 480, muted: true, cell: (tool) => tool.manager, sort: (tool) => tool.manager },
              { key: "recorded", label: "Recorded", from: 420, cell: (tool) => tool.version },
              {
                key: "observed",
                label: "Observed",
                from: 620,
                cell: (tool) => {
                  const version = observed(tool);
                  return <span data-differs={(seen && version !== tool.version && version !== "not scanned") || undefined}>{version}</span>;
                },
              },
              { key: "constraint", label: "Constraint", from: 700, muted: true, cell: (tool) => tool.constraint ?? "—" },
              {
                key: "status",
                label: "Status",
                cell: (tool) => <Status {...(tool.failure && { state: "failed" })}>{tool.failure ? "Failed" : "Installed"}</Status>,
                sort: (tool) => (tool.failure ? "Failed" : "Installed"),
              },
              { key: "failure", label: "Failure", from: 780, flex: true, muted: true, cell: (tool) => (tool.failure ? <span data-tip={tool.failure}>{tool.failure}</span> : "—") },
              {
                key: "actions",
                label: "",
                align: "end",
                width: "72px",
                cell: (tool) => (
                  <span className="mcx-nodes-actions">
                    <InlineIconButton icon="arrow-up" label={`Update ${displayName(tool)}`} disabled={locked} onClick={() => update(tool)} />
                    <InlineIconButton icon="delete" label={`Remove ${displayName(tool)}`} disabled={locked} onClick={() => remove(tool)} />
                  </span>
                ),
              },
            ]}
          />
        </Card>
        <Card title="Detected packages" {...(seen && { count: found.length })}>
          {seen ? (
            <>
              <Table
                label="Detected packages"
                rows={found}
                rowId={(entry) => `${entry.manager}:${entry.package}`}
                empty={set.unread.length ? "No packages in the completed scans." : "No unregistered packages."}
                detail={(entry) => `observed ${entry.version} · ${entry.dependency ? "dependency" : "root"} · ${entry.block ?? "supported"}`}
                columns={[
                  { key: "package", label: "Package", flex: true, cell: (entry) => entry.package, sort: (entry) => entry.package },
                  { key: "manager", label: "Manager", muted: true, cell: (entry) => entry.manager, sort: (entry) => entry.manager },
                  { key: "kind", label: "Kind", from: 420, muted: true, cell: (entry) => entry.kind, sort: (entry) => entry.kind },
                  { key: "observed", label: "Observed", from: 480, cell: (entry) => entry.version },
                  { key: "dependency", label: "Dependency", from: 620, muted: true, cell: (entry) => (entry.dependency ? "Yes" : "—") },
                  { key: "support", label: "Support", from: 560, flex: true, muted: true, cell: (entry) => entry.block ?? "supported" },
                  {
                    key: "adopt",
                    label: "",
                    align: "end",
                    width: "72px",
                    cell: (entry) =>
                      !entry.block && (
                        <span className="mcx-nodes-adopt" data-off={locked || undefined}>
                          <PropertyLink action onClick={() => !locked && setAdopting(entry)}>
                            Adopt
                          </PropertyLink>
                        </span>
                      ),
                  },
                ]}
              />
              <p className="mcx-nodes-foot">
                {set.unread.map((manager) => `${manager} was not read, so its packages are missing here. `)}
                What is found here does not change the node's health.
              </p>
            </>
          ) : (
            <p className="mcx-nodes-foot">{scan === "reading" ? "Reading installed packages…" : "Installed packages were not read."}</p>
          )}
        </Card>
      </Cards>
      {dialog === "install" && (
        <InstallTool
          node={node}
          busy={!!operation}
          onClose={() => setDialog(null)}
          onAction={({ adopt, manager, name, title, version }) => {
            setDialog(null);
            start(adopt ? "Adopting" : "Installing", title, () => {
              addTool(node.id, manager, name, version, title === name ? {} : { name: title });
              return { ok: true, text: `${adopt ? "Adopted" : "Installed"} ${title} with ${manager}.` };
            });
          }}
        />
      )}
      {dialog === "preferences" && (
        <ToolPreferences
          node={node}
          onClose={() => setDialog(null)}
          onSaved={(text) => {
            setDialog(null);
            say({ ok: true, text });
          }}
        />
      )}
      {adopting && (
        <AdoptTool
          node={node}
          entry={adopting}
          onClose={() => setAdopting(null)}
          onAdopt={(constraint) => {
            const { manager, package: name, version } = adopting;
            setAdopting(null);
            start("Adopting", name, () => {
              addTool(node.id, manager, name, version, constraint ? { constraint } : {});
              return { ok: true, text: `Adopted ${name} with ${manager}.` };
            });
          }}
        />
      )}
      {confirm.view}
    </section>
  );
}

/** Takes over a package that is there, held to a version if one is given. */
function AdoptTool({ node, entry, onAdopt, onClose }: { node: NodeRecord; entry: Found; onAdopt: (constraint: string) => void; onClose: () => void }) {
  const [constraint, setConstraint] = useState("");
  return (
    <Dialog title="Adopt package" confirm="Adopt" onSubmit={() => onAdopt(constraint.trim())} onClose={onClose}>
      <p className="mcx-nodes-lead">
        Orbit takes over {entry.package} ({entry.manager}) on {node.name} and manages its updates and removal. The observed version is{" "}
        {entry.version}; adopting does not install or update anything.
      </p>
      <Field label="Version constraint" hint="Optional. Updates stay within it.">
        <TextLine aria-label="Version constraint" placeholder="^1.0" value={constraint} onChange={(event) => setConstraint(event.target.value)} />
      </Field>
    </Dialog>
  );
}
