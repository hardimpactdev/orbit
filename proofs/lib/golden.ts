import { createHash } from "node:crypto";
import { globSync, readFileSync, statSync } from "node:fs";
import { allVolumes, appDevices, validateConnServerPin, volumeConfig, volumes, type ConnServerPin } from "./apps";
import {
  incus,
  incusAsync,
  isMachine,
  members,
  post,
  project,
  running,
  scoped,
  settle,
  poolFolder,
  sharedPool,
  volumePool,
  type World,
} from "./incus";
import { appNodes, topologies, type Node, type Topology } from "./topology";

// A golden world is an enrolled world without candidates worth trusting: its
// guests and volumes are cloned, then every candidate binary is replaced while
// the clones are still stopped. Only what enrollment leaves on disk is reused,
// so everything that decides those bytes belongs in the recipe.
export const enabled = process.env.ORBIT_PROOF_GOLDEN === "1";
const DAY = 86_400_000;
export const MAX_AGE = 7 * DAY;

// Templates outlive every run, so they must never land among a host's own instances.
// Pruning deletes them again, with or without the setting that makes a run use them.
export function checkHost(on = enabled, name = project, pool = sharedPool, requirePool = true) {
  if (!on) return;
  if (name === "default") throw Error("golden worlds need their own Incus project, set ORBIT_PROOF_PROJECT");
  if (poolFolder) throw Error("golden worlds shift their volumes, which a host with ORBIT_PROOF_POOL_FOLDER cannot");
  if (requirePool && !pool) throw Error("golden worlds need ORBIT_PROOF_POOL");
}

const tag = "user.proof-golden";
const baked = "user.proof-golden-baked";
const pinned = "user.proof-golden-conn-server";
const snapshot = "golden";

export const inputs = [
  "proofs/lib/{world,apps,topology,golden,warm,fixture}.ts",
  "proofs/fixtures/php-bridge/**",
  "proofs/instance/fixtures.ts",
  "crates/agent/assets/**",
  "crates/agent/src/executor/{roles,node_setup}/**",
  "crates/hub-core/src/nats_config.rs",
  "crates/core-yaml/core.yaml",
  "crates/agent-database/src/server.rs",
  "crates/ext-metrics/src/{workload,exporters}.rs",
  "proofs/fixtures/vault.py",
  "crates/*/database/migrations/**",
];

export function digestFiles(patterns: string[], cwd = ".") {
  const total = createHash("sha256");
  for (const pattern of patterns) {
    const files = globSync(pattern, { cwd })
      .filter((file) => statSync(cwd + "/" + file).isFile())
      .sort();
    if (!files.length) throw Error("golden recipe input is missing: " + pattern);
    for (const file of files) {
      const sum = createHash("sha256").update(readFileSync(cwd + "/" + file)).digest("hex");
      total.update(`${file}\0${sum}\n`);
    }
  }
  return total.digest("hex");
}

export type Recipe = Pick<World, "topology" | "image_fingerprint" | "machine_fingerprint" | "connServer" | "cidr">;
export function recipe(w: Recipe, spec: unknown, source = digestFiles(inputs)) {
  if (!w.cidr) throw Error("a golden world needs a fixed subnet");
  return createHash("sha256")
    .update(
      JSON.stringify([
        w.topology,
        spec,
        w.image_fingerprint,
        w.machine_fingerprint ?? null,
        w.connServer?.sha256 ?? null,
        w.cidr,
        source,
      ]),
    )
    .digest("hex");
}

export function templateName(w: { topology: Topology; slot?: number; golden?: string }) {
  if (!/^[0-9a-f]{64}$/.test(w.golden ?? "")) throw Error("invalid golden recipe key");
  return `golden-${w.topology}-${w.slot ?? 0}-${w.golden!.slice(0, 12)}`;
}

