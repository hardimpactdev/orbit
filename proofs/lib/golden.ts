import { createHash } from "node:crypto";
import { existsSync, globSync, readFileSync, statSync } from "node:fs";
import { allVolumes, appDevices, validateStationPin, volumeConfig, volumes, type StationPin } from "./apps";
import { incus, incusAsync, members, post, scoped, settle, volumePool, type World } from "./incus";
import { appNodes, type Node, type Topology } from "./topology";

// A golden world is an enrolled world without candidates worth trusting: its
// guests and volumes are cloned, then every candidate binary is replaced while
// the clones are still stopped. Only what enrollment leaves on disk is reused,
// so everything that decides those bytes belongs in the recipe.
export const enabled = process.env.ORBIT_PROOF_GOLDEN === "1";
const DAY = 86_400_000;
export const MAX_AGE = 7 * DAY;
const tag = "user.proof-golden";
const baked = "user.proof-golden-baked";
const pinned = "user.proof-golden-station";
const snapshot = "golden";

export const inputs = [
  "proofs/lib/{world,apps,topology,golden}.ts",
  "proofs/instance/fixtures.ts",
  "crates/agent/assets/**",
  "crates/agent/src/executor/{roles,node_setup}/**",
  "crates/hub-core/src/nats_config.rs",
  "crates/core-yaml/core.yaml",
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

export type Recipe = Pick<World, "topology" | "image_fingerprint" | "station" | "cidr">;
export function recipe(w: Recipe, spec: unknown, source = digestFiles(inputs)) {
  if (!w.cidr) throw Error("a golden world needs a fixed subnet");
  return createHash("sha256")
    .update(JSON.stringify([w.topology, spec, w.image_fingerprint, w.station?.sha256 ?? null, w.cidr, source]))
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

// Every Conn merge publishes another Station, which no proof here is about. Keep
// using the one a template was baked with. An explicit pin still decides.
export function stations(w: Pick<World, "topology" | "slot">, found: Inventory): StationPin[] {
  const family = new RegExp(`^golden-${w.topology}-${w.slot ?? 0}-[0-9a-f]{12}-gateway$`);
  return found.instances
    .filter((i) => family.test(i.name) && i.config[baked] && i.config[pinned])
    .sort((a, b) => b.config[baked].localeCompare(a.config[baked]))
    .map((i) => i.config[pinned].split(":"))
    .map(([commit, sha256]) => validateStationPin(commit, sha256));
}

async function remove(old: Inventory) {
  await settle(old.instances.map((i) => incusAsync("delete", i.name, "--force")), [], "golden cleanup failed");
  await settle(
    old.volumes.map((v) => incusAsync("storage", "volume", "delete", v.pool!, v.name)),
    [],
    "golden cleanup failed",
  );
}

// Turn a freshly enrolled world into the template. Snapshots come before the
// new names, so a clone inherits the enrolled configuration and not the tags.
export async function publish(w: World) {
  const base = templateName(w);
  const pool = volumePool(w);
  const old = inventory();
  const mine = (items: Item[]) => items.filter((i) => i.name.startsWith(base + "-"));
  await remove({ instances: mine(old.instances), volumes: mine(old.volumes) });
  await settle(members(w).map((g) => incusAsync("stop", w.id + "-" + g, "--timeout", "60")));
  await settle(
    members(w).map(async (g) => {
      const name = w.id + "-" + g;
      const devices = appNodes(w).includes(g as Node) ? Object.keys(appDevices(w, g as Node)) : [];
      await incusAsync("config", "device", "remove", name, "eth0", ...devices);
      await incusAsync("snapshot", "create", name, snapshot);
      await incusAsync("config", "set", name, tag + "=" + w.golden, "user.proof=");
      await incusAsync("rename", name, base + "-" + g);
    }),
  );
  await settle(
    allVolumes(w).map(async ({ volume, node, path }) => {
      await incusAsync("storage", "volume", "snapshot", "create", pool, volume, snapshot);
      await incusAsync("storage", "volume", "set", pool, volume, tag + "=" + w.golden, "user.proof=");
      await incusAsync("storage", "volume", "rename", pool, volume, `${base}-${node}-${path}`);
    }),
  );
  await incusAsync(
    "config",
    "set",
    base + "-gateway",
    ...(w.station ? [`${pinned}=${w.station.commit}:${w.station.sha256}`] : []),
    baked + "=" + new Date().toISOString(),
  );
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
        type: "container",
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
    if (incus("config", "get", w.id + "-" + g, "volatile.base_image") !== w.image_fingerprint)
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
    if (newest.get(base.slice(0, -13)) === base && now - time(base) < MAX_AGE) return [];
    return [{ base, ...items }];
  });
}

export async function prune() {
  const sets = stale(inventory());
  for (const set of sets) await remove(set);
  return { removed: sets.map((s) => s.base) };
}
