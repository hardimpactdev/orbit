import { readFileSync, existsSync, renameSync, unlinkSync, writeFileSync } from "node:fs";
import { randomBytes, createHash } from "node:crypto";
import {
  command,
  exec,
  guestStep,
  members,
  nested,
  incus,
  installPackages,
  readWorld,
  script,
  until,
  type World,
} from "./incus";
import { bin, hash, sha, verifiedBuild } from "./candidates";
import {
  attachPool,
  createPool,
  installedStation,
  nestedSetting,
  volumes,
  prepareApp,
  resolveStation,
  stageStation,
} from "./apps";
import { api, get, observe, Events, uuid } from "./api";

import { origin } from "../instance/fixtures";
import { appNodes, apps, spec, type App, type Node, type Topology } from "./topology";

const runtime = "/opt/orbit-runtime/current/bin";
const agent = "/opt/orbit-agent/current/bin";
export const root = "/opt/orbit-gateway";
const gatewayDir = (w: World) => (w.release ? root + "/current/bin" : runtime);
const services = (w: World) =>
  [
    ["gateway", "orbit-gateway", gatewayDir(w)],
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
      JSON.stringify([w.build_sha, w.image_fingerprint, processes, w.id, w.topology, w.commits, w.ips, w.release]),
    )
    .digest("hex");
}

export function attest(w: World) {
  if (sha() !== w.build_sha) throw Error("checkout changed");
  const processes = services(w).map(([guest, service, dir]) => {
    const pid = () => exec(w, guest, ["systemctl", "show", service, "-p", "MainPID", "--value"]);
    const before = pid();
    if (!/^[1-9]\d*$/.test(before)) throw Error(service + " absent");
    const sums = exec(w, guest, ["sha256sum", `${dir}/${service}`, `/proc/${before}/exe`])
      .split("\n")
      .map((line) => line.split(" ")[0]);
    verifyProcess(w.candidates[service], before, pid(), [hash(bin + "/" + service), ...sums]);
    return { guest, service, pid: Number(before), staged: sums[0], sha256: sums[1] };
  });
  const digest = identityDigest(w, processes);
  const memory_bytes = Object.fromEntries(
    members(w).map((g) => {
      const state = JSON.parse(incus("query", "/1.0/instances/" + w.id + "-" + g + "/state"));
      const usage = state.memory.usage;
      if (!Number.isSafeInteger(usage) || usage <= 0) throw Error("missing memory measurement");
      return [g, usage];
    }),
  );
  return { build_sha: w.build_sha, processes, digest, memory_bytes };
}

// Keep the initial managed install separate from the raw upload. Only the
// native updater creates B's version directory and switches current.
export function layout(w: Pick<World, "build_sha" | "release" | "candidates">) {
  const b = w.release!;
  const a = w.build_sha.slice(0, 12);
  const version = JSON.stringify({ commit: w.build_sha, sha256: w.candidates["orbit-gateway"] });
  const upload = root + "/artifacts/" + b.commit;
  return {
    upload,
    setup: `install -d ${root}/${a}/bin ${upload}
ln -s ${a} ${root}/current
echo '${version}' >${root}/${a}/release.json
printf %s ${b.sha256} >${upload}/sha256`,
  };
}

