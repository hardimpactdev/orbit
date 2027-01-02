import { readFileSync, existsSync, renameSync, unlinkSync, writeFileSync } from "node:fs";
import { randomBytes, createHash } from "node:crypto";
import {
  boot,
  client,
  command,
  commandAsync,
  exec,
  execAsync,
  guestStep,
  isMachine,
  members,
  nested,
  running,
  incus,
  incusAsync,
  installPackages,
  poolOf,
  project,
  readWorld,
  scoped,
  script,
  settle,
  sharedPool,
  until,
  volumePool,
  type Guest,
  type World,
} from "./incus";
import { bin, hash, sha, verifiedBuild } from "./candidates";
import {
  allVolumes,
  attachPool,
  createPool,
  installedConnServer,
  maskApparmor,
  nestedSetting,
  prepareApp,
  resolveConnServer,
  stageConnServer,
} from "./apps";
import { api, get, observe, Events, uuid } from "./api";
import { phpPackages } from "./fixture";
import * as golden from "./golden";
import { natsServer } from "./nats";
import { originRepository, originServer } from "../instance/fixtures";
import { warmNodes } from "./warm";
import { appNodes, databaseNodes, devNodes, hosts, rolesOf, spec, subnet, type Node, type Topology } from "./topology";

const runtime = "/opt/orbit-runtime/current/bin";
const agent = "/opt/orbit-agent/current/bin";
export const root = "/opt/orbit-hub";
const hubDir = (w: World) => (w.release ? root + "/current/bin" : runtime);
const services = (w: World) =>
  [
    ...([["orbit-hub", hubDir(w)], ["orbit-bus", runtime]] as const).map(([service, dir]) => ["gateway", service, dir] as const),
    ...appNodes(w).map((node) => [node, "orbit-agent", agent] as const),
  ] as const;
export function verifyProcess(expected: string, before: string, after: string, hashes: string[]) {
  if (
    !/^[1-9]\d*$/.test(before) ||
    before !== after ||
    !/^[0-9a-f]{64}$/.test(expected) ||
    hashes.length !== 3 ||
    hashes.some((h) => h !== expected)
  )
    throw Error(
      `service identity or candidate hash mismatch: PID ${before} -> ${after}, expected ${expected}, observed ${hashes.join(", ")}`,
    );
}

export function identityDigest(w: World, processes: unknown) {
  return createHash("sha256")
    .update(
      JSON.stringify([
        w.build_sha,
        w.image_fingerprint,
        processes,
        w.id,
        w.topology,
        w.commits,
        w.ips,
        w.release,
        w.golden,
        w.machine_fingerprint,
      ]),
    )
    .digest("hex");
}

export async function attest(w: World) {
  if (sha() !== w.build_sha) throw Error("checkout changed");
  const processes = await settle(
    services(w).map(async ([guest, service, dir]) => {
      const pid = () => execAsync(w, guest, ["systemctl", "show", service, "-p", "MainPID", "--value"]);
      const before = await pid();
      if (!/^[1-9]\d*$/.test(before)) throw Error(service + " absent");
      const [host, inside] = await Promise.all([
        commandAsync(["sha256sum", bin + "/" + service], "candidate hash"),
        execAsync(w, guest, ["sha256sum", `${dir}/${service}`, `/proc/${before}/exe`]),
      ]);
      const [candidate, staged, running] = (host + "\n" + inside).split("\n").map((line) => line.split(" ")[0]);
      verifyProcess(w.candidates[service], before, await pid(), [candidate, staged, running]);
      return { guest, service, pid: Number(before), staged, sha256: running };
    }),
    [],
    "attestation failed",
  );
  const digest = identityDigest(w, processes);
  const memory_bytes = Object.fromEntries(
    await settle(
      running(w).map(async (g) => {
        const state = JSON.parse(
          await incusAsync("query", scoped("/1.0/instances/" + w.id + "-" + g + "/state")),
        );
        const usage = state.memory.usage;
        if (!Number.isSafeInteger(usage) || usage <= 0) throw Error("missing memory measurement");
        return [g, usage] as const;
      }),
    ),
  );
  return { build_sha: w.build_sha, processes, digest, memory_bytes };
}