type Item = { name: string; created_at?: string; config: Record<string, string>; pool?: string };
export type Inventory = { instances: Item[]; volumes: Item[] };
export function inventory(run = incus): Inventory {
  const read = (path: string) => {
    const rows = JSON.parse(run("query", scoped(path + "?recursion=1"))) as Item[];
    if (rows.some((r) => !r?.name || !r.config)) throw Error("incomplete golden inventory");
    return rows.filter((r) => r.name.startsWith("golden-"));
  };
  return {
    instances: read("/1.0/instances"),
    volumes: read("/1.0/storage-pools").flatMap(({ name: pool }) =>
      read(`/1.0/storage-pools/${pool}/volumes/custom`).map((v) => ({ ...v, pool })),
    ),
  };
}

// The marker is written last. Without it, or with any part missing, the
// template is an interrupted bake and is never cloned.
export function complete(w: World, found: Inventory, now = Date.now()) {
  const base = templateName(w);
  const owned = (items: Item[], name: string) => items.find((i) => i.name === name && i.config[tag] === w.golden);
  const guests = members(w).map((g) => owned(found.instances, base + "-" + g));
  const disks = allVolumes(w).map((v) => owned(found.volumes, `${base}-${v.node}-${v.path}`));
  const age = now - Date.parse(guests[members(w).indexOf("gateway")]?.config[baked] ?? "");
  return [...guests, ...disks].every(Boolean) && age >= 0 && age < MAX_AGE;
}

// Every Conn merge publishes another Conn Server, which no proof here is about. Keep
// using the one a template was baked with. An explicit pin still decides.
export function connServers(w: Pick<World, "topology" | "slot">, found: Inventory): ConnServerPin[] {
  const family = new RegExp(`^golden-${w.topology}-${w.slot ?? 0}-[0-9a-f]{12}-gateway$`);
  return found.instances
    .filter((i) => family.test(i.name) && i.config[baked] && i.config[pinned])
    .sort((a, b) => b.config[baked].localeCompare(a.config[baked]))
    .map((i) => i.config[pinned].split(":"))
    .map(([commit, sha256]) => validateConnServerPin(commit, sha256));
}

type Run = (...args: string[]) => Promise<string>;
async function remove(old: Inventory, run: Run = incusAsync) {
  await settle(old.instances.map((i) => run("delete", i.name, "--force")), [], "golden cleanup failed");
  await settle(
    old.volumes.map((v) => run("storage", "volume", "delete", v.pool!, v.name)),
    [],
    "golden cleanup failed",
  );
}

// Everything else baked for this topology and slot. The caller holds the slot's only
// subnet, so no other run can be cloning or baking any of it.
export function superseded(found: Inventory, base: string): Inventory {
  const family = base.slice(0, -12);
  const old = (items: Item[]) =>
    items.filter((i) => {
      const key = i.name.slice(family.length);
      return i.name.startsWith(family) && /^[0-9a-f]{12}-/.test(key) && !i.name.startsWith(base + "-") && i.config[tag];
    });
  return { instances: old(found.instances), volumes: old(found.volumes) };
}

// After a rename, Incus refreshes the DNS of every bridge on the host. It reports a failure
// when another world deletes its bridge meanwhile, although the guest has its new name by
// then. The tag that is cleared next makes Incus write what it skipped.
async function rename(run: Run, from: string, to: string) {
  try {
    await run("rename", from, to);
  } catch (error) {
    if (!/for dnsmasq update: Network not found/.test(String(error))) throw error;
    await run("config", "show", to);
  }
}