function configure(w: World, cidr: string) {
  const gateway = gatewayDir(w);
  const unit = readFileSync("crates/agent/assets/systemd/nats-server.service", "utf8");
  const managed = w.release && layout(w);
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
${managed?.setup ?? ""}
ssh-keygen -q -t ed25519 -N '' -f /etc/orbit/ssh/gateway
`,
  );
  if (managed)
    incus(
      "file",
      "push",
      bin + "/orbit-gateway-b",
      w.id + "-gateway" + managed.upload + "/orbit-gateway",
      "--mode",
      "0755",
    );
  for (const [name, dir] of [
    ["orbit-gateway", gateway],
    ["orbit-agent", agent],
  ])
    incus(
      "file",
      "push",
      bin + "/" + name,
      w.id +
        "-gateway" +
        dir
          .replace("/orbit-agent/current", "/orbit-agent/candidate")
          .replace(root + "/current", root + "/" + w.build_sha.slice(0, 12)) +
        "/" +
        name,
      "--mode",
      "0755",
    );
  incus(
    "file",
    "push",
    process.env.ORBIT_TEST_NATS_SERVER || Bun.which("nats-server") || "nats-server",
    w.id + "-gateway" + runtime + "/nats-server",
    "--mode",
    "0755",
  );
  const pub = exec(w, "gateway", ["cat", "/etc/orbit/ssh/gateway.pub"]);
  for (const node of appNodes(w)) {
    script(w, node, "install -d -m700 /root/.ssh; ssh-keygen -A; systemctl enable --now ssh");
    exec(w, node, ["tee", "/root/.ssh/authorized_keys"], pub + "\n");
  }
  script(
    w,
    "gateway",
    `
umask 077
cat >/etc/orbit/gateway.env <<ENV
APP_KEY=base64:$(openssl rand -base64 32)
ORBIT_NATS_SEED=base64:$(openssl rand -base64 32)
ORBIT_DB=/var/lib/orbit/gateway.db
ORBIT_DOMAIN_SUFFIX=test
ORBIT_LISTEN=0.0.0.0:8080
${managed ? "ORBIT_GITHUB_API_URL=http://127.0.0.1:1" : ""}
ORBIT_NATS_URL=nats://127.0.0.1:4222
ORBIT_AGENT_NATS_URL=nats://${ip}:4222
ORBIT_SUBJECT_PREFIX=orbit
ORBIT_SERVING_NODE=gateway
ORBIT_SERVING_ADDRESS=${ip}
ORBIT_WIREGUARD_CIDR=${cidr}
ORBIT_REALTIME_URL=wss://${ip}:8443
ORBIT_NATS_WS_PEM=/etc/nats/ws.pem
ENV
set -a
source /etc/orbit/gateway.env
set +a
echo 'listen: 0.0.0.0:4222
jetstream { store_dir: "/var/lib/nats" }
${managed ? "http: 127.0.0.1:8222" : ""}
include "nats-auth.conf"' >/etc/nats/nats.conf
${gateway}/orbit-gateway nats-config >/etc/nats/nats-auth.conf
${managed ? `echo 'max_connections: 43210' >>/etc/nats/nats-auth.conf` : ""}
chown root:nats /etc/nats/{nats.conf,nats-auth.conf,ws.pem}
chmod 0640 /etc/nats/{nats.conf,nats-auth.conf,ws.pem}
umask 022
sed -e 's|{{binary}}|${runtime}/nats-server|' -e 's|{{config}}|/etc/nats/nats.conf|' >/etc/systemd/system/nats-server.service <<'UNIT'
${unit}
UNIT
cat >/etc/systemd/system/orbit-gateway.service <<UNIT
[Unit]
After=nats-server.service
Requires=nats-server.service
[Service]
EnvironmentFile=/etc/orbit/gateway.env
${managed ? "EnvironmentFile=-/opt/orbit-gateway/current/proof.env" : ""}
ExecStart=${gateway}/orbit-gateway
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
systemctl enable --now nats-server orbit-gateway events
`,
    120,
  );
}

async function ready(w: World, enrolled: boolean) {
  await until("Gateway readiness", 90, () => api(w, "/realtime").status === 200, true);
  if (enrolled)
    for (const name of appNodes(w))
      await until(name + " online", 120, () => {
        const node = get(w, "/nodes/" + name);
        return (
          node.online === true &&
          (!nested(w) || node.roles.some((r: any) => r.role === spec(w).roles[name] && r.status === "active"))
        );
      });
}

export function disks(w: World, restore: boolean, run = incus) {
  const names = members(w).map((g) => w.id + "-" + g);
  // Verify every owner before stopping anything, including after a saved
  // state file has outlived its original instances.
  for (const name of names) {
    if (run("config", "get", name, "user.proof") !== w.id) throw Error("guest ownership mismatch");
  }
  for (const name of names) run("stop", name, "--timeout", "60");
  for (const name of names) run("snapshot", restore ? "restore" : "create", name, "enrolled");
  for (const name of names) run("start", name);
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

// Never let up fail into teardown while another guest or Operation is busy.
async function settle(work: Promise<void>[], errors: unknown[] = []) {
  for (const result of await Promise.allSettled(work))
    if (result.status === "rejected") errors.push(result.reason);
  if (errors.length) throw new AggregateError(errors, "world setup failed");
}

function admitNode(w: World, name: Node): string {
  const fingerprint = exec(w, name, ["ssh-keygen", "-lf", "/etc/ssh/ssh_host_ed25519_key.pub"]).split(
    " ",
  )[1];
  const host = w.ips[name];
  console.error("Enrolling", name);
  const reply = api(w, "/nodes", "POST", {
    name,
    ...(nested(w) && { roles: [spec(w).roles[name]] }),
    host,
    wireguard_ip: host,
    ssh_host_fingerprint: fingerprint,
    ssh_user: "root",
    ssh_key: "gateway",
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

async function provision(w: World) {
  const tag = "user.proof=" + w.id;
  if (nested(w)) createPool(w);
  else incus("storage", "create", w.id, "dir", tag);
  incus("network", "create", w.id, "ipv4.address=auto", "ipv4.nat=true", "ipv6.address=none", tag);
  const bridge = incus("network", "get", w.id, "ipv4.address");
  if (!/^10\.\d+\.\d+\.1\/24$/.test(bridge)) throw Error("unexpected bridge range");
  if (w.runner_forwarding) runnerForwarding(w.id, true);
  const prefix = bridge.slice(0, -4);
  const limits = spec(w).memory;
  // At most four guests, one subprocess per guest. Pool and bridge creation
  // precede the fan-out. NIC and volume mutations stay synchronous.
  const guests = members(w).map(async (g, i) => {
    console.error("Creating", g);
    const name = w.id + "-" + g;
    w.ips[g] = prefix + (11 + i);
    await guestStep(
      g,
      "init",
      [
        "incus",
        "init",
        "local:proof-base",
        name,
        "--no-profiles",
        "-s",
        w.id,
        "-c",
        tag,
        "-c",
        "security.nesting=true",
        "-c",
        "limits.memory=" + limits[g] + "MiB",
      ],
      240,
    );
    if (incus("config", "get", name, "volatile.base_image") !== w.image_fingerprint)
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
    if (nested(w) && appNodes(w).some((n) => n === g)) attachPool(w, g as App);
    await guestStep(g, "start", ["incus", "start", name], 240);
    await until(
      g + " address",
      90,
      () => {
        return exec(w, g, ["ip", "-4", "addr", "show", "eth0"]).includes("inet " + w.ips[g] + "/");
      },
      true,
    );
    if (nested(w) && appNodes(w).some((n) => n === g)) prepareApp(w, g as App);
    if (nested(w) || g === "gateway" || g === "app-dev") {
      console.error("Installing packages on", g);
      const packages =
        g === "gateway"
          ? [
              "curl",
              "openssh-client",
              "openssl",
              "socat",
              ...(w.release ? ["jq"] : []),
              ...(nested(w) ? ["git", "apache2"] : []),
            ]
          : g === "allowed"
            ? ["curl", "ca-certificates"]
            : [
                "openssh-server",
                "nftables",
                "socat",
                ...(nested(w) ? ["curl", "ca-certificates", "git"] : []),
              ];
      await installPackages(w, g, packages);
    }
  });
  await settle(guests);
  if (nested(w)) {
    w.commits = origin(w);
    const appDevs = apps.filter((n) => spec(w).roles[n] === "app-dev");
    if (appDevs.length) {
      w.station = resolveStation();
      for (const node of appDevs) stageStation(w, node);
    }
  }
  w.WORLD_API_URL = `http://${w.ips.gateway}:8080/api/v1`;
  console.error("Configuring Gateway and NATS");
  configure(w, prefix + "0/24");
  await ready(w, false);
  await enroll(w);
  if (nested(w)) {
    for (const node of apps.filter((n) => spec(w).roles[n] === "app-dev"))
      if (installedStation(w, node) !== w.station!.sha256) throw Error("Station install mismatch");
  } else {
    await ready(w, true);
    disks(w, false);
  }
}