// Keep the initial managed install separate from the raw upload. Only the
// native updater creates B's version directory and switches current.
export function layout(w: Pick<World, "build_sha" | "release" | "candidates">) {
  const b = w.release!;
  const a = w.build_sha.slice(0, 12);
  const upload = root + "/artifacts/" + b.commit;
  const version = JSON.stringify({ commit: w.build_sha, sha256: w.candidates["orbit-hub"] });
  return {
    upload,
    initial: `${root}/${a}/bin/orbit-hub`,
    current: { path: root + "/current", target: a },
    texts: { [`${root}/${a}/release.json`]: version + "\n", [upload + "/sha256"]: b.sha256 },
  };
}

// Incus writes into a stopped guest's root as readily as a running one. A cold
// world stages the Hub and lets enrollment install the Agents. A clone also
// gets its Agents replaced, before anything in it can run an older candidate.
async function stageCandidates(w: World, guests: readonly Guest[]) {
  const push = (guest: Guest, source: string, target: string) =>
    commandAsync(
      client("file", "push", "--quiet", "--create-dirs", "--mode", "0755", source, w.id + "-" + guest + target),
      guest + " candidate push",
    );
  await settle(
    guests.map(async (guest) => {
      if (guest !== "gateway") return void (await push(guest, bin + "/orbit-agent", agent + "/orbit-agent"));
      const nats = natsServer();
      const managed = w.release && layout(w);
      await push(guest, bin + "/orbit-hub", managed ? managed.initial : runtime + "/orbit-hub");
      await push(guest, bin + "/orbit-agent", "/opt/orbit-agent/candidate/bin/orbit-agent");
      await push(guest, nats, runtime + "/nats-server");
      await push(guest, bin + "/orbit-bus", runtime + "/orbit-bus");
      if (!managed) return;
      await push(guest, bin + "/orbit-hub-b", managed.upload + "/orbit-hub");
      const name = w.id + "-gateway";
      for (const [path, text] of Object.entries(managed.texts))
        await commandAsync(
          client("file", "push", "--quiet", "--mode", "0644", "-", name + path),
          "release layout",
          30,
          text,
        );
      const { path, target } = managed.current;
      await incusAsync("file", "create", "--type=symlink", name + path, target);
    }),
  );
}

// Where every Hub looks for GitHub, so that none can reach the real one. Nothing listens
// there until a proof starts proofs/fixtures/outside.py or github_app.py. A managed Hub
// also publishes its own downloads.
const github = "ORBIT_GITHUB_API_URL=http://127.0.0.1:8099";
const external = (ip: string) => `ORBIT_HUB_RELEASE_URL=https://${ip}:8445
ORBIT_TRUSTED_PROXIES=127.0.0.1`;

// The Vault extension runs a Bitwarden CLI only when it has the digest its host pinned. A proof
// puts proofs/fixtures/vault.py there, and the pin is what refuses anything else.
export const bw = "/var/lib/proof-vault/bw";
const vault = () => `ORBIT_BW_PATH=${bw}
ORBIT_BW_SHA256=${hash("proofs/fixtures/vault.py")}`;

// The message bus beside NATS, as a real Hub host runs it. Each start makes the server a new config with a key of its own,
// which only root reads and which is only ever in memory: no golden template keeps one. A start before the Hub migrated the
// database is refused, and systemd tries again.
const busConfig = "/run/orbit-bus/bus.json";
export const bus = {
  config: (hub: string) => `#!/bin/sh
set -eu
umask 077
set -a
. /etc/orbit/hub.env
set +a
${hub}/orbit-hub bus-config >${busConfig}.new 2>/dev/null || { code=$?; rm -f ${busConfig}.new; echo "orbit-hub bus-config failed (exit $code)" >&2; exit 1; }
mv -f ${busConfig}.new ${busConfig}
`,
  unit: (source = readFileSync("crates/agent/assets/systemd/orbit-bus.service", "utf8")) =>
    source
      .replaceAll("{{prefix}}", "orbit")
      .replaceAll("{{binary}}", runtime + "/orbit-bus")
      .replaceAll("{{config}}", busConfig) +
    `
[Service]
RuntimeDirectory=orbit-bus
RuntimeDirectoryMode=0700
ExecStartPre=+/bin/sh /etc/orbit/bus-config
`,
  // Once the Hub answers, its database knows the bus role.
  start: (hub: string) => `
cat >/etc/orbit/bus-config <<'SH'
${bus.config(hub)}SH
cat >/etc/systemd/system/orbit-bus.service <<'UNIT'
${bus.unit()}UNIT
systemctl daemon-reload
systemctl enable --now orbit-bus
`,
};

// The Hub is on the bus and can use it. It names none while it cannot.
export const busUsable = (realtime: any) => !!realtime?.bus?.endpoints?.length && !!realtime.bus.root;

