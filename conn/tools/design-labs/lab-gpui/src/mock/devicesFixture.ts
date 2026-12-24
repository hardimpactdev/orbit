// Local fixture data mirroring the live GPUI Device panel and server device model:
// - conn/apps/gpui/crates/conn-panel-device/src/lib.rs (DevicePanel, picker, banners)
// - conn/apps/gpui/crates/conn-panel-device/src/ui.rs (primitives, DeviceLoadingView, DeviceHostUpdates, DeviceDiscoveryWarning, DeviceToolVersions)
// - conn/apps/gpui/crates/conn-panel-device/src/setup.rs (3-step DeviceSetup wizard)
// - conn/apps/gpui/crates/conn-panel-device/src/hosts.rs (HostConfigScreen overview + SSH / Expo / Simlock host editors)
// - conn/apps/gpui/crates/conn-panel-device/src/workspace.rs (DeviceStreamView, DeviceControlsRail, DeviceToolsPanel)
// - conn/apps/gpui/crates/conn-panel-device/src/stream.rs (StreamStatus)
// - conn/apps/gpui/crates/conn-panel-device/src/vm_screen.rs (Virtual Machines section & Mac VM viewport)
// - conn/apps/gpui/crates/conn-panel-device/src/vm_stream.rs (VmDisplayMode, ScreenTarget)
// - conn/apps/gpui/crates/conn-panel-device/src/logic.rs (group_devices, platform_setup_status, option lists)
// - conn/apps/server/crates/conn-devices/src/model.rs (Device, HostSummary, HostStatus, Availability, State)

export type DevicePlatform = "ios" | "android";
export type HostKind = "local" | "ssh" | "eas" | "simlock";
export type DeviceHostStatus = "disabled" | "idle" | "installing" | "starting" | "ready" | "failed";
/**
 * An Orbit Mac node has two independent switches (2026-12-23):
 * - Screen: Remote Control of the Mac's own desktop.
 * - Simulators: iOS simulators, connected iPhones and Android emulators (needs Xcode for iOS).
 * Either can be on alone; both start off. Orbit Mac VMs always have both on and no switches.
 */
export interface OrbitMacNode {
  id: string;
  name: string;
  model: string;
  note?: string;
  online: boolean;
  lastSeen?: string;
  screen: boolean;
  simulators: boolean;
  agentAccess: boolean;
  iosReady: boolean;
  androidReady: boolean;
  tools: {
    deviceHubVersion: string;
    agentDeviceVersion: string;
  };
}

export type DeviceAppearance = "light" | "dark";
export type DeviceTextSize = "small" | "default" | "large" | "extra-large";
export type DeviceLiquidGlass = "clear" | "tinted";
export type DeviceColorFilter =
  | "none"
  | "grayscale"
  | "red-green"
  | "green-red"
  | "blue-yellow";
export type DeviceOrientation =
  | "portrait"
  | "landscape-left"
  | "portrait-upside-down"
  | "landscape-right";

export interface PlatformAvailability {
  platform: DevicePlatform;
  available: boolean;
  reason?: string;
}

export interface ToolVersion {
  runningVersion?: string;
  requiredVersion: string;
  installedVersions: string[];
}

export interface HostToolVersions {
  hub: ToolVersion;
  agent: ToolVersion;
}

export interface DeviceHost {
  id: string;
  label: string;
  kind: HostKind;
  description: string;
  target?: string;
  gatewayUrl?: string;
  maxConcurrentSessions?: number;
  maxSessionMinutes?: number;
  idleMinutes?: number;
  maxLeases?: number;
  maxLeaseMinutes?: number;
  platforms: PlatformAvailability[];
  status: DeviceHostStatus;
  statusDetail?: string;
  incompletePlatforms?: DevicePlatform[];
  tools?: HostToolVersions;
  toolInspectionError?: string;
  hubInstalled: boolean;
  agentDeviceInstalled: boolean;
}

export interface DeviceSummary {
  hostId: string;
  id: string;
  platform: DevicePlatform;
  name: string;
  version: string;
  booted: boolean;
  physical: boolean;
}

/** An Orbit Mac VM: Screen and Simulators are always on. */
export interface VmCandidate {
  key: string;
  label: string;
  host: string;
  current: boolean;
}