// Only delete tagged resources. The initial state predates even the first create.
export function down(w: World, run = incus, host = command) {
  const errors = [];
  if (w.runner_forwarding) {
    try {
      runnerForwarding(w.id, false, host);
    } catch (e) {
      errors.push(e);
    }
  }
  for (const kind of ["", "network", "storage"]) {
    const args = kind ? [kind] : [];
    try {
      const collection = kind === "storage" ? "storage-pools" : kind === "network" ? "networks" : "instances";
      const resources = JSON.parse(run("query", "/1.0/" + collection + "?recursion=1"));
      for (const r of resources) {
        if (!r?.name) throw Error("incomplete " + collection + " inventory");
        if (!(kind ? r.name === w.id : members(w).some((g) => r.name === w.id + "-" + g))) continue;
        if (!r.config) {
          errors.push(Error("unknown owner of " + r.name));
          continue;
        }
        if (r.config["user.proof"] !== w.id) continue;
        try {
          if (kind === "storage" && nested(w)) {
            const custom = JSON.parse(
              run("query", "/1.0/storage-pools/" + w.id + "/volumes/custom?recursion=1"),
            );
            for (const v of custom) {
              if (!v?.name || !v.config) throw Error("incomplete volume inventory");
              if (
                v.config["user.proof"] !== w.id ||
                !apps.some((a) => volumes(w, a).some((x) => x.volume === v.name))
              )
                continue;
              try {
                run("storage", "volume", "delete", w.id, v.name);
              } catch (e) {
                errors.push(e);
              }
            }
          }
          run(...args, "delete", r.name, ...(kind ? [] : ["--force"]));
        } catch (e) {
          errors.push(e);
        }
      }
    } catch (e) {
      errors.push(e);
    }
  }
  if (nested(w)) {
    // Even a failed create may have left a loop or mount. Report both
    // without detaching anything or masking earlier deletion errors.
    for (const [args, path] of [
      [["sudo", "-n", "losetup", "--list", "--noheadings", "--output", "BACK-FILE"], "/" + w.id + ".img"],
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

export async function manage(action: string, path: string, topology?: Topology) {
  if (action === "down" && !existsSync(path)) return { removed: false };
  if (action === "up") {
    if (!topology) throw Error("missing topology");
    const build = verifiedBuild(bin, spec({ topology }).managed);
    const image_fingerprint = process.env.WORLD_IMAGE_FINGERPRINT;
    if (!image_fingerprint || !/^[0-9a-f]{64}$/.test(image_fingerprint))
      throw Error("missing or invalid proof image fingerprint");
    writeFileSync(
      path,
      JSON.stringify({
        id: "op" + randomBytes(6).toString("hex"),
        ...build,
        image_fingerprint,
        topology,
        ips: {},
        runner_forwarding: process.env.WORLD_RUNNER_FORWARDING === "1",
      }),
      { flag: "wx", mode: 0o600 },
    );
  }
  const w = readWorld(path);
  if (action === "down") {
    down(w);
    unlinkSync(path);
    return { removed: true };
  }
  if (action === "up") await provision(w);
  else if (!w.attestation_digest) throw Error("incomplete world");
  if (action === "reset") {
    // A guest root snapshot cannot rewind external nested pools.
    if (nested(w)) {
      down(w);
      w.ips = {} as World["ips"];
      await provision(w);
    } else disks(w, true);
  }
  if (action !== "attest") await ready(w, true);
  const evidence = attest(w);
  if (action === "attest") {
    if (evidence.digest !== w.attestation_digest) throw Error("processes changed since start");
    return evidence;
  }
  w.attestation_digest = evidence.digest;
  const temp = path + "." + w.id;
  writeFileSync(temp, JSON.stringify(w), { flag: "wx", mode: 0o600 });
  renameSync(temp, path);
  return w;
}