async function configure(w: World, cidr: string) {
  const hub = hubDir(w);
  const unit = readFileSync("crates/agent/assets/systemd/nats-server.service", "utf8");
  const managed = !!w.release;
  const ip = w.ips.gateway;
  script(
    w,
    "gateway",
    `
install -d ${runtime} /opt/orbit-agent/candidate/bin /etc/orbit/ssh /var/lib/orbit
useradd --system --user-group --home-dir /var/lib/nats --shell /usr/sbin/nologin nats
install -d -o nats -g nats -m0700 /var/lib/nats
install -d -o root -g nats -m0750 /etc/nats
ln -s candidate /opt/orbit-agent/current
ssh-keygen -q -t ed25519 -N '' -f /etc/orbit/ssh/hub
`,
  );
  await stageCandidates(w, ["gateway"]);
  const pub = exec(w, "gateway", ["cat", "/etc/orbit/ssh/hub.pub"]);
  // A managed Hub can adopt its own host, and a proof can enroll the plain peer.
  // Both admit the Hub's key as well.
  for (const node of [...appNodes(w), ...(managed ? (["gateway", "denied"] as const) : [])]) {
    script(w, node, "install -d -m700 /root/.ssh; ssh-keygen -A; systemctl enable --now ssh");
    exec(w, node, ["tee", "/root/.ssh/authorized_keys"], pub + "\n");
  }
  script(
    w,
    "gateway",
    `
umask 077
cat >/etc/orbit/hub.env <<ENV
APP_KEY=base64:$(openssl rand -base64 32)
ORBIT_NATS_SEED=base64:$(openssl rand -base64 32)
ORBIT_DB=/var/lib/orbit/hub.db
ORBIT_DOMAIN_SUFFIX=test
ORBIT_LISTEN=0.0.0.0:8080
${github}
${managed ? external(ip) : vault()}
ORBIT_NATS_URL=nats://127.0.0.1:4222
ORBIT_AGENT_NATS_URL=nats://${ip}:4222
ORBIT_HUB_URL=http://${ip}:8080
ORBIT_SUBJECT_PREFIX=orbit
ORBIT_SERVING_NODE=gateway
ORBIT_SERVING_ADDRESS=${ip}
ORBIT_WIREGUARD_CIDR=${cidr}
ORBIT_REALTIME_URL=wss://${ip}:8443
ORBIT_NATS_WS_PEM=/etc/nats/ws.pem
ENV
set -a
source /etc/orbit/hub.env
set +a
echo '${managed ? "server_name: proof-hub\n" : ""}listen: 0.0.0.0:4222
jetstream { store_dir: "/var/lib/nats" }
${managed ? "http: 127.0.0.1:8222" : ""}
include "nats-auth.conf"' >/etc/nats/nats.conf
${hub}/orbit-hub nats-config >/etc/nats/nats-auth.conf
${managed ? `echo 'max_connections: 43210' >>/etc/nats/nats-auth.conf` : ""}
chown root:nats /etc/nats/{nats.conf,nats-auth.conf,ws.pem}
chmod 0640 /etc/nats/{nats.conf,nats-auth.conf,ws.pem}
umask 022
sed -e 's|{{binary}}|${runtime}/nats-server|' -e 's|{{config}}|/etc/nats/nats.conf|' >/etc/systemd/system/nats-server.service <<'UNIT'
${unit}
UNIT
cat >/etc/systemd/system/orbit-hub.service <<UNIT
[Unit]
After=nats-server.service
Wants=nats-server.service
[Service]
EnvironmentFile=/etc/orbit/hub.env
${managed ? "EnvironmentFile=-/opt/orbit-hub/current/proof.env" : ""}
ExecStart=${hub}/orbit-hub
Restart=on-failure
RestartSec=2
[Install]
WantedBy=multi-user.target
UNIT
cat >/etc/systemd/system/events.service <<UNIT
[Unit]
After=nats-server.service
[Service]
ExecStart=/usr/bin/socat TCP4-LISTEN:8444,reuseaddr,fork TCP4:${ip}:8443
[Install]
WantedBy=multi-user.target
UNIT
systemctl enable --now nats-server orbit-hub events
`,
    120,
  );
}