export interface DeviceSettings {
  appearance: DeviceAppearance;
  textSize: DeviceTextSize;
  liquidGlass: DeviceLiquidGlass;
  colorFilter: DeviceColorFilter;
  reduceMotion: boolean;
  increaseContrast: boolean;
  reduceTransparency: boolean;
  showBorders: boolean;
  voiceOver: boolean;
  networkEnabled: boolean;
}

export interface EventLogEntry {
  timestamp: string;
  summary: string;
}

export interface DeviceAnnotationPin {
  id: string;
  number: number;
  comment: string;
  status: "todo" | "in_progress";
  xPct: number;
  yPct: number;
}

export const DEVICES_STATES = [
  "list",
  "no-devices",
  "enabling",
  "needs-xcode",
  "node-offline",
  "manage",
  "stream",
  "stream-tools",
  "vm-stream",
  "loading",
  "stream-error",
  "legacy-list",
  "legacy-list-warnings",
  "legacy-empty",
  "legacy-setup",
  "legacy-error",
  "legacy-hosts",
] as const;

export type DevicesStateId = (typeof DEVICES_STATES)[number];

export const TEXT_SIZES: readonly { value: DeviceTextSize; label: string }[] = [
  { value: "small", label: "Small" },
  { value: "default", label: "Default" },
  { value: "large", label: "Large" },
  { value: "extra-large", label: "Extra large" },
];

export const COLOR_FILTERS: readonly { value: DeviceColorFilter; label: string }[] = [
  { value: "none", label: "None" },
  { value: "grayscale", label: "Grayscale" },
  { value: "red-green", label: "Red / green (protanopia)" },
  { value: "green-red", label: "Green / red (deuteranopia)" },
  { value: "blue-yellow", label: "Blue / yellow (tritanopia)" },
];

export const ORIENTATIONS: readonly { value: DeviceOrientation; label: string }[] = [
  { value: "portrait", label: "Portrait" },
  { value: "landscape-left", label: "Landscape left" },
  { value: "portrait-upside-down", label: "Upside down" },
  { value: "landscape-right", label: "Landscape right" },
];

export const IOS_PERMISSIONS = [
  "Camera",
  "Microphone",
  "Photos",
  "Contacts",
  "Calendar",
  "Reminders",
  "Location",
  "Notifications",
  "Motion",
  "Media library",
  "Face ID",
] as const;

export const ANDROID_PERMISSIONS = [
  "Camera",
  "Microphone",
  "Photos",
  "Contacts",
  "Calendar",
  "Location",
  "Notifications",
  "Physical activity",
] as const;

export const LOCATION_PRESETS: readonly { label: string; lat: number; lon: number }[] = [
  { label: "San Francisco", lat: 37.7749, lon: -122.4194 },
  { label: "New York", lat: 40.7128, lon: -74.006 },
  { label: "London", lat: 51.5074, lon: -0.1278 },
  { label: "Stockholm", lat: 59.3293, lon: 18.0686 },
  { label: "Tokyo", lat: 35.6762, lon: 139.6503 },
];

export const INITIAL_ORBIT_NODES: OrbitMacNode[] = [
  {
    id: "node-2",
    name: "node-2",
    model: "Mac mini",
    note: "Always-on",
    online: true,
    screen: true,
    simulators: true,
    agentAccess: true,
    iosReady: true,
    androidReady: true,
    tools: {
      deviceHubVersion: "0.22.1",
      agentDeviceVersion: "0.21.36",
    },
  },
  {
    id: "node-3",
    name: "node-3",
    model: "Mac Studio",
    online: true,
    lastSeen: "14m ago",
    screen: true,
    simulators: false,
    agentAccess: true,
    iosReady: false,
    androidReady: true,
    tools: {
      deviceHubVersion: "0.22.1",
      agentDeviceVersion: "0.21.36",
    },
  },
  {
    id: "node-4",
    name: "node-4",
    model: "MacBook Pro",
    note: "Laptop",
    online: true,
    screen: false,
    simulators: false,
    agentAccess: false,
    iosReady: true,
    androidReady: false,
    tools: {
      deviceHubVersion: "0.22.1",
      agentDeviceVersion: "0.21.36",
    },
  },
];

