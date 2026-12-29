// Faithful browser mock of Conn Desktop's native GPUI Device panel (`conn-panel-device`).
// Mirrors `lib.rs`, `ui.rs`, `setup.rs`, `hosts.rs`, `workspace.rs`, `stream.rs`,
// `vm_screen.rs`, `vm_stream.rs`, and `logic.rs` using local fixtures in `devicesFixture.ts`.

import { useEffect, useRef, useState, useSyncExternalStore } from "react";
import { Icon } from "./Icon";
import { useLabChoice } from "./labState";
import {
  PanelBar,
  PanelBarButton,
  PanelBarGroup,
  PanelBarSearch,
  PanelBarSelector,
  PanelBarSpacer,
  PanelBarText,
} from "./PanelBar";
import {
  DEVICES_STATES,
  INITIAL_ANNOTATIONS,
  INITIAL_DEVICES,
  INITIAL_EVENT_LOG,
  INITIAL_HOSTS,
  INITIAL_ORBIT_DEVICES,
  INITIAL_ORBIT_NODES,
  INITIAL_VMS,
  devicePlatformIcon,
  groupDevicesByPlatform,
  hostBadgeLabel,
  isDevicesState,
  vmPlatformIcon,
  type DeviceAnnotationPin,
  type DeviceHost,
  type DeviceSummary,
  type DevicesStateId,
  type OrbitMacNode,
  type PlatformAvailability,
  type VmCandidate,
} from "./devicesFixture";
import iosScreenDark from "./device-screens/ios-screen-dark.svg";
import androidScreenDark from "./device-screens/android-screen-dark.svg";
import macosVmScreen from "./device-screens/macos-vm-screen.svg";
import "./DevicesPanel.css";

type SetupStep = 0 | 1 | 2;
type HostEditorKind = "overview" | "ssh" | "eas" | "simlock";
type WorkspaceMenu = "vm-target" | "annotations-queue";

const SETUP_STEPS: readonly { step: SetupStep; label: string }[] = [
  { step: 0, label: "Device hub" },
  { step: 1, label: "Simulators" },
  { step: 2, label: "Agent access" },
];

const devicesListeners = new Set<() => void>();
function emitDevicesUrl() {
  for (const listener of devicesListeners) listener();
}
function subscribeDevicesUrl(listener: () => void) {
  devicesListeners.add(listener);
  const onPop = () => listener();
  window.addEventListener("popstate", onPop);
  return () => {
    devicesListeners.delete(listener);
    window.removeEventListener("popstate", onPop);
  };
}
function readDevicesStateParam(): DevicesStateId | null {
  const raw = new URLSearchParams(location.search).get("devices-state");
  return isDevicesState(raw) ? raw : null;
}
function navigateDevicesState(next: DevicesStateId) {
  const url = new URL(location.href);
  url.searchParams.delete("state.devices.view");
  if (next === "list") url.searchParams.delete("devices-state");
  else url.searchParams.set("devices-state", next);
  history.replaceState(history.state, "", url);
  emitDevicesUrl();
  window.dispatchEvent(new PopStateEvent("popstate"));
}

function Switch({
  checked,
  disabled,
  size = "default",
  label,
  onToggle,
}: {
  checked: boolean;
  disabled?: boolean;
  size?: "default" | "small";
  label: string;
  onToggle: () => void;
}) {
  return (
    <button
      type="button"
      role="switch"
      className="dev-switch"
      data-size={size}
      aria-checked={checked}
      aria-label={label}
      disabled={disabled}
      onClick={onToggle}
    >
      <span className="dev-switch-thumb" />
    </button>
  );
}

function HostAvailabilityRow({ platforms }: { platforms: PlatformAvailability[] }) {
  return (
    <div className="dev-avail-row">
      {platforms.map((platform) => {
        const name = platform.platform === "ios" ? "iOS" : "Android";
        const text = platform.available ? `${name} available` : `${name} unavailable`;
        return (
          <span
            key={platform.platform}
            className="dev-avail-item"
            data-ok={platform.available || undefined}
            title={platform.reason || text}
          >
            <Icon name={platform.available ? "check" : "remove"} />
            {text}
          </span>
        );
      })}
    </div>
  );
}

/** The kind of tile an icon stands in. */
const KIND_BY_ICON: Record<string, string> = { apple: "ios", android: "android", phone: "mac", desktop: "mac" };

function DeviceLoadingView({
  icon = "phone",
  name,
  description,
  stage,
  message,
  isError,
  action,
}: {
  icon?: string | undefined;
  name: string;
  description?: string | undefined;
  stage: "opening" | "stream";
  message: string;
  isError?: boolean | undefined;
  action?: React.ReactNode;
}) {
  return (
    <div className="dev-loading-view">
      <div className="dev-loading-inner">
        <span className="dev-tile" data-size="lg" data-kind={KIND_BY_ICON[icon]}>
          <Icon name={icon} />
        </span>
        <div className="dev-loading-title-block">
          <div className="dev-loading-name">{name}</div>
          {description && <div className="dev-loading-desc">{description}</div>}
        </div>
        <div
          className="dev-status-line"
          data-tone={isError ? "error" : undefined}
          role={isError ? "alert" : "status"}
        >
          <span className="dev-status-icon">
            {isError ? (
              <Icon name="error-circle" />
            ) : (
              <span className="dev-spin">
                <Icon name="spinner" />
              </span>
            )}
          </span>
          <span>{message}</span>
        </div>
        {action}
        {!isError && (
          <div className="dev-loading-progress" aria-hidden="true">
            <span className="dev-loading-bar" data-active="true" />
            <span className="dev-loading-bar" data-active={stage === "stream" || undefined} />
          </div>
        )}
      </div>
    </div>
  );
}

// Shared layout primitives. Every Devices state composes these, so edges, paddings and
// heights stay on one grid (see the layout rules at the top of DevicesPanel.css).

type StatusTone = "success" | "warning" | "error" | "muted" | "progress";

/** A problem is a colored dot and label on no fill; a normal state is grey words. `dotOnly` is the dot alone, its
 *  label for assistive tech. */
function StatusLabel({
  tone,
  label,
  dotOnly,
}: {
  tone: StatusTone;
  label: string;
  dotOnly?: boolean;
}) {
  if (dotOnly) {
    return (
      <span
        className="dev-status"
        data-tone={tone}
        data-dot-only="true"
        role="img"
        aria-label={label}
        title={label}
      >
        <span className="dev-dot" />
      </span>
    );
  }
  return (
    <span className="dev-status" data-tone={tone}>
      {tone !== "success" && tone !== "muted" && <span className="dev-dot" aria-hidden="true" />}
      <span>{label}</span>
    </span>
  );
}

/** Panel toolbar (`chrome::toolbar_row`): back control, title + meta + status, end group. */
function Toolbar({
  back,
  title,
  meta,
  status,
  children,
}: {
  back?: { label: string; onClick: () => void };
  title: string;
  meta?: string | undefined;
  status?: React.ReactNode;
  children?: React.ReactNode;
}) {
  return (
    <div className="dev-toolbar">
      {back && (
        <button type="button" className="dev-btn" data-size="lg" onClick={back.onClick}>
          <Icon name="chevron-left" />
          {back.label}
        </button>
      )}
      <div className="dev-inline dev-toolbar-title">
        <span className="dev-title">{title}</span>
        {meta && <span className="dev-meta">{meta}</span>}
        {status}
      </div>
      {children}
    </div>
  );
}

/** Section header: 16px icon, title, inline meta + status, trailing 24px controls. */
function SectionHeader({
  icon,
  title,
  meta,
  status,
  actions,
  wrap,
  column,
}: {
  /** Its buttons stand in the column of the buttons in the rows under it. */
  column?: boolean;
  icon?: string;
  title: string;
  meta?: string | undefined;
  status?: React.ReactNode;
  actions?: React.ReactNode;
  wrap?: boolean;
}) {
  return (
    <div className="dev-section-head" data-wrap={wrap || undefined} data-column={column || undefined}>
      {icon && (
        <span className="dev-section-icon">
          <Icon name={icon} />
        </span>
      )}
      <div className="dev-inline">
        <span className="dev-section-title">{title}</span>
        {meta && <span className="dev-meta">{meta}</span>}
        {status}
      </div>
      {actions && <div className="dev-section-actions">{actions}</div>}
    </div>
  );
}

/** Callout above the list: neutral surface, colored status icon, optional title, actions. */
function Banner({
  tone,
  icon,
  title,
  children,
  actions,
  role,
}: {
  tone: "neutral" | "warning" | "error";
  icon: string;
  title?: string;
  children: React.ReactNode;
  actions?: React.ReactNode;
  role?: "alert" | "status";
}) {
  return (
    <div className="dev-banner" data-tone={tone} role={role}>
      <span className="dev-status-icon">
        {icon === "spinner" ? (
          <span className="dev-spin">
            <Icon name="spinner" />
          </span>
        ) : (
          <Icon name={icon} />
        )}
      </span>
      <div className="dev-banner-body">
        {title && <div className="dev-banner-title">{title}</div>}
        {children}
      </div>
      {actions && <div className="dev-banner-actions">{actions}</div>}
    </div>
  );
}

/** What a row is doing, and what it says while it does. */
type RowAction = "start" | "open" | "off" | "refresh";
const ROW_ACTION_WORDS: Record<RowAction, string> = { start: "Starting…", open: "Opening…", off: "Powering off…", refresh: "Refreshing…" };

/** A row says its state under its name. `about`, what it is and where it runs, is its tooltip and is read. */
const rowAbout = (name: string, about: string, state: string) => ({
  role: "group",
  "aria-label": `${name}, ${about}, ${state}`,
  "data-tip": about,
});

const deviceAbout = (device: DeviceSummary, mac: string) =>
  `${device.platform === "ios" ? "Simulator" : "Emulator"} · ${device.version} · ${mac}`;

/** A row's action: an icon, as in a bar. While it works, a spinner stands in its place. */
function RowButton({
  icon,
  label,
  busy,
  disabled,
  onClick,
}: {
  icon: string;
  label: string;
  busy?: boolean;
  disabled?: boolean;
  onClick?: () => void;
}) {
  return (
    <PanelBarButton
      icon={busy ? "spinner" : icon}
      label={label}
      aria-busy={busy || undefined}
      disabled={busy || disabled}
      onClick={onClick}
    />
  );
}