async function ready(w: World, enrolled: boolean) {
  await until("Hub readiness", 90, () => busUsable(get(w, "/realtime")), true);
  if (enrolled)
    for (const name of appNodes(w))
      await until(name + " online", 120, () => {
        const node = get(w, "/nodes/" + name);
        return (
          node.online === true &&
          rolesOf(w, name).every((role) => node.roles.some((r: any) => r.role === role && r.status === "active"))
        );
      });
}

// Guest roots and app volumes are one state. Stop every writer, move them all,
// then start. A guest root alone cannot rewind the pools mounted inside it.
export async function disks(
  w: World,
  restore: boolean,
  run: (...args: string[]) => Promise<string> = incusAsync,
  started = true,
) {
  const names = members(w).map((g) => w.id + "-" + g);
  // A proof that starts a machine stops it again, so there is never one to stop here.
  const booted = running(w).map((g) => w.id + "-" + g);
  const disks = allVolumes(w).map((v) => v.volume);
  const pool = volumePool(w);
  const all = <T>(work: Promise<T>[]) => settle(work, [], restore ? "world reset failed" : "snapshot failed");
  // Verify every owner before stopping anything, including after a saved
  // state file has outlived its original instances.
  const owners = await all([
    ...names.map((n) => run("config", "get", n, "user.proof")),
    ...disks.map((v) => run("storage", "volume", "get", pool, v, "user.proof")),
  ]);
  if (owners.some((owner) => owner !== w.id)) throw Error("guest ownership mismatch");
  if (started) await all(booted.map((n) => run("stop", n, ...(restore ? ["--force"] : ["--timeout", "60"]))));
  const verb = restore ? "restore" : "create";
  await all([
    ...names.map((n) => run("snapshot", verb, n, "enrolled")),
    ...disks.map((v) => run("storage", "volume", "snapshot", verb, pool, v, "enrolled")),
  ]);
  await all(running(w).map((g) => boot(w, g, 90, run)));
}

export function forwardDropped(run = command) {
  try {
    return run(["sudo", "-n", "iptables", "-w", "5", "-S", "FORWARD"]).split("\n").includes("-P FORWARD DROP");
  } catch {
    return false;
  }
}

// Docker can leave the hosted runner's iptables FORWARD policy at DROP.
// Incus's own nftables accept does not override a drop in another base chain.
// Keep the policy intact and only admit this bridge's peers, APT and replies.
export function runnerForwarding(id: string, add: boolean, run = command) {
  const tool = ["sudo", "-n", "iptables", "-w", "5"];
  const rules = run([...tool, "-S", "FORWARD"])
    .replaceAll('"', "")
    .split("\n");
  if (add && !rules.includes("-P FORWARD DROP")) return;
  for (const [label, match] of [
    ["peers", ["-i", id, "-o", id]],
    ["apt", ["-i", id, "-p", "tcp", "-m", "multiport", "--dports", "80,443"]],
    ["replies", ["-o", id, "-m", "conntrack", "--ctstate", "ESTABLISHED,RELATED"]],
  ] as const) {
    const tag = id + "-" + label;
    const present = rules.some((line) => (line + " ").includes(" --comment " + tag + " "));
    if (add === present) continue;
    const owner = ["-m", "comment", "--comment", tag];
    run([...tool, add ? "-I" : "-D", "FORWARD", ...match, ...owner, "-j", "ACCEPT"]);
  }
}

// A Node enrolls with every role it has here. A managed world adds its roles later, on every
// Node at once.
export function firstRoles(w: Pick<World, "topology" | "release">, name: Node) {
  const roles = rolesOf(w, name);
  return roles.length && !w.release ? { roles } : {};
}

function admitNode(w: World, name: Node): string {
  const fingerprint = exec(w, name, ["ssh-keygen", "-lf", "/etc/ssh/ssh_host_ed25519_key.pub"]).split(
    " ",
  )[1];
  const host = w.ips[name];
  console.error("Enrolling", name);
  const reply = api(w, "/nodes", "POST", {
    name,
    ...firstRoles(w, name),
    host,
    wireguard_ip: host,
    ssh_host_fingerprint: fingerprint,
    ssh_user: "root",
    ssh_key: "hub",
  });
  if (reply.status !== 202) throw Error(`${name} enrollment: ${reply.status} ${reply.code}`);
  return reply.data?.id;
}

async function waitForNode(w: World, id: string, remaining: number) {
  const { op } = await observe(id, new Events(), () => get(w, "/operations/" + id), remaining);
  return op;
}

