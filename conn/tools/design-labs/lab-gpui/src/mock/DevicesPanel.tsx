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
  type OrbitNodeReadiness,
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
        <div className="dev-loading-tile">
          <Icon name={icon} />
        </div>
        <div className="dev-loading-title-block">
          <div className="dev-loading-name">{name}</div>
          {description && <div className="dev-loading-desc">{description}</div>}
        </div>
        <div className="dev-loading-status" data-error={isError || undefined} role={isError ? "alert" : "status"}>
          {!isError && (
            <span className="dev-spin">
              <Icon name="spinner" />
            </span>
          )}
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
  const [checkingXcode, setCheckingXcode] = useState(false);

  // Interactive legacy fixture state
  const [hosts, setHosts] = useState<DeviceHost[]>(INITIAL_HOSTS);
  const [devices, setDevices] = useState<DeviceSummary[]>(INITIAL_DEVICES);
  const [vms] = useState<VmCandidate[]>(INITIAL_VMS);
  const [selectedDeviceId, setSelectedDeviceId] = useState<string>(INITIAL_ORBIT_DEVICES[0]!.id);
  const [selectedVmKey, setSelectedVmKey] = useState<string>(INITIAL_VMS[0]!.key);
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
  const activeHost = hosts.find((h) => h.id === activeDevice.hostId);
  const activeHostLabel = activeOrbitNode?.name ?? activeHost?.label ?? "Device host";
  const activeHostKind = activeOrbitNode ? "ssh" : activeHost?.kind;
  const activeVm = vms.find((v) => v.key === selectedVmKey) ?? vms[0]!;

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

  function toggleOrbitNodeDevices(nodeId: string) {
    setOrbitNodes((prev) =>
      prev.map((node) => {
        if (node.id !== nodeId) return node;
        const nextEnabled = !node.devicesEnabled;
        const nextReadiness: OrbitNodeReadiness = !nextEnabled
          ? "disabled"
          : !node.online
            ? "offline"
            : !node.iosReady
              ? "xcode_missing"
              : !node.androidReady
                ? "android_sdk_missing"
                : "ready";
        return {
          ...node,
          devicesEnabled: nextEnabled,
          agentAccess: nextEnabled ? node.agentAccess : false,
          readiness: nextReadiness,
        };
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

  function openVm(vm: VmCandidate) {
    setSelectedVmKey(vm.key);
    navigateDevicesState("vm-stream");
  }

  // 1. Legacy Setup wizard (`setup.rs`)
  if (view === "legacy-setup") {
    return (
      <div className="devices-panel">
        <div className="dev-setup-scroll">
          <div className="dev-setup-card" role="region" aria-label="Set up devices">
            <div className="dev-setup-header">
              <div className="dev-setup-title">Set up devices</div>
              <div className="dev-setup-subtitle">
                Review what runs on this environment before using simulators and emulators.
              </div>
              <div className="dev-setup-steps">
                {SETUP_STEPS.map(({ step, label }) => {
                  const current = step === setupStep;
                  const completed = step < setupStep;
                  return (
                    <button
                      key={step}
                      type="button"
                      className="dev-setup-step"
                      data-current={current || undefined}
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
                    <div className="dev-setup-status" data-tone="success">
                      <Icon name="check" />
                      <span>Device hub is ready.</span>
                    </div>
                  )}
                </div>
              )}

              {setupStep === 1 && (
                <div className="dev-setup-section">
                  <div className="dev-setup-section-title">Check simulator support</div>
                  <div className="dev-platform-card" data-ready="true">
                    <Icon name="check" />
                    <div className="dev-platform-card-copy">
                      <div className="dev-platform-card-title">
                        <Icon name="apple" />
                        <span>iOS</span>
                      </div>
                      <div className="dev-platform-card-msg">
                        Xcode and iOS Simulator are available.
                      </div>
                    </div>
                  </div>
                  <div className="dev-platform-card">
                    <Icon name="error-circle" />
                    <div className="dev-platform-card-copy">
                      <div className="dev-platform-card-title">
                        <Icon name="android" />
                        <span>Android</span>
                      </div>
                      <div className="dev-platform-card-msg">
                        The Android SDK is installed, but no virtual device exists. Create one in
                        Android Studio → Device Manager.
                      </div>
                    </div>
                  </div>
                  <div className="dev-setup-note">
                    You can use either platform. Fixing a missing platform does not block the other
                    one.
                  </div>
                  <div>
                    <button type="button" className="dev-btn dev-btn-compact">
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
                    <div className="dev-setup-status" data-tone="success">
                      <Icon name="check" />
                      <span>Agent tools are ready.</span>
                    </div>
                  )}
                  <div className="dev-setup-note">
                    Leave this off to keep manual device controls without giving agents access.
                  </div>
                </div>
              )}
            </div>

            <div className="dev-setup-footer">
              {setupStep === 0 ? (
                <button
                  type="button"
                  className="dev-btn dev-btn-outline-sm"
                  onClick={() => navigateDevicesState("legacy-list")}
                >
                  Cancel
                </button>
              ) : (
                <button
                  type="button"
                  className="dev-btn dev-btn-outline-sm"
                  onClick={() => setSetupStep((s) => (s === 2 ? 1 : 0))}
                >
                  Back
                </button>
              )}
              {setupStep < 2 ? (
                <button
                  type="button"
                  className="dev-btn dev-btn-primary-sm"
                  disabled={!setupHubEnabled}
                  onClick={() => setSetupStep((s) => (s === 0 ? 1 : 2))}
                >
                  Continue
                </button>
              ) : (
                <button
                  type="button"
                  className="dev-btn dev-btn-primary-sm"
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

    return (
      <div className="devices-panel">
        <div className="dev-hosts-header">
          <button
            type="button"
            className="dev-btn dev-btn-compact"
            onClick={() => {
              if (isOverview) navigateDevicesState("legacy-list");
              else setHostEditor("overview");
            }}
          >
            <Icon name="chevron-left" />
            {isOverview ? "Devices" : "Hosts"}
          </button>
          <div className="dev-hosts-title">{title}</div>
        </div>

        <div className="dev-hosts-scroll">
          <div className="dev-hosts-inner">
            {isOverview && (
              <>
                <div className="dev-settings-card">
                  <div className="dev-settings-row">
                    <div className="dev-settings-row-copy">
                      <div className="dev-settings-row-title">Enable the device hub</div>
                      <div className="dev-settings-row-sub">
                        Start and inspect simulators and emulators on this environment.
                      </div>
                    </div>
                    <Switch
                      checked={hubEnabled}
                      label="Enable the device hub"
                      onToggle={() => setHubEnabled((v) => !v)}
                    />
                  </div>
                  <div className="dev-settings-row">
                    <div className="dev-settings-row-copy">
                      <div className="dev-settings-row-title">Allow agent control</div>
                      <div className="dev-settings-row-sub">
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
                  <div className="dev-settings-actions">
                    <button
                      type="button"
                      className="dev-btn dev-btn-compact"
                      onClick={() => {
                        setSetupStep(0);
                        navigateDevicesState("legacy-setup");
                      }}
                    >
                      Setup wizard
                    </button>
                    <button type="button" className="dev-btn dev-btn-compact">
                      <Icon name="refresh" />
                      Check tool versions
                    </button>
                    <button type="button" className="dev-btn dev-btn-compact">
                      Update hub
                    </button>
                    <button type="button" className="dev-btn dev-btn-compact">
                      Update agent
                    </button>
                  </div>
                </div>

                <div className="dev-group">
                  <div className="dev-sources-head">
                    <div className="dev-sources-head-title">Device sources</div>
                    <div className="dev-sources-add">
                      <button
                        type="button"
                        className="dev-btn dev-btn-compact"
                        onClick={() => setHostEditor("ssh")}
                      >
                        <Icon name="add" />
                        Machine over SSH
                      </button>
                      <button
                        type="button"
                        className="dev-btn dev-btn-compact"
                        onClick={() => setHostEditor("eas")}
                      >
                        <Icon name="add" />
                        Expo Simulators
                      </button>
                      <button
                        type="button"
                        className="dev-btn dev-btn-compact"
                        onClick={() => setHostEditor("simlock")}
                      >
                        <Icon name="add" />
                        Simlock pool
                      </button>
                    </div>
                  </div>

                  <div className="dev-settings-card">
                    {hosts.map((host) => {
                      const badge = hostBadgeLabel(host.kind);
                      const statusLabel =
                        host.status === "ready"
                          ? "Ready"
                          : host.status === "failed"
                            ? "Failed"
                            : host.status === "disabled"
                              ? "Disabled"
                              : "Starting";
                      return (
                        <div key={host.id} className="dev-host-row">
                          <div className="dev-host-left">
                            <div className="dev-host-title-row">
                              <span className="dev-settings-row-title">
                                {host.kind === "local" ? "Local simulators" : host.label}
                              </span>
                              {badge && <span className="dev-host-badge">{badge}</span>}
                              <span className="dev-host-status" data-status={host.status}>
                                {statusLabel}
                              </span>
                            </div>
                            <div className="dev-settings-row-sub">{host.description}</div>
                            <HostAvailabilityRow platforms={host.platforms} />
                            {host.statusDetail && (
                              <div
                                className="dev-settings-row-sub"
                                style={
                                  host.status === "failed"
                                    ? { color: "var(--dev-destructive)" }
                                    : undefined
                                }
                              >
                                {host.statusDetail}
                              </div>
                            )}
                          </div>
                          {host.kind !== "local" && (
                            <div className="dev-row-actions">
                              <button
                                type="button"
                                className="dev-btn dev-btn-outline-xs"
                                onClick={() => setHostEditor(host.kind as HostEditorKind)}
                              >
                                Edit
                              </button>
                              <button
                                type="button"
                                className="dev-btn dev-btn-outline-xs"
                                onClick={() =>
                                  setHosts((prev) => prev.filter((h) => h.id !== host.id))
                                }
                              >
                                Remove
                              </button>
                            </div>
                          )}
                        </div>
                      );
                    })}
                  </div>
                </div>

                {localHost?.tools && (
                  <div className="dev-group">
                    <div className="dev-sources-head-title">Device tools</div>
                    <div className="dev-tools-card">
                      {(
                        [
                          ["Device hub", localHost.tools.hub],
                          ["Agent device", localHost.tools.agent],
                        ] as const
                      ).map(([label, tool]) => (
                        <div key={label} className="dev-tool-section">
                          <div className="dev-tool-kv">
                            <strong style={{ fontWeight: 500 }}>{label}</strong>
                            <span style={{ color: "var(--muted)" }}>
                              v{tool.runningVersion ?? tool.requiredVersion}
                            </span>
                          </div>
                          <div className="dev-tool-kv">
                            <span style={{ color: "var(--muted)" }}>Running</span>
                            <span className="dev-mono">
                              {tool.runningVersion ?? "Not running"}
                            </span>
                          </div>
                          <div className="dev-tool-kv">
                            <span style={{ color: "var(--muted)" }}>Required</span>
                            <span className="dev-mono">{tool.requiredVersion}</span>
                          </div>
                          <div className="dev-tool-kv">
                            <span style={{ color: "var(--muted)" }}>Installed</span>
                            <span className="dev-mono">
                              {tool.installedVersions.join(", ") || "None"}
                            </span>
                          </div>
                        </div>
                      ))}
                      <div className="dev-tool-footer">
                        Tools update automatically on this host when needed.
                      </div>
                    </div>
                  </div>
                )}
              </>
            )}

            {hostEditor === "ssh" && (
              <div className="dev-form">
                <div className="dev-settings-row-sub">
                  Connect to a Mac or Linux host over SSH. Hosts on the same machine are skipped.
                </div>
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
                    style={{ color: "var(--muted)", fontSize: 13 }}
                    onClick={() => setSshShowOptions((v) => !v)}
                  >
                    {sshShowOptions ? "▾ SSH options" : "▸ SSH options"}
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
                      <label className="dev-field" style={{ flex: "0 0 108px" }}>
                        Port
                        <input
                          className="dev-input dev-mono"
                          value={sshPort}
                          placeholder="Default"
                          onChange={(e) => setSshPort(e.target.value)}
                        />
                      </label>
                    </div>
                    <div className="dev-settings-row-sub">
                      Optional. Resolved separately on each environment.
                    </div>
                  </>
                )}
                <div className="dev-check-box">
                  <div className="dev-check-head">
                    <span style={{ color: "var(--muted)" }}>
                      {sshChecked ? "Connection checks passed" : "Check access before saving"}
                    </span>
                    <button
                      type="button"
                      className="dev-btn dev-btn-outline-sm"
                      onClick={() => setSshChecked(true)}
                    >
                      Test connection
                    </button>
                  </div>
                  {sshChecked && (
                    <div className="dev-check-result">
                      <HostAvailabilityRow
                        platforms={[
                          { platform: "ios", available: true },
                          { platform: "android", available: false, reason: "Android SDK missing" },
                        ]}
                      />
                    </div>
                  )}
                </div>
                <div className="dev-form-footer">
                  <button
                    type="button"
                    className="dev-btn dev-btn-ghost-sm"
                    onClick={() => setHostEditor("overview")}
                  >
                    Cancel
                  </button>
                  <button
                    type="button"
                    className="dev-btn dev-btn-primary-sm"
                    onClick={() => setHostEditor("overview")}
                  >
                    Save host
                  </button>
                </div>
              </div>
            )}

            {hostEditor === "eas" && (
              <div className="dev-form">
                <div className="dev-settings-row-sub">
                  The environment&apos;s server signs in to Expo and starts the sessions. Without a
                  token here it uses EXPO_TOKEN, then its eas login.
                </div>
                <label className="dev-field">
                  Name
                  <input className="dev-input" defaultValue="Expo Simulators" />
                </label>
                <label className="dev-field">
                  Expo access token
                  <input className="dev-input dev-mono" type="password" placeholder="Optional" />
                </label>
                <div className="dev-check-box">
                  <div className="dev-check-head">
                    <span style={{ color: "var(--muted)" }}>
                      Check the Expo account before choosing a project.
                    </span>
                    <button type="button" className="dev-btn dev-btn-outline-sm">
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
                <div className="dev-form-footer">
                  <button
                    type="button"
                    className="dev-btn dev-btn-ghost-sm"
                    onClick={() => setHostEditor("overview")}
                  >
                    Cancel
                  </button>
                  <button
                    type="button"
                    className="dev-btn dev-btn-primary-sm"
                    onClick={() => setHostEditor("overview")}
                  >
                    Save host
                  </button>
                </div>
              </div>
            )}

            {hostEditor === "simlock" && (
              <div className="dev-form">
                <div className="dev-settings-row-sub">
                  The environment&apos;s server leases devices from your Simlock gateway and
                  releases them when they close.
                </div>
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
                <div className="dev-check-box">
                  <div className="dev-check-head">
                    <span style={{ color: "var(--muted)" }}>
                      Check gateway identity before saving.
                    </span>
                    <button type="button" className="dev-btn dev-btn-outline-sm">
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
                <div className="dev-form-footer">
                  <button
                    type="button"
                    className="dev-btn dev-btn-ghost-sm"
                    onClick={() => setHostEditor("overview")}
                  >
                    Cancel
                  </button>
                  <button
                    type="button"
                    className="dev-btn dev-btn-primary-sm"
                    onClick={() => setHostEditor("overview")}
                  >
                    Save host
                  </button>
                </div>
              </div>
            )}
          </div>
        </div>
      </div>
    );
  }

  // 2b. New Orbit first-run & enabling states (`no-devices`, `enabling`)
  if (view === "no-devices" || view === "enabling") {
    const isEnabling = view === "enabling";
    const progressLabel =
      enablingStage === "starting" ? "Starting…" : "Installing device tools…";
    const progressDetail =
      enablingStage === "starting"
        ? "Connecting to device hub on mini"
        : "expo-device-hub 0.22.1, agent-device 0.21.36, Node";

    return (
      <div className="devices-panel">
        <div className="dev-orbit-onboarding">
          <div className="dev-orbit-onboarding-inner">
            <div className="dev-no-hub-tile" aria-hidden="true">
              <Icon name="phone" />
            </div>
            <div className="dev-no-hub-copy">
              <h2 className="dev-no-hub-title">Enable devices on a Mac</h2>
              <p className="dev-no-hub-desc">
                Preview and control iOS simulators, physical iPhones, and Android emulators right
                beside your thread. Choose a Mac node to turn devices on.
              </p>
            </div>

            <div className="dev-card dev-orbit-node-list" role="list" aria-label="Mac nodes">
              {INITIAL_ORBIT_NODES.map((node) => {
                const activeEnabling = isEnabling && node.id === "mini";
                return (
                  <div
                    key={node.id}
                    className="dev-orbit-node-row"
                    data-busy={activeEnabling || undefined}
                    role="listitem"
                  >
                    <div className="dev-orbit-node-main">
                      <span className="dev-row-icon">
                        <Icon name="apple" />
                      </span>
                      <div className="dev-row-copy">
                        <div className="dev-orbit-node-title">
                          <span className="dev-row-name">{node.name}</span>
                          <span className="dev-orbit-node-model">{node.model}</span>
                        </div>
                        <div className="dev-orbit-node-meta">
                          <span
                            className="dev-node-dot"
                            data-tone={activeEnabling ? "starting" : "online"}
                            aria-hidden="true"
                          />
                          <span>
                            {activeEnabling
                              ? progressLabel
                              : node.note
                                ? `Online · ${node.note}`
                                : "Online"}
                          </span>
                        </div>
                      </div>
                      <label className="dev-orbit-enable-control">
                        <span className="dev-orbit-enable-label">Enable devices</span>
                        <Switch
                          checked={activeEnabling}
                          disabled={activeEnabling}
                          label={`Enable devices on ${node.name}`}
                          onToggle={() => {
                            if (!isEnabling) navigateDevicesState("enabling");
                          }}
                        />
                      </label>
                    </div>

                    {activeEnabling && (
                      <div className="dev-orbit-progress" role="status">
                        <div className="dev-orbit-progress-line">
                          <span className="dev-spin">
                            <Icon name="spinner" />
                          </span>
                          <span className="dev-orbit-progress-text">{progressLabel}</span>
                          <span className="dev-orbit-progress-detail dev-mono">
                            {progressDetail}
                          </span>
                        </div>
                        <div className="dev-loading-progress" aria-hidden="true">
                          <span className="dev-loading-bar" data-active="true" />
                          <span
                            className="dev-loading-bar"
                            data-active={enablingStage === "starting" || undefined}
                          />
                        </div>
                      </div>
                    )}
                  </div>
                );
              })}
            </div>

            <p className="dev-no-hub-footnote">
              Orbit installs and runs the device tools on that Mac. You only need Xcode.
            </p>
          </div>
        </div>
      </div>
    );
  }

  // 2c. New Orbit `needs-xcode` state (`studio` enabled, Xcode missing)
  if (view === "needs-xcode") {
    const studioNode = orbitNodes.find((n) => n.id === "studio") ?? INITIAL_ORBIT_NODES[1]!;
    const studioAndroid = orbitDevices.filter(
      (d) => d.hostId === "studio" && d.platform === "android",
    );

    return (
      <div className="devices-panel">
        <div className="dev-hosts-header">
          <button
            type="button"
            className="dev-btn dev-btn-compact"
            onClick={() => navigateDevicesState("list")}
          >
            <Icon name="chevron-left" />
            Devices
          </button>
          <div className="dev-hosts-title">{studioNode.name}</div>
          <button
            type="button"
            className="dev-btn dev-btn-compact"
            onClick={() => navigateDevicesState("manage")}
          >
            <Icon name="settings" />
            Manage
          </button>
        </div>

        <div className="dev-picker-scroll">
          <div className="dev-picker-container">
            <div className="dev-xcode-card" role="region" aria-label="Xcode required">
              <div className="dev-xcode-card-head">
                <span className="dev-row-icon">
                  <Icon name="apple" />
                </span>
                <div className="dev-row-copy">
                  <div className="dev-orbit-node-title">
                    <span className="dev-row-name">{studioNode.name}</span>
                    <span className="dev-orbit-node-model">{studioNode.model}</span>
                  </div>
                  <div className="dev-orbit-node-meta" data-tone="warning">
                    <span className="dev-node-dot" data-tone="warning" aria-hidden="true" />
                    <span>Xcode missing</span>
                  </div>
                </div>
              </div>

              <div className="dev-xcode-card-body">
                <div className="dev-xcode-heading">Install Xcode to use iOS simulators</div>
                <p className="dev-xcode-copy">
                  Orbit installed the device tools on <strong>{studioNode.name}</strong>, but Xcode
                  was not found.
                </p>
                <ol className="dev-xcode-steps">
                  <li>Install Xcode from the Mac App Store on {studioNode.name}.</li>
                  <li>Open Xcode once to accept the license and finish simulator setup.</li>
                </ol>
                <div className="dev-xcode-actions">
                  <button
                    type="button"
                    className="dev-btn dev-btn-primary-sm"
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
                    className="dev-btn dev-btn-outline-sm"
                    onClick={() => navigateDevicesState("manage")}
                  >
                    Manage nodes
                  </button>
                </div>
              </div>
            </div>

            <section className="dev-group" aria-label="Android on studio">
              <div className="dev-group-header">
                <Icon name="android" />
                <span className="dev-group-title">Android still works on {studioNode.name}</span>
              </div>
              <div className="dev-android-note">
                Missing Xcode only blocks iOS simulators. Android emulators remain available
                whenever the Android SDK is installed on this Mac.
              </div>
              {studioAndroid.length > 0 && (
                <div className="dev-card">
                  {studioAndroid.map((device) => (
                    <div key={device.id} className="dev-device-row">
                      <span className="dev-row-icon">
                        <Icon name="android" />
                      </span>
                      <div className="dev-row-copy">
                        <div className="dev-row-name">{device.name}</div>
                        <div className="dev-row-sub">
                          {device.version} · {device.booted ? "Running" : "Stopped"}
                        </div>
                      </div>
                      <div className="dev-row-actions">
                        <button
                          type="button"
                          className="dev-btn dev-btn-outline-sm"
                          onClick={() => openDevice(device)}
                        >
                          <Icon name={device.booted ? "arrow-up-right" : "play"} />
                          {device.booted ? "Open" : "Start"}
                        </button>
                      </div>
                    </div>
                  ))}
                </div>
              )}
            </section>
          </div>
        </div>
      </div>
    );
  }

  // 2d. New Orbit `manage` settings / sources view
  if (view === "manage") {
    return (
      <div className="devices-panel">
        <div className="dev-hosts-header">
          <button
            type="button"
            className="dev-btn dev-btn-compact"
            onClick={() => navigateDevicesState("list")}
          >
            <Icon name="chevron-left" />
            Devices
          </button>
          <div className="dev-hosts-title">Manage device nodes</div>
        </div>

        <div className="dev-hosts-scroll">
          <div className="dev-hosts-inner">
            <div className="dev-hosts-section">
              <div className="dev-hosts-section-title">Orbit Mac nodes</div>
              <div className="dev-settings-row-sub">
                Flip devices on for any Mac connected to Orbit. Orbit Agent installs and updates
                the device tools automatically — you only need Xcode (and optionally the Android
                SDK).
              </div>

              <div className="dev-manage-list">
                {orbitNodes.map((node) => {
                  const readinessBadge = !node.devicesEnabled
                    ? { tone: "muted", label: "Disabled" }
                    : node.readiness === "ready"
                      ? { tone: "online", label: "Ready" }
                      : node.readiness === "xcode_missing"
                        ? { tone: "warning", label: "Xcode missing" }
                        : node.readiness === "android_sdk_missing"
                          ? { tone: "warning", label: "Android SDK missing" }
                          : node.readiness === "offline"
                            ? {
                                tone: "muted",
                                label: node.lastSeen ? `Offline · ${node.lastSeen}` : "Offline",
                              }
                            : { tone: "starting", label: "Starting…" };

                  return (
                    <div key={node.id} className="dev-settings-card dev-manage-node-card">
                      <div className="dev-settings-row">
                        <span className="dev-row-icon">
                          <Icon name="apple" />
                        </span>
                        <div className="dev-settings-row-copy">
                          <div className="dev-orbit-node-title">
                            <span className="dev-settings-row-title">{node.name}</span>
                            <span className="dev-orbit-node-model">{node.model}</span>
                            <span
                              className="dev-readiness-pill"
                              data-tone={readinessBadge.tone}
                            >
                              <span
                                className="dev-node-dot"
                                data-tone={readinessBadge.tone}
                                aria-hidden="true"
                              />
                              {readinessBadge.label}
                            </span>
                          </div>
                          <div className="dev-settings-row-sub">
                            {node.note ? `${node.note} · ` : ""}
                            {node.online ? "Node online" : `Offline (${node.lastSeen ?? "unreachable"})`}
                          </div>
                        </div>
                        <Switch
                          checked={node.devicesEnabled}
                          label={`Enable devices on ${node.name}`}
                          onToggle={() => toggleOrbitNodeDevices(node.id)}
                        />
                      </div>

                      {node.devicesEnabled && (
                        <>
                          <div className="dev-manage-node-section">
                            <div className="dev-avail-row">
                              <span
                                className="dev-avail-item"
                                data-ok={node.iosReady || undefined}
                              >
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
                              {node.readiness === "xcode_missing" && (
                                <button
                                  type="button"
                                  className="dev-btn dev-btn-micro"
                                  onClick={() => navigateDevicesState("needs-xcode")}
                                >
                                  How to fix
                                </button>
                              )}
                            </div>

                            <div className="dev-manage-tools-line dev-mono">
                              <span>expo-device-hub {node.tools.deviceHubVersion}</span>
                              <span>·</span>
                              <span>agent-device {node.tools.agentDeviceVersion}</span>
                            </div>
                          </div>

                          <div className="dev-settings-row">
                            <div className="dev-settings-row-copy">
                              <div className="dev-settings-row-title">
                                Allow agents to use devices
                              </div>
                              <div className="dev-settings-row-sub">
                                Let agent sessions boot, inspect, and control devices on{" "}
                                {node.name}.
                              </div>
                            </div>
                            <Switch
                              checked={node.agentAccess}
                              size="small"
                              label={`Allow agents to use devices on ${node.name}`}
                              onToggle={() => toggleOrbitNodeAgents(node.id)}
                            />
                          </div>
                        </>
                      )}
                    </div>
                  );
                })}
              </div>
            </div>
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
          <div className="dev-vm-toolbar" role="toolbar" aria-label="VM screen toolbar">
            <div className="dev-toolbar-group" data-grow="true">
              <span className="dev-vm-dot" data-status="connected" title="Connected" />
              <span className="dev-vm-platform-icon">
                <Icon name={vmPlatformIcon(activeVm)} />
              </span>
              <span className="dev-vm-name">{activeVm.label}</span>
            </div>

            <div className="dev-toolbar-group" data-display="true">
              <span>Dynamic</span>
              <Switch
                checked={vmDynamic}
                size="small"
                label="Dynamic display mode"
                onToggle={() => setVmDynamic((v) => !v)}
              />
            </div>

            <div className="dev-toolbar-group">
              {!vmHasControl && (
                <button
                  type="button"
                  className="dev-btn dev-btn-ghost-xs"
                  onClick={() => setVmHasControl(true)}
                >
                  Take control
                </button>
              )}
              <button
                type="button"
                className="dev-icon-pill"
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
              alt={`${activeVm.label} macOS desktop screen`}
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
          description={isStarting ? "mini · iOS 18.4" : undefined}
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
                          className="dev-btn dev-btn-outline-sm"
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
                  className="dev-icon-pill"
                  style={{ marginLeft: "auto" }}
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
                  <div className="dev-tools-inline">
                    <button type="button" className="dev-btn dev-btn-outline-xs">
                      Terminate
                    </button>
                    <button type="button" className="dev-btn dev-btn-outline-xs">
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
                      className="dev-btn dev-btn-outline-xs"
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
                      className="dev-btn dev-btn-outline-xs"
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
                    <div className="dev-segmented">
                      <button
                        type="button"
                        aria-pressed={settings.appearance === "light"}
                        onClick={() => setSettings((s) => ({ ...s, appearance: "light" }))}
                      >
                        Light
                      </button>
                      <button
                        type="button"
                        aria-pressed={settings.appearance === "dark"}
                        onClick={() => setSettings((s) => ({ ...s, appearance: "dark" }))}
                      >
                        Dark
                      </button>
                    </div>
                  </div>

                  <div className="dev-tools-row">
                    <span>Text size</span>
                    <div className="dev-select-wrap" onClick={(e) => e.stopPropagation()}>
                      <button
                        type="button"
                        className="dev-select-trigger"
                        style={{ width: 144 }}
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
                        <div className="dev-segmented">
                          <button
                            type="button"
                            aria-pressed={settings.liquidGlass === "clear"}
                            onClick={() => setSettings((s) => ({ ...s, liquidGlass: "clear" }))}
                          >
                            Clear
                          </button>
                          <button
                            type="button"
                            aria-pressed={settings.liquidGlass === "tinted"}
                            onClick={() => setSettings((s) => ({ ...s, liquidGlass: "tinted" }))}
                          >
                            Tinted
                          </button>
                        </div>
                      </div>

                      <div className="dev-tools-row">
                        <span>Color filter</span>
                        <div className="dev-select-wrap" onClick={(e) => e.stopPropagation()}>
                          <button
                            type="button"
                            className="dev-select-trigger"
                            style={{ width: 144 }}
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
                          style={{ width: 144 }}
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
                      <div style={{ paddingTop: 2 }}>
                        <button type="button" className="dev-btn dev-btn-outline-xs">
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
                        style={{ width: 118 }}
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
                    <button
                      type="button"
                      className="dev-btn dev-btn-outline-xs"
                      disabled={!latInput.trim() || !lonInput.trim()}
                    >
                      Set
                    </button>
                    {isIos && (
                      <button
                        type="button"
                        className="dev-btn dev-btn-ghost-xs"
                        onClick={() => {
                          setLatInput("");
                          setLonInput("");
                        }}
                      >
                        Clear
                      </button>
                    )}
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
                        style={{ width: 136 }}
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
                    <button type="button" className="dev-btn dev-btn-outline-xs">
                      Grant
                    </button>
                    <button type="button" className="dev-btn dev-btn-outline-xs">
                      Revoke
                    </button>
                    {isIos && (
                      <button type="button" className="dev-btn dev-btn-ghost-xs">
                        Reset
                      </button>
                    )}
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
                          className="dev-btn dev-btn-outline-xs"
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

  // 6. New Orbit node-grouped Device list (`list`, `node-offline`)
  if (view === "list" || view === "node-offline") {
    const isOfflineDemo = view === "node-offline";
    const displayNodes: OrbitMacNode[] = orbitNodes.map((node) =>
      isOfflineDemo && node.id === "studio"
        ? {
            ...node,
            online: false,
            devicesEnabled: true,
            readiness: "offline",
            lastSeen: "14m ago",
          }
        : node,
    );

    const enabledNodes = displayNodes.filter((n) => n.devicesEnabled);
    const disabledNodes = displayNodes.filter((n) => !n.devicesEnabled);

    return (
      <div
        className="devices-panel"
        onClick={() => openNodeMenu && setOpenNodeMenu(null)}
      >
        <div className="dev-hosts-header">
          <div className="dev-hosts-title">Devices</div>
          <button
            type="button"
            className="dev-icon-pill"
            aria-label="Refresh devices"
            data-tip="Refresh devices"
          >
            <Icon name="refresh" />
          </button>
          <button
            type="button"
            className="dev-btn dev-btn-compact"
            onClick={() => navigateDevicesState("manage")}
          >
            <Icon name="settings" />
            Manage
          </button>
        </div>

        <div className="dev-picker-scroll" aria-label="Device list">
          <div className="dev-picker-container">
            {/* Enabled Orbit Mac nodes */}
            {enabledNodes.map((node) => {
              const nodeDevices = orbitDevices
                .filter((d) => d.hostId === node.id)
                .sort((a, b) => {
                  if (a.booted !== b.booted) return a.booted ? -1 : 1;
                  return a.name.localeCompare(b.name);
                });
              const menuOpen = openNodeMenu === node.id;

              const nodeMenu = (
                <div className="dev-rail-anchor" onClick={(e) => e.stopPropagation()}>
                  <button
                    type="button"
                    className="dev-icon-pill"
                    aria-label={`${node.name} actions`}
                    aria-expanded={menuOpen}
                    data-tip="Node options"
                    onClick={() => setOpenNodeMenu((cur) => (cur === node.id ? null : node.id))}
                  >
                    <Icon name="more-horizontal" />
                  </button>
                  {menuOpen && (
                    <div className="dev-menu dev-node-menu" data-anchor="below-end">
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
                      <button
                        type="button"
                        className="dev-menu-row"
                        data-destructive="true"
                        onClick={() => {
                          setOpenNodeMenu(null);
                          toggleOrbitNodeDevices(node.id);
                        }}
                      >
                        <Icon name="power" />
                        <span className="dev-menu-row-label">Disable devices on this Mac</span>
                      </button>
                    </div>
                  )}
                </div>
              );

              // Collapsed single warning row when Xcode is missing
              if (node.readiness === "xcode_missing") {
                return (
                  <section key={node.id} className="dev-group" aria-label={node.name}>
                    <div className="dev-card dev-node-collapsed" data-tone="warning">
                      <div className="dev-node-collapsed-row">
                        <span className="dev-row-icon">
                          <Icon name="apple" />
                        </span>
                        <div className="dev-row-copy">
                          <div className="dev-orbit-node-title">
                            <span className="dev-row-name">{node.name}</span>
                            <span className="dev-orbit-node-model">{node.model}</span>
                            <span className="dev-readiness-pill" data-tone="warning">
                              <span className="dev-node-dot" data-tone="warning" aria-hidden="true" />
                              Needs Xcode
                            </span>
                          </div>
                          <div className="dev-row-sub">
                            Install Xcode and open it once to use iOS simulators on {node.name}.
                          </div>
                        </div>
                        <div className="dev-row-actions">
                          <button
                            type="button"
                            className="dev-btn dev-btn-outline-xs"
                            onClick={() => navigateDevicesState("needs-xcode")}
                          >
                            Fix
                          </button>
                          {nodeMenu}
                        </div>
                      </div>
                    </div>
                  </section>
                );
              }

              // Collapsed single row when enabled node is offline
              if (node.readiness === "offline") {
                return (
                  <section key={node.id} className="dev-group" aria-label={node.name}>
                    <div className="dev-card dev-node-collapsed" data-tone="offline">
                      <div className="dev-node-collapsed-row">
                        <span className="dev-row-icon">
                          <Icon name="apple" />
                        </span>
                        <div className="dev-row-copy">
                          <div className="dev-orbit-node-title">
                            <span className="dev-row-name">{node.name}</span>
                            <span className="dev-orbit-node-model">{node.model}</span>
                            <span className="dev-readiness-pill" data-tone="muted">
                              <span className="dev-node-dot" data-tone="muted" aria-hidden="true" />
                              Offline
                            </span>
                          </div>
                          <div className="dev-row-sub">
                            Last seen {node.lastSeen ?? "recently"} · Devices resume automatically
                            when {node.name} reconnects.
                          </div>
                        </div>
                        <div className="dev-row-actions">{nodeMenu}</div>
                      </div>
                    </div>
                  </section>
                );
              }

              // Ready (or android_sdk_missing) Mac node with its devices
              return (
                <section key={node.id} className="dev-group" aria-label={node.name}>
                  <div className="dev-group-header dev-node-header">
                    <Icon name="apple" />
                    <span className="dev-group-title">{node.name}</span>
                    <span className="dev-node-header-model">{node.model}</span>
                    <span
                      className="dev-node-dot"
                      data-tone="online"
                      title="Ready"
                      aria-label="Ready"
                    />
                    <div className="dev-node-header-end">{nodeMenu}</div>
                  </div>
                  <div className="dev-card">
                    {nodeDevices.map((device) => {
                      const kindLabel = device.physical
                        ? "Physical iPhone"
                        : device.platform === "ios"
                          ? "Simulator"
                          : "Emulator";
                      const stateLabel = device.physical
                        ? "Connected"
                        : device.booted
                          ? "Running"
                          : "Stopped";
                      const subtitle = `${kindLabel} · ${device.version} · ${stateLabel}`;
                      const canPowerOff = device.booted && !device.physical;
                      return (
                        <div key={device.id} className="dev-device-row">
                          <span className="dev-row-icon">
                            <Icon name={devicePlatformIcon(device.platform)} />
                          </span>
                          <div className="dev-row-copy">
                            <div className="dev-row-name">{device.name}</div>
                            <div className="dev-row-sub">{subtitle}</div>
                          </div>
                          <div className="dev-row-actions">
                            {canPowerOff && (
                              <button
                                type="button"
                                className="dev-icon-pill"
                                aria-label="Power off device"
                                data-tip="Power off device"
                                onClick={() => powerOffDevice(device)}
                              >
                                <Icon name="power" />
                              </button>
                            )}
                            <button
                              type="button"
                              className="dev-btn dev-btn-outline-sm"
                              onClick={() => openDevice(device)}
                            >
                              <Icon name={device.booted ? "arrow-up-right" : "play"} />
                              {device.booted ? "Open" : "Start"}
                            </button>
                          </div>
                        </div>
                      );
                    })}
                  </div>
                </section>
              );
            })}

            {/* Dim disabled Mac node rows at the bottom of the Mac nodes */}
            {disabledNodes.map((node) => (
              <div key={node.id} className="dev-card dev-node-disabled-row">
                <span className="dev-row-icon">
                  <Icon name="apple" />
                </span>
                <div className="dev-row-copy">
                  <div className="dev-row-name">Enable devices on {node.name}</div>
                  <div className="dev-row-sub">
                    {node.model}
                    {node.note ? ` · ${node.note}` : ""} · Online
                  </div>
                </div>
                <button
                  type="button"
                  className="dev-btn dev-btn-outline-xs"
                  onClick={() => toggleOrbitNodeDevices(node.id)}
                >
                  Enable
                </button>
              </div>
            ))}

            {/* Virtual Machines section (`vm_screen.rs`) */}
            <section className="dev-group" aria-label="Virtual Machines">
              <div className="dev-group-header">
                <Icon name="desktop" />
                <span className="dev-group-title">Virtual Machines</span>
                <button type="button" className="dev-btn dev-btn-compact">
                  <Icon name="refresh" />
                  Refresh
                </button>
              </div>
              <div className="dev-card">
                {vms.map((vm) => {
                  const parts = [vm.host];
                  if (vm.current) parts.push("this thread");
                  parts.push("Screen ready");
                  return (
                    <button
                      key={vm.key}
                      type="button"
                      className="dev-vm-row"
                      onClick={() => openVm(vm)}
                    >
                      <span className="dev-row-icon">
                        <Icon name={vmPlatformIcon(vm)} />
                      </span>
                      <span className="dev-row-copy">
                        <span className="dev-row-name">{vm.label}</span>
                        <span className="dev-row-sub">{parts.join(" · ")}</span>
                      </span>
                      <span className="dev-vm-row-arrow">
                        <Icon name="arrow-up-right" />
                      </span>
                    </button>
                  );
                })}
              </div>
            </section>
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

  return (
    <div
      className="devices-panel"
      onClick={() => warningDetailsOpen && setWarningDetailsOpen(false)}
    >
      {/* Top banners stack (`lib.rs` render) */}
      {(showWarnings || isErrorState) && (
        <div className="dev-banners">
          {showWarnings && !warningDismissed && (
            <div className="dev-discovery-warning">
              <div className="dev-discovery-warning-copy">
                <Icon name="error-circle" />
                <span>Android list on Mac mini may be incomplete.</span>
              </div>
              <div className="dev-discovery-warning-actions">
                <button
                  type="button"
                  className="dev-btn dev-btn-micro"
                  onClick={() => setRetryingHost("ssh-mini")}
                >
                  {retryingHost === "ssh-mini" ? "Retrying…" : "Retry"}
                </button>
                <div className="dev-rail-anchor" onClick={(e) => e.stopPropagation()}>
                  <button
                    type="button"
                    className="dev-btn dev-btn-micro"
                    onClick={() => setWarningDetailsOpen((v) => !v)}
                  >
                    Details
                  </button>
                  {warningDetailsOpen && (
                    <div className="dev-warning-popover dev-mono">
                      adb devices timed out after 5s on nick@mac-mini.local. Check USB debugging or
                      Android SDK tools on that host.
                    </div>
                  )}
                </div>
                <button
                  type="button"
                  className="dev-btn dev-btn-icon-micro"
                  aria-label="Dismiss"
                  data-tip="Dismiss"
                  onClick={() => setWarningDismissed(true)}
                >
                  <Icon name="close" />
                </button>
              </div>
            </div>
          )}

          {(showWarnings || isErrorState) && (
            <div className="dev-host-updates">
              {showWarnings && (
                <div className="dev-host-update-card">
                  <div className="dev-host-update-copy">
                    <div className="dev-host-update-title">Simlock Lab</div>
                    <div className="dev-host-update-detail">Starting device tools…</div>
                  </div>
                </div>
              )}
              {isErrorState && (
                <div className="dev-host-update-card">
                  <div className="dev-host-update-copy">
                    <div className="dev-host-update-title">Mac mini</div>
                    <div className="dev-host-update-detail">
                      SSH connection refused (nick@mac-mini.local:22).
                    </div>
                    <div className="dev-host-update-detail" style={{ marginTop: 2 }}>
                      Check the host connection and network access, then retry. Your device settings
                      are saved.
                    </div>
                  </div>
                  <button
                    type="button"
                    className="dev-btn dev-btn-compact"
                    onClick={() => navigateDevicesState("legacy-list")}
                  >
                    Retry
                  </button>
                </div>
              )}
            </div>
          )}

          {showWarnings && (
            <div className="dev-booting-banner">
              Starting Pixel 8a… This can take a minute.
            </div>
          )}

          {showWarnings && !noticeDismissed && (
            <div className="dev-notice" role="alert">
              <Icon name="error-circle" />
              <div className="dev-notice-text">
                Could not open iPhone 16 on Mac mini: simulator runtime iOS 18.4 is still
                verifying.
              </div>
              <button
                type="button"
                className="dev-icon-pill"
                aria-label="Dismiss"
                data-tip="Dismiss"
                onClick={() => setNoticeDismissed(true)}
              >
                <Icon name="close" />
              </button>
            </div>
          )}
        </div>
      )}

      <div className="dev-picker-scroll" aria-label="Device list">
        <div
          className="dev-picker-container"
          data-empty={grouped.length === 0 && !showVms ? "true" : undefined}
        >
          {/* Virtual Machines section (`vm_screen.rs`) */}
          {showVms && (
            <section className="dev-group" aria-label="Virtual Machines">
              <div className="dev-group-header">
                <Icon name="desktop" />
                <span className="dev-group-title">Virtual Machines</span>
                <button type="button" className="dev-btn dev-btn-compact">
                  <Icon name="refresh" />
                  Refresh
                </button>
              </div>
              <div className="dev-card">
                {vms.map((vm) => {
                  const parts = [vm.host];
                  if (vm.current) parts.push("this thread");
                  parts.push("Screen ready");
                  return (
                    <button
                      key={vm.key}
                      type="button"
                      className="dev-vm-row"
                      onClick={() => openVm(vm)}
                    >
                      <span className="dev-row-icon">
                        <Icon name={vmPlatformIcon(vm)} />
                      </span>
                      <span className="dev-row-copy">
                        <span className="dev-row-name">{vm.label}</span>
                        <span className="dev-row-sub">{parts.join(" · ")}</span>
                      </span>
                      <span className="dev-vm-row-arrow">
                        <Icon name="arrow-up-right" />
                      </span>
                    </button>
                  );
                })}
              </div>
            </section>
          )}

          {/* Error / Hub failure empty picker (`lib.rs`) */}
          {isErrorState && (
            <>
              <span className="dev-empty-icon">
                <Icon name="phone" />
              </span>
              <p className="dev-empty-copy" data-error="true" role="alert">
                The device hub failed to start on This machine: socket /tmp/conn-device-hub.sock did
                not become ready within 30s.
              </p>
              <button
                type="button"
                className="dev-btn dev-btn-outline-sm"
                onClick={() => navigateDevicesState("legacy-list")}
              >
                Retry
              </button>
            </>
          )}

          {/* Empty picker (`lib.rs`) */}
          {isEmptyState && (
            <>
              <span className="dev-empty-icon">
                <Icon name="phone" />
              </span>
              <p className="dev-empty-copy">
                {emptyVariant === "hub disabled"
                  ? "Device support is turned off on this environment."
                  : "No simulators or emulators were found on this environment."}
              </p>
            </>
          )}

          {/* Grouped iOS Simulators & Android Emulators (`lib.rs`) */}
          {grouped.map((group) => (
            <section key={group.platform} className="dev-group" aria-label={group.title}>
              <div className="dev-group-header">
                <Icon name={devicePlatformIcon(group.platform)} />
                <span className="dev-group-title">{group.title}</span>
              </div>
              <div className="dev-card">
                {group.devices.map((device) => {
                  const host = hosts.find((h) => h.id === device.hostId);
                  const hostLabel = host?.label ?? "Device host";
                  const stateLabel = device.booted ? "Running" : "Stopped";
                  const subtitle = `${hostLabel} · ${device.version} · ${stateLabel}`;
                  const canPowerOff = device.booted && host?.kind !== "simlock";
                  return (
                    <div key={device.id} className="dev-device-row">
                      <span className="dev-row-icon">
                        <Icon name={devicePlatformIcon(device.platform)} />
                      </span>
                      <div className="dev-row-copy">
                        <div className="dev-row-name">{device.name}</div>
                        <div className="dev-row-sub">{subtitle}</div>
                      </div>
                      <div className="dev-row-actions">
                        {canPowerOff && (
                          <button
                            type="button"
                            className="dev-icon-pill"
                            aria-label="Power off device"
                            data-tip="Power off device"
                            onClick={() => powerOffDevice(device)}
                          >
                            <Icon name="power" />
                          </button>
                        )}
                        <button
                          type="button"
                          className="dev-btn dev-btn-outline-sm"
                          onClick={() => openDevice(device)}
                        >
                          <Icon name={device.booted ? "arrow-up-right" : "play"} />
                          {device.booted ? "Open" : "Start"}
                        </button>
                      </div>
                    </div>
                  );
                })}
              </div>
            </section>
          ))}

          {/* Footer actions (`lib.rs`) */}
          <div className="dev-footer-actions">
            {isEmptyState && emptyVariant === "hub disabled" && (
              <button
                type="button"
                className="dev-btn dev-btn-outline-sm"
                onClick={() => navigateDevicesState("legacy-setup")}
              >
                <Icon name="settings" />
                Set up devices
              </button>
            )}
            <button type="button" className="dev-btn dev-btn-outline-sm">
              Refresh devices
            </button>
            {!showVms && (
              <button
                type="button"
                className="dev-btn dev-btn-outline-sm"
                data-tip="Look for running Mac VMs with screen sharing"
                onClick={() => navigateDevicesState("legacy-list")}
              >
                <Icon name="desktop" />
                Find VMs
              </button>
            )}
            <button
              type="button"
              className="dev-btn dev-btn-compact"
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
                  className="dev-btn dev-btn-micro"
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