export const INITIAL_ORBIT_DEVICES: DeviceSummary[] = [
  {
    hostId: "node-2",
    id: "orbit-node-2-iphone-16-pro",
    platform: "ios",
    name: "iPhone 16 Pro",
    version: "iOS 27",
    booted: true,
    physical: false,
  },
  {
    hostId: "node-2",
    id: "orbit-node-2-physical-iphone",
    platform: "ios",
    name: "Demo iPhone 16 Pro",
    version: "iOS 27",
    booted: true,
    physical: true,
  },
  {
    hostId: "node-2",
    id: "orbit-node-2-ipad-pro",
    platform: "ios",
    name: "iPad Pro 13-inch (M4)",
    version: "iOS 27",
    booted: false,
    physical: false,
  },
  {
    hostId: "node-2",
    id: "orbit-node-2-pixel-9-pro",
    platform: "android",
    name: "Pixel 9 Pro",
    version: "Android 15",
    booted: true,
    physical: false,
  },
  {
    hostId: "node-3",
    id: "orbit-node-3-pixel-8a",
    platform: "android",
    name: "Pixel 8a",
    version: "Android 14",
    booted: false,
    physical: false,
  },
  {
    hostId: "node-4",
    id: "orbit-node-4-iphone-16",
    platform: "ios",
    name: "iPhone 16",
    version: "iOS 27",
    booted: false,
    physical: false,
  },  // Orbit Mac VMs run iOS simulators only (no nested virtualization for Android emulators).
  {
    hostId: "vm-mac-runner-1",
    id: "vm-builder-iphone-16-pro",
    platform: "ios",
    name: "iPhone 16 Pro",
    version: "iOS 27",
    booted: true,
    physical: false,
  },
  {
    hostId: "vm-mac-runner-1",
    id: "vm-builder-ipad-air",
    platform: "ios",
    name: "iPad Air 11-inch (M3)",
    version: "iOS 27",
    booted: false,
    physical: false,
  },
  {
    hostId: "vm-mac-mini-desktop",
    id: "vm-desktop-iphone-16",
    platform: "ios",
    name: "iPhone 16",
    version: "iOS 27",
    booted: false,
    physical: false,
  },
];

export const INITIAL_HOSTS: DeviceHost[] = [
  {
    id: "local",
    label: "This machine",
    kind: "local",
    description: "Simulators and emulators installed on this environment's machine.",
    platforms: [
      { platform: "ios", available: true },
      { platform: "android", available: true },
    ],
    status: "ready",
    hubInstalled: true,
    agentDeviceInstalled: true,
    tools: {
      hub: {
        runningVersion: "0.14.2",
        requiredVersion: "0.14.2",
        installedVersions: ["0.14.2", "0.14.1"],
      },
      agent: {
        runningVersion: "0.9.4",
        requiredVersion: "0.9.4",
        installedVersions: ["0.9.4"],
      },
    },
  },
  {
    id: "ssh-node-2",
    label: "Mac mini",
    kind: "ssh",
    description: "dev@node-2.local",
    target: "dev@node-2.local",
    platforms: [
      { platform: "ios", available: true },
      {
        platform: "android",
        available: false,
        reason: "Android SDK was not found on this host.",
      },
    ],
    status: "ready",
    hubInstalled: true,
    agentDeviceInstalled: true,
  },
  {
    id: "eas-cloud",
    label: "Expo Simulators",
    kind: "eas",
    description: "Up to 2 sessions at once, each stopped after 30 min or 10 idle min",
    maxConcurrentSessions: 2,
    maxSessionMinutes: 30,
    idleMinutes: 10,
    platforms: [
      { platform: "ios", available: true },
      { platform: "android", available: true },
    ],
    status: "ready",
    hubInstalled: false,
    agentDeviceInstalled: false,
  },
  {
    id: "simlock-lab",
    label: "Simlock Lab",
    kind: "simlock",
    description:
      "gateway.example.ts.net:4700 · Up to 2 devices at once, each released after 60 min",
    gatewayUrl: "https://gateway.example.ts.net:4700",
    maxLeases: 2,
    maxLeaseMinutes: 60,
    platforms: [
      { platform: "ios", available: true },
      { platform: "android", available: false, reason: "No Android devices in this pool." },
    ],
    status: "ready",
    hubInstalled: false,
    agentDeviceInstalled: false,
  },
];

