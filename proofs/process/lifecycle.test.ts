import { expect, test } from "bun:test";
import { request } from "../lib/api";
import { protect } from "../lib/diagnostics";
import { record } from "../lib/evidence";
import { fixture, fixtures, serve } from "../lib/fixture";
import { exec, execAsync, script, settle, until, type Guest } from "../lib/incus";
import { lifecycle } from "../lib/lifecycle";

type Refused = [number, string, string, string, object?];
const REDACTED = "[REDACTED]";

test(
  "Processes run, change and leave on systemd and Docker, and a container reaches only what it was granted",
  () =>
    record("control", "process/create", async (w, observations) => {
      const { facts, outcomes } = observations;
      const { ok, refuse, run, quiet, online } = lifecycle(w, observations);
      const invalid = (method: string, path: string, body?: object) => [422, "validation.failed", method, path, body] as Refused;
      const show = (id: number) => ok("GET", "/processes/" + id).data;
      const text = (path: string) => request(w, path).text;
      const secret = () => {
        const value = "proof-" + crypto.randomUUID();
        protect(value);
        return value;
      };
      const step = (id: number, action: "start" | "stop" | "restart", node: string) =>
        run("POST", `/processes/${id}/${action}`, undefined, { kind: "process." + action, node, seconds: 90 });

      function refusals() {
        const systemd = { target_type: "node", target_id: "node-a", runtime: "systemd", command: ["/bin/sleep", "60"] };
        const docker = { target_type: "node", target_id: "node-b", runtime: "docker", image: `127.0.0.1:5000/proof/web@sha256:${"0".repeat(64)}` };
        const list = () => ok("GET", "/processes").data;
        expect(list()).toEqual([]);
        refuse(
          [
            [404, "not_found", "GET", "/processes/999999"],
            [404, "not_found", "GET", "/processes/not-a-number"],
            [404, "not_found", "PATCH", "/processes/999999", { command: ["/bin/sleep", "120"] }],
            [404, "not_found", "DELETE", "/processes/999999"],
            invalid("DELETE", "/processes/not-a-number"),
            ...["start", "stop", "restart"].flatMap((action) => [
              [404, "not_found", "POST", `/processes/999999/${action}`] as Refused,
              invalid("POST", `/processes/not-a-number/${action}`),
            ]),
            [404, "not_found", "POST", "/processes", { ...systemd, target_id: "no-such-node", name: "orphan" }],
            invalid("POST", "/processes", { ...systemd, name: "bad-runtime", runtime: "podman" }),
            invalid("POST", "/processes", { ...systemd, name: "bad-image", image: "alpine:3" }),
            invalid("POST", "/processes", { ...systemd, name: "bad-command", command: ["sleep", "60"] }),
            invalid("POST", "/processes", { ...systemd, name: "bad-user", user: "root" }),
            invalid("POST", "/processes", { ...systemd, name: "Bad_Name" }),
            invalid("POST", "/processes", { ...docker, name: "bad-tag", image: "alpine:3" }),
            // No list of destinations opens them all.
            invalid("POST", "/processes", { ...docker, name: "bad-egress", egress: [{ destination: "0.0.0.0/0", protocol: "tcp", port: 443 }] }),
            invalid("POST", "/processes", { ...docker, name: "bad-egress", egress: null }),
            invalid("GET", "/processes/1/logs?lines=0"),
            [403, "node_access.required", "GET", "/processes", undefined],
          ].map((row) => (row[0] === 403 ? [...row, { as: "node-b" }] : row)) as any,
          list,
        );
      }

      // The unit's own account of itself, read on the machine.
      const unit = (guest: Guest, id: number, name: string) => {
        const file = `orbit-process-${id}-${name}.service`;
        const [active, enabled, pid] = script(
          w,
          guest,
          `systemctl is-active ${file} || true; systemctl is-enabled ${file} 2>/dev/null || true; systemctl show ${file} -p MainPID --value`,
        ).split("\n");
        return { file, active, enabled, pid: Number(pid) };
      };

      async function systemd() {
        const node = "node-a";
        const [first, second] = [secret(), secret()];
        exec(w, node, ["tee", "/opt/proof-worker"], '#!/bin/sh\necho "worker $1 key=$PROOF_SECRET"\nexec sleep "$1"\n');
        script(w, node, "chmod 755 /opt/proof-worker; useradd --system --create-home proof-worker");
        const name = "worker";
        const wanted = {
          target_type: "node", target_id: node, name, runtime: "systemd", user: "proof-worker",
          command: ["/opt/proof-worker", "36001"], environment: { PROOF_SECRET: first },
        };
        const created = await run("POST", "/processes", wanted, { kind: "process.create", node, seconds: 60 });
        const id: number = created.input.process;
        const at = () => unit(node, id, name);
        // Nothing the Gateway shows or stores in the open holds the secret.
        const hidden = () => {
          const seen = [`/operations/${created.id}`, "/operations?node=" + node, `/processes/${id}`, "/processes", `/processes/${id}/logs`, `/activity?limit=50`].map(text);
          for (const value of [first, second]) for (const answer of seen) expect(answer).not.toContain(value);
        };
        const environment = (pid: number) => exec(w, node, ["cat", `/proc/${pid}/environ`]).split("\0");
        const arguments_ = (pid: number) => exec(w, node, ["cat", `/proc/${pid}/cmdline`]).split("\0").filter(Boolean);

        const started = at();
        expect(started).toMatchObject({ active: "active", enabled: "enabled" });
        expect(started.pid).toBeGreaterThan(1);
        expect(show(id)).toMatchObject({
          id, node, name, runtime: "systemd", status: "active", desired_state: "running", runtime_status: "active", instance_id: null,
          runtime_config: { command: wanted.command, environment: { PROOF_SECRET: REDACTED } },
        });
        expect(ok("GET", "/processes?limit=10").data.map((p: any) => p.id)).toEqual([id]);
        expect(ok("GET", `/processes?target_type=node&target_id=${node}`).data).toHaveLength(1);
        // The process has the secret. Its unit only names a file that root alone can read.
        expect(environment(started.pid)).toContain("PROOF_SECRET=" + first);
        expect(exec(w, node, ["ps", "-o", "user=", "-p", String(started.pid)]).trim()).toBe("proof-worker");
        const definition = exec(w, node, ["systemctl", "cat", started.file, "--no-pager"]);
        expect(definition).not.toContain(first);
        expect(exec(w, node, ["systemctl", "show", started.file])).not.toContain(first);
        const env = script(w, node, `stat -c '%U %a %n' /etc/orbit/processes/${id}/*`).split("\n");
        expect(env).toEqual([expect.stringMatching(new RegExp(`^root 600 /etc/orbit/processes/${id}/[0-9a-f]{64}\\.env$`))]);
        expect(definition).toContain(env[0].split(" ")[2]);

        // The journal is the machine's own and holds what the worker wrote. The API's copy does not.
        const journal = () => exec(w, node, ["journalctl", "--no-pager", "-o", "cat", "-u", started.file]);
        await until("the worker's first line", 10, () => journal().includes("worker 36001 key=" + first));
        const logs = () => JSON.stringify(ok("GET", `/processes/${id}/logs?lines=50`).data.logs);
        expect(logs()).toContain("worker 36001 key=" + REDACTED);
        hidden();
        refuse([[409, "process.name_taken", "POST", "/processes", { ...wanted, command: ["/bin/sleep", "60"] }]], () => show(id));

        await step(id, "stop", node);
        expect(at()).toMatchObject({ active: "inactive", enabled: "disabled", pid: 0 });
        script(w, node, `! test -e /proc/${started.pid}`);
        expect(show(id)).toMatchObject({ desired_state: "stopped", status: "active", runtime_status: "inactive" });
        await step(id, "start", node);
        const again = at();
        expect(again.active).toBe("active");
        expect(again.pid).not.toBe(started.pid);
        await step(id, "restart", node);
        const restarted = at();
        expect(restarted.active).toBe("active");
        expect(restarted.pid).not.toBe(again.pid);
        script(w, node, `! test -e /proc/${again.pid}`);
        expect(show(id)).toMatchObject({ desired_state: "running", runtime_status: "active" });

        refuse(
          [
            invalid("PATCH", "/processes/" + id, {}),
            invalid("PATCH", "/processes/" + id, { name: "renamed" }),
            invalid("PATCH", "/processes/" + id, { target_type: "node" }),
            invalid("PATCH", "/processes/" + id, { start: false }),
            invalid("PATCH", "/processes/" + id, { egress: [] }),
            [422, "process.target_unsupported", "PATCH", "/processes/" + id, { runtime: "docker", image: `127.0.0.1:5000/proof/web@sha256:${"0".repeat(64)}` }],
          ],
          () => show(id),
        );
        const change = (body: object, more: object = {}) => run("PATCH", "/processes/" + id, body, { kind: "process.update", node, seconds: 60, ...more });
        const updated = await change({ command: ["/opt/proof-worker", "36002"], environment: { PROOF_SECRET: second } });
        // The Operation names what changed and not to what.
        expect(text("/operations/" + updated.id)).not.toContain("36002");
        const next = at();
        expect(next.active).toBe("active");
        expect(next.pid).not.toBe(restarted.pid);
        expect(arguments_(next.pid)).toEqual(["sleep", "36002"]);
        expect(environment(next.pid)).toContain("PROOF_SECRET=" + second);
        expect(show(id)).toMatchObject({ desired_state: "running", runtime_config: { command: ["/opt/proof-worker", "36002"], environment: { PROOF_SECRET: REDACTED } } });
        await until("the second worker's line", 10, () => journal().includes("worker 36002 key=" + second));
        // The replaced secret still stands in older lines, and stays hidden there.
        expect(logs()).toContain("worker 36001 key=" + REDACTED);
        hidden();

        // A command that cannot be one is refused before anything moves.
        const before = { shown: { ...show(id), updated_at: null }, at: at() };
        const same = () => expect({ shown: { ...show(id), updated_at: null }, at: at() }).toEqual(before);
        await change({ command: ["/opt/no-such-program"] }, { status: "failed", code: "process.candidate_invalid" });
        same();
        // One that fails only when it starts, here because a folder it needs does not mount,
        // gives way to the unit that ran before.
        script(w, node, "printf '[Mount]\\nWhat=tmpfs\\nWhere=/mnt/proof\\nType=tmpfs\\nOptions=no-such-option\\n' >/run/systemd/system/mnt-proof.mount; systemctl daemon-reload");
        await change({ command: ["/opt/proof-worker", "36003"], required_mount_paths: ["/mnt/proof"] }, { status: "failed", code: "process.activation_failed" });
        const back = at();
        expect(back.active).toBe("active");
        expect(arguments_(back.pid)).toEqual(["sleep", "36002"]);
        expect(show(id)).toMatchObject({ status: "active", desired_state: "running", runtime_config: before.shown.runtime_config });
        outcomes.push({ id: "systemd-rollback", lane: "N", status: "failed", code: "process.activation_failed" });

        const parked = await run("POST", "/processes", { ...wanted, name: "parked", start: false }, { kind: "process.create", node, seconds: 60 });
        const other: number = parked.input.process;
        expect(unit(node, other, "parked")).toMatchObject({ active: "inactive", enabled: "disabled", pid: 0 });
        expect(show(other)).toMatchObject({ status: "active", desired_state: "stopped" });

        for (const [gone, label] of [[id, name], [other, "parked"]] as const) {
          await run("DELETE", "/processes/" + gone, undefined, { kind: "process.destroy", node, seconds: 60 });
          refuse([[404, "not_found", "GET", "/processes/" + gone]]);
          expect(unit(node, gone, label)).toMatchObject({ active: "inactive", enabled: "not-found", pid: 0 });
          script(w, node, `! test -e /etc/systemd/system/orbit-process-${gone}-${label}.service; ! test -e /etc/orbit/processes/${gone}`);
        }
        script(w, node, `! test -e /proc/${back.pid}`);
        expect(ok("GET", "/processes").data).toEqual([]);
        outcomes.push({ id: "systemd", lane: "N", status: "succeeded", code: "destroyed" });
      }

      // The places a container may reach, inside node-b: one public address behind a default
      // route, and three private ones on the bridge that Instances use.
      const node = "node-b";
      const [a, b, c] = w.ips.gateway.split(".");
      const near = (n: number) => `${a}.${b}.${c}.${n}`;
      const places = { public: "11.254.254.254", dns: near(203), gateway: near(202), other: near(204) };
      const flags = Object.entries(places).map(([name, ip]) => `--${name} ${ip}`).join(" ");
      const probe = `python3 -I ${fixtures}/egress_fixture.py ${flags}`;
      const ns = "proof-egress";
      let images: Record<"one" | "two", string>;

      function surroundings() {
        fixture(w, node, "egress_fixture.py");
        const registry = fixture(w, node, "registry.py");
        script(w, node, `install -d -m700 /run/proof-registry; systemctl enable --now docker.service`, 60);
        serve(w, node, "proof-registry", `python3 -I ${registry} /run/proof-registry one two`);
        images = JSON.parse(exec(w, node, ["cat", "/run/proof-registry/images.json"]));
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
ip -n ${ns} addr add ${places.public}/32 dev wan
ip -n ${ns} route add default via 198.18.221.1
ip route add ${places.public}/32 via 198.18.221.2
bridge=$(ip -4 -o addr show dev orbitinst0 scope global | awk 'NR==1 { split($4, a, "/"); print a[1] }')
# Private replies go back over the bridge they came from.
client=\${bridge%.*}.250
ip -n ${ns} addr add $client/32 dev lan
ip -n ${ns} rule add from $client table 53
ip -n ${ns} route add table 53 "$bridge"/32 dev lan
ip -n ${ns} route add table 53 default via "$bridge" dev lan
for ip in ${places.dns} ${places.gateway} ${places.other}; do
  ip -n ${ns} addr add $ip/32 dev lan
  ip route add $ip/32 dev orbitinst0
  ip -n ${ns} rule add from $ip table 53
done
`,
        );
        serve(w, node, "proof-egress", `${probe} serve`, ["NetworkNamespacePath=/run/netns/" + ns]);
        exec(w, node, ["bash", "-ec", probe + " host"]);
      }

      const container = (id: number, name: string) => `orbit-process-${id}-${name}`;
      const inspect = (name: string, format: string) => exec(w, node, ["docker", "inspect", "-f", format, name]);
      const page = (port = 19864) => exec(w, node, ["curl", "-fsS", "--noproxy", "*", "--max-time", "3", `http://127.0.0.1:${port}/`]);

      async function docker() {
        surroundings();
        const value = secret();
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
          { destination: places.dns, protocol: "udp", port: 53 },
          { destination: places.dns, protocol: "tcp", port: 53 },
          { destination: places.gateway, protocol: "tcp", port: 443 },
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

        await step(actor, "stop", node);
        expect(running()[0]).toBe("false");
        expect(show(actor)).toMatchObject({ desired_state: "stopped" });
        await step(actor, "start", node);
        await check(true, "stopped and started");

        await update({ egress: [] });
        expect(show(actor).runtime_config.egress).toEqual([]);
        await check(false, "revoked");

        const parked = await make("parked", { start: false, egress: grants.slice(0, 1) });
        expect(inspect(container(parked, "parked"), "{{.State.Status}}")).toBe("created");
        for (const id of [actor, sibling, parked]) {
          await run("DELETE", "/processes/" + id, undefined, { kind: "process.destroy", node, seconds: 60 });
          refuse([[404, "not_found", "GET", "/processes/" + id]]);
          expect(exec(w, node, ["docker", "container", "ls", "--all", "--quiet", "--filter", "label=orbit.process.id=" + id])).toBe("");
          script(w, node, `! test -e /etc/orbit/processes/${id}`);
        }
        expect(exec(w, node, ["docker", "container", "ls", "--all", "--format", "{{.Names}}"])).toBe("proof-control");
        script(w, node, "! curl -fsS --noproxy '*' --max-time 2 http://127.0.0.1:19864/ 2>/dev/null");
        // Every image came from inside.
        script(w, node, "docker rm -f proof-control >/dev/null", 30);
        outcomes.push({ id: "docker", lane: "N", status: "succeeded", code: "destroyed" });
      }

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

      // The fleet's allow list for Instances. No Instance lives in this world, so what a Node
      // shows of it is each new revision of its policy, and that private places stay closed
      // whatever the list says.
      async function allowList() {
        const path = "/egress";
        const list = () => ok("GET", path).data.egress_allow_domains;
        const bridge = script(w, node, `ip -4 -o addr show dev orbitinst0 scope global | awk 'NR==1 { split($4, a, "/"); print a[1] }'`);
        const ask = (url: string) =>
          script(w, node, `ip netns exec ${ns} curl --noproxy '' -sS --max-time 5 --interface ${bridge.replace(/\d+$/, "250")} -x http://${bridge}:3128 -w '%{http_code}' ${url}`, 15);
        // The proxy knows the private name for what it is and never looks it up.
        const closed = () => expect([ask("http://hub.orbit/"), ask(`http://${bridge}:3128/`)]).toEqual(["forbidden403", "forbidden403"]);
        const policy = () => JSON.parse(exec(w, node, ["cat", "/var/lib/orbit-proxy/egress.json"]));
        const newer = (than: number) => until("a newer policy on the Node", 20, () => policy().revision > than);
        const wanted = ["api.github.com", "*.githubusercontent.com"];

        expect(list()).toEqual([]);
        closed();
        const first = policy().revision as number;
        quiet(() => expect(ok("PATCH", path, { egress_allow_domains: [...wanted, wanted[0]] }).data.egress_allow_domains).toEqual(wanted));
        await newer(first);
        const second = policy();
        refuse(
          [
            ...[["127.0.0.1"], ["*.127.0.0.0x1"], ["https://github.com"], null].map((bad) => invalid("PATCH", path, { egress_allow_domains: bad })),
            invalid("PATCH", path, {}),
            invalid("PATCH", path, { egress_allow_domains: [], deny: [] }),
          ],
          list,
        );
        expect(list()).toEqual(wanted);
        script(w, node, "systemctl restart orbit-proxy.service", 30);
        await until("the proxy after its restart", 20, () => ask("http://hub.orbit/") === "forbidden403", true);
        closed();
        expect(policy()).toEqual(second);
        quiet(() => expect(ok("PATCH", path, { egress_allow_domains: [] }).data.egress_allow_domains).toEqual([]));
        await newer(second.revision);
        expect(list()).toEqual([]);
        closed();
        outcomes.push({ id: "egress-allow-list", lane: "N", status: "200", code: "cleared" });
      }

      for (const section of [refusals, systemd, docker, allowList]) {
        const start = performance.now();
        await section();
        facts.push({ section: section.name, ms: Math.round(performance.now() - start) });
      }
      for (const name of ["node-a", "node-b"]) await online(name);
    }),
  600000,
);