/** One device row: tile, name + subtitle, Open/Start (grouped with Power off when running). */
function DeviceRow({
  device,
  about,
  subtitle,
  canPowerOff,
  busy,
  onOpen,
  onPowerOff,
}: {
  device: DeviceSummary;
  /** Its type and Mac, where the second line does not say them. */
  about?: string;
  subtitle: string;
  canPowerOff: boolean;
  busy?: RowAction | undefined;
  onOpen: () => void;
  onPowerOff: () => void;
}) {
  const openLabel = device.booted ? "Open" : "Start";
  const openIcon = device.booted ? "arrow-up-right" : "play";
  return (
    <div className="dev-row" {...(about && rowAbout(device.name, about, subtitle))}>
      <span className="dev-tile" data-kind={device.platform}>
        <Icon name={devicePlatformIcon(device.platform)} />
      </span>
      <div className="dev-row-copy">
        <div className="dev-row-title">{device.name}</div>
        <div className="dev-row-sub">{subtitle}</div>
      </div>
      <div className="dev-row-actions">
        <PanelBarGroup {...(canPowerOff && { role: "group", "aria-label": `${device.name} actions` })}>
          {canPowerOff && (
            <RowButton
              icon="power"
              label={`Power off ${device.name}`}
              busy={busy === "off"}
              disabled={!!busy}
              onClick={onPowerOff}
            />
          )}
          <RowButton
            icon={openIcon}
            label={`${openLabel} ${device.name}`}
            busy={busy === "open" || busy === "start"}
            disabled={!!busy}
            onClick={onOpen}
          />
        </PanelBarGroup>
      </div>
    </div>
  );
}

/** A switch with its visible label (onboarding rows). */
function LabeledSwitch({
  text,
  checked,
  disabled,
  label,
  onToggle,
}: {
  text: string;
  checked: boolean;
  disabled?: boolean;
  label: string;
  onToggle: () => void;
}) {
  return (
    <label className="dev-switch-label">
      <span className="dev-switch-text">{text}</span>
      <Switch checked={checked} disabled={disabled ?? false} label={label} onToggle={onToggle} />
    </label>
  );
}

/** Screen row: the Mac's own desktop, opened in the Mac screen view (`vm_screen.rs`). */
function ScreenRow({ mac, busy, onOpen }: { mac: string; busy?: boolean; onOpen: () => void }) {
  const state = busy ? ROW_ACTION_WORDS.open : "Ready";
  return (
    <div className="dev-row" {...rowAbout("Screen", `Mac desktop · ${mac}`, state)}>
      <span className="dev-tile" data-kind="mac">
        <Icon name="desktop" />
      </span>
      <div className="dev-row-copy">
        <div className="dev-row-title">Screen</div>
        <div className="dev-row-sub">{state}</div>
      </div>
      <div className="dev-row-actions">
        <PanelBarGroup>
          <RowButton icon="arrow-up-right" label={`Open ${mac} screen`} busy={!!busy} onClick={onOpen} />
        </PanelBarGroup>
      </div>
    </div>
  );
}

/** Virtual Machines section (`vm_screen.rs` render_vm_section), legacy list only. */
function VmSection({ vms, onOpen }: { vms: VmCandidate[]; onOpen: (vm: VmCandidate) => void }) {
  return (
    <section className="dev-section" aria-label="Virtual Machines">
      <SectionHeader
        icon="desktop"
        title="Virtual Machines"
        actions={
          <button type="button" className="dev-btn" data-size="sm">
            <Icon name="refresh" />
            Refresh
          </button>
        }
      />
      <div className="dev-card">
        {vms.map((vm) => {
          const parts = [vm.host];
          if (vm.current) parts.push("this thread");
          parts.push("Screen ready");
          return (
            <button
              key={vm.key}
              type="button"
              className="dev-row"
              data-interactive="true"
              onClick={() => onOpen(vm)}
            >
              <span className="dev-tile" data-kind="mac">
                <Icon name={vmPlatformIcon(vm)} />
              </span>
              <span className="dev-row-copy">
                <span className="dev-row-title">{vm.label}</span>
                <span className="dev-row-sub">{parts.join(" · ")}</span>
              </span>
              <span className="dev-row-actions dev-row-chevron">
                <Icon name="arrow-up-right" />
              </span>
            </button>
          );
        })}
      </div>
    </section>
  );
}

type Status = { tone: StatusTone; label: string };

/** Screen switch (Remote Control of the Mac's desktop). */
function screenStatus(node: OrbitMacNode): Status {
  if (!node.screen) return { tone: "muted", label: "Off" };
  if (!node.online) return { tone: "warning", label: "Offline" };
  return { tone: "success", label: "Ready" };
}

/** Simulators switch: iOS needs Xcode; Android needs the SDK. */
function simulatorsStatus(node: OrbitMacNode): Status {
  if (!node.simulators) return { tone: "muted", label: "Off" };
  if (!node.online) return { tone: "warning", label: "Offline" };
  if (!node.iosReady) return { tone: "warning", label: "Needs Xcode" };
  if (!node.androidReady) return { tone: "warning", label: "Android SDK missing" };
  return { tone: "success", label: "Ready" };
}

/** One label for a Mac's section header: the worst of its switches. */
function nodeStatus(node: OrbitMacNode): Status {
  if (!node.screen && !node.simulators) return { tone: "muted", label: "Off" };
  if (!node.online) return { tone: "warning", label: "Offline" };
  const sims = simulatorsStatus(node);
  return sims.tone === "warning" ? sims : { tone: "success", label: "Ready" };
}

type ScreenTarget = { key: string; label: string; kind: "mac" | "vm" };

/** Whether every word of the search is in what a row says about itself: its name, type, state and Mac. */
function searcher(query: string) {
  const words = query.toLowerCase().split(/\s+/).filter(Boolean);
  return (...said: string[]) => {
    const text = said.join(" ").toLowerCase();
    return words.every((word) => text.includes(word));
  };
}

const stateWords = (device: DeviceSummary, busy: RowAction | undefined) =>
  busy ? ROW_ACTION_WORDS[busy] : device.booted ? "Running" : "Stopped";

const deviceWords = (device: DeviceSummary) => [
  device.name,
  device.platform === "ios" ? "iOS simulator" : "Android emulator",
  device.booted ? "Running" : "Stopped",
];

/** The list's bar: the search, refresh and Manage. The panel's heading is read, not drawn. */
function ListBar({
  query,
  onQuery,
  disabled,
}: {
  query: string;
  onQuery: (query: string) => void;
  /** There is nothing to search. */
  disabled?: boolean;
}) {
  return (
    <>
      <h2 className="dev-sr">Devices</h2>
      <PanelBar label="Devices toolbar">
        <PanelBarSearch
          label="Search devices"
          value={disabled ? "" : query}
          onChange={onQuery}
          disabled={!!disabled}
          clearable
        />
        <PanelBarGroup>
          <PanelBarButton icon="refresh" label="Refresh devices" />
          <PanelBarButton
            icon="settings"
            label="Manage device nodes"
            data-tip="Manage"
            onClick={() => navigateDevicesState("manage")}
          >
            <span className="dev-collapse">Manage</span>
          </PanelBarButton>
        </PanelBarGroup>
      </PanelBar>
    </>
  );
}

function NoMatch({ query }: { query: string }) {
  return (
    <p className="dev-note" role="status">
      No devices match “{query.trim()}”
    </p>
  );
}

