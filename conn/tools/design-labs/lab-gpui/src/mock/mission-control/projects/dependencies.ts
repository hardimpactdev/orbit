// What Swamp found in a project's repository and on its instances: invented packages, versions and advisories.
import { INSTANCES, type FleetInstance } from "../shared";

export interface DependencySource {
  readonly id: string;
  readonly path: string;
  readonly manager: string;
  readonly freshness: "current" | "stale";
  /** Why the last attempt to read this source failed. */
  readonly errorCode?: string;
}
export interface DependencyPackage {
  readonly id: string;
  readonly name: string;
  readonly version: string;
  readonly direct: boolean;
  readonly scopes: readonly string[];
  readonly origin: string;
}
export interface DependencyFinding {
  readonly id: string;
  readonly package: string;
  readonly kind: string;
  readonly current: readonly string[];
  /** The version to go to, once one is verified. */
  readonly target?: string;
  readonly advisories: readonly string[];
  readonly state: "ready" | "in progress" | "waiting" | "blocked";
  readonly reason: string;
  readonly group?: number;
  readonly run?: string;
}
export interface DependencyReport {
  /** Whose versions these are, in words. */
  readonly provenance: string;
  readonly commit: string;
  readonly observedAt: string;
  readonly stale: boolean;
  readonly packages: readonly DependencyPackage[];
  readonly findings: readonly DependencyFinding[];
}
export interface BatchPullRequest {
  readonly status: "open" | "absent" | "unknown";
  readonly number?: number;
  readonly group?: number;
  /** When its state was last known, for one that is unknown now. */
  readonly verifiedAt?: string;
  readonly href?: string;
}
export interface DependencyResults {
  readonly availability: "available" | "stale" | "unavailable";
  readonly attempt?: { readonly status: string; readonly errorCode?: string };
  readonly sources: readonly DependencySource[];
  /** By source; a source without one was never read. */
  readonly reports: Readonly<Record<string, DependencyReport>>;
  readonly batch: BatchPullRequest;
}

const WORDS =
  "router forms storage-client charts dates markdown queue-worker sync-client cache validator icons table-core dialog session-store metrics test-runner bundler css-parser image-tools mailer search-client feature-flags logger money pdf-writer websocket rate-limiter csv-reader color-utils i18n schema tokenizer diff-viewer event-bus retry crypto-utils yaml-reader tree-shaker virtual-list drag-drop".split(
    " ",
  );
const DEEP =
  "ansi-width array-chunk async-pool base-encoder byte-size call-limit deep-equal end-of-line escape-html fast-glob-lite file-uri get-caller glob-parent hash-sum inherits-lite iterator-core json-buffer key-order line-column map-obj media-types mime-lookup normalize-path object-keys once-only path-parts picomatch-lite pump-stream queue-tick random-bytes-lite readable-core regex-escape resolve-from safe-buffer-lite semver-lite signal-exit-lite source-map-lite stack-trace string-width strip-bom supports-color-lite text-table through-stream tiny-inflate to-regex type-check unicode-data uri-reader util-deprecate which-bin wrap-text yocto-queue-lite".split(
    " ",
  );

/** The same number for the same words, so that a version does not change from one visit to the next. */
const numberOf = (text: string) => [...text].reduce((sum, letter) => (sum * 31 + letter.charCodeAt(0)) % 99_991, 7);
/** The pull request of this update is in the lab's Pull requests. */
const KNOWN: Readonly<Record<string, string>> = { "ledger-app example-sync-client": "4.2.0" };
const versionOf = (name: string, seed: string) => {
  const known = KNOWN[`${seed} ${name}`];
  if (known) return known;
  const n = numberOf(name + seed);
  return `${(n % 9) + 1}.${n % 17}.${n % 23}`;
};

function packages(seed: string, manager: string, count: number): DependencyPackage[] {
  const prefix = manager === "composer" || manager === "cargo" ? "example-" : "@example/";
  const names = [
    ...WORDS.map((word) => [`${prefix}${word}`, true] as const),
    ...DEEP.map((word) => [`example-${word}`, false] as const),
    ...DEEP.map((word) => [`example-${word}-types`, false] as const),
  ];
  // Direct ones first, then what they bring along.
  const direct = Math.min(WORDS.length, Math.round(count / 4));
  return [...names.slice(0, direct), ...names.slice(WORDS.length)].slice(0, count).map(([name, isDirect]) => {
    const dev = numberOf(name) % 4 === 0;
    return {
      id: `${seed}:${name}`,
      name,
      version: versionOf(name, seed),
      direct: isDirect,
      scopes: dev ? ["development"] : numberOf(name) % 7 === 0 ? ["production", "development"] : ["production"],
      origin: "registry",
    };
  });
}

/** A finding as it is written below: its versions follow from the package's own. */
type Found = Omit<DependencyFinding, "id" | "current" | "target"> & { readonly to?: "major" | "minor" | "patch" };
function target(version: string, to: Found["to"]) {
  const [major = 0, minor = 0, patch = 0] = version.split(".").map(Number);
  return to === "major" ? `${major + 1}.0.0` : to === "minor" ? `${major}.${minor + 1}.0` : `${major}.${minor}.${patch + 1}`;
}
const findings = (seed: string, list: readonly Found[]): DependencyFinding[] =>
  list.map(({ to, ...finding }, index) => {
    const current = versionOf(finding.package, seed);
    return { ...finding, id: `${seed}:finding-${index}`, current: [current], ...(to && { target: target(current, to) }) };
  });