export async function enroll(w: World, admit = admitNode, wait = waitForNode) {
  const started = new Map<string, { name: Node; deadline: number }>();
  const errors: unknown[] = [];
  // api() blocks. Finish both admissions before polling either Operation.
  for (const name of appNodes(w)) {
    try {
      const deadline = performance.now() + (nested(w) ? 1200000 : 660000);
      const id = admit(w, name);
      if (!uuid.test(id) || started.has(id)) throw Error(name + " invalid enrollment ID");
      started.set(id, { name, deadline });
    } catch (error) {
      errors.push(error);
    }
  }
  await settle(
    Array.from(started, async ([id, { name, deadline }]) => {
      const op = await wait(w, id, deadline - performance.now());
      if (op.node !== name || op.kind !== "node.add" || op.status !== "succeeded")
        throw Error(`${name} enrollment ${id} failed: ${op.error_code} ${op.error ?? ""}`);
    }),
    errors,
  );
}

async function timed<T>(w: World, phase: string, work: () => T | Promise<T>): Promise<T> {
  const start = performance.now();
  try {
    return await work();
  } finally {
    const ms = Math.round(performance.now() - start);
    (w.phases ??= {})[phase] = ms;
    console.error(`${phase}: ${(ms / 1000).toFixed(1)}s`);
  }
}

function createNetwork(w: World) {
  const address = w.cidr ?? "auto";
  // The bridge is what claims a slot, and with it the slot's template and Btrfs pool.
  const claimed = () => {
    if (!w.cidr) return;
    const networks: any[] = JSON.parse(incus("query", "/1.0/networks?recursion=1"));
    if (networks.some((n) => n.name !== w.id && n.config?.["ipv4.address"] === w.cidr))
      throw Error(`${w.cidr} is in use by another world, pass a free --slot`);
  };
  claimed();
  incus(
    "network",
    "create",
    w.id,
    "ipv4.address=" + address,
    "ipv4.nat=true",
    "ipv6.address=none",
    "user.proof=" + w.id,
  );
  // Incus takes the same address twice. Two worlds that both saw it free both stop here.
  claimed();
  const bridge = incus("network", "get", w.id, "ipv4.address");
  if (!/^10\.\d+\.\d+\.1\/24$/.test(bridge)) throw Error("unexpected bridge range");
  if (w.runner_forwarding) runnerForwarding(w.id, true);
  members(w).forEach((g, i) => (w.ips[g] = bridge.slice(0, -4) + (11 + i)));
  w.WORLD_API_URL = `http://${w.ips.gateway}:8080/api/v1`;
}

// A machine's disk is a block device, which must stay off the shared ZFS pool. Nothing on it
// outlives a host crash, so its flushes are dropped. Incus takes one option per flag.
export const machineDisk = ["--vm", "-d", "root,size=8GiB", "-d", "root,io.cache=unsafe"];

async function createGuests(w: World) {
  if (nested(w)) createPool(w);
  else if (!w.pool) incus("storage", "create", w.id, "dir", "user.proof=" + w.id);
  const { memory: limits, swap } = spec(w);
  // At most six guests, one subprocess per guest. Pool and bridge creation
  // precede the fan-out.
  const guests = members(w).map(async (g) => {
    console.error("Creating", g);
    const name = w.id + "-" + g;
    const machine = isMachine(w, g);
    await guestStep(
      g,
      "init",
      client(
        "init",
        machine ? "local:proof-machine" : "local:proof-base",
        name,
        "--no-profiles",
        ...(machine ? machineDisk : []),
        "-s",
        machine ? volumePool(w) : poolOf(w),
        "-c",
        "user.proof=" + w.id,
        "-c",
        machine ? "security.secureboot=false" : "security.nesting=true",
        "-c",
        "limits.memory=" + limits[g] + "MiB",
        ...(swap?.[g] ? ["-c", "limits.memory.swap=" + swap[g] + "MiB"] : []),
      ),
      240,
    );
    if (incus("config", "get", name, "volatile.base_image") !== imageOf(w, g))
      throw Error(g + " base image mismatch");
    incus(
      "config",
      "device",
      "add",
      name,
      "eth0",
      "nic",
      "network=" + w.id,
      "name=eth0",
      "ipv4.address=" + w.ips[g],
    );
    const app = nested(w) && appNodes(w).find((n) => n === g);
    if (app) await attachPool(w, app);
    await boot(w, g, machine ? 180 : 90);
    if (app) prepareApp(w, app);
    const packages = packagesOf(w, g);
    if (packages.length) {
      console.error("Installing packages on", g);
      await installPackages(w, g, packages);
    }
    if (machine) await prepareMachine(w, g);
  });
  await settle(guests);
}

