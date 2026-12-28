import { expect } from "bun:test";
import { request } from "../lib/api";
import { protect } from "../lib/diagnostics";
import type { Observations } from "../lib/evidence";
import { fixture, fixtures, serve } from "../lib/fixture";
import { exec, execAsync, script, settle, until, type World } from "../lib/incus";
import { lifecycle } from "../lib/lifecycle";
import type { Node } from "../lib/topology";

const REDACTED = "[REDACTED]";
export const namespace = "proof-egress";
const ns = namespace;

// The places a container may reach, inside one Node: one public address behind a default
// route, and three private ones on the bridge that Instances use.
export function places(w: World) {
  const near = (n: number) => w.ips.gateway.replace(/\d+$/, String(n));
  return { public: "11.254.254.254", dns: near(203), gateway: near(202), other: near(204) };
}

// Listeners at those places, and a registry with two versions of one image.
export function surroundings(w: World, node: Node) {
  const at = places(w);
  const flags = Object.entries(at).map(([name, ip]) => `--${name} ${ip}`).join(" ");
  const probe = `python3 -I ${fixtures}/egress_fixture.py ${flags}`;
  fixture(w, node, "egress_fixture.py");
  const registry = fixture(w, node, "registry.py");
  script(w, node, `install -d -m700 /run/proof-registry; systemctl enable --now docker.service`, 60);
  serve(w, node, "proof-registry", `python3 -I ${registry} /run/proof-registry one two`);
  const images: Record<"one" | "two", string> = JSON.parse(exec(w, node, ["cat", "/run/proof-registry/images.json"]));
  script(
    w,
    node,
    `
ip netns add ${ns}
ip link add proof-public type veth peer name wan netns ${ns}
ip link add proof-private type veth peer name lan netns ${ns}
ip link set proof-private master orbitinst0
ip link set proof-public up; ip link set proof-private up
ip addr add 198.18.221.1/30 dev proof-public
for link in lo wan lan; do ip -n ${ns} link set $link up; done
ip -n ${ns} addr add 198.18.221.2/30 dev wan
ip -n ${ns} addr add ${at.public}/32 dev wan
ip -n ${ns} route add default via 198.18.221.1
ip route add ${at.public}/32 via 198.18.221.2
bridge=$(ip -4 -o addr show dev orbitinst0 scope global | awk 'NR==1 { split($4, a, "/"); print a[1] }')
# Private replies go back over the bridge they came from.
client=\${bridge%.*}.250
ip -n ${ns} addr add $client/32 dev lan
ip -n ${ns} rule add from $client table 53
ip -n ${ns} route add table 53 "$bridge"/32 dev lan
ip -n ${ns} route add table 53 default via "$bridge" dev lan
for ip in ${at.dns} ${at.gateway} ${at.other}; do
  ip -n ${ns} addr add $ip/32 dev lan
  ip route add $ip/32 dev orbitinst0
  ip -n ${ns} rule add from $ip table 53
done
`,
  );
  serve(w, node, "proof-egress", `${probe} serve`, ["NetworkNamespacePath=/run/netns/" + ns]);
  exec(w, node, ["bash", "-ec", probe + " host"]);
  return { probe, images };
}

