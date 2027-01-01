import "./env";
import { expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { byInstance, cadvisorGaps, lineGaps, moveGaps } from "../lib/cadvisor";
import { allVolumes } from "../lib/apps";
import { inputs, templateName } from "../lib/golden";
import { gate, members, nested, running, volumePool, type World } from "../lib/incus";
import { appNodes, databaseNodes, devNodes, hosts, rolesOf, spec, subnet, topologies, worlds, type Topology } from "../lib/topology";
import { bw, enginePins, firstRoles, metricsPins, packagesOf } from "../lib/world";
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
  // `tunnel` runs `wg` and `socat` on every Node it joins, and firewall/access joins all three.
  for (const peer of ["dev", "app-a", "app-b"] as const)
    expect(packagesOf(app, peer)).toEqual(expect.arrayContaining(["wireguard-tools", "socat"]));
  expect(packagesOf({ ...app, topology: "transfer-dev" } as World, "app-a")).not.toContain("docker.io");
});

test("four World B slots share neither subnet, template nor pool, and keep every proof", () => {
  const plan = spread({ app: catalog.app });
  expect(plan.map((lane) => lane.slot)).toEqual([0, 1, 2, 3]);
  expect(SLOTS.app).toBe(4);
  expect(plan.flatMap((lane) => lane.proofs.map((p) => p.test)).toSorted()).toEqual(catalog.app.map((p) => p.test).toSorted());
  const own = plan.map(({ topology, slot }) => {
    const world = { ...app, topology, slot, cidr: subnet(topology, slot), golden: "a".repeat(64) } as World;
    return [world.cidr, volumePool(world), templateName(world)];
  });
  for (const column of [0, 1, 2]) expect(new Set(own.map((row) => row[column])).size).toBe(4);
  expect(own.map((row) => row[1])).toEqual(["golden-app-0", "golden-app-1", "golden-app-2", "golden-app-3"]);
});

test("the database images are the ones the Agent pins, and a new pin bakes a new world", () => {
  const pins = enginePins();
  expect(pins.map((pin) => pin.split("@")[0])).toEqual(["postgres", "mysql", "valkey/valkey"]);
  expect(new Set(pins).size).toBe(3);
  expect(() => enginePins('const POSTGRES_IMAGE: &str = "postgres:18";')).toThrow("three database engines");
  expect(inputs).toContain("crates/agent-database/src/server.rs");
  expect(inputs).toContain("proofs/fixtures/php-bridge/**");
});

test("the Metrics images and the vault's CLI are pinned the same way", () => {
  const pins = metricsPins();
  expect(new Set(pins.map((pin) => pin.split("@")[0]))).toEqual(new Set(["prom/prometheus", "grafana/grafana", "prom/node-exporter", "ghcr.io/google/cadvisor"]));
  expect(() => metricsPins(['"prom/prometheus:latest"'])).toThrow("four metrics images");
  expect(spec(app).metrics).toEqual(["dev"]);
  for (const input of ["crates/ext-metrics/src/{workload,exporters}.rs", "proofs/fixtures/vault.py"]) expect(inputs).toContain(input);
  // The Hub checks the digest of what it runs there, so the path is nobody else's.
  expect(bw).toStartWith("/var/lib/proof-vault/");
});

test("a Node's cAdvisor counts only with CPU and memory of the Node, its Instance and its Docker containers", () => {
  const container = "a".repeat(64);
  const [cpu, memory] = ["container_cpu_usage_seconds_total", "container_memory_working_set_bytes"] as const;
  const groups = ["/", "/lxc.payload.orbit-instances_instance-7", `/system.slice/docker-${container}.scope`];
  const series = (names: string[], ids: string[]) => names.flatMap((__name__) => ids.map((id) => ({ __name__, id })));
  const gaps = (kept: Record<string, string>[]) => cadvisorGaps(kept, 7, container);
  expect(gaps(series([cpu, memory], groups))).toEqual([]);
  expect(gaps(series([memory], groups))).toEqual([`${cpu} of the Node`, `${cpu} of the Instance`, `${cpu} of the Docker container`]);
  // The Node and the Instance alone are two series, and still no Docker.
  expect(gaps([...series([cpu], groups.slice(0, 2)), ...series([memory], groups)])).toEqual([`${cpu} of the Docker container`]);
  const nested = `${groups[1]}/system.slice/docker-${container}.scope`;
  expect(gaps(series([cpu, memory], [...groups, nested]))).toEqual([`unexpected ${nested}`]);
  // A Process of Orbit is there with CPU and memory alone, and no other service is.
  const process = `${groups[1]}/system.slice/orbit-process-3-queue.service`;
  expect(gaps(series([cpu, memory], [...groups, process]))).toEqual([]);
  expect(gaps([...series([cpu, memory], groups), ...series(["container_spec_memory_limit_bytes"], [process])])).toEqual([`unexpected ${process}`]);
  expect(gaps(series([cpu, memory], [...groups, `${groups[1]}/system.slice/web.service`]))).toEqual([`unexpected ${groups[1]}/system.slice/web.service`]);
  expect(gaps(series([cpu, memory], ["/", `${groups[1]}0`, groups[2]!]))).toEqual([`${cpu} of the Instance`, `${memory} of the Instance`]);
});

