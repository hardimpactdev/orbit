import { expect, test } from "bun:test";
import { request } from "../lib/api";
import { protect } from "../lib/diagnostics";
import { record } from "../lib/evidence";
import { exec, script, until, type Guest } from "../lib/incus";
import { lifecycle } from "../lib/lifecycle";
import { dockerEgress, namespace } from "./egress";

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
      // All but what the Node sees of it, which is new every minute.
      const kept = (id: number) => ({ ...show(id), observed: null });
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
            invalid("POST", "/processes", { ...docker, name: "bad-command", command: [] }),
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
        // Nothing the Hub shows or stores in the open holds the secret.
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
        refuse([[409, "process.name_taken", "POST", "/processes", { ...wanted, command: ["/bin/sleep", "60"] }]], () => kept(id));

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
          () => kept(id),
        );
        // The Node looks once a minute. A crash between two looks is a restart of its own, and the one above by Orbit is none.
        await until("the Node to see the worker", 130, () => show(id).observed.state === "running");
        expect(show(id).observed).toMatchObject({ restarts: 0, exit_code: null, unknown: null });
        // Its memory is known at once, and its CPU from the next look on.
        expect(show(id).observed.memory_bytes).toBeGreaterThan(0);
        await until("the CPU of the worker", 130, () => typeof show(id).observed.cpu === "number");
        exec(w, node, ["kill", "-KILL", String(restarted.pid)]);
        await until("the Node to see the crash", 130, () => show(id).observed.restarts === 1);
        expect(show(id)).toMatchObject({ desired_state: "running", runtime_status: "active", observed: { state: "running", unknown: null } });
        const revived = at();
        expect(revived.pid).not.toBe(restarted.pid);

        const change = (body: object, more: object = {}) => run("PATCH", "/processes/" + id, body, { kind: "process.update", node, seconds: 60, ...more });
        const updated = await change({ command: ["/opt/proof-worker", "36002"], environment: { PROOF_SECRET: second } });
        // The Operation names what changed and not to what.
        expect(text("/operations/" + updated.id)).not.toContain("36002");
        const next = at();
        expect(next.active).toBe("active");
        expect(next.pid).not.toBe(revived.pid);
        expect(arguments_(next.pid)).toEqual(["sleep", "36002"]);
        expect(environment(next.pid)).toContain("PROOF_SECRET=" + second);
        expect(show(id)).toMatchObject({ desired_state: "running", runtime_config: { command: ["/opt/proof-worker", "36002"], environment: { PROOF_SECRET: REDACTED } } });
        await until("the second worker's line", 10, () => journal().includes("worker 36002 key=" + second));
        // The replaced secret still stands in older lines, and stays hidden there.
        expect(logs()).toContain("worker 36001 key=" + REDACTED);
        hidden();

        // A command that cannot be one is refused before anything moves.
        const before = { shown: { ...kept(id), updated_at: null }, at: at() };
        const same = () => expect({ shown: { ...kept(id), updated_at: null }, at: at() }).toEqual(before);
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

      const node = "node-b";
      const docker = () => dockerEgress(w, observations, node);

      // The fleet's allow list for Instances. No Instance lives in this world, so what a Node
      // shows of it is each new revision of its policy, and that private places stay closed
      // whatever the list says.
      async function allowList() {
        const path = "/egress";
        const list = () => ok("GET", path).data.egress_allow_domains;
        const bridge = script(w, node, `ip -4 -o addr show dev orbitinst0 scope global | awk 'NR==1 { split($4, a, "/"); print a[1] }'`);
        const ask = (url: string) =>
          script(w, node, `ip netns exec ${namespace} curl --noproxy '' -sS --max-time 5 --interface ${bridge.replace(/\d+$/, "250")} -x http://${bridge}:3128 -w '%{http_code}' ${url}`, 15);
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
