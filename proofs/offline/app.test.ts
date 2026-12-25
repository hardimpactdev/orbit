import "./env";
import { expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { allVolumes } from "../lib/apps";
import { inputs, templateName } from "../lib/golden";
import { gate, members, nested, running, volumePool, type World } from "../lib/incus";
import { appNodes, databaseNodes, devNodes, hosts, rolesOf, spec, subnet, topologies, worlds, type Topology } from "../lib/topology";
import { enginePins, firstRoles, packagesOf } from "../lib/world";
import { catalog, SLOTS, spread } from "../run";

const app = { id: "op0123456789ab", topology: "app" } as World;

test("World B is one topology with every service on one Node and a second database Node", () => {
  expect(worlds.b).toEqual(["app"]);
  expect(members(app)).toEqual(["gateway", "dev", "app-a", "app-b", "allowed", "denied"]);
  expect(running(app)).toEqual(members(app));
  expect([nested(app), hosts(app)]).toEqual([true, true]);
  expect(devNodes(app)).toEqual(["dev"]);
  // A database server can move to app-a, and must be refused on app-b.
  expect(databaseNodes(app)).toEqual(["dev", "app-a"]);
  expect(rolesOf(app, "app-b")).toEqual(["app-prod"]);
  expect(allVolumes(app).map((v) => [v.node, v.path])).toEqual([
    ["dev", "instance-pool"],
    ["app-a", "release-pool"],
    ["app-b", "release-pool"],
  ]);
});

test("a Node enrolls with all of its roles at once, a bare one with none, a managed one later", () => {
  expect(firstRoles(app, "dev")).toEqual({ roles: ["app-dev", "database", "websocket"] });
  expect(firstRoles(app, "app-a")).toEqual({ roles: ["app-prod", "database"] });
  expect(firstRoles(app, "app-b")).toEqual({ roles: ["app-prod"] });
  const control = { ...app, topology: "control" } as World;
  expect(firstRoles(control, "node-a")).toEqual({});
  expect(firstRoles({ ...control, release: { commit: "a", sha256: "b" } }, "node-b")).toEqual({});
  // The other worlds keep the single roles they had.
  const roles = (topology: Topology) => Object.fromEntries(appNodes({ topology }).map((node) => [node, rolesOf({ topology }, node)]));
  expect(roles("control")).toEqual({ "node-a": [], "node-b": ["app-prod"] });
  expect(roles("transfer-dev")).toEqual({ "app-a": ["app-dev"], "app-b": ["app-dev"] });
  expect(roles("transfer-prod")).toEqual({ "app-a": ["app-prod"], "app-b": ["app-prod"], "app-dev": ["app-dev"] });
  for (const topology of ["control", "transfer-dev", "transfer-prod"] as const) expect(databaseNodes({ topology })).toEqual([]);
});

test("guests get what their topology names beside the common packages, each once", () => {
  for (const topology of Object.keys(topologies) as Topology[]) {
    const world = { ...app, topology } as World;
    for (const guest of members(world)) {
      const packages = packagesOf(world, guest);
      expect(new Set(packages).size).toBe(packages.length);
      for (const extra of spec(world).packages?.[guest] ?? []) expect(packages).toContain(extra);
    }
  }
  expect(packagesOf(app, "dev")).toEqual(expect.arrayContaining(["docker.io", "python3", "git", "openssh-server"]));
  expect(packagesOf(app, "denied")).toEqual(["curl", "ca-certificates"]);
  expect(packagesOf({ ...app, topology: "transfer-dev" } as World, "app-a")).not.toContain("docker.io");
});

test("three World B slots share neither subnet, template nor pool, and keep every proof", () => {
  const plan = spread({ app: catalog.app });
  expect(plan.map((lane) => lane.slot)).toEqual([0, 1, 2]);
  expect(SLOTS.app).toBe(3);
  expect(plan.flatMap((lane) => lane.proofs.map((p) => p.test)).toSorted()).toEqual(catalog.app.map((p) => p.test).toSorted());
  const own = plan.map(({ topology, slot }) => {
    const world = { ...app, topology, slot, cidr: subnet(topology, slot), golden: "a".repeat(64) } as World;
    return [world.cidr, volumePool(world), templateName(world)];
  });
  for (const column of [0, 1, 2]) expect(new Set(own.map((row) => row[column])).size).toBe(3);
  expect(own.map((row) => row[1])).toEqual(["golden-app-0", "golden-app-1", "golden-app-2"]);
});

test("the database images are the ones the Agent pins, and a new pin bakes a new world", () => {
  const pins = enginePins();
  expect(pins.map((pin) => pin.split("@")[0])).toEqual(["postgres", "mysql", "valkey/valkey"]);
  expect(new Set(pins).size).toBe(3);
  expect(() => enginePins('const POSTGRES_IMAGE: &str = "postgres:18";')).toThrow("three database engines");
  expect(inputs).toContain("crates/agent-database/src/server.rs");
  expect(inputs).toContain("proofs/fixtures/php-bridge/**");
});

test("a command waits for its first line of input, inside a container as on the Node", () => {
  const run = Bun.spawnSync([...gate, ...gate, "cat"], { stdin: Buffer.from("\n\nthe script\n") });
  expect(run.stdout.toString()).toBe("the script\n");
  // Without that line nothing starts at all.
  expect(Bun.spawnSync([...gate, "echo", "ran"], { stdin: Buffer.from("") }).stdout.toString()).toBe("");
});

test("only the gated helpers reach into a guest or into a container on one", () => {
  const files = [...new Bun.Glob("proofs/**/*.{ts,py}").scanSync()].filter((file) => !file.startsWith("proofs/offline/"));
  const reaching = files.filter((file) => /["'`]incus["'`],\s*["'`]exec["'`]|client\(\s*["'`]exec["'`]|\bincus (--\S+ )*exec\b/.test(readFileSync(file, "utf8")));
  expect(reaching.toSorted()).toEqual(["proofs/fixtures/php-bridge/php_bridge_http_fixture.py", "proofs/lib/incus.ts", "proofs/lib/instances.ts"]);
  for (const file of reaching) expect(readFileSync(file, "utf8")).toMatch(/"-T"|'-T'/);
});