const imageOf = (w: World, g: Guest) => (isMachine(w, g) ? w.machine_fingerprint : w.image_fingerprint);

export const packagesOf = (w: World, g: Guest) => [
  ...new Set([...commonPackages(w, g), ...(spec(w).packages?.[g] ?? [])]),
];
function commonPackages(w: World, g: Guest): string[] {
  const inside = nested(w);
  const { managed } = spec(w);
  if (g === "gateway")
    return [
      "curl",
      "openssh-client",
      "openssl",
      "socat",
      ...(managed ? ["jq", "openssh-server", "nftables", "python3"] : []),
      ...(hosts(w) ? ["git", "apache2"] : []),
    ];
  if (g === "machine") return ["openssh-server", "curl", "ca-certificates", "btrfs-progs", "incus-base", "incus-client"];
  if (g === "denied") return managed ? ["openssh-server", "wireguard-tools", "curl", "python3"] : [];
  if (g === "allowed") return inside ? ["curl", "ca-certificates"] : [];
  return [
    "openssh-server",
    "nftables",
    "socat",
    ...(inside ? ["curl", "ca-certificates", "git"] : []),
    ...(managed ? ["wireguard-tools", "iproute2", "docker.io", "btrfs-progs", "zstd", "python3"] : []),
    // The ingress role's cache, the key tool every signed apt repository needs, and the one
    // static binary a proof's own container image holds.
    ...(managed ? ["varnish", "varnish-modules", "gnupg", "busybox-static"] : []),
  ];
}

// The machine holds one small Incus pool in a loop file, the only kind an Agent grows.
async function prepareMachine(w: World, g: Guest) {
  script(
    w,
    g,
    `
systemctl enable --now ssh
incus admin waitready --timeout 60
incus storage create proof-pool btrfs size=1GiB
`,
    120,
  );
  await incusAsync("stop", w.id + "-" + g, "--timeout", "60");
}

// Everything a golden template keeps: packages, keys, configuration and enrollment.
async function enrolledWorld(w: World) {
  await timed(w, "guests", () => createGuests(w));
  if (hosts(w)) {
    await originServer(w);
    for (const node of devNodes(w)) stageConnServer(w, node);
  }
  console.error("Configuring Hub, NATS and the message bus");
  // A managed world keeps its bridge a small part of the WireGuard network, so that a
  // Node's address on the tunnel can differ from the one on the bridge.
  const [a, b, c] = w.ips.gateway.split(".");
  await configure(w, w.release ? `${a}.${b}.0.0/16` : `${a}.${b}.${c}.0/24`);
  await until("Hub database", 90, () => get(w, "/hub/status").database_ok === true, true);
  script(w, "gateway", bus.start(hubDir(w)));
  await ready(w, false);
  await timed(w, "enroll", () => enroll(w));
  if (w.release) await timed(w, "roles", () => warmNodes(w));
  await timed(w, "images", () => images(w));
  if (spec(w).composer) await timed(w, "packages", () => settle(devNodes(w).map((node) => phpPackages(w, node))));
  await ready(w, true);
}

// The engines a database server runs, by the digests the Agent pins. A world pulls them once,
// so no proof waits for a registry on the internet or depends on one.
export function enginePins(source = readFileSync("crates/agent-database/src/server.rs", "utf8")) {
  const pins = [...source.matchAll(/^const \w+_IMAGE: &str =\s*"([\w./-]+@sha256:[0-9a-f]{64})";/gm)].map((m) => m[1]);
  if (pins.length !== 3) throw Error(`expected the pins of three database engines, found ${pins.length}`);
  return pins;
}
// What the Metrics extension runs on the Node that takes it, by the digests it pins.
export function metricsPins(sources = ["workload", "exporters"].map((name) => readFileSync(`crates/ext-metrics/src/${name}.rs`, "utf8"))) {
  const pins = sources.flatMap((source) => [...source.matchAll(/"([\w./-]+@sha256:[0-9a-f]{64})"/g)].map((m) => m[1]));
  if (new Set(pins).size !== 4) throw Error(`expected the pins of four metrics images, found ${pins.length}`);
  return pins;
}
async function images(w: World) {
  const { metrics } = spec(w);
  const wanted = (node: Node) => [
    ...(databaseNodes(w).includes(node) ? enginePins() : []),
    ...(metrics?.includes(node) ? metricsPins() : []),
  ];
  await settle(
    appNodes(w).flatMap((node) => {
      const pull = wanted(node).map((pin) => `docker pull --quiet ${pin} >/dev/null`).join("\n");
      return pull ? [execAsync(w, node, ["bash", "-ec", pull], "", 600)] : [];
    }),
  );
}