// The whole life of a stock Docker Process that may open nothing by itself: granted, restarted,
// refused two changes, upgraded, revoked and destroyed, beside a sibling that is never granted
// anything and a container Orbit does not manage.
export async function dockerEgress(w: World, observations: Observations, node: Node, made = surroundings(w, node)) {
  const { facts, outcomes } = observations;
  const { ok, refuse, run } = lifecycle(w, observations);
  const show = (id: number) => ok("GET", "/processes/" + id).data;
  const text = (path: string) => request(w, path).text;
  const step = (id: number, action: "start" | "stop") =>
    run("POST", `/processes/${id}/${action}`, undefined, { kind: "process." + action, node, seconds: 90 });
  const at = places(w);
  const { probe, images } = made;
  const container = (id: number, name: string) => `orbit-process-${id}-${name}`;
  const inspect = (name: string, format: string) => exec(w, node, ["docker", "inspect", "-f", format, name]);
  const page = (port = 19864) => exec(w, node, ["curl", "-fsS", "--noproxy", "*", "--max-time", "3", `http://127.0.0.1:${port}/`]);
  const containers = () => exec(w, node, ["docker", "container", "ls", "--all", "--format", "{{.Names}}"]).split("\n").filter(Boolean).toSorted();
  const before = containers();
  const value = "proof-" + crypto.randomUUID();
  protect(value);
  const spec = { target_type: "node", target_id: node, runtime: "docker", image: images.one };
  const make = async (name: string, more: object = {}) =>
    (await run("POST", "/processes", { ...spec, name, ...more }, { kind: "process.create", node, seconds: 120 })).input.process as number;
  const ports = ["127.0.0.1:19864:80"];
  const [actor, sibling] = await settle([make("actor", { ports, environment: { PROOF_SECRET: value } }), make("sibling")]);
  const [mine, theirs] = [container(actor, "actor"), container(sibling, "sibling")];
  // Docker pulled the pinned digest itself, from the registry in this guest.
  const pulled = exec(w, node, ["cat", "/run/proof-registry/requests"]);
  expect(pulled).toContain(`/v2/proof/web/manifests/${images.one.split("@")[1]}`);
  expect(inspect(mine, "{{.Config.Image}}")).toBe(images.one);
  expect(inspect(mine, "{{.HostConfig.Runtime}}")).toBe("runc");
  expect(inspect(mine, "{{json .Config.Env}}")).toContain(value);
  expect(text("/processes/" + actor)).not.toContain(value);
  expect(show(actor)).toMatchObject({ status: "active", runtime_status: "running", runtime_config: { image: images.one, ports, egress: [], environment: { PROOF_SECRET: REDACTED } } });
  expect(page()).toBe("one");

  // The same image, started by hand on the same bridge, shows what Docker alone allows.
  script(w, node, `docker run -d -p 127.0.0.1:19865:80 --name proof-control ${images.one} >/dev/null`, 30);
  exec(w, node, ["bash", "-ec", `${probe} container proof-control unmanaged`]);

  const check = async (granted: boolean, label: string) => {
    const probes = [`${probe} container ${mine} ${granted ? "grant" : "deny"}`, `${probe} container ${theirs} deny`];
    if (granted)
      probes.push(`nsenter -t "$(docker inspect -f '{{.State.Pid}}' ${mine})" -n curl --noproxy '*' -fsS --max-time 3 -o /dev/null http://${w.ips.gateway}:8080/health`);
    await settle(probes.map((line) => execAsync(w, node, ["bash", "-ec", line])), [], `egress ${label}`);
    // A published port answers whatever the container itself may open.
    const body = page();
    facts.push({ egress: label, granted, page: body });
    return body;
  };
  expect(await check(false, "default")).toBe("one");

  const update = (body: object, more: object = {}) => run("PATCH", "/processes/" + actor, body, { kind: "process.update", node, seconds: 120, ...more });
  const grants = [
    { destination: "public", protocol: "tcp", port: 443 },
    { destination: at.dns, protocol: "udp", port: 53 },
    { destination: at.dns, protocol: "tcp", port: 53 },
    { destination: at.gateway, protocol: "tcp", port: 443 },
    { destination: w.ips.gateway, protocol: "tcp", port: 8080 },
  ];
  await update({ egress: grants });
  expect(show(actor).runtime_config.egress).toEqual(grants);
  await check(true, "granted");

  // The policy belongs to the container, so it comes back with it, whoever starts it.
  const running = () => inspect(mine, "{{.State.Running}} {{.State.Pid}}").split(" ");
  const old = running()[1];
  script(w, node, `docker restart ${mine} >/dev/null`, 40);
  await check(true, "container restarted");
  script(w, node, "systemctl restart docker.service", 60);
  await until("the container after Docker restarted", 30, () => running()[0] === "true" && page() === "one", true);
  expect(running()[1]).not.toBe(old);
  script(w, node, "docker start proof-control >/dev/null; systemctl restart orbit-proxy.service", 40);
  await check(true, "Docker and proxy restarted");
  await follows(actor);

  // Two updates that cannot work. The first container serves on, with its own policy.
  const wrong = await update({ ports: ["127.0.0.1:19865:80"] }, { status: "failed", code: "process.upgrade_rolled_back" });
  expect(wrong.error).toContain("docker.port_in_use");
  await update({ egress: [], health_check: { command: ["/bin/false"], timeout_seconds: 1 } }, { status: "failed", code: "process.upgrade_rolled_back" });
  expect(show(actor)).toMatchObject({ status: "active", runtime_config: { ports, egress: grants } });
  expect(show(actor).runtime_config.health_check ?? null).toBeNull();
  expect(await check(true, "rolled back")).toBe("one");
  outcomes.push({ id: "docker-rollback", lane: "N", status: "failed", code: "process.upgrade_rolled_back" });

  // A new version keeps the policy nobody mentioned.
  await update({ image: images.two });
  expect(show(actor).runtime_config.egress).toEqual(grants);
  expect(await check(true, "new image")).toBe("two");

  await step(actor, "stop");
  expect(running()[0]).toBe("false");
  expect(show(actor)).toMatchObject({ desired_state: "stopped" });
  await step(actor, "start");
  await check(true, "stopped and started");

  await update({ egress: [] });
  expect(show(actor).runtime_config.egress).toEqual([]);
  await check(false, "revoked");

  // A command replaces the image's CMD word for word, survives a restart and a failed update, and null brings the
  // CMD back. The entrypoint stays.
  const argv = () => ["Entrypoint", "Cmd"].map((key) => JSON.parse(inspect(mine, `{{json .Config.${key}}}`)));
  const stock = argv();
  const command = ["httpd", "-f", "-vv", "-p", "80", "-r", "$HOME; `id`", "-h", "/www"];
  await update({ command });
  expect(argv()).toEqual([stock[0], command]);
  expect(show(actor).runtime_config.command).toEqual(command);
  expect(page()).toBe("two");
  const kept = inspect(mine, "{{.Id}}");
  await update({ command });
  await step(actor, "stop");
  await step(actor, "start");
  await update({ command: ["false"] }, { status: "failed", code: "process.upgrade_rolled_back" });
  expect(inspect(mine, "{{.Id}}")).toBe(kept);
  expect(argv()).toEqual([stock[0], command]);
  expect(show(actor).runtime_config.command).toEqual(command);
  await update({ command: null });
  expect(argv()).toEqual(stock);
  expect(show(actor).runtime_config).not.toHaveProperty("command");
  expect(page()).toBe("two");

  const parked = await make("parked", { start: false, egress: grants.slice(0, 1) });
  expect(inspect(container(parked, "parked"), "{{.State.Status}}")).toBe("created");
  for (const id of [actor, sibling, parked]) {
    await run("DELETE", "/processes/" + id, undefined, { kind: "process.destroy", node, seconds: 60 });
    refuse([[404, "not_found", "GET", "/processes/" + id]]);
    expect(exec(w, node, ["docker", "container", "ls", "--all", "--quiet", "--filter", "label=orbit.process.id=" + id])).toBe("");
    script(w, node, `! test -e /etc/orbit/processes/${id}`);
  }
  expect(containers()).toEqual([...before, "proof-control"].toSorted());
  script(w, node, "! curl -fsS --noproxy '*' --max-time 2 http://127.0.0.1:19864/ 2>/dev/null");
  // Every image came from inside.
  script(w, node, "docker rm -f proof-control >/dev/null", 30);
  outcomes.push({ id: "docker", lane: "N", status: "succeeded", code: "destroyed" });

  // A reader that stays connected gets the line a request writes while it waits.
  async function follows(id: number) {
    const marker = "/follow-" + id;
    const out = "/run/proof-follow";
    const reading = execAsync(w, "gateway", ["bash", "-c", `curl -sS -N --noproxy '*' --interface ${w.ips.gateway} --max-time 12 -D ${out}.head '${w.WORLD_API_URL}/processes/${id}/logs?follow=true&lines=1' >${out} || test $? = 28`], "", 20);
    await until("the log's first batch", 10, () => exec(w, "gateway", ["cat", out]).includes('"log.lines"'), true);
    expect(exec(w, "gateway", ["cat", out])).not.toContain(marker);
    script(w, node, `curl -sS --noproxy '*' --max-time 4 -o /dev/null 'http://127.0.0.1:19864${marker}'`);
    await until("the new line", 10, () => exec(w, "gateway", ["cat", out]).includes("follow-" + id));
    expect(exec(w, "gateway", ["cat", out + ".head"]).toLowerCase()).toContain("content-type: application/x-ndjson");
    script(w, "gateway", "pkill -f 'logs[?]follow=true'");
    await reading.catch(() => {});
  }
}
