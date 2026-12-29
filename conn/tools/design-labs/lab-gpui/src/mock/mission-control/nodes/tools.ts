// The invented packages of the nodes: those Orbit manages, those a scan found beside them, what the registries
// answer to a search, and the order in which Orbit asks the package managers.
import { store } from "../firewall/fixture";

export interface Tool {
  readonly id: string;
  readonly manager: string;
  readonly package: string;
  readonly name?: string;
  /** What Orbit has on record. */
  readonly version: string;
  /** What the scan saw, where that is another one. */
  readonly observed?: string;
  readonly constraint?: string;
  readonly failure?: string;
  /** What an update brings. Without it the tool is current. */
  readonly latest?: string;
}
/** A package that is there and that Orbit does not manage. */
export interface Found {
  readonly manager: string;
  readonly package: string;
  readonly kind: string;
  readonly version: string;
  readonly dependency?: boolean;
  /** Why Orbit cannot take it over. */
  readonly block?: string;
}
export interface ToolSet {
  readonly tools: readonly Tool[];
  readonly found: readonly Found[];
  /** Managers the scan did not finish. */
  readonly unread: readonly string[];
}

let next = 1;
const tool = (manager: string, name: string, version: string, rest: Partial<Tool> = {}): Tool => ({
  id: `tool-${next++}`,
  manager,
  package: name,
  version,
  ...rest,
});
const found = (manager: string, name: string, version: string, rest: Partial<Found> = {}): Found => ({
  manager,
  package: name,
  kind: manager === "brew" ? "formula" : manager === "brew-cask" ? "cask" : "package",
  version,
  ...rest,
});

export const TOOL_SETS = store<Readonly<Record<string, ToolSet>>>({
  "node-1": {
    tools: [
      tool("orbit", "frankenphp", "1.11.1", { name: "FrankenPHP", latest: "1.11.2" }),
      tool("orbit", "node", "24.3.0", { name: "Node.js", constraint: "^24" }),
      tool("apt", "postgresql-17", "17.4", { name: "PostgreSQL", constraint: "~17.4", latest: "17.6" }),
      tool("apt", "valkey-server", "8.1.1", { name: "Valkey", latest: "8.1.3" }),
      tool("apt", "ripgrep", "14.1.0", { failure: "update · apt_lock_timeout", latest: "14.1.1" }),
      tool("release", "restic", "0.18.0"),
    ],
    found: [
      found("apt", "jq", "1.7.1"),
      found("apt", "htop", "3.4.1"),
      found("apt", "libpq5", "17.4", { dependency: true, block: "dependency" }),
      found("apt", "openssh-server", "9.9p2", { block: "system package" }),
    ],
    unread: [],
  },
  "node-2": {
    tools: [
      tool("vp", "node", "24.3.0", { name: "Node.js", constraint: "^24" }),
      tool("bun", "typescript", "6.0.3", { name: "TypeScript", latest: "6.1.0", constraint: "~6.0" }),
      tool("uv", "ruff", "0.14.2", { latest: "0.14.9" }),
      tool("brew", "gh", "2.83.0", { name: "GitHub CLI" }),
      tool("brew-cask", "orbstack", "2.0.4", { name: "OrbStack" }),
      tool("mas", "497799835", "26.2", { name: "Xcode" }),
    ],
    found: [
      found("brew", "ffmpeg", "8.0.1"),
      found("brew", "x264", "r3222", { dependency: true, block: "dependency" }),
      found("npm", "corepack", "0.34.0", { block: "shipped with node" }),
    ],
    unread: ["cargo"],
  },
  "node-3": {
    tools: [
      tool("orbit", "frankenphp", "1.11.1", { name: "FrankenPHP", observed: "1.11.0" }),
      tool("orbit", "node", "24.3.0", { name: "Node.js", constraint: "^24" }),
      tool("apt", "imagemagick", "7.1.2", { name: "ImageMagick", latest: "7.1.2-8" }),
      tool("apt", "sqlite3", "3.51.0", { name: "SQLite", observed: "absent" }),
      tool("release", "act", "0.2.83", { observed: "not scanned" }),
    ],
    found: [found("apt", "tmux", "3.6"), found("apt", "libmagickcore-7", "7.1.2", { dependency: true, block: "dependency" })],
    unread: ["release"],
  },
  "node-4": {
    tools: [
      tool("vp", "node", "24.2.0", { name: "Node.js", constraint: "^24" }),
      tool("brew", "gh", "2.81.0", { name: "GitHub CLI" }),
    ],
    found: [],
    unread: [],
  },
});
export const NO_TOOLS: ToolSet = { tools: [], found: [], unread: [] };

export const displayName = (item: { readonly package: string; readonly name?: string }) => item.name ?? item.package;

const change = (nodeId: string, step: (set: ToolSet) => ToolSet) =>
  TOOL_SETS.change((sets) => ({ ...sets, [nodeId]: step(sets[nodeId] ?? NO_TOOLS) }));

