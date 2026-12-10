import { useState } from "react";
import { MOCK_NETWORKS, type ManagedTool, type ScenarioId } from "../../data";
import { ConfirmQuit } from "./ConfirmQuit";
import { ActivityTab } from "./ActivityTab";
import { GlassSegmented, ToolbarGroup, ToolbarMenu, type MenuItem } from "./kit";
import { OverviewTab } from "./OverviewTab";
import { ProcessesTab } from "./ProcessesTab";
import { ToolsTab } from "./ToolsTab";
import { UPDATABLE, useOrbitState } from "./state";

// The Orbit menu-bar panel: one 54 pt bar with the tabs as plain words (a glass pill slides to
// the chosen one) and the chosen tab's "…" menu, a hairline, then the tab's list. kitContent
// all the way and full-width rows, as in Operator's panel.

type Tab = "overview" | "tools" | "processes" | "activity";

const TAB_OPTIONS: { value: Tab; label: string }[] = [
  { value: "overview", label: "Overview" },
  { value: "tools", label: "Tools" },
  { value: "processes", label: "Processes" },
  { value: "activity", label: "Activity" },
];

export function OrbitFlyout({ scenario, appearance }: { scenario: ScenarioId; appearance: "dark" | "light" }) {
  const state = useOrbitState(scenario);
  const [tab, setTab] = useState<Tab>("overview");
  const [autoMaintain, setAutoMaintain] = useState(true);
  // Updates that wait on the person agreeing that open apps may quit.
  const [confirm, setConfirm] = useState<{ names: string[]; apps: ManagedTool[] } | null>(null);

  const { progress, network } = state;

  // Apps that must quit to update ask first; everything else starts at once.
  const requestUpdate = (names: string[]) => {
    const apps = UPDATABLE.filter(
      (t) => t.needsQuit && names.includes(t.name) && state.updates[t.name] === "available",
    );
    if (apps.length > 0) setConfirm({ names, apps });
    else state.queue(names);
  };
  const requestQuit = (name: string) => {
    const app = UPDATABLE.find((t) => t.name === name);
    if (app) setConfirm({ names: [name], apps: [app] });
  };
  const confirmQuit = () => {
    if (!confirm) return;
    for (const app of confirm.apps) {
      if (state.updates[app.name] === "waiting") state.quitAndUpdate(app.name);
    }
    state.queueWithQuit(confirm.names);
    setConfirm(null);
  };
  // One Orbit network at a time: choosing another leaves the current one.
  const networks: MenuItem[] = [
    { header: "Network" },
    ...MOCK_NETWORKS.map((net) => ({
      label: net.name,
      checked: net.id === network.activeId || net.id === network.connectingId,
      onSelect: () => {
        if (net.id !== network.activeId) network.toggle(net.id);
      },
    })),
    ...(network.activeId ? [{ label: "Disconnect", onSelect: () => network.toggle(network.activeId!) }] : []),
    { label: "Add Network…" },
  ];
  // Every tab's menu ends with the agent's settings and facts.
  const agent: MenuItem[] = [
    "divider",
    { label: "Automatic Maintenance", checked: autoMaintain, onSelect: () => setAutoMaintain((v) => !v) },
    "divider",
    { label: "Orbit Agent 0.4.2", disabled: true },
    { label: "Quit Orbit", shortcut: "⌘Q" },
  ];
  // The "…" menu follows the chosen tab.
  const menus: Record<Tab, MenuItem[]> = {
    overview: [...networks, ...agent],
    tools: [
      {
        label: "Update All",
        disabled: !state.online || progress.available.length === 0,
        onSelect: () => requestUpdate(progress.available),
      },
      { label: "Check for Updates" },
      ...agent,
    ],
    processes: [{ label: "Open Logs…" }, ...agent],
    activity: [{ label: "Check for Updates" }, ...agent],
  };

  return (
    <div
      className={`${appearance === "dark" ? "kit-dark" : "kit-light"} relative h-[413px] w-[352px] overflow-hidden rounded-[16px] border-[0.5px] border-kit-separator bg-kit-content text-kit-primary shadow-[0_18px_50px_rgba(0,0,0,0.4)] select-none`}
    >
      <header className="absolute inset-x-0 top-0 z-20 flex h-[54px] items-center gap-3 border-b-[0.5px] border-kit-separator px-3">
        <div className="flex h-[30px] min-w-0 flex-1">
          <GlassSegmented value={tab} onChange={setTab} options={TAB_OPTIONS} bare fit />
        </div>
        <ToolbarGroup>
          <ToolbarMenu items={menus[tab]} />
        </ToolbarGroup>
      </header>

      {/* Each tab owns its scroll position. Overview never scrolls; longer lists fade out
          before they reach the header. */}
      <div
        key={tab}
        className={`absolute inset-x-0 top-[54px] bottom-0 overflow-y-auto [scrollbar-width:none] ${
          tab === "overview" ? "" : "kit-top-fade"
        }`}
      >
        {tab === "overview" && (
          <OverviewTab state={state} onShowTools={() => setTab("tools")} onShowProcesses={() => setTab("processes")} />
        )}
        {tab === "tools" && <ToolsTab state={state} onUpdate={requestUpdate} onQuit={requestQuit} />}
        {tab === "processes" && <ProcessesTab state={state} />}
        {tab === "activity" && <ActivityTab />}
      </div>

      {confirm && <ConfirmQuit apps={confirm.apps} onCancel={() => setConfirm(null)} onConfirm={confirmQuit} />}
    </div>
  );
}