test("an Instance's line may break only while its exporter is replaced", () => {
  const during = { from: 130, to: 170, every: 90 };
  const line = (times: number[], value = (at: number) => at) => [{ metric: {}, values: times.map((at) => [at, String(value(at))] as [number, string]) }];
  expect(lineGaps(line([0, 60, 120, 220, 280]), { ...during, counter: true })).toEqual([]);
  // The replacement took 40 seconds, which only the gap around it may add.
  expect(lineGaps(line([0, 60, 120, 260, 320]), during)).toEqual(["140 s without a sample, 130 s allowed"]);
  expect(lineGaps(line([0, 60, 120, 180, 290]), during)).toEqual(["110 s without a sample, 90 s allowed"]);
  expect(lineGaps(line([0, 100, 125, 180, 240]), during)).toEqual(["100 s without a sample, 90 s allowed"]);
  // Two series are two lines, also when one starts where the other ends.
  expect(lineGaps([...line([0, 60, 120]), ...line([180, 240])], during)).toEqual(["2 lines"]);
  expect(lineGaps([], during)).toEqual(["0 lines"]);
  expect(lineGaps(line([0, 60, 120]), during)).toEqual(["no line after the replacement"]);
  expect(lineGaps(line([180, 240]), during)).toEqual(["no line before the replacement"]);
  // Only a counter has to grow.
  const restarted = line([0, 60, 120, 180, 240], (at) => at % 180);
  expect(lineGaps(restarted, during)).toEqual([]);
  expect(lineGaps(restarted, { ...during, counter: true })).toEqual(["the counter went back from 120 to 0"]);
});

test("an Instance has moved only when its new Node measures it and its old one no longer does", () => {
  const during = { left: 130, arrived: 140, every: 90 };
  const line = (...times: number[]) => [{ metric: {}, values: times.map((at) => [at, String(at)] as [number, string]) }];
  const source = line(0, 60, 120), destination = line(170, 230, 290);
  expect(moveGaps(source, destination, { ...during, counter: true })).toEqual([]);
  // The old Node's samples answer a query over five minutes long after the move. They are not the new Node's.
  expect(moveGaps(source, [], during)).toEqual(["0 lines on the new Node"]);
  expect(moveGaps(source, line(170), during)).toEqual(["1 samples on the new Node, a rate needs 2"]);
  expect(moveGaps(source, line(100, 130), during)).toEqual(["0 samples on the new Node, a rate needs 2"]);
  expect(moveGaps(line(0, 60, 120, 180), destination, during)).toEqual(["the old Node still measures it after the move"]);
  expect(moveGaps([], destination, during)).toEqual(["0 lines on the old Node"]);
  expect(moveGaps(line(140, 150), destination, during)).toContain("no line on the old Node before the move");
  // Each Node is scraped at its own second, so up to one scrape is missing on either side.
  expect(moveGaps(source, line(330, 390), during)).toEqual(["210 s without a sample over the move, 190 s allowed"]);
  expect(moveGaps(source, line(170, 230, 330), during)).toEqual(["100 s without a sample on the new Node, 90 s allowed"]);
  // A CPU that stands still is not measured.
  const still = [{ metric: {}, values: [170, 230].map((at) => [at, "5"] as [number, string]) }];
  expect(moveGaps(source, still, during)).toEqual([]);
  expect(moveGaps(source, still, { ...during, counter: true })).toEqual(["the counter does not grow on the new Node"]);
});

test("the query of an Instance is the one the documentation gives", () => {
  const documented = readFileSync("docs/concepts/metrics.mdx", "utf8").replaceAll(/\s+/g, "");
  const asked = byInstance("cpu", [7], ["node"]).replaceAll(/\s+/g, "");
  expect(documented).toContain(asked.slice(0, asked.indexOf("andon(")));
  expect(byInstance("memory", [7, 8])).toContain("container_memory_working_set_bytes");
});

test("no proof Hub can ask the real GitHub", () => {
  const source = readFileSync("proofs/lib/world.ts", "utf8");
  // One address for every world, on its own loopback, whatever else the world adds.
  expect(source.match(/ORBIT_GITHUB_API_URL=\S+?(?=["`\n])/g)).toEqual(["ORBIT_GITHUB_API_URL=http://127.0.0.1:8099"]);
  expect(source).toContain("ORBIT_LISTEN=0.0.0.0:8080\n${github}\n");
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
