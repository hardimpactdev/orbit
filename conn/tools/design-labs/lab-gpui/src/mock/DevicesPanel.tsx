// Faithful browser mock of Conn Desktop's native GPUI Device panel (`conn-panel-device`).
// Mirrors `lib.rs`, `ui.rs`, `setup.rs`, `hosts.rs`, `workspace.rs`, `stream.rs`,
// `vm_screen.rs`, `vm_stream.rs`, and `logic.rs` using local fixtures in `devicesFixture.ts`.

import { useEffect, useState, useSyncExternalStore } from "react";
import { Icon } from "./Icon";
import { useLabChoice } from "./labState";
import {
  ANDROID_PERMISSIONS,
  COLOR_FILTERS,
  DEVICES_STATES,
  INITIAL_ANNOTATIONS,
  INITIAL_DEVICES,
  INITIAL_DEVICE_SETTINGS,
  INITIAL_EVENT_LOG,
  INITIAL_HOSTS,
  INITIAL_ORBIT_DEVICES,
  INITIAL_ORBIT_NODES,
  INITIAL_VMS,
  IOS_PERMISSIONS,
  LOCATION_PRESETS,
  ORIENTATIONS,
  TEXT_SIZES,
  devicePlatformIcon,
  groupDevicesByPlatform,
  hostBadgeLabel,
  isDevicesState,
  runsHostCommands,
  vmPlatformIcon,
  type DeviceAnnotationPin,
  type DeviceColorFilter,
  type DeviceHost,
  type DeviceOrientation,
  type DeviceSettings,
  type DeviceSummary,
  type DeviceTextSize,
  type DevicesStateId,
  type OrbitMacNode,
  type PlatformAvailability,
  type VmCandidate,
} from "./devicesFixture";
import iosScreenDark from "./device-screens/ios-screen-dark.svg";
import iosScreenLight from "./device-screens/ios-screen-light.svg";
import androidScreenDark from "./device-screens/android-screen-dark.svg";
import androidScreenLight from "./device-screens/android-screen-light.svg";
import macosVmScreen from "./device-screens/macos-vm-screen.svg";
import "./DevicesPanel.css";

type SetupStep = 0 | 1 | 2;
type HostEditorKind = "overview" | "ssh" | "eas" | "simlock";
type WorkspaceMenu =
  | "rail-rotate"
  | "rail-text-size"
  | "rail-more"
  | "tools-text-size"
  | "tools-color-filter"
  | "tools-orientation"
  | "tools-location"
  | "tools-permission"
  | "annotations-queue";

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
        <span className="dev-tile" data-size="lg">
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

