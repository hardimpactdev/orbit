import { useEffect, useRef, useState } from "react";
import { blockedReason, useMcpPanelStore } from "@/store";
import type { CatalogKind, Change, ServerConfig } from "@/catalog";
import {
  Bar,
  BarButton,
  BarDivider,
  BarGroup,
  BarSpacer,
  Empty,
  Notice,
  Tabs,
  Tooltip,
} from "./Chrome";
import { Menu, type MenuEntry } from "./Menu";
import { ProtocolLog, useProtocolLog } from "./ProtocolLog";
import { Tools } from "./Tools";
import { CatalogBrowser, useCatalog } from "./CatalogBrowser";
import { Edit, ServerTab, useConfiguration } from "./Server";

const names = { tools: "Tools", resources: "Resources", prompts: "Prompts" } as const;
type Tab = (typeof names)[CatalogKind] | "Log" | "Server";

const transports = { stdio: "Local command", http: "Streamable HTTP", sse: "Legacy SSE" } as const;

const blank: ServerConfig = {
  id: "",
  name: "",
  label: "",
  transport: "stdio",
  cwd: "",
  headers: [],
  env: [],
  headerNames: [],
  envNames: [],
  selected: false,
  connected: false,
};

export function McpPanel() {
  const { scope, context } = useMcpPanelStore();
  return <Panel key={JSON.stringify([scope, context?.ownerKey, context?.workspaceRoot])} />;
}
function Panel() {
  const s = useMcpPanelStore(),
    config = useConfiguration();
  const live = s.connection.status === "connected" ? s.connection : null,
    opening = s.connection.status === "connecting";
  const list = s.servers.status === "ready" ? s.servers.value : [];
  const selectedConfig =
    config.snapshot?.servers.find((i) => i.id === s.selectedServerId) ??
    (config.snapshot?.servers.length === 0 && !list.length ? blank : undefined);
  const server = list.find((i) => i.id === s.selectedServerId) ?? selectedConfig;
  const panel = useRef<HTMLElement>(null);
  const [requested, setTab] = useState<Tab>("Tools");
  const [play, setPlay] = useState(false),
    [revision, refresh] = useState(0);
  const allowed = (kind: CatalogKind) =>
    live?.catalog
      ? live.catalog[kind].status !== "unsupported"
      : live?.info?.capabilities
        ? live.info.capabilities[kind]
        : true;
  const resources = useCatalog("resources", !!live && allowed("resources"), revision);
  const prompts = useCatalog("prompts", !!live && allowed("prompts"), revision);
  const pages = { resources, prompts };
  /** What the last listing found; none for a list that failed. */
  const count = (kind: CatalogKind) => {
    if (!live) return undefined;
    const listed = live.catalog?.[kind];
    const tools = s.tools.status === "ready" ? s.tools.value : undefined;
    const items = kind === "tools" ? tools : pages[kind].data?.items;
    const failed = kind === "tools" ? s.tools.status === "error" : !!pages[kind].error;
    return items?.length ?? (failed || listed?.status === "error" ? undefined : listed?.count);
  };
  const tabs: { id: Tab; count?: number }[] = (Object.keys(names) as CatalogKind[])
    .filter(allowed)
    .map((k) => ({ id: names[k], count: count(k) }));
  const log = useProtocolLog(
    requested === "Log" || (!tabs.some((t) => t.id === requested) && requested !== "Server"),
  );
  tabs.push({ id: "Log", count: log.entries.length }, { id: "Server" });
  const tab = tabs.some((t) => t.id === requested) ? requested : "Log";
  useEffect(() => {
    const key = (e: globalThis.KeyboardEvent) => {
      if (e.defaultPrevented || e.repeat || e.key !== "Enter" || (!e.metaKey && !e.ctrlKey)) return;
      if (panel.current?.querySelector('[aria-haspopup="menu"][aria-expanded="true"]')) return;
      if (!live && server?.id && !config.busy && !blockedReason(s)) {
        e.preventDefault();
        if (opening) void s.disconnect(true);
        else void s.connect();
      } else if (live && play) {
        const button = panel.current?.querySelector<HTMLButtonElement>(
          ".mcp-page:not([hidden]) button[type=submit]:not([disabled])",
        );
        if (button) {
          e.preventDefault();
          button.click();
        }
      }
    };
    document.addEventListener("keydown", key);
    return () => document.removeEventListener("keydown", key);
  }, [s, live, server, opening, play, config.busy]);
  useEffect(
    () =>
      useMcpPanelStore.subscribe((next, previous) => {
        const call = next.invocation;
        if (
          call !== previous.invocation &&
          (call.status === "done" || call.status === "error") &&
          call.byAgent
        ) {
          setTab("Tools");
          setPlay(true);
        }
      }),
    [],
  );
  const blocked = blockedReason(s),
    target = server?.url || server?.command || "";
  const locked = opening || config.busy;
  const serverEntries: MenuEntry[] = list.map((i) => ({
    label: i.label,
    hint: i.transport.toUpperCase(),
    checked: i.id === s.selectedServerId,
    disabled: locked,
    run: () => {
      if (config.snapshot) void config.change({ op: "select", serverId: i.id });
      else s.selectServer(i.id);
    },
  }));
  if (config.snapshot) {
    const { imports } = config.snapshot;
    const edit = (label: string, input: Change) => ({
      label,
      disabled: locked,
      run: () => void config.change(input),
    });
    if (imports.length) serverEntries.push({ heading: "From .mcp.json" });
    for (const i of imports)
      serverEntries.push({
        ...edit(i.name, { op: "import", serverId: i.id }),
        hint: i.transport.toUpperCase(),
      });
    if (serverEntries.length) serverEntries.push("separator");
    serverEntries.push(edit("New server", { op: "create" }));
    if (server?.id)
      serverEntries.push(
        edit("Duplicate", { op: "duplicate", serverId: server.id }),
        edit("Delete", { op: "delete", serverId: server.id }),
      );
  } else if (!list.length) serverEntries.push({ heading: "No saved servers" });
  const problem =
    blocked ||
    (s.servers.status === "error"
      ? s.servers.error
      : s.connection.status === "error"
        ? s.connection.error
        : null);
  return (
    <main className="mcp" aria-label="MCP Client" ref={panel}>
      <Bar label="MCP toolbar">
        <BarGroup>
          <Menu
            label="Servers"
            entries={serverEntries}
            onOpen={() => {
              void config.refresh();
              void s.loadServers();
            }}
          >
            {(opener) => <BarButton icon="list" label="Servers" {...opener} />}
          </Menu>
        </BarGroup>
        <BarGroup wide>
          <Menu
            label="Transport"
            entries={(["stdio", "http", "sse"] as const).map((transport) => ({
              label: transport.toUpperCase(),
              hint: transports[transport],
              checked: transport === selectedConfig?.transport,
              run: () => {
                if (selectedConfig)
                  void config.change({ op: "edit", serverId: selectedConfig.id, transport });
              },
            }))}
          >
            {(opener) => (
              <BarButton
                className="mcp-transport"
                label={server ? "Transport: " + server.transport.toUpperCase() : "Transport"}
                caret
                disabled={!selectedConfig || locked}
                {...opener}
              >
                {server?.transport.toUpperCase() ?? "—"}
              </BarButton>
            )}
          </Menu>
          <BarDivider />
          {selectedConfig && server ? (
            <label className="panel-bar-field">
              <Edit
                key={JSON.stringify([server.id, server.transport])}
                label={server.transport === "stdio" ? "Replace command" : "Replace URL"}
                value=""
                placeholder={target || (server.transport === "stdio" ? "Command" : "URL")}
                saved={!!target}
                disabled={locked}
                onSave={(v) =>
                  config.change({
                    op: "edit",
                    serverId: server.id,
                    [server.transport === "stdio" ? "commandLine" : "url"]: v,
                  })
                }
              />
            </label>
          ) : (
            <span className="panel-bar-text mcp-target">{target}</span>
          )}
        </BarGroup>
        <BarGroup>
          {live && (
            <BarButton
              icon="refresh"
              label="Reload tools, resources and prompts"
              onClick={() => {
                void s.loadTools();
                refresh((n) => n + 1);
              }}
            />
          )}
          <BarButton
            className="mcp-connect"
            icon={opening ? "spinner" : "plug"}
            label={live ? "Disconnect" : opening ? "Cancel" : "Connect"}
            data-live={!!live || undefined}
            aria-busy={opening || undefined}
            disabled={!!blocked || !server?.id || config.busy}
            onClick={() => {
              if (live || opening) void s.disconnect(opening);
              else void s.connect();
            }}
          />
        </BarGroup>
      </Bar>
      {problem && <Notice>{problem}</Notice>}
      {s.agentError && <Notice>{s.agentError}</Notice>}
      {s.agentNote && <Notice quiet>{s.agentNote}</Notice>}
      {s.connectionNote && <Notice quiet>{s.connectionNote}</Notice>}
      {config.snapshot && config.error && tab !== "Server" && <Notice>{config.error}</Notice>}
      <Bar line label="Section toolbar">
        <Tabs
          label="MCP sections"
          items={tabs}
          active={tab}
          onSelect={(t) => {
            setTab(t);
            if (t === "Server") void config.refresh();
          }}
        />
        <BarSpacer />
        {tab === "Log" && log.entries.length ? (
          <BarGroup>
            <BarButton icon="clean" label="Clear log" onClick={log.clear} />
          </BarGroup>
        ) : (
          live?.info && (
            <span className="panel-bar-text mcp-connected">
              <span>{live.info.title || live.info.name}</span>
            </span>
          )
        )}
      </Bar>
      {s.host?.kind === "fixture" && (
        <p className="mcp-notice" data-quiet>
          Development fixture
        </p>
      )}
      {tab === "Server" ? (
        <ServerTab
          key={server?.id}
          server={server}
          info={live?.info}
          config={selectedConfig}
          configuration={config}
        />
      ) : tab === "Log" ? (
        <ProtocolLog key={log.binding} entries={log.entries} error={log.error} />
      ) : !live ? (
        <Empty>
          {opening ? "Connecting…" : "Connect to the server to see its " + tab.toLowerCase() + "."}
        </Empty>
      ) : null}
      {live && allowed("tools") && (
        <div className="mcp-page" hidden={tab !== "Tools"}>
          <Tools play={play} setPlay={setPlay} />
        </div>
      )}
      {live &&
        (["resources", "prompts"] as const).filter(allowed).map((kind) => {
          const page = pages[kind];
          return (
            <div
              key={JSON.stringify([live.serverId, live.generation, kind])}
              hidden={tab !== names[kind]}
              className="mcp-page"
            >
              <CatalogBrowser
                kind={kind}
                play={play}
                setPlay={setPlay}
                page={page}
                error={
                  page.data
                    ? undefined
                    : (live.catalog?.[kind].error ??
                      (live.generation === undefined
                        ? "This host does not expose a session generation."
                        : undefined))
                }
                canRead={!!s.host?.read && s.catalogGeneration() !== undefined}
              />
            </div>
          );
        })}
      <Tooltip />
    </main>
  );
}