// Turn a freshly enrolled world into the template. Snapshots come before the
// new names, so a clone inherits the enrolled configuration and not the tags.
// The world's own tag goes last. A failure before that leaves every part either to
// `down`, by its old name and owner, or to pruning, by its new name and golden tag.
export async function publish(w: World, run: Run = incusAsync, found = inventory()) {
  const base = templateName(w);
  const pool = volumePool(w);
  const mine = (items: Item[]) => items.filter((i) => i.name.startsWith(base + "-"));
  await remove({ instances: mine(found.instances), volumes: mine(found.volumes) }, run);
  await settle(running(w).map((g) => run("stop", w.id + "-" + g, "--timeout", "60")));
  await settle(
    members(w).map(async (g) => {
      const name = w.id + "-" + g;
      const devices = appNodes(w).includes(g as Node) ? Object.keys(appDevices(w, g as Node)) : [];
      await run("config", "device", "remove", name, "eth0", ...devices);
      await run("snapshot", "create", name, snapshot);
      await run("config", "set", name, tag + "=" + w.golden);
      await rename(run, name, base + "-" + g);
      await run("config", "set", base + "-" + g, "user.proof=");
    }),
  );
  await settle(
    allVolumes(w).map(async ({ volume, node, path }) => {
      const kept = `${base}-${node}-${path}`;
      await run("storage", "volume", "snapshot", "create", pool, volume, snapshot);
      await run("storage", "volume", "set", pool, volume, tag + "=" + w.golden);
      await run("storage", "volume", "rename", pool, volume, kept);
      await run("storage", "volume", "set", pool, kept, "user.proof=");
    }),
  );
  await run(
    "config",
    "set",
    base + "-gateway",
    ...(w.connServer ? [`${pinned}=${w.connServer.commit}:${w.connServer.sha256}`] : []),
    baked + "=" + new Date().toISOString(),
  );
  await remove(superseded(found, base), run);
}

// Copy-on-write clones, tagged with their owner by the same call that makes them.
export async function clone(w: World) {
  const base = templateName(w);
  const from = (name: string) => ({ type: "copy", source: name + "/" + snapshot, instance_only: true });
  const pool = volumePool(w);
  await settle(
    allVolumes(w).map(({ volume, node, path }) =>
      post(`/1.0/storage-pools/${pool}/volumes/custom`, {
        name: volume,
        type: "custom",
        content_type: "filesystem",
        config: volumeConfig(w),
        source: { type: "copy", pool, name: `${base}-${node}-${path}/${snapshot}`, volume_only: true },
      }),
    ),
  );
  await settle(
    members(w).map((g) =>
      post("/1.0/instances", {
        name: w.id + "-" + g,
        type: isMachine(w, g) ? "virtual-machine" : "container",
        profiles: [],
        config: { "user.proof": w.id },
        devices: {
          eth0: { type: "nic", name: "eth0", network: w.id, "ipv4.address": w.ips[g] },
          ...(volumes(w, g as Node).length ? appDevices(w, g as Node) : {}),
        },
        source: from(base + "-" + g),
      }),
    ),
  );
  for (const g of members(w))
    if (
      incus("config", "get", w.id + "-" + g, "volatile.base_image") !==
      (isMachine(w, g) ? w.machine_fingerprint : w.image_fingerprint)
    )
      throw Error(g + " base image mismatch");
}

// Templates another run may still be baking are left alone for an hour.
export function stale(found: Inventory, now = Date.now()) {
  const sets = new Map<string, { instances: Item[]; volumes: Item[] }>();
  for (const kind of ["instances", "volumes"] as const)
    for (const item of found[kind]) {
      const base = /^golden-[a-z-]+-\d-[0-9a-f]{12}(?=-)/.exec(item.name)?.[0];
      if (!base || !item.config[tag]) continue;
      if (!sets.has(base)) sets.set(base, { instances: [], volumes: [] });
      sets.get(base)![kind].push(item);
    }
  const time = (base: string) =>
    Date.parse(sets.get(base)!.instances.find((i) => i.config[baked])?.config[baked] ?? "") || 0;
  const newest = new Map<string, string>();
  for (const base of sets.keys()) {
    const family = base.slice(0, -13);
    if (time(base) > (newest.has(family) ? time(newest.get(family)!) : 0)) newest.set(family, base);
  }
  return [...sets].flatMap(([base, items]) => {
    const created = Math.max(
      ...[...items.instances, ...items.volumes].map((i) => Date.parse(i.created_at ?? "") || 0),
    );
    if (!time(base) && now - created < DAY / 24) return [];
    // No run can ask for a topology that is gone.
    if (!Object.hasOwn(topologies, base.slice("golden-".length, -15))) return [{ base, ...items }];
    if (newest.get(base.slice(0, -13)) === base && now - time(base) < MAX_AGE) return [];
    return [{ base, ...items }];
  });
}

export async function prune() {
  const sets = stale(inventory());
  for (const set of sets) await remove(set);
  return { removed: sets.map((s) => s.base) };
}