/** Colored dot + colored label on no fill. `dotOnly` keeps the label for assistive tech. */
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
      <span className="dev-dot" aria-hidden="true" />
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
}: {
  icon?: string;
  title: string;
  meta?: string | undefined;
  status?: React.ReactNode;
  actions?: React.ReactNode;
  wrap?: boolean;
}) {
  return (
    <div className="dev-section-head" data-wrap={wrap || undefined}>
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

/** One device row: tile, name + subtitle, Open/Start (grouped with Power off when running). */
function DeviceRow({
  device,
  subtitle,
  canPowerOff,
  onOpen,
  onPowerOff,
}: {
  device: DeviceSummary;
  subtitle: string;
  canPowerOff: boolean;
  onOpen: () => void;
  onPowerOff: () => void;
}) {
  const openLabel = device.booted ? "Open" : "Start";
  const openIcon = device.booted ? "arrow-up-right" : "play";
  return (
    <div className="dev-row">
      <span className="dev-tile">
        <Icon name={devicePlatformIcon(device.platform)} />
      </span>
      <div className="dev-row-copy">
        <div className="dev-row-title">{device.name}</div>
        <div className="dev-row-sub">{subtitle}</div>
      </div>
      <div className="dev-row-actions">
        {canPowerOff ? (
          <div className="dev-btn-group" role="group" aria-label={`${device.name} actions`}>
            <button
              type="button"
              className="dev-icon-btn"
              aria-label="Power off device"
              data-tip="Power off device"
              onClick={onPowerOff}
            >
              <Icon name="power" />
            </button>
            <button type="button" className="dev-btn" data-variant="ghost" onClick={onOpen}>
              <Icon name={openIcon} />
              {openLabel}
            </button>
          </div>
        ) : (
          <button type="button" className="dev-btn" onClick={onOpen}>
            <Icon name={openIcon} />
            {openLabel}
          </button>
        )}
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
function ScreenRow({ sub, onOpen }: { sub: string; onOpen: () => void }) {
  return (
    <div className="dev-row">
      <span className="dev-tile">
        <Icon name="desktop" />
      </span>
      <div className="dev-row-copy">
        <div className="dev-row-title">Screen</div>
        <div className="dev-row-sub">{sub}</div>
      </div>
      <div className="dev-row-actions">
        <button type="button" className="dev-btn" onClick={onOpen}>
          <Icon name="arrow-up-right" />
          Open
        </button>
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
              <span className="dev-tile">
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

/** Segmented control: darker track, lighter selected segment, 2px even inset. */
function Segmented<T extends string>({
  options,
  value,
  onChange,
  label,
}: {
  options: readonly { value: T; label: string }[];
  value: T;
  onChange: (value: T) => void;
  label: string;
}) {
  return (
    <div className="dev-seg" role="group" aria-label={label}>
      {options.map((opt) => (
        <button
          key={opt.value}
          type="button"
          aria-pressed={value === opt.value}
          onClick={() => onChange(opt.value)}
        >
          {opt.label}
        </button>
      ))}
    </div>
  );
}

type Status = { tone: StatusTone; label: string };

/** Screen switch (Remote Control of the Mac's desktop). */
function screenStatus(node: OrbitMacNode): Status {
  if (!node.screen) return { tone: "muted", label: "Off" };
  if (!node.online) return { tone: "muted", label: "Offline" };
  return { tone: "success", label: "Ready" };
}

/** Simulators switch: iOS needs Xcode; Android needs the SDK. */
function simulatorsStatus(node: OrbitMacNode): Status {
  if (!node.simulators) return { tone: "muted", label: "Off" };
  if (!node.online) return { tone: "muted", label: "Offline" };
  if (!node.iosReady) return { tone: "warning", label: "Needs Xcode" };
  if (!node.androidReady) return { tone: "warning", label: "Android SDK missing" };
  return { tone: "success", label: "Ready" };
}

/** One label for a Mac's section header: the worst of its switches. */
function nodeStatus(node: OrbitMacNode): Status {
  if (!node.screen && !node.simulators) return { tone: "muted", label: "Off" };
  if (!node.online) return { tone: "muted", label: "Offline" };
  const sims = simulatorsStatus(node);
  return sims.tone === "warning" ? sims : { tone: "success", label: "Ready" };
}

type ScreenTarget = { key: string; label: string; kind: "mac" | "vm" };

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
  const studioSimulators = useLabChoice(
    "Devices",
    "studioSimulators",
    "studio Simulators",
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
  const [vmAgentAccess, setVmAgentAccess] = useState<Record<string, boolean>>({});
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
  const [settings, setSettings] = useState<DeviceSettings>(INITIAL_DEVICE_SETTINGS);
  const [landscape, setLandscape] = useState(false);
  const [toolsOpen, setToolsOpen] = useState(view === "stream-tools");
  const [menu, setMenu] = useState<WorkspaceMenu | null>(null);
  const [annotating, setAnnotating] = useState(false);
  const [annotations] = useState<DeviceAnnotationPin[]>(INITIAL_ANNOTATIONS);
  const [screenshotNotice, setScreenshotNotice] = useState<string | null>(null);
  const [eventLogOpen, setEventLogOpen] = useState(true);

  // Tools drawer inputs
  const [urlInput, setUrlInput] = useState("");
  const [launchInput, setLaunchInput] = useState("");
  const [latInput, setLatInput] = useState("37.7749");
  const [lonInput, setLonInput] = useState("-122.4194");
  const [permAppInput, setPermAppInput] = useState("");
  const [selectedPerm, setSelectedPerm] = useState("Camera");
  const [pushInput, setPushInput] = useState("");

  // Mac VM screen (`vm_screen.rs`)
  const [vmDynamic, setVmDynamic] = useState(true);
  const [vmHasControl, setVmHasControl] = useState(true);

  // Hosts config screen (`hosts.rs`)
  const [hostEditor, setHostEditor] = useState<HostEditorKind>("overview");
  const [sshShowOptions, setSshShowOptions] = useState(false);
  const [sshName, setSshName] = useState("Mac Studio");
  const [sshTarget, setSshTarget] = useState("nick@studio.local");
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
  const activeHostKind = activeOrbitNode || activeOrbitVm ? "ssh" : activeHost?.kind;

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
                      <span className="dev-tile">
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
                      <span className="dev-tile">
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
                  The environment&apos;s server leases devices from your Simlock gateway and
                  releases them when they close.
                </p>
                <label className="dev-field">
                  Name
                  <input className="dev-input" defaultValue="Simlock Lab" />
                </label>
                <label className="dev-field">
                  Gateway URL
                  <input
                    className="dev-input dev-mono"
                    defaultValue="https://simlock.internal.ts.net:4700"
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
                        Check gateway identity before saving.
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
        ? "Connecting to device hub on mini"
        : "expo-device-hub 0.22.1, agent-device 0.21.36, Node";

    return (
      <div className="devices-panel">
        <div className="dev-scroll" data-center="true">
          <div className="dev-hero">
            <span className="dev-tile" data-size="lg" aria-hidden="true">
              <Icon name="desktop" />
            </span>
            <div className="dev-hero-copy">
              <h2 className="dev-hero-title">Turn on a Mac</h2>
              <p className="dev-hero-desc">
                Screen lets you see and control the Mac. Simulators runs iOS simulators, connected
                iPhones and Android emulators on it, right beside your thread.
              </p>
            </div>

            <div className="dev-card" role="list" aria-label="Mac nodes">
              {INITIAL_ORBIT_NODES.map((node) => {
                const busy = isEnabling && node.id === "mini";
                const screenOn = busy || !!onboardScreen[node.id];
                return (
                  <div key={node.id} className="dev-row-block" role="listitem">
                    <div className="dev-row" data-stack="narrow">
                      <span className="dev-tile">
                        <Icon name="apple" />
                      </span>
                      <div className="dev-row-copy">
                        <div className="dev-inline">
                          <span className="dev-row-title">{node.name}</span>
                          <span className="dev-meta">{node.model}</span>
                        </div>
                        <div className="dev-row-sub">
                          <StatusLabel tone="success" label="Online" />
                          {node.note ? ` · ${node.note}` : ""}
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
              Orbit sets everything up. Simulators needs Xcode on that Mac.
            </p>
          </div>
        </div>
      </div>
    );
  }

  // 2c. Orbit `needs-xcode`: studio's Simulators are on but Xcode is missing. Screen and
  // Android keep working.
  if (view === "needs-xcode") {
    const baseStudio = orbitNodes.find((n) => n.id === "studio") ?? INITIAL_ORBIT_NODES[1]!;
    const studioNode: OrbitMacNode = { ...baseStudio, simulators: true };
    const studioAndroid = orbitDevices.filter(
      (d) => d.hostId === "studio" && d.platform === "android",
    );

    return (
      <div className="devices-panel">
        <Toolbar
          back={{ label: "Devices", onClick: () => navigateDevicesState("list") }}
          title={studioNode.name}
          meta={studioNode.model}
          status={<StatusLabel {...simulatorsStatus(studioNode)} />}
        >
          <button
            type="button"
            className="dev-btn"
            data-size="lg"
            data-collapse="true"
            data-tip="Manage"
            onClick={() => navigateDevicesState("manage")}
          >
            <Icon name="settings" />
            <span className="dev-btn-label">Manage</span>
          </button>
        </Toolbar>

        <div className="dev-scroll">
          <div className="dev-stack">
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
                  </div>
                </div>
              </div>
            </div>

            <section className="dev-section" aria-label={`Still working on ${studioNode.name}`}>
              <SectionHeader icon="apple" title={`Still working on ${studioNode.name}`} />
              <div className="dev-card">
                {studioNode.screen && (
                  <ScreenRow
                    sub="Mac desktop · Ready"
                    onOpen={() =>
                      openScreen({ key: studioNode.id, label: studioNode.name, kind: "mac" })
                    }
                  />
                )}
                {studioAndroid.map((device) => (
                  <DeviceRow
                    key={device.id}
                    device={device}
                    subtitle={`Emulator · ${device.version} · ${device.booted ? "Running" : "Stopped"}`}
                    canPowerOff={device.booted}
                    onOpen={() => openDevice(device)}
                    onPowerOff={() => powerOffDevice(device)}
                  />
                ))}
              </div>
            </section>
          </div>
        </div>
      </div>
    );
  }

  // 2d. Orbit `manage`: Screen and Simulators switches per Mac, readiness per switch.
  if (view === "manage") {
    return (
      <div className="devices-panel">
        <Toolbar
          back={{ label: "Devices", onClick: () => navigateDevicesState("list") }}
          title="Manage device nodes"
        />

        <div className="dev-scroll">
          <div className="dev-stack">
            <section className="dev-section" aria-label="Orbit Mac nodes">
              <div className="dev-section-intro">
                <SectionHeader title="Orbit Mac nodes" />
                <p className="dev-note">
                  Turn on Screen to see and control a Mac, and Simulators to run iOS simulators,
                  iPhones and Android emulators on it. Orbit sets everything up; Simulators needs
                  Xcode. Orbit Mac VMs always have both on.
                </p>
              </div>

              {orbitNodes.map((node) => {
                const screen = screenStatus(node);
                const sims = simulatorsStatus(node);
                return (
                  <div key={node.id} className="dev-card">
                    <div className="dev-row">
                      <span className="dev-tile">
                        <Icon name="apple" />
                      </span>
                      <div className="dev-row-copy">
                        <div className="dev-inline">
                          <span className="dev-row-title">{node.name}</span>
                          <span className="dev-meta">{node.model}</span>
                        </div>
                        <div className="dev-row-sub">
                          <StatusLabel
                            tone={node.online ? "success" : "muted"}
                            label={node.online ? "Online" : `Offline · ${node.lastSeen ?? ""}`}
                          />
                          {node.note ? ` · ${node.note}` : ""}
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
                            <div className="dev-row-sub dev-mono dev-versions">
                              <span>expo-device-hub {node.tools.deviceHubVersion}</span>
                              <span>agent-device {node.tools.agentDeviceVersion}</span>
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
                            Let agent sessions boot, inspect, and control simulators on {node.name}.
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

  // 3. Mac VM desktop screen (`vm_screen.rs`)
  if (view === "vm-stream") {
    return (
      <div className="devices-panel">
        <div className="dev-vm-screen">
          <div className="dev-toolbar dev-vm-toolbar" role="toolbar" aria-label="VM screen toolbar">
            <div className="dev-btn-group dev-vm-title" data-size="lg">
              <StatusLabel tone="success" label="Connected" dotOnly />
              <span className="dev-vm-platform-icon">
                <Icon name="apple" />
              </span>
              <span className="dev-vm-name">{screenTarget.label}</span>
            </div>

            <label className="dev-btn-group dev-vm-display" data-size="lg">
              <span>Dynamic</span>
              <Switch
                checked={vmDynamic}
                size="small"
                label="Dynamic display mode"
                onToggle={() => setVmDynamic((v) => !v)}
              />
            </label>

            <div className="dev-btn-group" data-size="lg">
              {!vmHasControl && (
                <button
                  type="button"
                  className="dev-btn"
                  data-variant="ghost"
                  onClick={() => setVmHasControl(true)}
                >
                  Take control
                </button>
              )}
              <button
                type="button"
                className="dev-icon-btn"
                aria-label="Disconnect"
                data-tip="Disconnect"
                onClick={() => navigateDevicesState("list")}
              >
                <Icon name="unplug" />
              </button>
            </div>
          </div>

          <div className="dev-vm-viewport" aria-label="Mac desktop">
            <img
              className="dev-vm-img"
              data-mode={vmDynamic ? "dynamic" : "fit"}
              src={macosVmScreen}
              alt={`${screenTarget.label} macOS desktop screen`}
            />
          </div>
        </div>
      </div>
    );
  }

  // 4. Standalone Loading state (`ui.rs` DeviceLoadingView)
  if (view === "loading") {
    if (loadingVariant === "connecting video") {
      return (
        <div className="devices-panel">
          <div className="dev-workspace">
            <div className="dev-stage">
              <div className="dev-screen-area">
                <div className="dev-viewport">
                  <DeviceLoadingView
                    icon={devicePlatformIcon(activeDevice.platform)}
                    name={activeDevice.name}
                    description={`${activeHostLabel} · ${activeDevice.version}`}
                    stage="stream"
                    message="Connecting video…"
                  />
                </div>
                <ControlsRail
                  device={activeDevice}
                  hostKind={activeHostKind}
                  settings={settings}
                  toolsOpen={false}
                  menu={null}
                  annotating={false}
                  annotations={annotations}
                  streaming={false}
                  onMenu={setMenu}
                  onToggleTools={() => {}}
                  onToggleAppearance={() => {}}
                  onSetTextSize={() => {}}
                  onRotate={() => {}}
                  onScreenshot={() => {}}
                  onToggleAnnotating={() => {}}
                  onSwitchDevice={() => navigateDevicesState("list")}
                  onPowerOff={() => navigateDevicesState("list")}
                />
              </div>
            </div>
          </div>
        </div>
      );
    }

    const isStarting = loadingVariant === "starting device";
    return (
      <div className="devices-panel">
        <DeviceLoadingView
          icon={isStarting ? "apple" : "phone"}
          name={isStarting ? "iPhone 16 Pro" : "Devices"}
          description={isStarting ? "mini · iOS 27" : undefined}
          stage="opening"
          message={isStarting ? "Starting device…" : "Finding devices…"}
        />
      </div>
    );
  }

  // 5. Active Device Workspace (`stream`, `stream-tools`, `stream-error`)
  if (view === "stream" || view === "stream-tools" || view === "stream-error") {
    const isIos = activeDevice.platform === "ios";
    const isStreamError = view === "stream-error";
    const screenSrc = isIos
      ? settings.appearance === "dark"
        ? iosScreenDark
        : iosScreenLight
      : settings.appearance === "dark"
        ? androidScreenDark
        : androidScreenLight;
    const foregroundAppId = isIos ? "dev.hardimpact.conn" : "dev.hardimpact.orders";

    return (
      <div className="devices-panel" onClick={() => menu && setMenu(null)}>
        <div className="dev-workspace">
          <div className="dev-stage">
            {screenshotNotice && (
              <div className="dev-stage-notice">{screenshotNotice}</div>
            )}
            <div className="dev-screen-area">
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
                      src={screenSrc}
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

                {isStreamError && (
                  <div className="dev-stream-overlay">
                    <DeviceLoadingView
                      icon={devicePlatformIcon(activeDevice.platform)}
                      name={activeDevice.name}
                      description={`${activeHostLabel} · ${activeDevice.version}`}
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

              <ControlsRail
                device={activeDevice}
                hostKind={activeHostKind}
                settings={settings}
                toolsOpen={toolsOpen}
                menu={menu}
                annotating={annotating}
                annotations={annotations}
                streaming={!isStreamError}
                onMenu={(next) => setMenu((cur) => (cur === next ? null : next))}
                onToggleTools={() => {
                  setToolsOpen((v) => !v);
                  setMenu(null);
                }}
                onToggleAppearance={() =>
                  setSettings((s) => ({
                    ...s,
                    appearance: s.appearance === "dark" ? "light" : "dark",
                  }))
                }
                onSetTextSize={(textSize) => {
                  setSettings((s) => ({ ...s, textSize }));
                  setMenu(null);
                }}
                onRotate={() => {
                  setLandscape((v) => !v);
                  setMenu(null);
                }}
                onScreenshot={() =>
                  setScreenshotNotice(
                    `Saved screenshot to ~/Desktop/${activeDevice.name.replaceAll(" ", "-")}.png`,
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
            </div>
          </div>

          {toolsOpen && (
            <aside className="dev-tools" aria-label="Device tools">
              <div className="dev-tools-header">
                <span className="dev-tools-title">
                  <Icon name={devicePlatformIcon(activeDevice.platform)} />
                  <span>Tools</span>
                </span>
                <button
                  type="button"
                  className="dev-icon-btn"
                  aria-label="Close tools"
                  data-tip="Close tools"
                  onClick={() => {
                    setToolsOpen(false);
                    setMenu(null);
                  }}
                >
                  <Icon name="close" />
                </button>
              </div>

              <div className="dev-tools-scroll">
                {/* 1. App section */}
                <section className="dev-tools-section">
                  <div className="dev-tools-section-title">App</div>
                  <div className="dev-tools-row">
                    <span>Foreground</span>
                    <span className="dev-tools-fg-app dev-mono" title={foregroundAppId}>
                      {foregroundAppId}
                    </span>
                  </div>
                  <div className="dev-btn-group" role="group" aria-label="Foreground app">
                    <button type="button" className="dev-btn" data-variant="ghost">
                      Terminate
                    </button>
                    <button type="button" className="dev-btn" data-variant="ghost">
                      Relaunch
                    </button>
                  </div>
                  <div className="dev-tools-inline">
                    <input
                      className="dev-input dev-mono"
                      value={urlInput}
                      placeholder="https://… or myapp://"
                      onChange={(e) => setUrlInput(e.target.value)}
                    />
                    <button
                      type="button"
                      className="dev-btn"
                      disabled={!urlInput.trim()}
                      onClick={() => setUrlInput("")}
                    >
                      Open
                    </button>
                  </div>
                  <div className="dev-tools-inline">
                    <input
                      className="dev-input dev-mono"
                      value={launchInput}
                      placeholder={isIos ? "Bundle ID to launch" : "Package name to launch"}
                      onChange={(e) => setLaunchInput(e.target.value)}
                    />
                    <button
                      type="button"
                      className="dev-btn"
                      disabled={!launchInput.trim()}
                      onClick={() => setLaunchInput("")}
                    >
                      Launch
                    </button>
                  </div>
                </section>

                {/* 2. Simulator / Emulator section */}
                <section className="dev-tools-section">
                  <div className="dev-tools-section-title">
                    {isIos ? "Simulator" : "Emulator"}
                  </div>
                  <div className="dev-tools-row">
                    <span>Appearance</span>
                    <Segmented
                      label="Appearance"
                      value={settings.appearance}
                      options={[
                        { value: "light", label: "Light" },
                        { value: "dark", label: "Dark" },
                      ]}
                      onChange={(appearance) => setSettings((s) => ({ ...s, appearance }))}
                    />
                  </div>

                  <div className="dev-tools-row">
                    <span>Text size</span>
                    <div className="dev-select-wrap" onClick={(e) => e.stopPropagation()}>
                      <button
                        type="button"
                        className="dev-select-trigger"
                        onClick={() =>
                          setMenu((m) => (m === "tools-text-size" ? null : "tools-text-size"))
                        }
                      >
                        <span>
                          {TEXT_SIZES.find((t) => t.value === settings.textSize)?.label ??
                            "Default"}
                        </span>
                        <Icon name="chevron-down" />
                      </button>
                      {menu === "tools-text-size" && (
                        <div className="dev-menu" data-anchor="below-end">
                          {TEXT_SIZES.map((opt) => (
                            <button
                              key={opt.value}
                              type="button"
                              className="dev-menu-row"
                              data-checked={settings.textSize === opt.value || undefined}
                              onClick={() => {
                                setSettings((s) => ({ ...s, textSize: opt.value }));
                                setMenu(null);
                              }}
                            >
                              <span className="dev-menu-row-label">{opt.label}</span>
                              {settings.textSize === opt.value && (
                                <span className="dev-menu-row-check">
                                  <Icon name="check" />
                                </span>
                              )}
                            </button>
                          ))}
                        </div>
                      )}
                    </div>
                  </div>

                  {isIos ? (
                    <>
                      <div className="dev-tools-row">
                        <span>Liquid Glass</span>
                        <Segmented
                          label="Liquid Glass"
                          value={settings.liquidGlass}
                          options={[
                            { value: "clear", label: "Clear" },
                            { value: "tinted", label: "Tinted" },
                          ]}
                          onChange={(liquidGlass) => setSettings((s) => ({ ...s, liquidGlass }))}
                        />
                      </div>

                      <div className="dev-tools-row">
                        <span>Color filter</span>
                        <div className="dev-select-wrap" onClick={(e) => e.stopPropagation()}>
                          <button
                            type="button"
                            className="dev-select-trigger"
                            onClick={() =>
                              setMenu((m) =>
                                m === "tools-color-filter" ? null : "tools-color-filter",
                              )
                            }
                          >
                            <span>
                              {COLOR_FILTERS.find((c) => c.value === settings.colorFilter)?.label ??
                                "None"}
                            </span>
                            <Icon name="chevron-down" />
                          </button>
                          {menu === "tools-color-filter" && (
                            <div className="dev-menu" data-anchor="below-end">
                              {COLOR_FILTERS.map((opt) => (
                                <button
                                  key={opt.value}
                                  type="button"
                                  className="dev-menu-row"
                                  data-checked={settings.colorFilter === opt.value || undefined}
                                  onClick={() => {
                                    setSettings((s) => ({
                                      ...s,
                                      colorFilter: opt.value as DeviceColorFilter,
                                    }));
                                    setMenu(null);
                                  }}
                                >
                                  <span className="dev-menu-row-label">{opt.label}</span>
                                  {settings.colorFilter === opt.value && (
                                    <span className="dev-menu-row-check">
                                      <Icon name="check" />
                                    </span>
                                  )}
                                </button>
                              ))}
                            </div>
                          )}
                        </div>
                      </div>
                    </>
                  ) : (
                    <div className="dev-tools-row">
                      <span>Orientation</span>
                      <div className="dev-select-wrap" onClick={(e) => e.stopPropagation()}>
                        <button
                          type="button"
                          className="dev-select-trigger"
                          data-placeholder="true"
                          onClick={() =>
                            setMenu((m) =>
                              m === "tools-orientation" ? null : "tools-orientation",
                            )
                          }
                        >
                          <span>Rotate to…</span>
                          <Icon name="chevron-down" />
                        </button>
                        {menu === "tools-orientation" && (
                          <div className="dev-menu" data-anchor="below-end">
                            {ORIENTATIONS.map((opt) => (
                              <button
                                key={opt.value}
                                type="button"
                                className="dev-menu-row"
                                onClick={() => {
                                  setLandscape(
                                    opt.value === "landscape-left" ||
                                      opt.value === "landscape-right",
                                  );
                                  setMenu(null);
                                }}
                              >
                                <span className="dev-menu-row-label">{opt.label}</span>
                              </button>
                            ))}
                          </div>
                        )}
                      </div>
                    </div>
                  )}

                  <div className="dev-tools-row">
                    <span>Reduce Motion</span>
                    <Switch
                      checked={settings.reduceMotion}
                      size="small"
                      label="Reduce Motion"
                      onToggle={() => setSettings((s) => ({ ...s, reduceMotion: !s.reduceMotion }))}
                    />
                  </div>
                  {isIos ? (
                    <>
                      <div className="dev-tools-row">
                        <span>Increase Contrast</span>
                        <Switch
                          checked={settings.increaseContrast}
                          size="small"
                          label="Increase Contrast"
                          onToggle={() =>
                            setSettings((s) => ({ ...s, increaseContrast: !s.increaseContrast }))
                          }
                        />
                      </div>
                      <div className="dev-tools-row">
                        <span>Reduce Transparency</span>
                        <Switch
                          checked={settings.reduceTransparency}
                          size="small"
                          label="Reduce Transparency"
                          onToggle={() =>
                            setSettings((s) => ({
                              ...s,
                              reduceTransparency: !s.reduceTransparency,
                            }))
                          }
                        />
                      </div>
                      <div className="dev-tools-row">
                        <span>Show Borders</span>
                        <Switch
                          checked={settings.showBorders}
                          size="small"
                          label="Show Borders"
                          onToggle={() =>
                            setSettings((s) => ({ ...s, showBorders: !s.showBorders }))
                          }
                        />
                      </div>
                      <div className="dev-tools-row">
                        <span>VoiceOver</span>
                        <Switch
                          checked={settings.voiceOver}
                          size="small"
                          label="VoiceOver"
                          onToggle={() => setSettings((s) => ({ ...s, voiceOver: !s.voiceOver }))}
                        />
                      </div>
                      <div className="dev-actions">
                        <button type="button" className="dev-btn">
                          Shake gesture
                        </button>
                      </div>
                    </>
                  ) : (
                    <div className="dev-tools-row">
                      <span>Network</span>
                      <Switch
                        checked={settings.networkEnabled}
                        size="small"
                        label="Network"
                        onToggle={() =>
                          setSettings((s) => ({ ...s, networkEnabled: !s.networkEnabled }))
                        }
                      />
                    </div>
                  )}
                </section>

                {/* 3. Accessibility section */}
                <section className="dev-tools-section">
                  <div className="dev-tools-section-title">Accessibility</div>
                  <div className="dev-tools-row">
                    <span>Overlay element frames</span>
                    <Switch
                      checked={false}
                      disabled
                      size="small"
                      label="Overlay element frames"
                      onToggle={() => {}}
                    />
                  </div>
                </section>

                {/* 4. Location section */}
                <section className="dev-tools-section">
                  <div className="dev-tools-section-title">Location</div>
                  <div className="dev-tools-inline">
                    <input
                      className="dev-input dev-mono"
                      value={latInput}
                      placeholder="Latitude"
                      onChange={(e) => setLatInput(e.target.value)}
                    />
                    <input
                      className="dev-input dev-mono"
                      value={lonInput}
                      placeholder="Longitude"
                      onChange={(e) => setLonInput(e.target.value)}
                    />
                  </div>
                  <div className="dev-tools-wrap">
                    <div className="dev-select-wrap" onClick={(e) => e.stopPropagation()}>
                      <button
                        type="button"
                        className="dev-select-trigger"
                        data-placeholder="true"
                        onClick={() =>
                          setMenu((m) => (m === "tools-location" ? null : "tools-location"))
                        }
                      >
                        <span>Preset…</span>
                        <Icon name="chevron-down" />
                      </button>
                      {menu === "tools-location" && (
                        <div className="dev-menu" data-anchor="below-start">
                          {LOCATION_PRESETS.map((loc) => (
                            <button
                              key={loc.label}
                              type="button"
                              className="dev-menu-row"
                              onClick={() => {
                                setLatInput(String(loc.lat));
                                setLonInput(String(loc.lon));
                                setMenu(null);
                              }}
                            >
                              <span className="dev-menu-row-label">{loc.label}</span>
                            </button>
                          ))}
                        </div>
                      )}
                    </div>
                    <div className="dev-btn-group" role="group" aria-label="Location">
                      <button
                        type="button"
                        className="dev-btn"
                        data-variant="ghost"
                        disabled={!latInput.trim() || !lonInput.trim()}
                      >
                        Set
                      </button>
                      {isIos && (
                        <button
                          type="button"
                          className="dev-btn"
                          data-variant="ghost"
                          onClick={() => {
                            setLatInput("");
                            setLonInput("");
                          }}
                        >
                          Clear
                        </button>
                      )}
                    </div>
                  </div>
                </section>

                {/* 5. Permissions section */}
                <section className="dev-tools-section" data-last={!isIos || undefined}>
                  <div className="dev-tools-section-title">Permissions</div>
                  <input
                    className="dev-input dev-mono"
                    value={permAppInput}
                    placeholder={foregroundAppId}
                    onChange={(e) => setPermAppInput(e.target.value)}
                  />
                  <div className="dev-tools-wrap">
                    <div className="dev-select-wrap" onClick={(e) => e.stopPropagation()}>
                      <button
                        type="button"
                        className="dev-select-trigger"
                        onClick={() =>
                          setMenu((m) => (m === "tools-permission" ? null : "tools-permission"))
                        }
                      >
                        <span>{selectedPerm}</span>
                        <Icon name="chevron-down" />
                      </button>
                      {menu === "tools-permission" && (
                        <div className="dev-menu" data-anchor="below-start">
                          {(isIos ? IOS_PERMISSIONS : ANDROID_PERMISSIONS).map((perm) => (
                            <button
                              key={perm}
                              type="button"
                              className="dev-menu-row"
                              data-checked={selectedPerm === perm || undefined}
                              onClick={() => {
                                setSelectedPerm(perm);
                                setMenu(null);
                              }}
                            >
                              <span className="dev-menu-row-label">{perm}</span>
                              {selectedPerm === perm && (
                                <span className="dev-menu-row-check">
                                  <Icon name="check" />
                                </span>
                              )}
                            </button>
                          ))}
                        </div>
                      )}
                    </div>
                    <div className="dev-btn-group" role="group" aria-label="Permission">
                      <button type="button" className="dev-btn" data-variant="ghost">
                        Grant
                      </button>
                      <button type="button" className="dev-btn" data-variant="ghost">
                        Revoke
                      </button>
                      {isIos && (
                        <button type="button" className="dev-btn" data-variant="ghost">
                          Reset
                        </button>
                      )}
                    </div>
                  </div>
                </section>

                {/* 6 & 7. Push notification & Event log (iOS only) */}
                {isIos && (
                  <>
                    <section className="dev-tools-section">
                      <div className="dev-tools-section-title">Push notification</div>
                      <div className="dev-tools-inline">
                        <input
                          className="dev-input dev-mono"
                          value={pushInput}
                          placeholder="Alert text"
                          onChange={(e) => setPushInput(e.target.value)}
                        />
                        <button
                          type="button"
                          className="dev-btn"
                          disabled={!pushInput.trim()}
                          onClick={() => setPushInput("")}
                        >
                          Send
                        </button>
                      </div>
                    </section>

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
                  </>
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
      if (node.id !== "studio") return node;
      if (isOfflineDemo) return { ...node, online: false, lastSeen: "14m ago" };
      if (studioSimulators === "needs Xcode") return { ...node, simulators: true };
      return node;
    });
    const activeNodes = displayNodes.filter((n) => n.screen || n.simulators);
    const offNodes = displayNodes.filter((n) => !n.screen && !n.simulators);

    const deviceSubtitle = (device: DeviceSummary) => {
      const kind = device.physical
        ? "Physical iPhone"
        : device.platform === "ios"
          ? "Simulator"
          : "Emulator";
      const state = device.physical ? "Connected" : device.booted ? "Running" : "Stopped";
      return `${kind} · ${device.version} · ${state}`;
    };
    const devicesOn = (hostId: string) =>
      orbitDevices
        .filter((d) => d.hostId === hostId)
        .sort((a, b) => {
          if (a.booted !== b.booted) return a.booted ? -1 : 1;
          return a.name.localeCompare(b.name);
        });
    const deviceRows = (hostId: string) =>
      devicesOn(hostId).map((device) => (
        <DeviceRow
          key={device.id}
          device={device}
          subtitle={deviceSubtitle(device)}
          canPowerOff={device.booted && !device.physical}
          onOpen={() => openDevice(device)}
          onPowerOff={() => powerOffDevice(device)}
        />
      ));

    const sectionMenu = (
      id: string,
      name: string,
      items: { agentAccess: boolean; onAgents: () => void; node?: OrbitMacNode },
    ) => {
      const menuOpen = openNodeMenu === id;
      const node = items.node;
      return (
        <div className="dev-anchor" onClick={(e) => e.stopPropagation()}>
          <button
            type="button"
            className="dev-icon-btn"
            aria-label={`${name} actions`}
            aria-expanded={menuOpen}
            data-tip={menuOpen ? undefined : "Options"}
            onClick={() => setOpenNodeMenu((cur) => (cur === id ? null : id))}
          >
            <Icon name="more-horizontal" />
          </button>
          {menuOpen && (
            <div className="dev-menu dev-node-menu" data-anchor="below-end" role="menu">
              {(!node || node.simulators) && (
                <button
                  type="button"
                  className="dev-menu-row"
                  role="menuitemcheckbox"
                  aria-checked={items.agentAccess}
                  onClick={items.onAgents}
                >
                  <Icon name="agent" />
                  <span className="dev-menu-row-label">Allow agents to use devices</span>
                  <span className="dev-menu-row-check">
                    {items.agentAccess && <Icon name="check" />}
                  </span>
                </button>
              )}
              {node && (
                <>
                  {node.simulators && <div className="dev-menu-sep" />}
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
                </>
              )}
            </div>
          )}
        </div>
      );
    };

    return (
      <div className="devices-panel" onClick={() => openNodeMenu && setOpenNodeMenu(null)}>
        <Toolbar title="Devices">
          <div className="dev-btn-group" data-size="lg" role="group" aria-label="Devices">
            <button
              type="button"
              className="dev-icon-btn"
              aria-label="Refresh devices"
              data-tip="Refresh devices"
            >
              <Icon name="refresh" />
            </button>
            <button
              type="button"
              className="dev-btn"
              data-variant="ghost"
              onClick={() => navigateDevicesState("manage")}
            >
              <Icon name="settings" />
              Manage
            </button>
          </div>
        </Toolbar>

        <div className="dev-scroll" aria-label="Device list">
          <div className="dev-stack">
            {activeNodes.map((node) => {
              const status = nodeStatus(node);
              const on = [node.screen && "Screen", node.simulators && "simulators"].filter(Boolean);
              return (
                <section key={node.id} className="dev-section" aria-label={node.name}>
                  <SectionHeader
                    icon="apple"
                    title={node.name}
                    meta={node.model}
                    status={
                      <StatusLabel
                        tone={status.tone}
                        label={status.label}
                        dotOnly={status.tone === "success"}
                      />
                    }
                    actions={sectionMenu(node.id, node.name, {
                      node,
                      agentAccess: node.agentAccess,
                      onAgents: () => toggleOrbitNodeAgents(node.id),
                    })}
                  />

                  <div className="dev-card">
                    {!node.online ? (
                      // Collapsed: one row while the Mac is away.
                      <div className="dev-row">
                        <span className="dev-tile">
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
                        {node.screen && (
                          <ScreenRow
                            sub="Mac desktop · Ready"
                            onOpen={() => openScreen({ key: node.id, label: node.name, kind: "mac" })}
                          />
                        )}
                        {node.simulators &&
                          (!node.iosReady ? (
                            // Collapsed: one warning row until Xcode is installed.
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
                                <button
                                  type="button"
                                  className="dev-btn"
                                  onClick={() => navigateDevicesState("needs-xcode")}
                                >
                                  Fix
                                </button>
                              </div>
                            </div>
                          ) : (
                            deviceRows(node.id)
                          ))}
                      </>
                    )}
                  </div>
                </section>
              );
            })}

            {/* Macs with both switches off stay below the others. */}
            {offNodes.length > 0 && (
              <div className="dev-card" data-variant="dashed">
                {offNodes.map((node) => (
                  <div key={node.id} className="dev-row">
                    <span className="dev-tile">
                      <Icon name="apple" />
                    </span>
                    <div className="dev-row-copy">
                      <div className="dev-row-title">Turn on {node.name}</div>
                      <div className="dev-row-sub">
                        {node.model}
                        {node.note ? ` · ${node.note}` : ""} · Online
                      </div>
                    </div>
                    <div className="dev-row-actions">
                      <button
                        type="button"
                        className="dev-btn"
                        onClick={() => navigateDevicesState("manage")}
                      >
                        Enable
                      </button>
                    </div>
                  </div>
                ))}
              </div>
            )}

            {/* Orbit Mac VMs: Screen and Simulators always on, no switches. */}
            {vms.map((vm) => {
              const agentAccess = vmAgentAccess[vm.key] ?? true;
              return (
                <section key={vm.key} className="dev-section" aria-label={vm.label}>
                  <SectionHeader
                    icon="apple"
                    title={vm.label}
                    meta={`VM on ${vm.host}${vm.current ? " · this thread" : ""}`}
                    status={<StatusLabel tone="success" label="Ready" dotOnly />}
                    actions={sectionMenu(vm.key, vm.label, {
                      agentAccess,
                      onAgents: () =>
                        setVmAgentAccess((prev) => ({ ...prev, [vm.key]: !agentAccess })),
                    })}
                  />
                  <div className="dev-card">
                    <ScreenRow sub="VM desktop · Ready" onOpen={() => openVm(vm)} />
                    {deviceRows(vm.key)}
                  </div>
                </section>
              );
            })}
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
                    onClick={() => setRetryingHost("ssh-mini")}
                  >
                    {retryingHost === "ssh-mini" ? "Retrying…" : "Retry"}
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
                        adb devices timed out after 5s on nick@mac-mini.local. Check USB debugging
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
              <div>SSH connection refused (nick@mac-mini.local:22).</div>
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

function ControlsRail({
  device,
  hostKind,
  settings,
  toolsOpen,
  menu,
  annotating,
  annotations,
  streaming,
  onMenu,
  onToggleTools,
  onToggleAppearance,
  onSetTextSize,
  onRotate,
  onScreenshot,
  onToggleAnnotating,
  onSwitchDevice,
  onPowerOff,
}: {
  device: DeviceSummary;
  hostKind: DeviceHost["kind"] | undefined;
  settings: DeviceSettings;
  toolsOpen: boolean;
  menu: WorkspaceMenu | null;
  annotating: boolean;
  annotations: DeviceAnnotationPin[];
  streaming: boolean;
  onMenu: (menu: WorkspaceMenu) => void;
  onToggleTools: () => void;
  onToggleAppearance: () => void;
  onSetTextSize: (size: DeviceTextSize) => void;
  onRotate: (orientation?: DeviceOrientation) => void;
  onScreenshot: () => void;
  onToggleAnnotating: () => void;
  onSwitchDevice: () => void;
  onPowerOff: () => void;
}) {
  const isAndroid = device.platform === "android";
  const isSimlock = hostKind === "simlock";
  const hostCommands = runsHostCommands(hostKind);
  const inputDisabled = !streaming;

  return (
    <div className="dev-rail-wrap">
      <div className="dev-rail-pill" onClick={(e) => e.stopPropagation()}>
        <button
          type="button"
          className="dev-rail-btn"
          aria-label="Home"
          data-tip="Home"
          disabled={inputDisabled}
        >
          <Icon name="home" />
        </button>

        {isAndroid ? (
          <>
            <button
              type="button"
              className="dev-rail-btn"
              aria-label="Back"
              data-tip="Back"
              disabled={inputDisabled}
            >
              <Icon name="chevron-left" />
            </button>
            <button
              type="button"
              className="dev-rail-btn"
              aria-label="Recents"
              data-tip="Recents"
              disabled={inputDisabled}
            >
              <Icon name="stop" />
            </button>
            {hostCommands && (
              <div className="dev-rail-anchor">
                <button
                  type="button"
                  className="dev-rail-btn"
                  aria-label="Rotate device"
                  data-tip="Rotate device"
                  aria-pressed={menu === "rail-rotate"}
                  disabled={inputDisabled}
                  onClick={() => onMenu("rail-rotate")}
                >
                  <Icon name="retry" />
                </button>
                {menu === "rail-rotate" && (
                  <div className="dev-menu" data-anchor="left-of-rail">
                    <button
                      type="button"
                      className="dev-menu-row"
                      onClick={() => onRotate("portrait")}
                    >
                      <span className="dev-menu-row-label">Portrait</span>
                    </button>
                    <button
                      type="button"
                      className="dev-menu-row"
                      onClick={() => onRotate("landscape-left")}
                    >
                      <span className="dev-menu-row-label">Landscape</span>
                    </button>
                  </div>
                )}
              </div>
            )}
          </>
        ) : (
          !isSimlock && (
            <button
              type="button"
              className="dev-rail-btn"
              aria-label="Rotate device"
              data-tip="Rotate device"
              disabled={inputDisabled}
              onClick={() => onRotate()}
            >
              <Icon name="retry" />
            </button>
          )
        )}

        {hostCommands && (
          <>
            <div className="dev-rail-divider" />
            <button
              type="button"
              className="dev-rail-btn"
              aria-label={
                settings.appearance === "dark"
                  ? "Switch device to light mode"
                  : "Switch device to dark mode"
              }
              data-tip={
                settings.appearance === "dark"
                  ? "Switch device to light mode"
                  : "Switch device to dark mode"
              }
              disabled={inputDisabled}
              onClick={onToggleAppearance}
            >
              <Icon name={settings.appearance === "dark" ? "theme-light" : "theme-dark"} />
            </button>

            <div className="dev-rail-anchor">
              <button
                type="button"
                className="dev-rail-btn"
                aria-label="Device text size"
                data-tip="Device text size"
                aria-pressed={menu === "rail-text-size"}
                disabled={inputDisabled}
                onClick={() => onMenu("rail-text-size")}
              >
                <Icon name="type" />
              </button>
              {menu === "rail-text-size" && (
                <div className="dev-menu" data-anchor="left-of-rail">
                  {TEXT_SIZES.map((opt) => (
                    <button
                      key={opt.value}
                      type="button"
                      className="dev-menu-row"
                      data-checked={settings.textSize === opt.value || undefined}
                      onClick={() => onSetTextSize(opt.value)}
                    >
                      <span className="dev-menu-row-label">{opt.label}</span>
                      {settings.textSize === opt.value && (
                        <span className="dev-menu-row-check">
                          <Icon name="check" />
                        </span>
                      )}
                    </button>
                  ))}
                </div>
              )}
            </div>

            <button
              type="button"
              className="dev-rail-btn"
              aria-label="Device tools"
              data-tip="Device tools"
              aria-pressed={toolsOpen}
              onClick={onToggleTools}
            >
              <Icon name="adjust" />
            </button>
          </>
        )}

        {!isSimlock && (
          <button
            type="button"
            className="dev-rail-btn"
            aria-label="Save screenshot"
            data-tip="Save screenshot"
            disabled={!streaming}
            onClick={onScreenshot}
          >
            <Icon name="camera" />
          </button>
        )}

        <div className="dev-rail-anchor">
          <button
            type="button"
            className="dev-rail-btn"
            aria-label="More device actions"
            data-tip="More device actions"
            aria-pressed={menu === "rail-more"}
            onClick={() => onMenu("rail-more")}
          >
            <Icon name="more-horizontal" />
          </button>
          {menu === "rail-more" && (
            <div className="dev-menu" data-anchor="left-of-rail">
              <button type="button" className="dev-menu-row" onClick={onSwitchDevice}>
                <Icon name="phone" />
                <span className="dev-menu-row-label">Switch device</span>
              </button>
              <button type="button" className="dev-menu-row" onClick={onSwitchDevice}>
                <Icon name="close" />
                <span className="dev-menu-row-label">Close device panel</span>
              </button>
              <div className="dev-menu-sep" />
              <button
                type="button"
                className="dev-menu-row"
                data-destructive="true"
                onClick={onPowerOff}
              >
                <Icon name="power" />
                <span className="dev-menu-row-label">
                  {isSimlock ? "Return device to the pool" : "Power off device"}
                </span>
              </button>
            </div>
          )}
        </div>

        <div className="dev-rail-divider" />
        <button
          type="button"
          className="dev-rail-btn"
          aria-label={annotating ? "Stop annotating screen" : "Annotate screen"}
          data-tip={annotating ? "Stop annotating screen" : "Annotate screen"}
          aria-pressed={annotating}
          onClick={onToggleAnnotating}
        >
          <Icon name="comment-text" />
        </button>

        <div className="dev-rail-anchor">
          <button
            type="button"
            className="dev-rail-btn"
            aria-label={`Annotations queue (${annotations.length} waiting)`}
            data-tip={`Annotations queue (${annotations.length} waiting)`}
            aria-pressed={menu === "annotations-queue"}
            onClick={() => onMenu("annotations-queue")}
          >
            <Icon name="checklist" />
          </button>
          {annotations.length > 0 && (
            <span className="dev-rail-badge">{annotations.length}</span>
          )}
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
        </div>

        <div className="dev-rail-divider" />
        <button
          type="button"
          className="dev-rail-btn"
          aria-label="3D view"
          data-tip="3D view"
          disabled
        >
          <Icon name="package" />
        </button>
        <button
          type="button"
          className="dev-rail-btn"
          aria-label="Flat view"
          data-tip="Flat view"
          aria-pressed="true"
        >
          <Icon name="phone" />
        </button>
      </div>
    </div>
  );
}
