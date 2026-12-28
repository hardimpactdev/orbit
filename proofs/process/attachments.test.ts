import { expect, test } from "bun:test";
import { protect } from "../lib/diagnostics";
import { record, section } from "../lib/evidence";
import { exec, script, until } from "../lib/incus";
import { environment, inside, instances, records } from "../lib/instances";
import { dockerEgress, places, surroundings } from "./egress";

const node = "dev";
const REDACTED = "[REDACTED]";

test(
  "an Instance gets its Project's Processes, the Node services it names, and only the destinations it may reach",
  () =>
    record("app", "project-process/create", async (w, observations) => {
      const { facts, outcomes } = observations;
      const { ok, call, run, refuse, quiet, project, create, awake, destroy } = instances(w, observations);
      const slug = "proof-attachments";
      const own = `/projects/${slug}/processes`;
      const secret = "proof-" + crypto.randomUUID();
      protect(secret);

      const spec = { runtime: "systemd", command: ["/bin/sh", "-c", 'echo "worker started"; exec sleep 36100'], restart_policy: "always" };
      let worker: string;
      function definitions() {
        project(slug, { type: "laravel-package", root: "." });
        quiet(() => {
          expect(ok("GET", own).data).toEqual([]);
          const body = { name: "worker", environments: ["development"], spec: { ...spec, command: ["/bin/sleep", "1"], environment: { WORKER_TOKEN: secret } } };
          const made = ok("POST", own, body, { status: 201 }).data;
          worker = made.id;
          expect(made).toMatchObject({ name: "worker", environments: ["development"], spec: { runtime: "systemd", environment: { WORKER_TOKEN: REDACTED } } });
          // An update may send the redacted value back, which keeps the one that is stored.
          const changed = ok("PUT", `${own}/${worker}`, { ...body, spec: { ...spec, restart_on_deploy: true, environment: { WORKER_TOKEN: REDACTED } } }).data;
          expect(changed.spec).toMatchObject({ command: spec.command, restart_on_deploy: true });
          expect(ok("GET", `${own}/${worker}`).data).toMatchObject({ id: worker, name: "worker" });
          ok("POST", own, { name: "production-only", environments: ["production"], spec }, { status: 201 });
          expect(ok("GET", own).data.map((p: any) => p.name).toSorted()).toEqual(["production-only", "worker"]);
        });
        const good = { name: "other", environments: ["development"], spec };
        refuse(
          [
            [409, "project_process.name_taken", "POST", own, { ...good, name: "worker" }],
            [404, "not_found", "POST", "/projects/no-such-project/processes", good],
            [404, "not_found", "GET", own + "/none"],
            [404, "not_found", "PUT", own + "/none", good],
            [422, "validation.failed", "POST", own, { ...good, environments: [] }],
            [422, "validation.failed", "POST", own, { ...good, spec: { ...spec, runtime: "podman" } }],
            [422, "validation.failed", "POST", own, { ...good, spec: { ...spec, environment: { WORKER_TOKEN: REDACTED } } }],
          ],
          () => ok("GET", own).data,
        );
        for (const row of records(w, "SELECT spec FROM project_processes")) expect(row.spec).not.toContain(secret);
      }

      const at = (instance: any, source: string, seconds = 30) => inside(w, node, instance.container, source, { seconds });
      let first: any;
      let second: any;
      // Every Instance runs its own copy, under a unit of its own name.
      async function materialized() {
        first = await awake((await create(slug)).id);
        second = await create(slug, "feat-sibling");
        const pids: string[] = [];
        for (const instance of [first, second]) {
          const list = ok("GET", `/processes?target_type=instance&target_id=${instance.id}`).data;
          expect(list.map((p: any) => p.name)).toEqual(["worker"]);
          expect(list[0]).toMatchObject({ status: "active", desired_state: "running", runtime: "systemd", instance_id: instance.id });
          const unit = `orbit-process-${list[0].id}-worker.service`;
          await until("the worker in " + instance.name, 20, () => at(instance, `systemctl is-active ${unit} || true`) === "active");
          const [pid, user, token] = at(
            instance,
            `pid=$(systemctl show ${unit} -p MainPID --value); echo $pid; ps -o user= -p $pid; tr '\\0' '\\n' </proc/$pid/environ | sed -n 's/^WORKER_TOKEN=//p'`,
          ).split("\n");
          expect(Number(pid)).toBeGreaterThan(1);
          expect(user).not.toBe("root");
          expect(token === secret).toBe(true);
          pids.push(`${instance.id}:${list[0].id}`);
          expect(ok("GET", `/processes/${list[0].id}/logs?lines=20`).data.logs).toBeTruthy();
        }
        expect(new Set(pids).size).toBe(2);
        // The definition goes and what runs already stays.
        ok("DELETE", `${own}/${worker}`);
        refuse([[404, "not_found", "GET", `${own}/${worker}`]]);
        expect(ok("GET", `/processes?target_type=instance&target_id=${first.id}`).data).toHaveLength(1);
      }

      let around: ReturnType<typeof surroundings>;
      async function nodeService() {
        around = surroundings(w, node);
        const { images } = around;
        const bridge = script(w, node, `ip -4 -o addr show dev orbitinst0 scope global | awk 'NR==1 { split($4, a, "/"); print a[1] }'`);
        const elsewhere = w.ips[node];
        const service = (await run(
          "POST",
          "/processes",
          { target_type: "node", target_id: node, name: "service", runtime: "docker", image: images.one, ports: [`${bridge}:19870:80`, `${elsewhere}:19870:80`] },
          { kind: "process.create", node, seconds: 120 },
        )).input.process as number;
        const targets = `/instances/${first.id}/node-service-targets`;
        const body = { process_id: service, host_env_key: "SVC_HOST", port_env_key: "SVC_PORT" };
        const list = () => ok("GET", targets).data;
        expect(list()).toEqual([]);
        refuse(
          [
            [404, "not_found", "GET", "/instances/999999/node-service-targets"],
            [404, "not_found", "POST", "/instances/999999/node-service-targets", body],
            [404, "not_found", "DELETE", "/instances/999999/node-service-targets/1"],
            [404, "not_found", "DELETE", targets + "/999999"],
            [422, "validation.failed", "POST", targets, { ...body, host_env_key: "bad-key!" }],
            [422, "validation.failed", "POST", targets, { ...body, port_env_key: "SVC_HOST" }],
            [422, "instance.node_service_process_missing", "POST", targets, { ...body, process_id: 999999 }],
            [422, "instance.node_service_port_unpublished", "POST", targets, { ...body, port: 19871 }],
          ],
          list,
        );
        // Neither Instance reaches the port before one of them names it.
        const reach = (instance: any) =>
          at(instance, `curl -sS --noproxy '*' --max-time 3 http://${bridge}:19870/ 2>/dev/null || echo "refused $?"`);
        for (const instance of [first, second]) expect(reach(instance)).toMatch(/^refused (7|28)$/);

        const attached = ok("POST", targets, body).data;
        expect(attached).toMatchObject({ process_id: service, node, address: bridge, port: 19870, protocol: "tcp", changed: true });
        quiet(() => expect(ok("POST", targets, body).data).toMatchObject({ id: attached.id, changed: false, reason_code: "instance.node_service_target_unchanged" }));
        refuse([[409, "instance.node_service_environment_conflict", "POST", targets, { ...body, port: 19870, port_env_key: "OTHER_PORT" }]], list);
        expect(list()).toHaveLength(1);
        expect(list()[0]).toMatchObject({ host_env_key: "SVC_HOST", port_env_key: "SVC_PORT", address: bridge, port: 19870 });
        // An attachment opens the network and records the two names. It writes no value under
        // them, so the Project's own way of setting one does.
        expect(environment(w, node, first.container)).not.toHaveProperty("SVC_HOST");
        for (const [key, value] of [["SVC_HOST", bridge], ["SVC_PORT", "19870"]])
          await run("PUT", `/instances/${first.id}/environment/${key}`, { value }, { kind: "instance.sync_environment", node });
        // What the application does: read its settings and open the address they name.
        const use = () => at(first, `. <(grep '^SVC_' /srv/workspace/.env); curl -fsS --noproxy '*' --max-time 3 "http://$SVC_HOST:$SVC_PORT/"`);
        expect(use()).toBe("one");
        expect(reach(second)).toMatch(/^refused (7|28)$/);
        expect(environment(w, node, second.container)).not.toHaveProperty("SVC_HOST");

        // The service may change, as long as what the Instance relies on stays.
        const update = (change: object) => call("PATCH", "/processes/" + service, change);
        const moved = update({ ports: [`${bridge}:19871:80`] });
        facts.push({ moved: { status: moved.status, code: moved.code } });
        expect(moved).toMatchObject({ status: 409, code: "process.node_service_endpoint_in_use" });
        const removed = call("DELETE", "/processes/" + service);
        expect(removed).toMatchObject({ status: 409, code: "process.required_by_instance_node_service" });
        // The other address may go, because no Instance uses it. The Node itself asks: what an
        // Instance may reach is restricted.
        const fromNode = (address: string) =>
          script(w, node, `curl -sS --noproxy '*' --max-time 3 http://${address}:19870/ 2>/dev/null || echo "refused $?"`);
        expect([fromNode(bridge), fromNode(elsewhere)]).toEqual(["one", "one"]);
        await run("PATCH", "/processes/" + service, { ports: [`${bridge}:19870:80`] }, { kind: "process.update", node, seconds: 120 });
        expect([fromNode(bridge), fromNode(elsewhere)]).toEqual(["one", "refused 7"]);
        expect(use()).toBe("one");
        expect(list()).toHaveLength(1);
        expect(list()[0]).toMatchObject({ id: attached.id, address: bridge, port: 19870 });
        const readdressed = update({ ports: [`${elsewhere}:19870:80`] });
        expect(readdressed).toMatchObject({ status: 409, code: "process.node_service_endpoint_in_use" });
        await run("PATCH", "/processes/" + service, { image: images.two }, { kind: "process.update", node, seconds: 120 });
        expect(use()).toBe("two");
        expect(reach(second)).toMatch(/^refused (7|28)$/);

        const detached = await run("DELETE", `${targets}/${attached.id}`, undefined, { kind: "instance.node_service_detach", node, seconds: 60 });
        expect(detached.result).toMatchObject({ detached: true });
        expect(list()).toEqual([]);
        expect(reach(first)).toMatch(/^refused (7|28)$/);
        expect(exec(w, node, ["curl", "-fsS", "--noproxy", "*", `http://${bridge}:19870/`])).toBe("two");
        await run("DELETE", "/processes/" + service, undefined, { kind: "process.destroy", node, seconds: 60 });
        expect(exec(w, node, ["docker", "ps", "--all", "--quiet", "--filter", "label=orbit.process.id=" + service])).toBe("");
        outcomes.push({ id: "node-service", lane: "N", status: "succeeded", code: "detached" });
      }

      // An Instance has one way out, the Node's proxy, and the proxy knows which Instance asks.
      // Three names, all from this Node's hosts file: two lead to the public listener of the
      // surroundings, one to a private address.
      async function allowList() {
        const { public: open, gateway: closed } = places(w);
        script(w, node, `printf '%s\\n' '${open} api.allowed.example' '${open} elsewhere.example' '${closed} internal.allowed.example' >>/etc/hosts`);
        const connect = (instance: any, host: string, port = 443) =>
          at(
            instance,
            `proxy=$(ip route show default | awk 'NR==1 {print $3}')
exec 3<>/dev/tcp/$proxy/3128
printf 'CONNECT ${host}:${port} HTTP/1.1\\r\\nHost: ${host}:${port}\\r\\n\\r\\n' >&3
IFS=' ' read -r -t 8 _ status _ <&3
length=0
while IFS= read -r -t 5 line <&3; do
  line=\${line%$'\\r'}
  test -n "$line" || break
  case \${line,,} in content-length:*) length=\${line##*[: ]} ;; esac
done
# A tunnel leads to the listener, which answers. A refusal holds its reason.
if [ "$status" = 200 ]; then printf proof >&3; length=5; fi
IFS= read -r -t 5 -N "$length" answer <&3
echo "$status $answer"`,
          );
        const both = (wanted: Record<string, string>, instance = first) =>
          Object.fromEntries(Object.keys(wanted).map((host) => [host, connect(instance, host)]));
        const free = { "api.allowed.example": "200 reply", "elsewhere.example": "200 reply", "internal.allowed.example": "403 forbidden", "hub.orbit": "403 forbidden" };
        const limited = {
          "api.allowed.example": "200 reply",
          "elsewhere.example": "403 egress.domain_not_allowed",
          "internal.allowed.example": "403 forbidden",
          "hub.orbit": "403 egress.domain_not_allowed",
        };
        expect(both(free)).toEqual(free);
        // Going around the proxy leads nowhere.
        expect(at(first, `rc=0; timeout 3 bash -c 'exec 3<>/dev/tcp/${open}/443' 2>/dev/null || rc=$?; echo $rc`)).not.toBe("0");

        // A list of the Project's own, for a second Project's Instance to be free of.
        const stranger = "proof-stranger";
        project(stranger, { type: "laravel-package", root: "." });
        const outside = await awake((await create(stranger)).id);
        const patch = (domains: string[]) => quiet(() => ok("PATCH", "/projects/" + slug, { egress_allow_domains: domains }).data.egress_allow_domains);
        expect(patch(["*.allowed.example"])).toEqual(["*.allowed.example"]);
        const settled = (wanted: Record<string, string>) =>
          until("the Node's new policy", 25, () => connect(first, "elsewhere.example") === wanted["elsewhere.example"], true);
        await settled(limited);
        expect(both(limited)).toEqual(limited);
        expect(both(limited, second)).toEqual(limited);
        expect(both(free, outside)).toEqual(free);

        // The policy is on disk, so a proxy that starts anew never opens what was closed.
        script(w, node, "test -s /var/lib/orbit-proxy/egress.json; systemctl restart orbit-proxy.service", 30);
        await until("the proxy after its restart", 20, () => connect(first, "api.allowed.example") === "200 reply", true);
        expect(both(limited)).toEqual(limited);

        expect(patch([])).toEqual([]);
        await settled(free);
        expect(both(free)).toEqual(free);
        // The fleet's own list holds for every Project.
        quiet(() => ok("PATCH", "/egress", { egress_allow_domains: ["api.allowed.example"] }));
        await until("the fleet's policy", 25, () => connect(outside, "elsewhere.example") === limited["elsewhere.example"], true);
        const fleet = { ...limited, "internal.allowed.example": "403 egress.domain_not_allowed" };
        for (const instance of [outside, first]) expect(both(fleet, instance)).toEqual(fleet);
        quiet(() => ok("PATCH", "/egress", { egress_allow_domains: [] }));
        await settled(free);
        outcomes.push({ id: "allow-list", lane: "N", status: "403", code: "egress.domain_not_allowed" });
      }

      const docker = () => dockerEgress(w, observations, node, around);

      async function gone() {
        await destroy(second.id);
        await destroy(first.id);
        expect(ok("GET", "/processes").data).toEqual([]);
      }

      for (const part of [definitions, materialized, nodeService, allowList, docker, gone]) await section(observations, part.name, part);
    }),
  900000,
);