export function DevicesPanel() {
  const urlState = useSyncExternalStore(subscribeDevicesUrl, readDevicesStateParam);
  const view = useLabChoice(
    "Devices",
    "view",
    "State",
    DEVICES_STATES,
    urlState ?? "list",
  ) as DevicesStateId;

  const emptyVariant = useLabChoice(
    "Devices",
    "emptyKind",
    "Empty reason",
    ["none found", "hub disabled"],
    "none found",
    view === "legacy-empty",
  );
  const enablingStage = useLabChoice(
    "Devices",
    "enablingStage",
    "Enabling step",
    ["installing", "starting"],
    "installing",
    view === "enabling",
  );
  const node3Simulators = useLabChoice(
    "Devices",
    "node3Simulators",
    "node-3 Simulators",
    ["off", "needs Xcode"],
    "off",
    view === "list",
  );
  const loadingVariant = useLabChoice(
    "Devices",
    "loadingKind",
    "Loading stage",
    ["connecting video", "starting device", "finding devices"],
    "connecting video",
    view === "loading",
  );

  // What `vm_screen.rs` and `workspace.rs` can be in while open.
  const vmConnection = useLabChoice(
    "Devices",
    "vmConnection",
    "Connection",
    ["connected", "connecting", "disconnected", "TCC required"],
    "connected",
    view === "vm-stream",
  ) as VmConnection;
  const vmNotice = useLabChoice(
    "Devices",
    "vmNotice",
    "Notice",
    ["none", "screen locked", "secure text field"],
    "none",
    view === "vm-stream",
  );
  const vmKeyboard = useLabChoice(
    "Devices",
    "vmKeyboard",
    "Keyboard access",
    ["granted", "missing"],
    "granted",
    view === "vm-stream",
  );
  const inputState = useLabChoice(
    "Devices",
    "input",
    "Input",
    ["connected", "disconnected"],
    "connected",
    view === "stream" || view === "stream-tools",
  );

  // What the list is searched for. It stays while a device or a Mac is open.
  const [search, setSearch] = useState("");
  const found = searcher(search);

  // Starting, opening and powering off take a moment, which the row shows.
  const [busy, setBusy] = useState<Record<string, RowAction>>({});
  const timers = useRef<number[]>([]);
  function work(key: string, action: RowAction, done: () => void) {
    setBusy((rows) => ({ ...rows, [key]: action }));
    timers.current.push(
      window.setTimeout(() => {
        setBusy((rows) => {
          const rest = { ...rows };
          delete rest[key];
          return rest;
        });
        done();
      }, 1200),
    );
  }
  // Another view drops what was still under way.
  useEffect(
    () => () => {
      timers.current.forEach(window.clearTimeout);
      timers.current = [];
      setBusy({});
    },
    [view],
  );

  // Orbit-managed Mac node state (new model)
  const [orbitNodes, setOrbitNodes] = useState<OrbitMacNode[]>(INITIAL_ORBIT_NODES);
  const [orbitDevices, setOrbitDevices] = useState<DeviceSummary[]>(INITIAL_ORBIT_DEVICES);
  const [openNodeMenu, setOpenNodeMenu] = useState<string | null>(null);
  const [onboardScreen, setOnboardScreen] = useState<Record<string, boolean>>({});
  const [checkingXcode, setCheckingXcode] = useState(false);

  // Interactive legacy fixture state
  const [hosts, setHosts] = useState<DeviceHost[]>(INITIAL_HOSTS);
  const [devices, setDevices] = useState<DeviceSummary[]>(INITIAL_DEVICES);
  const [vms] = useState<VmCandidate[]>(INITIAL_VMS);
  const [selectedDeviceId, setSelectedDeviceId] = useState<string>(INITIAL_ORBIT_DEVICES[0]!.id);
  const [screenTarget, setScreenTarget] = useState<ScreenTarget>({
    key: INITIAL_VMS[0]!.key,
    label: INITIAL_VMS[0]!.label,
    kind: "vm",
  });
  const [hubEnabled, setHubEnabled] = useState(true);
  const [agentAccess, setAgentAccess] = useState(true);

  // Warnings & notices in `list-warnings`
  const [warningDismissed, setWarningDismissed] = useState(false);
  const [warningDetailsOpen, setWarningDetailsOpen] = useState(false);
  const [noticeDismissed, setNoticeDismissed] = useState(false);
  const [retryingHost, setRetryingHost] = useState<string | null>(null);

  // Setup wizard (`setup.rs`)
  const [setupStep, setSetupStep] = useState<SetupStep>(0);
  const [setupHubEnabled, setSetupHubEnabled] = useState(true);
  const [setupAgentAccess, setSetupAgentAccess] = useState(false);

  // Active workspace (`workspace.rs`)
  const [landscape, setLandscape] = useState(false);
  const [toolsOpen, setToolsOpen] = useState(view === "stream-tools");
  const [menu, setMenu] = useState<WorkspaceMenu | null>(null);
  const [annotating, setAnnotating] = useState(false);
  const [annotations] = useState<DeviceAnnotationPin[]>(INITIAL_ANNOTATIONS);
  const [screenshotNotice, setScreenshotNotice] = useState<string | null>(null);
  const [eventLogOpen, setEventLogOpen] = useState(false);
  const [launchInput, setLaunchInput] = useState("");

  // Mac screen (`vm_screen.rs`)
  const [parked, setParked] = useState<string[]>([]);

  // Hosts config screen (`hosts.rs`)
  const [hostEditor, setHostEditor] = useState<HostEditorKind>("overview");
  const [sshShowOptions, setSshShowOptions] = useState(false);
  const [sshName, setSshName] = useState("Mac Studio");
  const [sshTarget, setSshTarget] = useState("dev@node-3.local");
  const [sshIdentity, setSshIdentity] = useState("");
  const [sshPort, setSshPort] = useState("");
  const [sshChecked, setSshChecked] = useState(false);

  // Sync tools drawer visibility when switching between `stream` and `stream-tools`
  useEffect(() => {
    if (view === "stream-tools") setToolsOpen(true);
    else if (view === "stream") setToolsOpen(false);
    setMenu(null);
    setOpenNodeMenu(null);
    setHostEditor("overview");
  }, [view]);

  const activeDevice =
    orbitDevices.find((d) => d.id === selectedDeviceId) ??
    devices.find((d) => d.id === selectedDeviceId) ??
    orbitDevices[0] ??
    INITIAL_ORBIT_DEVICES[0]!;
  const activeOrbitNode = orbitNodes.find((n) => n.id === activeDevice.hostId);
  const activeOrbitVm = vms.find((v) => v.key === activeDevice.hostId);
  const activeHost = hosts.find((h) => h.id === activeDevice.hostId);
  const activeHostLabel =
    activeOrbitNode?.name ?? activeOrbitVm?.label ?? activeHost?.label ?? "Device host";

  function openDevice(device: DeviceSummary) {
    setSelectedDeviceId(device.id);
    setOrbitDevices((prev) =>
      prev.map((d) => (d.id === device.id ? { ...d, booted: true } : d)),
    );
    setDevices((prev) =>
      prev.map((d) => (d.id === device.id ? { ...d, booted: true } : d)),
    );
    setLandscape(false);
    setScreenshotNotice(null);
    navigateDevicesState("stream");
  }

  function powerOffDevice(device: DeviceSummary) {
    setOrbitDevices((prev) =>
      prev.map((d) => (d.id === device.id ? { ...d, booted: false } : d)),
    );
    setDevices((prev) =>
      prev.map((d) => (d.id === device.id ? { ...d, booted: false } : d)),
    );
  }

  function toggleOrbitNodeSwitch(nodeId: string, which: "screen" | "simulators") {
    setOrbitNodes((prev) =>
      prev.map((node) => {
        if (node.id !== nodeId) return node;
        const next = { ...node, [which]: !node[which] };
        // Agents only use simulators, so turning Simulators off also withdraws their access.
        if (which === "simulators" && !next.simulators) next.agentAccess = false;
        return next;
      }),
    );
  }

  function toggleOrbitNodeAgents(nodeId: string) {
    setOrbitNodes((prev) =>
      prev.map((node) =>
        node.id === nodeId ? { ...node, agentAccess: !node.agentAccess } : node,
      ),
    );
  }

  function openScreen(target: ScreenTarget) {
    setScreenTarget(target);
    navigateDevicesState("vm-stream");
  }

  function openVm(vm: VmCandidate) {
    openScreen({ key: vm.key, label: vm.label, kind: "vm" });
  }

  // 1. Legacy Setup wizard (`setup.rs`)
  if (view === "legacy-setup") {
    return (
      <div className="devices-panel">
        <div className="dev-scroll" data-center="true">
          <div className="dev-card dev-setup-card" role="region" aria-label="Set up devices">
            <div className="dev-setup-header">
              <div className="dev-setup-title">Set up devices</div>
              <div className="dev-setup-subtitle">
                Review what runs on this environment before using simulators and emulators.
              </div>
              <div className="dev-seg dev-setup-steps" role="group" aria-label="Setup steps">
                {SETUP_STEPS.map(({ step, label }) => {
                  const current = step === setupStep;
                  const completed = step < setupStep;
                  return (
                    <button
                      key={step}
                      type="button"
                      className="dev-setup-step"
                      aria-pressed={current}
                      aria-label={label}
                      disabled={step > setupStep && !setupHubEnabled}
                      onClick={() => setSetupStep(step)}
                    >
                      <span
                        className="dev-setup-badge"
                        data-state={completed ? "completed" : current ? "current" : "idle"}
                      >
                        {completed ? <Icon name="check" /> : step + 1}
                      </span>
                      <span className="dev-setup-step-label">{label}</span>
                    </button>
                  );
                })}
              </div>
            </div>

            <div className="dev-setup-body">
              {setupStep === 0 && (
                <div className="dev-setup-section">
                  <div className="dev-setup-section-title">Enable the device hub</div>
                  <div className="dev-setup-row">
                    <span>
                      Enable this environment to open simulators and emulators, whether they run
                      here or on a remote device host.
                    </span>
                    <Switch
                      checked={setupHubEnabled}
                      label="Enable the device hub"
                      onToggle={() => setSetupHubEnabled((v) => !v)}
                    />
                  </div>
                  {setupHubEnabled && (
                    <div className="dev-status-line" data-tone="success">
                      <span className="dev-status-icon">
                        <Icon name="check" />
                      </span>
                      <span>Device hub is ready.</span>
                    </div>
                  )}
                </div>
              )}

              {setupStep === 1 && (
                <div className="dev-setup-section">
                  <div className="dev-setup-section-title">Check simulator support</div>
                  <div className="dev-card dev-card-inset">
                    <div className="dev-row" data-align="start">
                      <span className="dev-tile" data-kind="ios">
                        <Icon name="apple" />
                      </span>
                      <div className="dev-row-copy">
                        <div className="dev-inline">
                          <span className="dev-row-title">iOS</span>
                          <span className="dev-status-glyph" data-tone="success">
                            <Icon name="check" />
                          </span>
                        </div>
                        <div className="dev-row-sub" data-wrap="true">
                          Xcode and iOS Simulator are available.
                        </div>
                      </div>
                    </div>
                    <div className="dev-row" data-align="start">
                      <span className="dev-tile" data-kind="android">
                        <Icon name="android" />
                      </span>
                      <div className="dev-row-copy">
                        <div className="dev-inline">
                          <span className="dev-row-title">Android</span>
                          <span className="dev-status-glyph" data-tone="muted">
                            <Icon name="error-circle" />
                          </span>
                        </div>
                        <div className="dev-row-sub" data-wrap="true">
                          The Android SDK is installed, but no virtual device exists. Create one in
                          Android Studio → Device Manager.
                        </div>
                      </div>
                    </div>
                  </div>
                  <div className="dev-note">
                    You can use either platform. Fixing a missing platform does not block the other
                    one.
                  </div>
                  <div className="dev-actions">
                    <button type="button" className="dev-btn">
                      Check again
                    </button>
                  </div>
                </div>
              )}

              {setupStep === 2 && (
                <div className="dev-setup-section">
                  <div className="dev-setup-section-title">Allow agent control</div>
                  <div className="dev-setup-row">
                    <span>
                      Allow new agent sessions in this environment to start and control local and
                      remote devices, with required tools set up automatically.
                    </span>
                    <Switch
                      checked={setupAgentAccess}
                      label="Allow agent control"
                      onToggle={() => setSetupAgentAccess((v) => !v)}
                    />
                  </div>
                  {setupAgentAccess && (
                    <div className="dev-status-line" data-tone="success">
                      <span className="dev-status-icon">
                        <Icon name="check" />
                      </span>
                      <span>Agent tools are ready.</span>
                    </div>
                  )}
                  <div className="dev-note">
                    Leave this off to keep manual device controls without giving agents access.
                  </div>
                </div>
              )}
            </div>

            <div className="dev-setup-footer dev-actions" data-align="end">
              {setupStep === 0 ? (
                <button
                  type="button"
                  className="dev-btn"
                  onClick={() => navigateDevicesState("legacy-list")}
                >
                  Cancel
                </button>
              ) : (
                <button
                  type="button"
                  className="dev-btn"
                  onClick={() => setSetupStep((s) => (s === 2 ? 1 : 0))}
                >
                  Back
                </button>
              )}
              {setupStep < 2 ? (
                <button
                  type="button"
                  className="dev-btn" data-variant="primary"
                  disabled={!setupHubEnabled}
                  onClick={() => setSetupStep((s) => (s === 0 ? 1 : 2))}
                >
                  Continue
                </button>
              ) : (
                <button
                  type="button"
                  className="dev-btn" data-variant="primary"
                  disabled={!setupHubEnabled}
                  onClick={() => navigateDevicesState("legacy-list")}
                >
                  Done
                </button>
              )}
            </div>
          </div>
        </div>
      </div>
    );
  }

  // 2. Legacy Hosts & setup config view (`hosts.rs`)
  if (view === "legacy-hosts") {
    const isOverview = hostEditor === "overview";
    const title =
      hostEditor === "overview"
        ? "Device hosts & setup"
        : hostEditor === "ssh"
          ? "Add device host"
          : hostEditor === "eas"
            ? "Add Expo host"
            : "Add Simlock host";
    const localHost = hosts.find((h) => h.kind === "local");
    const formFooter = (
      <div className="dev-actions" data-align="end">
        <button type="button" className="dev-btn" onClick={() => setHostEditor("overview")}>
          Cancel
        </button>
        <button
          type="button"
          className="dev-btn"
          data-variant="primary"
          onClick={() => setHostEditor("overview")}
        >
          Save host
        </button>
      </div>
    );

    return (
      <div className="devices-panel">
        <Toolbar
          back={{
            label: isOverview ? "Devices" : "Hosts",
            onClick: () => {
              if (isOverview) navigateDevicesState("legacy-list");
              else setHostEditor("overview");
            },
          }}
          title={title}
        />

        <div className="dev-scroll">
          <div className="dev-stack">
            {isOverview && (
              <>
                <div className="dev-card">
                  <div className="dev-row">
                    <div className="dev-row-copy">
                      <div className="dev-row-title">Enable the device hub</div>
                      <div className="dev-row-sub" data-wrap="true">
                        Start and inspect simulators and emulators on this environment.
                      </div>
                    </div>
                    <Switch
                      checked={hubEnabled}
                      label="Enable the device hub"
                      onToggle={() => setHubEnabled((v) => !v)}
                    />
                  </div>
                  <div className="dev-row">
                    <div className="dev-row-copy">
                      <div className="dev-row-title">Allow agent control</div>
                      <div className="dev-row-sub" data-wrap="true">
                        Let agent sessions open and drive local and remote devices.
                      </div>
                    </div>
                    <Switch
                      checked={agentAccess}
                      disabled={!hubEnabled}
                      label="Allow agent control"
                      onToggle={() => setAgentAccess((v) => !v)}
                    />
                  </div>
                  <div className="dev-row dev-actions">
                    <button
                      type="button"
                      className="dev-btn"
                      onClick={() => {
                        setSetupStep(0);
                        navigateDevicesState("legacy-setup");
                      }}
                    >
                      Setup wizard
                    </button>
                    <button type="button" className="dev-btn">
                      <Icon name="refresh" />
                      Check tool versions
                    </button>
                    <button type="button" className="dev-btn">
                      Update hub
                    </button>
                    <button type="button" className="dev-btn">
                      Update agent
                    </button>
                  </div>
                </div>

                <section className="dev-section" aria-label="Device sources">
                  <SectionHeader
                    title="Device sources"
                    wrap
                    actions={
                      <>
                        <button
                          type="button"
                          className="dev-btn"
                          data-size="sm"
                          onClick={() => setHostEditor("ssh")}
                        >
                          <Icon name="add" />
                          Machine over SSH
                        </button>
                        <button
                          type="button"
                          className="dev-btn"
                          data-size="sm"
                          onClick={() => setHostEditor("eas")}
                        >
                          <Icon name="add" />
                          Expo Simulators
                        </button>
                        <button
                          type="button"
                          className="dev-btn"
                          data-size="sm"
                          onClick={() => setHostEditor("simlock")}
                        >
                          <Icon name="add" />
                          Simlock pool
                        </button>
                      </>
                    }
                  />

                  <div className="dev-card">
                    {hosts.map((host) => {
                      const badge = hostBadgeLabel(host.kind);
                      const status =
                        host.status === "ready"
                          ? { tone: "success" as const, label: "Ready" }
                          : host.status === "failed"
                            ? { tone: "error" as const, label: "Failed" }
                            : host.status === "disabled"
                              ? { tone: "muted" as const, label: "Disabled" }
                              : { tone: "progress" as const, label: "Starting" };
                      return (
                        <div key={host.id} className="dev-row" data-align="start" data-stack="narrow">
                          <div className="dev-row-copy">
                            <div className="dev-inline">
                              <span className="dev-row-title">
                                {host.kind === "local" ? "Local simulators" : host.label}
                              </span>
                              {badge && <span className="dev-badge">{badge}</span>}
                              <StatusLabel tone={status.tone} label={status.label} />
                            </div>
                            <div className="dev-row-sub" data-wrap="true">
                              {host.description}
                            </div>
                            <HostAvailabilityRow platforms={host.platforms} />
                            {host.statusDetail && (
                              <div
                                className="dev-row-sub"
                                data-wrap="true"
                                data-tone={host.status === "failed" ? "error" : undefined}
                              >
                                {host.statusDetail}
                              </div>
                            )}
                          </div>
                          {host.kind !== "local" && (
                            <div className="dev-row-actions">
                              <div className="dev-btn-group" role="group" aria-label={host.label}>
                                <button
                                  type="button"
                                  className="dev-btn"
                                  data-variant="ghost"
                                  onClick={() => setHostEditor(host.kind as HostEditorKind)}
                                >
                                  Edit
                                </button>
                                <button
                                  type="button"
                                  className="dev-btn"
                                  data-variant="ghost"
                                  onClick={() =>
                                    setHosts((prev) => prev.filter((h) => h.id !== host.id))
                                  }
                                >
                                  Remove
                                </button>
                              </div>
                            </div>
                          )}
                        </div>
                      );
                    })}
                  </div>
                </section>

                {localHost?.tools && (
                  <section className="dev-section" aria-label="Device tools">
                    <SectionHeader title="Device tools" />
                    <div className="dev-card">
                      {(
                        [
                          ["Device hub", localHost.tools.hub],
                          ["Agent device", localHost.tools.agent],
                        ] as const
                      ).map(([label, tool]) => (
                        <div key={label} className="dev-row dev-kv-group">
                          <div className="dev-kv">
                            <span className="dev-row-title">{label}</span>
                            <span className="dev-kv-value">
                              v{tool.runningVersion ?? tool.requiredVersion}
                            </span>
                          </div>
                          <div className="dev-kv">
                            <span>Running</span>
                            <span className="dev-mono">
                              {tool.runningVersion ?? "Not running"}
                            </span>
                          </div>
                          <div className="dev-kv">
                            <span>Required</span>
                            <span className="dev-mono">{tool.requiredVersion}</span>
                          </div>
                          <div className="dev-kv">
                            <span>Installed</span>
                            <span className="dev-mono">
                              {tool.installedVersions.join(", ") || "None"}
                            </span>
                          </div>
                        </div>
                      ))}
                      <div className="dev-row">
                        <div className="dev-row-sub" data-wrap="true">
                          Tools update automatically on this host when needed.
                        </div>
                      </div>
                    </div>
                  </section>
                )}
              </>
            )}

            {hostEditor === "ssh" && (
              <div className="dev-form">
                <p className="dev-note">
                  Connect to a Mac or Linux host over SSH. Hosts on the same machine are skipped.
                </p>
                <label className="dev-field">
                  Name
                  <input
                    className="dev-input"
                    value={sshName}
                    placeholder="Mac mini"
                    onChange={(e) => setSshName(e.target.value)}
                  />
                </label>
                <label className="dev-field">
                  SSH target
                  <input
                    className="dev-input dev-mono"
                    value={sshTarget}
                    placeholder="user@host or SSH alias"
                    onChange={(e) => setSshTarget(e.target.value)}
                  />
                </label>
                <div>
                  <button
                    type="button"
                    className="dev-btn"
                    data-variant="ghost"
                    data-size="sm"
                    aria-expanded={sshShowOptions}
                    onClick={() => setSshShowOptions((v) => !v)}
                  >
                    <Icon name={sshShowOptions ? "chevron-down" : "chevron-right"} />
                    SSH options
                  </button>
                </div>
                {sshShowOptions && (
                  <>
                    <div className="dev-form-row">
                      <label className="dev-field">
                        Identity file
                        <input
                          className="dev-input dev-mono"
                          value={sshIdentity}
                          placeholder="SSH config default"
                          onChange={(e) => setSshIdentity(e.target.value)}
                        />
                      </label>
                      <label className="dev-field" data-width="port">
                        Port
                        <input
                          className="dev-input dev-mono"
                          value={sshPort}
                          placeholder="Default"
                          onChange={(e) => setSshPort(e.target.value)}
                        />
                      </label>
                    </div>
                    <p className="dev-note">Optional. Resolved separately on each environment.</p>
                  </>
                )}
                <div className="dev-card">
                  <div className="dev-row">
                    <div className="dev-row-copy">
                      <div className="dev-row-sub" data-wrap="true">
                        {sshChecked ? "Connection checks passed" : "Check access before saving"}
                      </div>
                    </div>
                    <button type="button" className="dev-btn" onClick={() => setSshChecked(true)}>
                      Test connection
                    </button>
                  </div>
                  {sshChecked && (
                    <div className="dev-row">
                      <HostAvailabilityRow
                        platforms={[
                          { platform: "ios", available: true },
                          { platform: "android", available: false, reason: "Android SDK missing" },
                        ]}
                      />
                    </div>
                  )}
                </div>
                {formFooter}
              </div>
            )}

            {hostEditor === "eas" && (
              <div className="dev-form">
                <p className="dev-note">
                  The environment&apos;s server signs in to Expo and starts the sessions. Without a
                  token here it uses EXPO_TOKEN, then its eas login.
                </p>
                <label className="dev-field">
                  Name
                  <input className="dev-input" defaultValue="Expo Simulators" />
                </label>
                <label className="dev-field">
                  Expo access token
                  <input className="dev-input dev-mono" type="password" placeholder="Optional" />
                </label>
                <div className="dev-card">
                  <div className="dev-row">
                    <div className="dev-row-copy">
                      <div className="dev-row-sub" data-wrap="true">
                        Check the Expo account before choosing a project.
                      </div>
                    </div>
                    <button type="button" className="dev-btn">
                      Check account
                    </button>
                  </div>
                </div>
                <div className="dev-form-row">
                  <label className="dev-field">
                    Sessions at once
                    <input className="dev-input dev-mono" defaultValue="2" />
                  </label>
                  <label className="dev-field">
                    Session minutes
                    <input className="dev-input dev-mono" defaultValue="30" />
                  </label>
                  <label className="dev-field">
                    Idle minutes
                    <input className="dev-input dev-mono" defaultValue="10" />
                  </label>
                </div>
                {formFooter}
              </div>
            )}

            {hostEditor === "simlock" && (
              <div className="dev-form">
                <p className="dev-note">
                  The environment&apos;s server leases devices from your Simlock server and
                  releases them when they close.
                </p>
                <label className="dev-field">
                  Name
                  <input className="dev-input" defaultValue="Simlock Lab" />
                </label>
                <label className="dev-field">
                  Hub URL
                  <input
                    className="dev-input dev-mono"
                    defaultValue="https://simlock.example.ts.net:4700"
                  />
                </label>
                <label className="dev-field">
                  Agent token
                  <input
                    className="dev-input dev-mono"
                    type="password"
                    placeholder="Saved token (enter to replace)"
                  />
                </label>
                <div className="dev-card">
                  <div className="dev-row">
                    <div className="dev-row-copy">
                      <div className="dev-row-sub" data-wrap="true">
                        Check server identity before saving.
                      </div>
                    </div>
                    <button type="button" className="dev-btn">
                      Check identity
                    </button>
                  </div>
                </div>
                <div className="dev-form-row">
                  <label className="dev-field">
                    Devices at once
                    <input className="dev-input dev-mono" defaultValue="2" />
                  </label>
                  <label className="dev-field">
                    Lease minutes
                    <input className="dev-input dev-mono" defaultValue="60" />
                  </label>
                </div>
                {formFooter}
              </div>
            )}
          </div>
        </div>
      </div>
    );
  }

  // 2b. Orbit first-run & enabling (`no-devices`, `enabling`): Screen + Simulators per Mac.
  if (view === "no-devices" || view === "enabling") {
    const isEnabling = view === "enabling";
    const progressLabel =
      enablingStage === "starting" ? "Starting device tools…" : "Installing device tools…";
    const progressDetail =
      enablingStage === "starting"
        ? "Connecting to device hub on node-2"
        : "expo-device-hub 0.22.1, agent-device 0.21.36, Node";

    return (
      <div className="devices-panel">
        <ListBar query={search} onQuery={setSearch} disabled />
        <div className="dev-scroll" data-center="true">
          <div className="dev-hero">
            <span className="dev-tile" data-size="lg" data-kind="mac" aria-hidden="true">
              <Icon name="desktop" />
            </span>
            <div className="dev-hero-copy">
              <h2 className="dev-hero-title">Turn on a Mac</h2>
              <p className="dev-hero-desc">
                Screen lets you see and control the Mac. Simulators runs iOS simulators and Android
                emulators on it, right beside your thread.
              </p>
            </div>

            <div className="dev-card" role="list" aria-label="Mac nodes">
              {INITIAL_ORBIT_NODES.map((node) => {
                const busy = isEnabling && node.id === "node-2";
                const screenOn = busy || !!onboardScreen[node.id];
                return (
                  <div key={node.id} className="dev-row-block" role="listitem">
                    <div className="dev-row" data-stack="narrow">
                      <span className="dev-tile" data-kind="mac">
                        <Icon name="apple" />
                      </span>
                      <div className="dev-row-copy">
                        <div className="dev-row-title">{node.name}</div>
                        <div className="dev-row-sub">
                          <StatusLabel tone="success" label="Online" />
                        </div>
                      </div>
                      <div className="dev-row-actions dev-switches">
                        <LabeledSwitch
                          text="Screen"
                          checked={screenOn}
                          label={`Screen on ${node.name}`}
                          onToggle={() =>
                            setOnboardScreen((prev) => ({ ...prev, [node.id]: !prev[node.id] }))
                          }
                        />
                        <LabeledSwitch
                          text="Simulators"
                          checked={busy}
                          disabled={busy}
                          label={`Simulators on ${node.name}`}
                          onToggle={() => {
                            if (!isEnabling) navigateDevicesState("enabling");
                          }}
                        />
                      </div>
                    </div>

                    {busy && (
                      <div className="dev-row-detail" role="status">
                        <div className="dev-status-line" data-tone="progress">
                          <span className="dev-status-icon">
                            <span className="dev-spin">
                              <Icon name="spinner" />
                            </span>
                          </span>
                          <span className="dev-truncate">
                            <span className="dev-strong">Simulators</span> · {progressLabel}
                          </span>
                        </div>
                        <div className="dev-status-indent">
                          <span className="dev-mono dev-truncate dev-row-sub" title={progressDetail}>
                            {progressDetail}
                          </span>
                          <div className="dev-loading-progress" aria-hidden="true">
                            <span className="dev-loading-bar" data-active="true" />
                            <span
                              className="dev-loading-bar"
                              data-active={enablingStage === "starting" || undefined}
                            />
                          </div>
                        </div>
                      </div>
                    )}
                  </div>
                );
              })}
            </div>

            <p className="dev-note">
              Orbit sets everything up. Simulators needs Xcode on that Mac. Only a device with Hub
              access can change these switches.
            </p>
          </div>
        </div>
      </div>
    );
  }

  // 2c. Orbit `needs-xcode`: node-3's Simulators are on but Xcode is missing. Screen and
  // Android keep working.
  if (view === "needs-xcode") {
    const baseStudio = orbitNodes.find((n) => n.id === "node-3") ?? INITIAL_ORBIT_NODES[1]!;
    const studioNode: OrbitMacNode = { ...baseStudio, simulators: true };
    const studioAndroid = orbitDevices.filter(
      (d) => d.hostId === "node-3" && d.platform === "android",
    );

    const xcode = found(studioNode.name, "iOS simulator", "Needs Xcode");
    const screen = studioNode.screen && found(studioNode.name, "Screen Mac desktop", "Ready");
    const working = studioAndroid.filter((device) => found(studioNode.name, ...deviceWords(device)));

    return (
      <div className="devices-panel">
        <ListBar query={search} onQuery={setSearch} />

        <div className="dev-scroll" data-list>
          <div className="dev-stack">
            {!xcode && !screen && !working.length && <NoMatch query={search} />}
            {xcode && (
            <div className="dev-card" role="region" aria-label="Xcode required">
              <div className="dev-row" data-align="start">
                <span className="dev-tile" data-tone="warning">
                  <Icon name="warning" />
                </span>
                <div className="dev-row-copy dev-prose">
                  <div className="dev-prose-title">Install Xcode to use iOS simulators</div>
                  <p>
                    Orbit set up Simulators on <strong>{studioNode.name}</strong>, but Xcode was
                    not found. Only iOS simulators wait for it.
                  </p>
                  <ol className="dev-steps">
                    <li>Install Xcode from the Mac App Store on {studioNode.name}.</li>
                    <li>Open Xcode once to accept the license and finish simulator setup.</li>
                  </ol>
                  <div className="dev-actions">
                    <button
                      type="button"
                      className="dev-btn"
                      data-variant="primary"
                      disabled={checkingXcode}
                      onClick={() => {
                        setCheckingXcode(true);
                        window.setTimeout(() => setCheckingXcode(false), 900);
                      }}
                    >
                      {checkingXcode ? (
                        <span className="dev-spin">
                          <Icon name="spinner" />
                        </span>
                      ) : (
                        <Icon name="refresh" />
                      )}
                      {checkingXcode ? "Checking…" : "Check again"}
                    </button>
                    <button
                      type="button"
                      className="dev-btn"
                      onClick={() => navigateDevicesState("manage")}
                    >
                      Manage nodes
                    </button>
                    <button type="button" className="dev-btn" onClick={() => navigateDevicesState("list")}>
                      Back to devices
                    </button>
                  </div>
                </div>
              </div>
            </div>
            )}

            {(screen || working.length > 0) && (
            <section className="dev-section" aria-label={`Still working on ${studioNode.name}`}>
              <SectionHeader icon="apple" title={`Still working on ${studioNode.name}`} />
              <div className="dev-card">
                {screen && (
                  <ScreenRow
                    mac={studioNode.name}
                    busy={!!busy[`screen:${studioNode.id}`]}
                    onOpen={() =>
                      work(`screen:${studioNode.id}`, "open", () =>
                        openScreen({ key: studioNode.id, label: studioNode.name, kind: "mac" }),
                      )
                    }
                  />
                )}
                {working.map((device) => (
                  <DeviceRow
                    key={device.id}
                    device={device}
                    about={deviceAbout(device, studioNode.name)}
                    subtitle={stateWords(device, busy[device.id])}
                    canPowerOff={device.booted}
                    busy={busy[device.id]}
                    onOpen={() => work(device.id, device.booted ? "open" : "start", () => openDevice(device))}
                    onPowerOff={() => work(device.id, "off", () => powerOffDevice(device))}
                  />
                ))}
              </div>
            </section>
            )}
          </div>
        </div>
      </div>
    );
  }

  // 2d. Orbit `manage`: Screen and Simulators switches per Mac, readiness per switch.
  if (view === "manage") {
    return (
      <div className="devices-panel">
        <PanelBar line label="Devices toolbar">
          <BackButton />
          <PanelBarText className="dev-bar-title">Manage device nodes</PanelBarText>
        </PanelBar>

        <div className="dev-scroll" data-list>
          <div className="dev-stack">
            <section className="dev-section" aria-label="Orbit Mac nodes">
              <div className="dev-section-intro">
                <SectionHeader title="Orbit Mac nodes" />
                <p className="dev-note">
                  Turn on Screen to see and control a Mac, and Simulators to run iOS simulators and
                  Android emulators on it. Orbit sets everything up; Simulators needs Xcode. Only a
                  device with Hub access can change these switches.
                </p>
              </div>

              {orbitNodes.map((node) => {
                const screen = screenStatus(node);
                const sims = simulatorsStatus(node);
                return (
                  <div key={node.id} className="dev-card">
                    <div className="dev-row">
                      <span className="dev-tile" data-kind="mac">
                        <Icon name="apple" />
                      </span>
                      <div className="dev-row-copy">
                        <div className="dev-row-title">{node.name}</div>
                        <div className="dev-row-sub">
                          <StatusLabel
                            tone={node.online ? "success" : "warning"}
                            label={
                              node.online ? "Online" : `Offline · last seen ${node.lastSeen ?? ""}`
                            }
                          />
                        </div>
                      </div>
                    </div>

                    <div className="dev-row" data-indent="true" data-size="compact">
                      <div className="dev-row-copy">
                        <div className="dev-inline">
                          <span className="dev-row-title">Screen</span>
                          {node.screen && <StatusLabel {...screen} />}
                        </div>
                      </div>
                      <Switch
                        checked={node.screen}
                        label={`Screen on ${node.name}`}
                        onToggle={() => toggleOrbitNodeSwitch(node.id, "screen")}
                      />
                    </div>

                    <div
                      className="dev-row"
                      data-indent="true"
                      data-size="compact"
                      data-align={node.simulators ? "start" : undefined}
                    >
                      <div className="dev-row-copy">
                        <div className="dev-inline">
                          <span className="dev-row-title">Simulators</span>
                          {node.simulators && <StatusLabel {...sims} />}
                        </div>
                        {node.simulators && (
                          <div className="dev-row-lines">
                            <div className="dev-avail-row">
                              <span className="dev-avail-item" data-ok={node.iosReady || undefined}>
                                <Icon name={node.iosReady ? "check" : "remove"} />
                                {node.iosReady ? "iOS ready" : "Xcode missing"}
                              </span>
                              <span
                                className="dev-avail-item"
                                data-ok={node.androidReady || undefined}
                              >
                                <Icon name={node.androidReady ? "check" : "remove"} />
                                {node.androidReady ? "Android ready" : "Android SDK missing"}
                              </span>
                            </div>
                            <div className="dev-row-sub dev-mono" data-wrap="true">
                              expo-device-hub {node.tools.deviceHubVersion} · agent-device{" "}
                              {node.tools.agentDeviceVersion}
                            </div>
                            {!node.iosReady && (
                              <div className="dev-actions">
                                <button
                                  type="button"
                                  className="dev-btn"
                                  data-size="sm"
                                  onClick={() => navigateDevicesState("needs-xcode")}
                                >
                                  How to fix
                                </button>
                              </div>
                            )}
                          </div>
                        )}
                      </div>
                      <Switch
                        checked={node.simulators}
                        label={`Simulators on ${node.name}`}
                        onToggle={() => toggleOrbitNodeSwitch(node.id, "simulators")}
                      />
                    </div>

                    {node.simulators && (
                      <div className="dev-row" data-indent="2">
                        <div className="dev-row-copy">
                          <div className="dev-row-title">Allow agents to use devices</div>
                          <div className="dev-row-sub" data-wrap="true">
                            Let agent sessions start and control simulators and emulators on {node.name}.
                          </div>
                        </div>
                        <Switch
                          checked={node.agentAccess}
                          label={`Allow agents to use devices on ${node.name}`}
                          onToggle={() => toggleOrbitNodeAgents(node.id)}
                        />
                      </div>
                    )}
                  </div>
                );
              })}
            </section>
          </div>
        </div>
      </div>
    );
  }

  // 3. Mac screen (`vm_screen.rs`): a Mac's own desktop or a Mac VM's.
  if (view === "vm-stream") {
    const targets: ScreenTarget[] = [
      ...orbitNodes
        .filter((n) => n.screen && n.online)
        .map((n) => ({ key: n.id, label: n.name, kind: "mac" as const })),
      ...vms.map((vm) => ({ key: vm.key, label: vm.label, kind: "vm" as const })),
    ];
    const connected = vmConnection === "connected";
    const notice =
      vmConnection === "TCC required"
        ? { text: "Screen Recording is not allowed for Orbit on this Mac.", error: true }
        : vmConnection === "disconnected"
          ? { text: "The Mac closed the connection.", error: true }
          : vmNotice === "screen locked" && connected
            ? { text: "The remote Mac's screen is locked.", error: false }
            : vmNotice === "secure text field"
              ? { text: "A secure text field on the VM is blocking typed input.", error: false }
              : null;
    return (
      <div className="devices-panel" onClick={() => menu && setMenu(null)}>
        <PanelBar line label="VM screen toolbar">
          {/* The screen under the bar shows the state; screen readers get it from here. */}
          <span className="dev-bar-state" role="status">
            {VM_STATUS[vmConnection]}
          </span>
          <PanelBarSelector
            className="dev-bar-identity"
            label={screenTarget.label}
            name={screenTarget.label}
            aria-expanded={menu === "vm-target"}
            onClick={(e) => {
              e.stopPropagation();
              setMenu(menu === "vm-target" ? null : "vm-target");
            }}
          >
            {menu === "vm-target" && (
              <div
                className="dev-menu"
                data-anchor="below-start"
                role="menu"
                onClick={(e) => e.stopPropagation()}
              >
                {targets.map((target) => (
                  <button
                    key={target.key}
                    type="button"
                    role="menuitem"
                    className="dev-menu-row"
                    data-checked={target.key === screenTarget.key || undefined}
                    onClick={() => {
                      if (target.key !== screenTarget.key)
                        setParked((all) => [
                          ...all.filter((key) => key !== target.key),
                          screenTarget.key,
                        ]);
                      setScreenTarget(target);
                      setMenu(null);
                    }}
                  >
                    <Icon name="desktop" />
                    <span className="dev-menu-row-label">{target.label}</span>
                    {parked.includes(target.key) && target.key !== screenTarget.key && (
                      <span className="dev-menu-row-detail">Parked</span>
                    )}
                    {target.key === screenTarget.key && (
                      <span className="dev-menu-row-check">
                        <Icon name="check" />
                      </span>
                    )}
                  </button>
                ))}
              </div>
            )}
          </PanelBarSelector>
          {vmConnection === "disconnected" && (
            <PanelBarButton label="Reconnect">Reconnect</PanelBarButton>
          )}
          <PanelBarGroup>
            {vmKeyboard === "missing" && (
              <PanelBarButton
                icon="keyboard"
                label="Allow full keyboard control"
                data-tip="Allow Accessibility so every key goes to the viewed Mac"
              />
            )}
            <PanelBarButton
              icon="unplug"
              label="Disconnect"
              onClick={() => navigateDevicesState("list")}
            />
          </PanelBarGroup>
        </PanelBar>
        {notice && (
          <div className="dev-vm-notice" role="status" data-tone={notice.error ? "error" : undefined}>
            {notice.text}
          </div>
        )}
        <div className="dev-vm-viewport" aria-label="Mac desktop">
          {connected ? (
            <img
              className="dev-vm-img"
              src={macosVmScreen}
              alt={`${screenTarget.label} macOS desktop screen`}
            />
          ) : (
            <p className="dev-vm-message">
              {vmConnection === "disconnected"
                ? "The Mac closed the connection."
                : "Connecting to the VM's screen…"}
            </p>
          )}
        </div>
      </div>
    );
  }

  // 4. Standalone Loading state (`ui.rs` DeviceLoadingView)
  if (view === "loading") {
    if (loadingVariant === "connecting video") {
      return (
        <div className="devices-panel">
          <DeviceBar
            device={activeDevice}
            toolsOpen={false}
            menu={null}
            annotating={false}
            annotations={annotations}
            streaming={false}
            inputConnected={false}
            onSwitchDevice={() => navigateDevicesState("list")}
          />
          <div className="dev-viewport">
            <DeviceLoadingView
              icon={devicePlatformIcon(activeDevice.platform)}
              name={activeDevice.name}
              description={`${activeHostLabel} · ${activeDevice.platform === "ios" ? "iOS" : "Android"}`}
              stage="stream"
              message="Connecting video…"
            />
          </div>
        </div>
      );
    }

    const isStarting = loadingVariant === "starting device";
    return (
      <div className="devices-panel">
        {loadingVariant === "finding devices" && <ListBar query={search} onQuery={setSearch} disabled />}
        <DeviceLoadingView
          icon={isStarting ? "apple" : "phone"}
          name={isStarting ? "iPhone 16 Pro" : "Devices"}
          description={isStarting ? "node-2 · iOS 27" : undefined}
          stage="opening"
          message={
            isStarting
              ? "Starting device… The first start can take a few minutes."
              : "Finding devices…"
          }
          action={
            isStarting ? (
              <button type="button" className="dev-btn" onClick={() => navigateDevicesState("list")}>
                Back to devices
              </button>
            ) : undefined
          }
        />
      </div>
    );
  }

  // 5. The open device (`workspace.rs`): its screen under the controls and, when open, Tools.
  if (view === "stream" || view === "stream-tools" || view === "stream-error") {
    const isIos = activeDevice.platform === "ios";
    const isStreamError = view === "stream-error";
    const inputConnected = !isStreamError && inputState === "connected";
    return (
      <div className="devices-panel" onClick={() => menu && setMenu(null)}>
        <div className="dev-workspace">
          <div className="dev-stage">
            <DeviceBar
              device={activeDevice}
              toolsOpen={toolsOpen}
              menu={menu}
              annotating={annotating}
              annotations={annotations}
              streaming={!isStreamError}
              inputConnected={inputConnected}
              onMenu={(next) => setMenu((cur) => (cur === next ? null : next))}
              onToggleTools={() => {
                setToolsOpen((v) => !v);
                setMenu(null);
              }}
              onRotate={() => setLandscape((v) => !v)}
              onScreenshot={() =>
                setScreenshotNotice(
                  `Saved screenshot to ${activeDevice.name.replaceAll(" ", "-")}.png`,
                )
              }
              onToggleAnnotating={() => {
                setAnnotating((v) => !v);
                setMenu(null);
              }}
              onSwitchDevice={() => {
                setMenu(null);
                navigateDevicesState("list");
              }}
              onPowerOff={() => {
                setMenu(null);
                powerOffDevice(activeDevice);
                navigateDevicesState("list");
              }}
            />
            {screenshotNotice && <div className="dev-stage-notice">{screenshotNotice}</div>}
            <div
              className="dev-viewport"
              data-annotating={annotating || undefined}
              aria-label="Device screen"
            >
              {!isStreamError && (
                <div className="dev-screen-frame">
                  <img
                    className="dev-screen-img"
                    data-landscape={landscape || undefined}
                    src={isIos ? iosScreenDark : androidScreenDark}
                    alt={`${activeDevice.name} live screen`}
                  />
                  {annotating &&
                    annotations.map((pin) => (
                      <span
                        key={pin.id}
                        className="dev-pin"
                        style={{ left: `${pin.xPct}%`, top: `${pin.yPct}%` }}
                        title={pin.comment}
                      >
                        {pin.number}
                      </span>
                    ))}
                </div>
              )}
              {!isStreamError && !inputConnected && (
                <div className="dev-input-banner">Input disconnected, reconnecting…</div>
              )}
              {isStreamError && (
                <div className="dev-stream-overlay">
                  <DeviceLoadingView
                    icon={devicePlatformIcon(activeDevice.platform)}
                    name={activeDevice.name}
                    description={`${activeHostLabel} · ${isIos ? "iOS" : "Android"}`}
                    stage="stream"
                    message="Video stream disconnected: device hub closed the connection."
                    isError
                    action={
                      <button
                        type="button"
                        className="dev-btn"
                        onClick={() => navigateDevicesState("stream")}
                      >
                        Reconnect
                      </button>
                    }
                  />
                </div>
              )}
            </div>
          </div>

          {toolsOpen && (
            <aside className="dev-tools" aria-label="Device tools">
              <PanelBar line label="Tools">
                <PanelBarText className="dev-bar-title">Tools</PanelBarText>
                <PanelBarSpacer />
                <PanelBarButton icon="close" label="Close tools" onClick={() => setToolsOpen(false)} />
              </PanelBar>
              <div className="dev-tools-scroll">
                <section className="dev-tools-section" data-last={!isIos || undefined}>
                  <div className="dev-tools-section-title">App</div>
                  {isIos && (
                    <div className="dev-tools-row">
                      <span className="dev-tools-label">Foreground</span>
                      <span className="dev-mono dev-tools-fg-app">dev.example.app</span>
                    </div>
                  )}
                  <div className="dev-tools-inline">
                    <input
                      className="dev-input dev-mono"
                      aria-label="Bundle ID or package name"
                      placeholder="Bundle ID or package name"
                      value={launchInput}
                      onChange={(e) => setLaunchInput(e.target.value)}
                    />
                    <button
                      type="button"
                      className="dev-btn"
                      data-size="sm"
                      disabled={!launchInput.trim()}
                      onClick={() => setLaunchInput("")}
                    >
                      Launch
                    </button>
                  </div>
                </section>
                {isIos && (
                  <div>
                    <button
                      type="button"
                      className="dev-event-log-toggle"
                      aria-expanded={eventLogOpen}
                      onClick={() => setEventLogOpen((v) => !v)}
                    >
                      <span>Event log</span>
                      <Icon name={eventLogOpen ? "chevron-down" : "chevron-left"} />
                    </button>
                    {eventLogOpen && (
                      <div className="dev-event-log-list dev-mono">
                        {INITIAL_EVENT_LOG.map((entry) => (
                          <div key={entry.timestamp} className="dev-event-log-entry">
                            <span className="dev-event-log-time">
                              {entry.timestamp.slice(11, 19)}
                            </span>
                            <span className="dev-event-log-msg">{entry.summary}</span>
                          </div>
                        ))}
                      </div>
                    )}
                  </div>
                )}
              </div>
            </aside>
          )}
        </div>
      </div>
    );
  }

  // 6. Orbit node-grouped list (`list`, `node-offline`). Each Mac section starts with its Screen
  // row when Screen is on, then its simulators when Simulators is on. Orbit Mac VMs look the same,
  // with both always on and no switches.
  if (view === "list" || view === "node-offline") {
    const isOfflineDemo = view === "node-offline";
    const displayNodes: OrbitMacNode[] = orbitNodes.map((node) => {
      if (node.id !== "node-3") return node;
      if (isOfflineDemo) return { ...node, online: false, lastSeen: "14m ago" };
      if (node3Simulators === "needs Xcode") return { ...node, simulators: true };
      return node;
    });
    const activeNodes = displayNodes.filter((n) => n.screen || n.simulators);
    const offNodes = displayNodes.filter((n) => !n.screen && !n.simulators);

    const devicesOn = (hostId: string) =>
      orbitDevices
        .filter((d) => d.hostId === hostId && !d.physical)
        .sort((a, b) => {
          if (a.booted !== b.booted) return a.booted ? -1 : 1;
          return a.name.localeCompare(b.name);
        });
    const deviceRow = (device: DeviceSummary) => (
      <DeviceRow
        key={device.id}
        device={device}
        about={deviceAbout(device, orbitNodes.find((node) => node.id === device.hostId)!.name)}
        subtitle={stateWords(device, busy[device.id])}
        canPowerOff={device.booted}
        busy={busy[device.id]}
        onOpen={() => work(device.id, device.booted ? "open" : "start", () => openDevice(device))}
        onPowerOff={() => work(device.id, "off", () => powerOffDevice(device))}
      />
    );

    // What the search leaves: each Mac's rows, the Macs that are off and the virtual machines.
    const shownNodes = activeNodes
      .map((node) => ({
        node,
        away:
          !node.online &&
          found(
            node.name,
            "Offline",
            node.screen ? "Mac desktop" : "",
            node.simulators ? "iOS simulator Android emulator" : "",
          ),
        xcode: node.online && node.simulators && !node.iosReady && found(node.name, "iOS simulator", "Needs Xcode"),
        screen: node.online && node.screen && found(node.name, "Screen Mac desktop", "Ready"),
        devices:
          node.online && node.simulators
            ? devicesOn(node.id).filter(
                (device) =>
                  (node.iosReady || device.platform === "android") && found(node.name, ...deviceWords(device)),
              )
            : [],
      }))
      .filter((shown) => shown.away || shown.xcode || shown.screen || shown.devices.length || found(shown.node.name));
    const shownOff = offNodes.filter((node) => found(node.name, "Mac", "Off", "Online"));
    const shownVms = vms.filter((vm) =>
      found(vm.label, "Mac desktop virtual machine screen", "Ready", vm.host, vm.current ? "this thread" : ""),
    );

    const sectionMenu = (node: OrbitMacNode) => {
      const menuOpen = openNodeMenu === node.id;
      return (
        <div className="dev-anchor" onClick={(e) => e.stopPropagation()}>
          <button
            type="button"
            className="dev-icon-btn"
            aria-label={`${node.name} actions`}
            aria-expanded={menuOpen}
            data-tip={menuOpen ? undefined : "Options"}
            onClick={() => setOpenNodeMenu((cur) => (cur === node.id ? null : node.id))}
          >
            <Icon name="more-horizontal" />
          </button>
          {menuOpen && (
            <div className="dev-menu dev-node-menu" data-anchor="below-end" role="menu">
              {node.simulators && (
                <>
                  <button
                    type="button"
                    className="dev-menu-row"
                    role="menuitemcheckbox"
                    aria-checked={node.agentAccess}
                    onClick={() => toggleOrbitNodeAgents(node.id)}
                  >
                    <Icon name="agent" />
                    <span className="dev-menu-row-label">Allow agents to use devices</span>
                    <span className="dev-menu-row-check">
                      {node.agentAccess && <Icon name="check" />}
                    </span>
                  </button>
                  <div className="dev-menu-sep" />
                </>
              )}
              {(["screen", "simulators"] as const).map((which) => {
                const on = node[which];
                const label = which === "screen" ? "Screen" : "Simulators";
                return (
                  <button
                    key={which}
                    type="button"
                    className="dev-menu-row"
                    role="menuitem"
                    data-destructive={on || undefined}
                    onClick={() => {
                      setOpenNodeMenu(null);
                      toggleOrbitNodeSwitch(node.id, which);
                    }}
                  >
                    <Icon name={on ? "power" : which === "screen" ? "desktop" : "phone"} />
                    <span className="dev-menu-row-label">
                      {on ? `Turn off ${label}` : `Turn on ${label}`}
                    </span>
                  </button>
                );
              })}
            </div>
          )}
        </div>
      );
    };

    return (
      <div className="devices-panel" onClick={() => openNodeMenu && setOpenNodeMenu(null)}>
        <ListBar query={search} onQuery={setSearch} />

        <div className="dev-scroll" data-list aria-label="Device list">
          <div className="dev-stack">
            {!shownNodes.length && !shownOff.length && !shownVms.length && <NoMatch query={search} />}
            {shownNodes.map(({ node, away, xcode, screen, devices }) => {
              const status = nodeStatus(node);
              const on = [node.screen && "Screen", node.simulators && "simulators"].filter(Boolean);
              return (
                <section key={node.id} className="dev-section" aria-label={node.name}>
                  <SectionHeader
                    column
                    icon="apple"
                    title={node.name}
                    status={
                      <StatusLabel
                        tone={status.tone}
                        label={status.label}
                        dotOnly={status.tone === "success"}
                      />
                    }
                    actions={sectionMenu(node)}
                  />

                  <div className="dev-card">
                    {away ? (
                      // Collapsed: one row while the Mac is away.
                      <div className="dev-row">
                        <span className="dev-tile" data-tone="warning">
                          <Icon name="unplug" />
                        </span>
                        <div className="dev-row-copy">
                          <div className="dev-row-title">Last seen {node.lastSeen ?? "recently"}</div>
                          <div className="dev-row-sub">
                            {on.join(" and ")} resume{on.length === 1 ? "s" : ""} when {node.name}{" "}
                            reconnects.
                          </div>
                        </div>
                      </div>
                    ) : (
                      <>
                        {xcode && (
                          <div className="dev-row">
                            <span className="dev-tile" data-tone="warning">
                              <Icon name="warning" />
                            </span>
                            <div className="dev-row-copy">
                              <div className="dev-row-title" data-wrap="true">
                                Install Xcode to use iOS simulators
                              </div>
                              <div className="dev-row-sub" data-wrap="true">
                                Open it once on {node.name} to finish setup.
                              </div>
                            </div>
                            <div className="dev-row-actions">
                              <PanelBarGroup>
                                <PanelBarButton
                                  label={`Fix Xcode on ${node.name}`}
                                  onClick={() => navigateDevicesState("needs-xcode")}
                                >
                                  Fix
                                </PanelBarButton>
                              </PanelBarGroup>
                            </div>
                          </div>
                        )}
                        {screen && (
                          <ScreenRow
                            mac={node.name}
                            busy={!!busy[`screen:${node.id}`]}
                            onOpen={() =>
                              work(`screen:${node.id}`, "open", () =>
                                openScreen({ key: node.id, label: node.name, kind: "mac" }),
                              )
                            }
                          />
                        )}
                        {devices.map(deviceRow)}
                      </>
                    )}
                  </div>
                </section>
              );
            })}

            {/* Macs with both switches off stay below the others. */}
            {shownOff.length > 0 && (
              <div className="dev-card" data-variant="dashed">
                {shownOff.map((node) => (
                  <div key={node.id} className="dev-row">
                    <span className="dev-tile" data-kind="mac">
                      <Icon name="apple" />
                    </span>
                    <div className="dev-row-copy">
                      <div className="dev-row-title">Turn on {node.name}</div>
                      <div className="dev-row-sub">
                        <StatusLabel tone="success" label="Online" />
                      </div>
                    </div>
                    <div className="dev-row-actions">
                      <PanelBarGroup>
                        <PanelBarButton label={`Enable ${node.name}`} onClick={() => navigateDevicesState("manage")}>
                          Enable
                        </PanelBarButton>
                      </PanelBarGroup>
                    </div>
                  </div>
                ))}
              </div>
            )}

            {/* Mac VMs have no switches: a running one shares its screen. */}
            {shownVms.length > 0 && (
            <section className="dev-section" aria-label="Virtual Machines">
              <SectionHeader
                column
                icon="desktop"
                title="Virtual Machines"
                actions={
                  <button
                    type="button"
                    className="dev-icon-btn"
                    aria-label="Refresh virtual machines"
                    aria-busy={!!busy["vm-refresh"] || undefined}
                    data-tip="Refresh virtual machines"
                    onClick={() => !busy["vm-refresh"] && work("vm-refresh", "refresh", () => {})}
                  >
                    {busy["vm-refresh"] ? (
                      <span className="dev-spin">
                        <Icon name="spinner" />
                      </span>
                    ) : (
                      <Icon name="refresh" />
                    )}
                  </button>
                }
              />
              <div className="dev-card">
                {shownVms.map((vm) => {
                  const state = [busy[vm.key] ? ROW_ACTION_WORDS.open : "Ready", vm.current && "this thread"]
                    .filter(Boolean)
                    .join(" · ");
                  return (
                  <div key={vm.key} className="dev-row" {...rowAbout(vm.label, `Mac virtual machine · ${vm.host}`, state)}>
                    <span className="dev-tile" data-kind="mac">
                      <Icon name="desktop" />
                    </span>
                    <div className="dev-row-copy">
                      <div className="dev-row-title">{vm.label}</div>
                      <div className="dev-row-sub">{state}</div>
                    </div>
                    <div className="dev-row-actions">
                      <PanelBarGroup>
                        <RowButton
                          icon="arrow-up-right"
                          label={`Open ${vm.label}`}
                          busy={!!busy[vm.key]}
                          onClick={() => work(vm.key, "open", () => openVm(vm))}
                        />
                      </PanelBarGroup>
                    </div>
                  </div>
                  );
                })}
              </div>
            </section>
            )}
          </div>
        </div>
      </div>
    );
  }

  // 7. Legacy picker states (`legacy-list`, `legacy-list-warnings`, `legacy-empty`, `legacy-error`)
  const isErrorState = view === "legacy-error";
  const isEmptyState = view === "legacy-empty";
  const showWarnings = view === "legacy-list-warnings";
  const grouped = isEmptyState || isErrorState ? [] : groupDevicesByPlatform(devices);
  const showVms = !isEmptyState && !isErrorState;
  const centered = grouped.length === 0 && !showVms;

  return (
    <div
      className="devices-panel"
      onClick={() => warningDetailsOpen && setWarningDetailsOpen(false)}
    >
      {/* Top banners stack (`lib.rs` render): discovery warning, host updates, booting, notice. */}
      {(showWarnings || isErrorState) && (
        <div className="dev-banners">
          {showWarnings && !warningDismissed && (
            <Banner
              tone="warning"
              icon="error-circle"
              actions={
                <>
                  <button
                    type="button"
                    className="dev-btn"
                    data-variant="ghost"
                    data-size="sm"
                    onClick={() => setRetryingHost("ssh-node-2")}
                  >
                    {retryingHost === "ssh-node-2" ? "Retrying…" : "Retry"}
                  </button>
                  <div className="dev-anchor" onClick={(e) => e.stopPropagation()}>
                    <button
                      type="button"
                      className="dev-btn"
                      data-variant="ghost"
                      data-size="sm"
                      aria-expanded={warningDetailsOpen}
                      onClick={() => setWarningDetailsOpen((v) => !v)}
                    >
                      Details
                    </button>
                    {warningDetailsOpen && (
                      <div className="dev-popover dev-mono">
                        adb devices timed out after 5s on dev@node-2.local. Check USB debugging
                        or Android SDK tools on that host.
                      </div>
                    )}
                  </div>
                  <button
                    type="button"
                    className="dev-icon-btn"
                    aria-label="Dismiss"
                    data-tip="Dismiss"
                    onClick={() => setWarningDismissed(true)}
                  >
                    <Icon name="close" />
                  </button>
                </>
              }
            >
              Android list on Mac mini may be incomplete.
            </Banner>
          )}

          {showWarnings && (
            <Banner tone="neutral" icon="spinner" title="Simlock Lab" role="status">
              Starting device tools…
            </Banner>
          )}

          {isErrorState && (
            <Banner
              tone="error"
              icon="error-circle"
              title="Mac mini"
              role="alert"
              actions={
                <button
                  type="button"
                  className="dev-btn"
                  data-size="sm"
                  onClick={() => navigateDevicesState("legacy-list")}
                >
                  Retry
                </button>
              }
            >
              <div>SSH connection refused (dev@node-2.local:22).</div>
              <div>
                Check the host connection and network access, then retry. Your device settings are
                saved.
              </div>
            </Banner>
          )}

          {showWarnings && (
            <Banner tone="neutral" icon="spinner" role="status">
              Starting Pixel 8a… This can take a minute.
            </Banner>
          )}

          {showWarnings && !noticeDismissed && (
            <Banner
              tone="error"
              icon="error-circle"
              role="alert"
              actions={
                <button
                  type="button"
                  className="dev-icon-btn"
                  aria-label="Dismiss"
                  data-tip="Dismiss"
                  onClick={() => setNoticeDismissed(true)}
                >
                  <Icon name="close" />
                </button>
              }
            >
              Could not open iPhone 16 on Mac mini: simulator runtime iOS 27 is still verifying.
            </Banner>
          )}
        </div>
      )}

      <div className="dev-scroll" data-center={centered || undefined} aria-label="Device list">
        <div className="dev-stack" data-center={centered || undefined}>
          {showVms && <VmSection vms={vms} onOpen={openVm} />}

          {/* Error / Hub failure empty picker (`lib.rs`) */}
          {isErrorState && (
            <div className="dev-empty">
              <span className="dev-empty-icon">
                <Icon name="phone" />
              </span>
              <p className="dev-empty-copy" data-tone="error" role="alert">
                The device hub failed to start on This machine: socket /tmp/conn-device-hub.sock did
                not become ready within 30s.
              </p>
              <button
                type="button"
                className="dev-btn"
                onClick={() => navigateDevicesState("legacy-list")}
              >
                Retry
              </button>
            </div>
          )}

          {/* Empty picker (`lib.rs`) */}
          {isEmptyState && (
            <div className="dev-empty">
              <span className="dev-empty-icon">
                <Icon name="phone" />
              </span>
              <p className="dev-empty-copy">
                {emptyVariant === "hub disabled"
                  ? "Device support is turned off on this environment."
                  : "No simulators or emulators were found on this environment."}
              </p>
            </div>
          )}

          {/* Grouped iOS Simulators & Android Emulators (`lib.rs`) */}
          {grouped.map((group) => (
            <section key={group.platform} className="dev-section" aria-label={group.title}>
              <SectionHeader icon={devicePlatformIcon(group.platform)} title={group.title} />
              <div className="dev-card">
                {group.devices.map((device) => {
                  const host = hosts.find((h) => h.id === device.hostId);
                  const hostLabel = host?.label ?? "Device host";
                  const stateLabel = device.booted ? "Running" : "Stopped";
                  return (
                    <DeviceRow
                      key={device.id}
                      device={device}
                      subtitle={`${hostLabel} · ${device.version} · ${stateLabel}`}
                      canPowerOff={device.booted && host?.kind !== "simlock"}
                      onOpen={() => openDevice(device)}
                      onPowerOff={() => powerOffDevice(device)}
                    />
                  );
                })}
              </div>
            </section>
          ))}

          {/* Footer actions (`lib.rs`) */}
          <div className="dev-actions" data-align={centered ? "center" : undefined}>
            {isEmptyState && emptyVariant === "hub disabled" && (
              <button
                type="button"
                className="dev-btn"
                onClick={() => navigateDevicesState("legacy-setup")}
              >
                <Icon name="settings" />
                Set up devices
              </button>
            )}
            <button type="button" className="dev-btn">
              Refresh devices
            </button>
            {!showVms && (
              <button
                type="button"
                className="dev-btn"
                data-tip="Look for running Mac VMs with screen sharing"
                onClick={() => navigateDevicesState("legacy-list")}
              >
                <Icon name="desktop" />
                Find VMs
              </button>
            )}
            <button
              type="button"
              className="dev-btn"
              onClick={() => navigateDevicesState("legacy-hosts")}
            >
              <Icon name="server" />
              Hosts &amp; setup
            </button>
          </div>
        </div>
      </div>
    </div>
  );
}