const COMMIT = "3f9c1a2b7d40e58c6a19f0b2d47e83c5a6b1d902";
const report = (
  seed: string,
  manager: string,
  count: number,
  found: readonly Found[],
  rest: Partial<DependencyReport> = {},
): DependencyReport => ({
  provenance: "Locked repository versions",
  commit: COMMIT,
  observedAt: "Dec 29, 2026, 06:12",
  stale: false,
  packages: packages(seed, manager, count),
  findings: findings(seed, found),
  ...rest,
});

const NO_BATCH: BatchPullRequest = { status: "absent" };
const succeeded = { status: "succeeded" };

const RESULTS: Readonly<Record<string, DependencyResults>> = {
  orbit: {
    availability: "available",
    attempt: succeeded,
    sources: [
      { id: "web", path: "apps/web", manager: "npm", freshness: "current" },
      { id: "crates", path: "crates", manager: "cargo", freshness: "current" },
      { id: "docs", path: "docs/site", manager: "npm", freshness: "stale", errorCode: "source.lockfile_unreadable" },
    ],
    reports: {
      web: report("orbit-web", "npm", 128, [
        {
          package: "@example/markdown",
          kind: "advisory",
          to: "patch",
          advisories: ["EXA-2026-0142"],
          state: "in progress",
          reason: "A long list can stop the parser. The next patch fixes it.",
          group: 18,
          run: "7f3a",
        },
        {
          package: "@example/session-store",
          kind: "advisory",
          advisories: ["EXA-2026-0127"],
          state: "blocked",
          reason: "The fixed version needs a newer runtime than this project allows.",
        },
        {
          package: "@example/bundler",
          kind: "major",
          to: "major",
          advisories: [],
          state: "waiting",
          reason: "A new major version. It waits until it is two weeks old.",
        },
        {
          package: "@example/charts",
          kind: "update",
          to: "minor",
          advisories: [],
          state: "ready",
          reason: "Compatible with every package that asks for it.",
          group: 19,
          run: "81c0",
        },
        {
          package: "@example/icons",
          kind: "update",
          to: "patch",
          advisories: [],
          state: "ready",
          reason: "Compatible with every package that asks for it.",
          group: 19,
          run: "81c0",
        },
      ]),
      crates: report("orbit-crates", "cargo", 74, [
        {
          package: "example-websocket",
          kind: "update",
          to: "minor",
          advisories: [],
          state: "ready",
          reason: "Compatible with every package that asks for it.",
          group: 20,
          run: "90ab",
        },
      ]),
      docs: report("orbit-docs", "npm", 31, [], { observedAt: "Dec 21, 2026, 06:10", stale: true }),
    },
    batch: { status: "open", number: 4902, group: 19 },
  },
  ledger: {
    availability: "available",
    attempt: succeeded,
    sources: [
      { id: "app", path: "app", manager: "composer", freshness: "current" },
      { id: "assets", path: "resources", manager: "npm", freshness: "current" },
    ],
    reports: {
      app: report("ledger-app", "composer", 63, [
        {
          package: "example-sync-client",
          kind: "update",
          to: "minor",
          advisories: [],
          state: "in progress",
          reason: "Fixes a reconnect loop after a pause.",
          group: 7,
          run: "2c51",
        },
      ]),
      assets: report("ledger-assets", "npm", 22, []),
    },
    batch: {
      status: "open",
      number: 57,
      group: 7,
      href: `?${new URLSearchParams({ panel: "mission-control", view: "pull-requests", item: "example-labs/ledger#57" })}`,
    },
  },
  atlas: {
    availability: "stale",
    attempt: { status: "failed", errorCode: "repository.clone_timeout" },
    sources: [{ id: "app", path: "apps/web", manager: "npm", freshness: "stale" }],
    reports: { app: report("atlas-app", "npm", 46, [], { observedAt: "Dec 24, 2026, 06:11", stale: true }) },
    batch: { status: "unknown", number: 1204, group: 11, verifiedAt: "Dec 24, 2026, 06:30" },
  },
  lumen: {
    availability: "available",
    attempt: succeeded,
    sources: [{ id: "app", path: "app", manager: "composer", freshness: "current" }],
    reports: { app: report("lumen-app", "composer", 38, []) },
    batch: NO_BATCH,
  },
  relay: {
    availability: "available",
    attempt: { status: "running" },
    sources: [{ id: "app", path: "service", manager: "npm", freshness: "current" }],
    reports: { app: report("relay-app", "npm", 52, []) },
    batch: NO_BATCH,
  },
};

const NOTHING: DependencyResults = { availability: "available", sources: [], reports: {}, batch: NO_BATCH };

/** Only the instances that run what was read have versions of their own: not those of a feature or a task. */
const isObserved = (instance: FleetInstance | undefined) => instance?.name === "production" || instance?.name === "dev";

/** A project's results, or those of one of its instances. */
export function dependencyResults(project: string, instance?: string): DependencyResults {
  const results = RESULTS[project] ?? NOTHING;
  if (!instance) return results;
  if (!isObserved(INSTANCES.find((entry) => entry.id === instance))) return { ...results, sources: [], reports: {} };
  return {
    ...results,
    reports: Object.fromEntries(
      Object.entries(results.reports).map(([id, entry]) => [
        id,
        { ...entry, provenance: "Installed versions on this Instance" },
      ]),
    ),
  };
}