export const INITIAL_DEVICES: DeviceSummary[] = [
  {
    hostId: "local",
    id: "4E2A9B10-8C12-4F5A-9A01-9D2B31C80E11",
    platform: "ios",
    name: "iPhone 16 Pro",
    version: "iOS 27",
    booted: true,
    physical: false,
  },
  {
    hostId: "simlock-lab",
    id: "00008130-001A452E2208001C",
    platform: "ios",
    name: "iPhone 15 Pro (Physical · Lab #2)",
    version: "iOS 27",
    booted: true,
    physical: true,
  },
  {
    hostId: "local",
    id: "7B91C22E-11A4-4E91-B332-08B7A622D419",
    platform: "ios",
    name: "iPad Pro 13-inch (M4)",
    version: "iOS 27",
    booted: false,
    physical: false,
  },
  {
    hostId: "ssh-node-2",
    id: "A91C0E20-5D43-4F2B-8122-33D712FA8801",
    platform: "ios",
    name: "iPhone 16",
    version: "iOS 27",
    booted: false,
    physical: false,
  },
  {
    hostId: "local",
    id: "Pixel_9_Pro_API_35",
    platform: "android",
    name: "Pixel 9 Pro",
    version: "Android 15",
    booted: true,
    physical: false,
  },
  {
    hostId: "eas-cloud",
    id: "eas-android-pixel-8a",
    platform: "android",
    name: "Pixel 8a",
    version: "Android 14",
    booted: false,
    physical: false,
  },
];

export const INITIAL_VMS: VmCandidate[] = [
  {
    key: "vm-mac-runner-1",
    label: "mac-runner-1",
    host: "node-1",
    current: true,
  },
  {
    key: "vm-mac-mini-desktop",
    label: "mac-mini-desktop",
    host: "Orbit",
    current: false,
  },
];

export const INITIAL_DEVICE_SETTINGS: DeviceSettings = {
  appearance: "dark",
  textSize: "default",
  liquidGlass: "clear",
  colorFilter: "none",
  reduceMotion: false,
  increaseContrast: false,
  reduceTransparency: false,
  showBorders: false,
  voiceOver: false,
  networkEnabled: true,
};

export const INITIAL_EVENT_LOG: EventLogEntry[] = [
  { timestamp: "2026-12-23T09:40:12Z", summary: "foreground app: dev.hardimpact.conn" },
  { timestamp: "2026-12-23T09:40:19Z", summary: "tap (196, 252) -> ThreadRow" },
  { timestamp: "2026-12-23T09:40:31Z", summary: "appearance changed -> dark" },
  { timestamp: "2026-12-23T09:41:04Z", summary: "url opened: conn://thread/ios-cache" },
];

export const INITIAL_ANNOTATIONS: DeviceAnnotationPin[] = [
  {
    id: "ann-1",
    number: 1,
    comment: "Top pill filter overlaps the status bar on Dynamic Island devices.",
    status: "todo",
    xPct: 38,
    yPct: 21,
  },
  {
    id: "ann-2",
    number: 2,
    comment: "Make the Working status dot align with the baseline of the badge text.",
    status: "todo",
    xPct: 26,
    yPct: 33,
  },
];

export function hostBadgeLabel(kind: HostKind): string | null {
  switch (kind) {
    case "local":
      return null;
    case "ssh":
      return "SSH";
    case "eas":
      return "Expo";
    case "simlock":
      return "Simlock";
  }
}

export function devicePlatformIcon(platform: DevicePlatform): string {
  return platform === "ios" ? "apple" : "android";
}

export function vmPlatformIcon(_vm: VmCandidate): string {
  return "apple";
}

export function runsHostCommands(kind: HostKind | undefined): boolean {
  return kind === "local" || kind === "ssh";
}

export function groupDevicesByPlatform(devices: DeviceSummary[]) {
  const platforms: { platform: DevicePlatform; title: string }[] = [
    { platform: "ios", title: "iOS Simulators" },
    { platform: "android", title: "Android Emulators" },
  ];
  return platforms
    .map(({ platform, title }) => {
      const grouped = devices
        .filter((d) => d.platform === platform)
        .sort((a, b) => {
          if (a.booted !== b.booted) return a.booted ? -1 : 1;
          const lower = a.name.toLowerCase().localeCompare(b.name.toLowerCase());
          return lower !== 0 ? lower : a.name.localeCompare(b.name);
        });
      return { platform, title, devices: grouped };
    })
    .filter((group) => group.devices.length > 0);
}

export function isDevicesState(value: string | null): value is DevicesStateId {
  return value !== null && (DEVICES_STATES as readonly string[]).includes(value);
}