export const setTool = (nodeId: string, id: string, step: (now: Tool) => Tool) =>
  change(nodeId, (set) => ({ ...set, tools: set.tools.map((entry) => (entry.id === id ? step(entry) : entry)) }));
export const removeTool = (nodeId: string, id: string) =>
  change(nodeId, (set) => ({ ...set, tools: set.tools.filter((entry) => entry.id !== id) }));
/** Installs a package, or takes over one that is there. */
export const addTool = (nodeId: string, manager: string, name: string, version: string, rest: Partial<Tool> = {}) =>
  change(nodeId, (set) => ({
    ...set,
    tools: [...set.tools, tool(manager, name, version, rest)],
    found: set.found.filter((entry) => entry.manager !== manager || entry.package !== name),
  }));

/** A tool operation holds the node: one at a time, also when its tab is closed. */
export interface ToolOperation {
  readonly id: number;
  readonly doing: string;
  readonly name: string;
}
let operation = 8845;
/** The number of an operation that is started here, after those of the Operations page. */
export const nextOperation = () => operation++;
export const TOOL_OPERATIONS = store<Readonly<Record<string, ToolOperation | undefined>>>({});

/* The search over the registries. */
export interface SearchOption {
  readonly manager: string;
  readonly package: string;
  readonly version?: string;
  readonly warnings?: readonly string[];
}
export interface SearchGroup {
  readonly name: string;
  readonly description: string;
  readonly options: readonly SearchOption[];
}
const REGISTRY: readonly SearchGroup[] = [
  {
    name: "ripgrep",
    description: "Searches files for a pattern, and leaves out what Git ignores.",
    options: [
      { manager: "apt", package: "ripgrep", version: "14.1.1" },
      { manager: "brew", package: "ripgrep", version: "15.1.0" },
      { manager: "cargo", package: "ripgrep", version: "15.1.0", warnings: ["Builds from source"] },
    ],
  },
  {
    name: "jq",
    description: "Reads, filters and changes JSON on the command line.",
    options: [
      { manager: "apt", package: "jq", version: "1.7.1" },
      { manager: "brew", package: "jq", version: "1.8.1" },
    ],
  },
  {
    name: "FrankenPHP",
    description: "A PHP application server with HTTP/3 and worker mode.",
    options: [
      { manager: "orbit", package: "frankenphp", version: "1.11.2" },
      { manager: "brew", package: "example-org/tap/frankenphp", version: "1.11.2", warnings: ["Third-party tap"] },
    ],
  },
  {
    name: "Ruff",
    description: "Checks and formats Python code.",
    options: [
      { manager: "uv", package: "ruff", version: "0.14.9" },
      { manager: "brew", package: "ruff", version: "0.14.9" },
      { manager: "release", package: "ruff", version: "0.14.9", warnings: ["No checksum published"] },
    ],
  },
  {
    name: "FFmpeg",
    description: "Converts and streams audio and video.",
    options: [
      { manager: "apt", package: "ffmpeg", version: "7.1.2" },
      { manager: "brew", package: "ffmpeg", version: "8.0.1" },
    ],
  },
  {
    name: "Pixelmator Pro",
    description: "Edits images on a Mac.",
    options: [{ manager: "mas", package: "1289583905", version: "3.7" }],
  },
];

/* The package managers, in the order Orbit asks them in. */
export const MANAGERS = {
  linux: ["orbit", "apt", "release"],
  macos: ["orbit", "brew-cask", "brew", "vp", "bun", "uv", "cargo", "mas", "npm", "pnpm", "composer"],
} as const;
export type Platform = keyof typeof MANAGERS;

export interface Preferences {
  readonly priority: readonly string[];
  readonly muted: readonly string[];
}
export const PREFERENCES = store<Readonly<Record<string, Preferences | undefined>>>({
  linux: { priority: MANAGERS.linux, muted: [] },
  macos: { priority: MANAGERS.macos, muted: ["pnpm"] },
  "node-2": { priority: ["orbit", "vp", "bun", "uv", "brew", "brew-cask", "mas", "cargo", "npm", "pnpm", "composer"], muted: ["composer"] },
});

/** What fits the words, with the managers in the node's order and the muted ones left out. */
export function searchTools(query: string, preferences: Preferences) {
  const words = query.trim().toLowerCase();
  return REGISTRY.filter((group) => `${group.name} ${group.description} ${group.options.map((option) => option.package)}`.toLowerCase().includes(words))
    .map((group) => ({
      ...group,
      options: group.options
        .filter((option) => !preferences.muted.includes(option.manager))
        .toSorted((a, b) => rank(preferences, a.manager) - rank(preferences, b.manager)),
    }))
    .filter((group) => group.options.length);
}
function rank({ priority }: Preferences, manager: string) {
  const at = priority.indexOf(manager);
  return at < 0 ? priority.length : at;
}