const needsConnServer = (w: World) => nested(w) && devNodes(w).length > 0;

// Whether a template is ready to clone. It also gives the world its Conn Server: the one a template holds, unless the
// environment chooses another. Only a world that must be baked asks for a newer one.
export function warm(w: World, found: golden.Inventory, env: Record<string, string | undefined> = process.env) {
  const usable = () => {
    w.golden = golden.recipe(w, spec(w));
    return golden.complete(w, found);
  };
  if (!needsConnServer(w)) return usable();
  if (!env.WORLD_CONN_SERVER_COMMIT && golden.connServers(w, found).some((pin) => ((w.connServer = pin), usable()))) return true;
  w.connServer = resolveConnServer(env);
  return usable();
}

async function provision(w: World) {
  createNetwork(w);
  if (nested(w)) maskApparmor(w);
  if (!w.cidr) {
    if (needsConnServer(w)) w.connServer = resolveConnServer();
    await enrolledWorld(w);
    await timed(w, "snapshot", () => disks(w, false));
    return;
  }
  if (!warm(w, golden.inventory()))
    await timed(w, "bake", async () => {
      await enrolledWorld(w);
      // The version directories belong to one candidate. Every clone lays out its own.
      if (w.release) script(w, "gateway", `systemctl stop orbit-hub\nrm -rf ${root}`);
      await golden.publish(w);
    });
  await timed(w, "clone", () => golden.clone(w));
  await timed(w, "candidates", () => stageCandidates(w, ["gateway", ...appNodes(w)]));
  // The clones have not started yet, so their reset point costs no extra restart.
  await timed(w, "snapshot and start", () => disks(w, false, incusAsync, false));
}

// Work a restored or cloned world repeats, because it names this world or this start.
async function resume(w: World) {
  await timed(w, "ready", () => ready(w, true));
  if (!hosts(w)) return;
  await timed(w, "origin", async () => {
    w.commits = await originRepository(w);
  });
  for (const node of devNodes(w))
    if (installedConnServer(w, node) !== w.connServer!.sha256) throw Error("Conn Server install mismatch");
}

// Listing loop devices needs no root, but the tool lives in sbin, which a service's
// PATH can lack.
export const losetup = (which = Bun.which, exists = existsSync) =>
  which("losetup") ?? ["/usr/sbin/losetup", "/sbin/losetup"].find((path) => exists(path)) ?? "losetup";

// Incus goes on with what an interrupted client asked for. Beside it a delete fails, or misses
// what is made next. A guest command does not matter: it ends with its guest.
async function unfinished(w: World, run: (...args: string[]) => Promise<string>) {
  // The client prints nothing at all when there is none.
  const { pending = [], running = [] } = JSON.parse((await run("query", scoped("/1.0/operations?recursion=1"))) || "{}");
  return [...pending, ...running].some((op: any) => op.class === "task" && JSON.stringify(op.resources).includes(w.id));
}

// The second attempt is for a teardown that ran beside this one until its own run was killed.
export async function down(w: World, run: (...args: string[]) => Promise<string> = incusAsync, host = command) {
  const attempt = async () => {
    await until("Incus operations of " + w.id, 180, async () => !(await unfinished(w, run)));
    await teardown(w, run, host);
  };
  await attempt().catch(attempt);
}