/** The open device's controls (`workspace.rs` render_controls_rail), in the rail's order. */
function DeviceBar({
  device,
  toolsOpen,
  menu,
  annotating,
  annotations,
  streaming,
  inputConnected,
  onMenu,
  onToggleTools,
  onRotate,
  onScreenshot,
  onToggleAnnotating,
  onSwitchDevice,
  onPowerOff,
}: {
  device: DeviceSummary;
  toolsOpen: boolean;
  menu: WorkspaceMenu | null;
  annotating: boolean;
  annotations: DeviceAnnotationPin[];
  streaming: boolean;
  inputConnected: boolean;
  onMenu?: (menu: WorkspaceMenu) => void;
  onToggleTools?: () => void;
  onRotate?: () => void;
  onScreenshot?: () => void;
  onToggleAnnotating?: () => void;
  onSwitchDevice: () => void;
  onPowerOff?: () => void;
}) {
  const queue =
    annotations.length > 0 ? `Annotations queue (${annotations.length} waiting)` : "Annotations queue";
  return (
    <PanelBar line label="Device controls" onClick={(e) => e.stopPropagation()}>
      <PanelBarGroup>
        <PanelBarButton icon="home" label="Home" disabled={!inputConnected} />
        {device.platform === "android" ? (
          <>
            <PanelBarButton icon="chevron-left" label="Back" disabled={!inputConnected} />
            <PanelBarButton icon="stop" label="Recents" disabled={!inputConnected} />
          </>
        ) : (
          <PanelBarButton
            icon="retry"
            label="Rotate device"
            disabled={!inputConnected}
            onClick={onRotate}
          />
        )}
      </PanelBarGroup>
      <PanelBarGroup>
        <PanelBarButton
          icon="adjust"
          label="Device tools"
          aria-pressed={toolsOpen}
          onClick={onToggleTools}
        />
        <PanelBarButton
          icon="camera"
          label="Save screenshot"
          disabled={!streaming}
          onClick={onScreenshot}
        />
        <PanelBarButton icon="phone" label="Switch device" onClick={onSwitchDevice} />
        <PanelBarButton icon="power" label="Power off device" onClick={onPowerOff} />
      </PanelBarGroup>
      <PanelBarSpacer />
      <PanelBarGroup>
        <PanelBarButton
          icon="comment-text"
          label={annotating ? "Stop annotating screen" : "Annotate screen"}
          aria-pressed={annotating}
          onClick={onToggleAnnotating}
        />
        <span className="dev-anchor">
          <PanelBarButton
            icon="checklist"
            label={queue}
            data-tip={queue}
            aria-expanded={menu === "annotations-queue"}
            onClick={() => onMenu?.("annotations-queue")}
          >
            {annotations.length > 0 ? <span className="dev-rail-badge">{annotations.length}</span> : null}
          </PanelBarButton>
          {menu === "annotations-queue" && (
            <div className="dev-ann-popover">
              <div className="dev-ann-popover-head">
                <span>Annotations ({annotations.length})</span>
                <button
                  type="button"
                  className="dev-btn"
                  data-variant="ghost"
                  data-size="sm"
                  onClick={onToggleAnnotating}
                >
                  {annotating ? "Done" : "Annotate"}
                </button>
              </div>
              {annotations.map((pin) => (
                <div key={pin.id} className="dev-ann-item">
                  <span className="dev-ann-num">{pin.number}</span>
                  <span>{pin.comment}</span>
                </div>
              ))}
            </div>
          )}
        </span>
      </PanelBarGroup>
    </PanelBar>
  );
}

/** Goes from a Devices page back to the list. */
function BackButton() {
  return (
    <PanelBarButton
      icon="chevron-left"
      label="Back to devices"
      onClick={() => navigateDevicesState("list")}
    >
      Devices
    </PanelBarButton>
  );
}

const VM_STATUS = {
  connected: "Connected",
  connecting: "Connecting",
  disconnected: "Disconnected",
  "TCC required": "TCC required",
} as const;
type VmConnection = keyof typeof VM_STATUS;