// Only delete tagged resources. The initial state predates even the first create.
async function teardown(w: World, run: (...args: string[]) => Promise<string>, host: typeof command) {
  const errors: unknown[] = [];
  if (w.runner_forwarding) {
    try {
      runnerForwarding(w.id, false, host);
    } catch (e) {
      errors.push(e);
    }
  }
  const existing = new Set<string>();
  async function owned(collection: string, names: string[]) {
    try {
      const rows = JSON.parse(await run("query", scoped("/1.0/" + collection + "?recursion=1")));
      return rows.flatMap((r: any) => {
        if (!r?.name) throw Error("incomplete " + collection + " inventory");
        existing.add(r.name);
        if (!names.includes(r.name)) return [];
        if (!r.config) {
          errors.push(Error("unknown owner of " + r.name));
          return [];
        }
        return r.config["user.proof"] === w.id ? [r.name as string] : [];
      }) as string[];
    } catch (e) {
      errors.push(e);
      return [];
    }
  }
  async function remove(names: string[], args: (name: string) => string[]) {
    for (const result of await Promise.allSettled(names.map((name) => run(...args(name)))))
      if (result.status === "rejected") errors.push(result.reason);
  }
  const guests = await owned(
    "instances",
    members(w).map((g) => w.id + "-" + g),
  );
  await remove(guests, (name) => ["delete", name, "--force"]);
  // Guests hold the bridge and the volumes, so those can only go now.
  // A golden world's volumes sit in a pool that outlives it. Neither pool exists yet
  // after an early failure, and Incus refuses to list the volumes of a missing one.
  const pools = await owned("storage-pools", [w.id]);
  const kept = !!w.cidr && existing.has(volumePool(w));
  await Promise.all([
    owned("networks", [w.id]).then((names) => remove(names, (name) => ["network", "delete", name])),
    (async () => {
      const names = allVolumes(w).map((v) => v.volume);
      if (names.length && (kept || pools.length))
        await remove(await owned(`storage-pools/${volumePool(w)}/volumes/custom`, names), (name) => [
          "storage",
          "volume",
          "delete",
          volumePool(w),
          name,
        ]);
      await remove(pools, (name) => ["storage", "delete", name]);
    })(),
  ]);
  if (nested(w)) {
    // Even a failed create may have left a loop or mount. Report both
    // without detaching anything or masking earlier deletion errors.
    for (const [args, path] of [
      [[losetup(), "--list", "--noheadings", "--output", "BACK-FILE"], "/" + w.id + ".img"],
      [["findmnt", "--raw", "--noheadings", "--output", "TARGET"], "/storage-pools/" + w.id],
    ] as const) {
      try {
        if (host([...args]).includes(path)) errors.push(Error("leaked pool resource " + path));
      } catch (error) {
        errors.push(error);
      }
    }
    if (!errors.length && existsSync(nestedSetting(w))) unlinkSync(nestedSetting(w));
  }
  if (errors.length) throw new AggregateError(errors, "world cleanup incomplete");
}

export async function manage(action: string, path: string, topology?: Topology, slot = 0) {
  if (action === "prune-golden") {
    golden.checkHost(true, project, sharedPool, false);
    return golden.prune();
  }
  if (action === "down" && !existsSync(path)) return { removed: false };
  if (action === "up") {
    if (!topology) throw Error("missing topology");
    const build = verifiedBuild(bin, spec({ topology }).managed);
    const image_fingerprint = process.env.WORLD_IMAGE_FINGERPRINT;
    if (!image_fingerprint || !/^[0-9a-f]{64}$/.test(image_fingerprint))
      throw Error("missing or invalid proof image fingerprint");
    golden.checkHost();
    natsServer();
    const machine_fingerprint = process.env.WORLD_MACHINE_FINGERPRINT;
    if (spec({ topology }).machines && !/^[0-9a-f]{64}$/.test(machine_fingerprint ?? ""))
      throw Error("missing or invalid proof machine fingerprint");
    const forwarding = process.env.WORLD_RUNNER_FORWARDING;
    writeFileSync(
      path,
      JSON.stringify({
        id: "op" + randomBytes(6).toString("hex"),
        ...build,
        image_fingerprint,
        ...(spec({ topology }).machines && { machine_fingerprint }),
        topology,
        ips: {},
        runner_forwarding: forwarding ? forwarding === "1" : forwardDropped(),
        project,
        pool: sharedPool,
        ...(golden.enabled && { slot, cidr: subnet(topology, slot) }),
      }),
      { flag: "wx", mode: 0o600 },
    );
  }
  const w = readWorld(path);
  if (action === "down") {
    await down(w);
    unlinkSync(path);
    return { removed: true };
  }
  if (action === "up") await provision(w);
  else if (!w.attestation_digest) throw Error("incomplete world");
  if (action === "attest") {
    const evidence = await attest(w);
    if (evidence.digest !== w.attestation_digest) throw Error("processes changed since start");
    return evidence;
  }
  if (action === "reset") {
    w.phases = {};
    await timed(w, "restore", () => disks(w, true));
  }
  await resume(w);
  w.attestation_digest = (await timed(w, "attest", () => attest(w))).digest;
  const temp = path + "." + w.id;
  writeFileSync(temp, JSON.stringify(w), { flag: "wx", mode: 0o600 });
  renameSync(temp, path);
  return w;
}
