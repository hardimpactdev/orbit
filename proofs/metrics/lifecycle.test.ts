import { expect, test } from "bun:test";
import { request } from "../lib/api";
import { protect } from "../lib/diagnostics";
import { record, section } from "../lib/evidence";
import { ask, fixture } from "../lib/fixture";
import { exec, script, until, type Guest } from "../lib/incus";
import { development, instances, production, records } from "../lib/instances";
import { checkRollout, type Rollout } from "./rollout";

// `app-b` serves production Instances and has no Docker.
const node = "dev", other = "app-a", bare = "app-b";
const exporters = "/metrics/exporters/";

test(
  "Metrics scrape every Node and awake Instance for real, replace an old cAdvisor in place, keep Instances as a whole and nothing inside them, and leave no trace when they go",
  () =>
    record("app", "metrics/enable", async (w, observations) => {
      const { facts, outcomes } = observations;
      const { ok, call, run, refuse, quiet, project, create, awake, power, destroy, show } = instances(w, observations);
      const [ip, otherIp] = [w.ips[node], w.ips[other]];
      const enable = (on: string, body?: object, more: object = {}) =>
        run("PUT", exporters + on, body, { kind: "metrics.exporter_enable", seconds: 180, ...more });
      const disable = (on: string) => run("DELETE", exporters + on, undefined, { kind: "metrics.exporter_disable", seconds: 120 });
      const converge = (on: string) => run("POST", `/nodes/${on}/converge`, {}, { kind: "node.converge", node: on, seconds: 300 });
      const status = () => ok("GET", "/metrics/status").data;
      const exporter = (on: string) => status().exporters.find((row: any) => row.node === on);
      const discovery = (as: Guest = node) => JSON.parse(request(w, "/metrics/discovery", "GET", undefined, { as }).text) as { targets: string[]; labels: Record<string, string> }[];
      // What Prometheus is told to scrape, one line per target.
      const targets = () => discovery().map(({ targets, labels }) => [labels.job, labels.node ?? "", targets[0], labels.__metrics_path__ ?? ""].join(" ").trim());
      const http = (guest: Guest, url: string) =>
        exec(w, guest, ["bash", "-c", 'curl -qsS --noproxy "*" --max-time 5 -o /dev/null -w "%{http_code}" "$1" 2>/dev/null || true', "status", url]);
      const text = (guest: Guest, url: string) => exec(w, guest, ["curl", "-qfsS", "--noproxy", "*", "--max-time", "10", url]);

      const cadvisor = (on: Guest = node) => {
        const id = exec(w, on, ["docker", "ps", "-aq", "--no-trunc", "--filter", "name=metrics-cadvisor-"]);
        if (!id) return undefined;
        expect(id.split("\n")).toHaveLength(1);
        const [c] = JSON.parse(exec(w, on, ["docker", "inspect", id]));
        return { id: c.Id, name: c.Name.slice(1), process: Number(c.Config.Labels["orbit.process.id"]), spec: c.Config.Labels["orbit.process.spec"], command: c.Config.Cmd, check: c.Config.Healthcheck?.Test, health: c.State.Health?.Status };
      };
      const current = {
        command: [`--listen_ip=${ip}`, "--port=19102", "--enable_metrics=cpu,memory", "--store_container_labels=false", "--docker_only=true", "--raw_cgroup_prefix_whitelist=/lxc.payload."],
        check: ["CMD", "wget", "-q", "-O", "/dev/null", `http://${ip}:19102/healthz`],
      };
      // The control group of an Instance's container, and what Prometheus keeps of it.
      const whole = (container: string) => `/lxc.payload.${development}_${container}`;
      const measures = ["container_cpu_usage_seconds_total", "container_memory_usage_bytes", "container_memory_working_set_bytes"];
      const rewrite = (what: "record" | "rules", process: number) =>
        exec(w, "gateway", ["python3", "-I", fixture(w, "gateway", "legacy_cadvisor.py"), what, "/var/lib/orbit/hub.db", "/etc/orbit/hub.env", String(process)]);
      // Puts the cAdvisor of an earlier release in the place of `now`, and answers its container's ID.
      const earlierCadvisor = (now: { process: number; name: string }, on: Guest = node) => {
        rewrite("record", now.process);
        return exec(w, on, ["python3", "-I", fixture(w, on, "legacy_cadvisor.py"), "container", now.name], "", 60);
      };
      const healthy = () => until("a healthy cAdvisor", 90, () => cadvisor()?.health === "healthy", true);

      await section(observations, "before anything runs", async () => {
        refuse([[409, "extension.disabled", "GET", "/metrics/status"], [409, "extension.disabled", "GET", "/analytics/credentials"]]);
        ok("POST", "/extensions/metrics/enable");
        expect(status()).toMatchObject({ enabled: false, prometheus: "missing", grafana: "missing", exporters: [] });
        expect(discovery()).toEqual([]);
        expect(request(w, "/metrics/grafana/authorize").status).toBe(204);
        const insights = request(w, "/metrics/task-insights");
        expect([insights.status, insights.headers["content-type"]]).toEqual([200, expect.stringContaining("text/plain")]);
        refuse(
          [
            [409, "metrics.assignment_missing", "GET", "/metrics/credentials"],
            [409, "metrics.assignment_missing", "POST", "/metrics/credentials/reset"],
            [422, "validation.failed", "POST", "/metrics", { node: "" }],
            [404, "not_found", "POST", "/metrics", { node: "no-such-node" }],
            [404, "not_found", "PUT", exporters + "no-such-node"],
            [422, "validation.failed", "PUT", exporters + node, { mode: "external", port: 0 }],
            [422, "validation.failed", "PUT", exporters + node, { mode: "docker", port: 9100 }],
            [422, "validation.failed", "PUT", exporters + node, { mode: "host", port: 19102 }],
          ],
          status,
        );
        // Turning off what is not there is done at once.
        await run("DELETE", "/metrics", undefined, { kind: "metrics.disable", seconds: 30 });
        await disable(node);
      });

      const instance = await section(observations, "an Instance to watch", async () => {
        project("proof-metrics");
        const instance = await awake((await create("proof-metrics")).id);
        await run("POST", "/routes", { domain: "proof-metrics.test", instance_id: instance.id }, { kind: "route.create", node, seconds: 60 });
        // The Nodes keep their firewall. The Hub probes them and Prometheus reads them from another host, over a bridge that
        // is no WireGuard network.
        const open = { gateway: [[node, "9100"], [other, "9100"], [other, "19103"], [bare, "9100"], [bare, "19102"]], [node]: [[other, "9100"], [other, "19102"], [bare, "9100"], [bare, "19102"]] } as const;
        for (const [from, ports] of Object.entries(open))
          for (const [on, port] of ports)
            await run("POST", `/nodes/${on}/firewall-rules`, { action: "allow", protocol: "tcp", port, source: w.ips[from as Guest] }, { kind: "firewall.allow", node: on, seconds: 60 });
        return instance;
      });

      await section(observations, "exporters", async () => {
        // A guest sees the host's own sensors. They are read one at a time and take seconds on a busy host, longer
        // than a probe may. A Node of its own has none of that.
        for (const on of [node, other, bare] as const) script(w, on, "mount -t tmpfs none /sys/class/hwmon");
        await enable(node);
        expect(exporter(node)).toMatchObject({ enabled: true, mode: "host", port: 9100, node_exporter: "running", cadvisor: "running" });
        const first = cadvisor()!;
        expect(first).toMatchObject(current);
        await healthy();
        // It answers on the private address only, and knows this Node's root, its containers and its Instances, not
        // the Node's own units.
        expect([http(node, `http://${ip}:19102/healthz`), http(node, "http://127.0.0.1:19102/healthz")]).toEqual(["200", "000"]);
        const groups = [...new Set([...text(node, `http://${ip}:19102/metrics`).matchAll(/[{,]id="([^"]*)"/g)].map((m) => m[1]))];
        expect(groups).toContain("/");
        expect(groups).toContain(whole(instance.container));
        expect(groups.some((id) => /^\/system\.slice\/docker-[0-9a-f]{64}\.scope$/.test(id))).toBe(true);
        expect(groups.filter((id) => id !== "/" && !id.startsWith("/lxc.payload.") && !/docker[-/][0-9a-f]{64}(\.scope)?$/.test(id))).toEqual([]);
        refuse([[409, "process.extension_managed", "PATCH", `/processes/${first.process}`, { restart_policy: "always" }]]);

        // Each probe reads the whole answer. One that hung up would leave a line per metric in this log.
        for (let i = 0; i < 5; i++) expect(exporter(node).node_exporter).toBe("running");
        const log = exec(w, node, ["bash", "-c", "journalctl -u prometheus-node-exporter -o cat --no-pager"]);
        expect(log).toContain("Listening on");
        expect(log).not.toMatch(/broken pipe|connection reset/i);

        // The same again, the other mode and back leave the healthy container alone.
        const same = () => expect(cadvisor()).toMatchObject({ id: first.id, health: "healthy" });
        const nodeExporter = () => exec(w, node, ["docker", "ps", "-aq", "--no-trunc", "--filter", "name=metrics-node-exporter-"]);
        await enable(node);
        same();
        await enable(node, { mode: "docker" });
        same();
        const docker = nodeExporter();
        expect(docker).toMatch(/^[0-9a-f]{64}$/);
        await enable(node, { mode: "docker" });
        same();
        expect(nodeExporter()).toBe(docker);
        await enable(node, { mode: "host" });
        same();
        expect(nodeExporter()).toBe("");
        expect(ok("GET", "/processes?node=" + other).data).toEqual([]);
      });

      await section(observations, "an earlier release's cAdvisor", async () => {
        const wanted = cadvisor()!;
        const legacy = earlierCadvisor(wanted);
        const old = cadvisor()!;
        expect(old).toMatchObject({ id: legacy, process: wanted.process });
        expect(old.command).not.toContain("--docker_only=true");
        expect(old.check).not.toEqual(current.check);
        expect(old.spec).not.toBe(wanted.spec);
        // A converge comes by itself and leaves a running container alone, old as it is.
        await converge(node);
        expect(cadvisor()!.id).toBe(legacy);
        // Asking for the exporter replaces it in place: the same Process, healthy when that ends.
        await enable(node);
        const replaced = cadvisor()!;
        expect(replaced).toMatchObject({ ...current, process: wanted.process, spec: wanted.spec, health: "healthy" });
        expect(replaced.id).not.toBe(legacy);
        await enable(node);
        expect(cadvisor()!.id).toBe(replaced.id);
        const kinds = records(w, `SELECT kind, status, json_extract(result, '$.outcome') AS outcome FROM operations WHERE kind IN ('process.update', 'process.destroy') AND CAST(json_extract(params, '$.process') AS TEXT) = '${wanted.process}'`);
        expect(kinds).toEqual([{ kind: "process.update", status: "succeeded", outcome: "applied" }]);
      });

      const prometheus = "http://127.0.0.1:19090";
      await section(observations, "the stack", async () => {
        await run("POST", "/metrics", { node }, { kind: "metrics.enable", seconds: 240 });
        expect(status()).toMatchObject({ enabled: true, prometheus: "running", grafana: "running" });
        refuse([[409, "metrics.node_changed", "POST", "/metrics", { node: other }]], status);
        const flags = text(node, prometheus + "/metrics").split("\n").filter((line) => line.startsWith("prometheus_tsdb_retention_limit_")).map((line) => Number(line.split(" ")[1]));
        expect(flags.toSorted((a, b) => a - b)).toEqual([32 * 86400, 20 * 1024 ** 3]);
        // The website dashboard reads this Prometheus.
        const grafana = exec(w, node, ["docker", "ps", "-q", "--filter", "name=metrics-grafana-"]);
        const dashboard = JSON.parse(exec(w, node, ["docker", "exec", grafana, "cat", "/etc/grafana/provisioning/dashboards/orbit-sites.json"]));
        expect([dashboard.uid, dashboard.panels[0].datasource.uid]).toEqual(["orbit-sites", "orbit-prometheus"]);

        // Its login is not in Docker's configuration, works over the private Route, and ends with a reset.
        const root = "/run/proof-root.crt";
        exec(w, "gateway", ["tee", root], exec(w, node, ["cat", "/var/lib/orbit/caddy/orbit-ca/root.crt"]) + "\n");
        const page = (path: string, more: string[] = [], from: Guest = "gateway") =>
          exec(w, from, ["curl", "-qsS", "--noproxy", "*", "--max-time", "10", "--cacert", from === node ? "/var/lib/orbit/caddy/orbit-ca/root.crt" : root, "--resolve", `metrics.test:443:${ip}`, "-o", "/dev/null", "-w", "%{http_code}", ...more, "https://metrics.test" + path]);
        const login = () => {
          const reply = request(w, "/metrics/credentials", "GET", undefined, { seconds: 20 });
          const { url, username, password } = JSON.parse(reply.text).data;
          protect(password);
          expect([url, username, reply.headers["cache-control"]]).toEqual(["https://metrics.test", "admin", "no-store"]);
          return password as string;
        };
        const user = (password: string) => {
          exec(w, "gateway", ["bash", "-c", "umask 077; cat >/run/proof-grafana"], `user = "admin:${password}"\n`);
          return page("/api/user", ["-K", "/run/proof-grafana"]);
        };
        const password = login();
        expect(password).not.toBe("admin");
        expect(exec(w, node, ["docker", "inspect", grafana])).not.toContain(password);
        expect([user(password), user("admin")]).toEqual(["200", "401"]);
        await run("POST", "/metrics/credentials/reset", undefined, { kind: "metrics.credentials_reset", seconds: 60 });
        const next = login();
        expect([next === password, user(next), user(password)]).toEqual([false, "200", "401"]);
        // Grafana lets in who may use the Hub, and nobody else, not even its own Node.
        expect([page("/"), page("/", [], node)]).toEqual(["200", "403"]);
        // Only the Node that hosts Grafana may say for whom it asks.
        const asks = (as: Guest, headers: string[] = []) => request(w, "/metrics/grafana/authorize", "GET", undefined, { as, headers }).status;
        expect([asks("gateway"), asks("denied"), asks("gateway", ["X-Orbit-Forwarded-Peer: " + otherIp])]).toEqual([204, 403, 403]);
        refuse([[403, "metrics.scraper_required", "GET", "/metrics/discovery"]]);
      });

      const watched = `frankenphp ${node} ${ip}:19101 /frankenphp/${instance.id}`;
      await section(observations, "discovery", async () => {
        // The converge enrolls the second Node's exporter by itself, now that something scrapes it.
        await converge(other);
        expect(exporter(other)).toMatchObject({ enabled: true, mode: "host", node_exporter: "running" });
        const always = [`node_exporter ${node} ${ip}:9100`, `cadvisor ${node} ${ip}:19102`, `caddy ${node} ${ip}:19101 /metrics`, `node_exporter ${other} ${otherIp}:9100`];
        expect(targets()).toEqual(expect.arrayContaining(always));
        // A development Instance is watched when it asks for it, while it is awake, and until it takes that back.
        expect([show(instance.id).metrics, targets().includes(watched)]).toEqual([false, false]);
        quiet(() => expect(ok("PATCH", "/instances/" + instance.id, { metrics: true }).data.metrics).toBe(true));
        expect(targets()).toContain(watched);
        for (const path of ["/metrics", "/frankenphp/" + instance.id]) expect(text(node, `http://${ip}:19101${path}`)).toMatch(/^# HELP /m);
        expect([http(node, `http://${ip}:19101/config/`), http(other, `http://${ip}:19101/metrics`)]).toEqual(["404", expect.stringMatching(/^(000|403|404)$/)]);

        // Prometheus reads the list and every address on it, over the Nodes' own firewalls.
        const up = () => (ask(w, node, prometheus + "/api/v1/targets?state=active").data.activeTargets as any[]).map((t) => ({ job: t.labels.job, node: t.labels.node ?? "", health: t.health, url: t.scrapeUrl }));
        const live = ["prometheus", "grafana", "task-insights", "node_exporter", "cadvisor", "caddy", "frankenphp"];
        await until("every target of this Node to be scraped", 100, () => live.every((job) => up().some((t) => t.job === job && (t.node === node || t.node === "") && t.health === "up")), true);
        await until("the exporters of the second Node to be scraped", 100, () => ["node_exporter", "cadvisor"].every((job) => up().some((t) => t.job === job && t.node === other && t.health === "up")), true);
        facts.push({ targets: up() });
        const query = (q: string) => ask(w, node, `${prometheus}/api/v1/query?query=${encodeURIComponent(q)}`).data.result as any[];
        expect(query(`node_uname_info{node="${node}"}`)).toHaveLength(1);
        expect(query(`container_cpu_usage_seconds_total{node="${node}"}`).length).toBeGreaterThan(1);

        // Reading the list wakes nobody, and a sleeping Instance is not on it.
        await power(instance.id, "sleep");
        expect(targets()).not.toContain(watched);
        expect(show(instance.id).power).toBe("asleep");
        expect(targets()).toEqual(expect.arrayContaining(always));
        await power(instance.id, "wake");
        expect(targets()).toContain(watched);
        quiet(() => expect(ok("PATCH", "/instances/" + instance.id, { metrics: null }).data).toMatchObject({ power: "awake", metrics: false }));
        expect(targets()).not.toContain(watched);
      });

      // An installation of an earlier release: two Nodes whose cAdvisor reports every control group, and a Prometheus that keeps
      // all of it. The Nodes are changed one at a time.
      await section(observations, "what is kept of an Instance", async () => {
        const api = (path: string) => ask(w, node, prometheus + "/api/v1/" + path).data;
        const query = (q: string) => api("query?query=" + encodeURIComponent(q)).result as { metric: Record<string, string>; value: [number, string]; values: [number, string][] }[];
        const number = (q: string) => Number(query(q)[0]?.value[1] ?? Number.NaN);
        const container = instance.container as string;
        const insides = "/lxc[.]payload[.][^/]+/.+";
        // The samples as Prometheus stored them, with the time of each.
        const samples = (on: string, more: string, range = "30m") => query(`{__name__=~"container_.+",node="${on}"${more}}[${range}]`);
        const last = (series: { values: [number, string][] }) => series.values.at(-1)![0];
        const latest = (on: string, id: string) => Math.max(0, ...query(`container_memory_usage_bytes{node="${on}",id=~"${id}"}[30m]`).map(last));
        const scraped = (on: string) => {
          const of = (metric: string) => number(`${metric}{job="cadvisor",node="${on}"}`);
          return { at: number(`timestamp(up{job="cadvisor",node="${on}"})`), exported: of("scrape_samples_scraped"), stored: of("scrape_samples_post_metric_relabeling") };
        };
        // Two whole scrapes after `time`: a sample can be up to a minute older than its scrape.
        const after = (time: number, on: string) => until(`two scrapes of ${on}`, 210, () => scraped(on).at > time + 65, true);
        const seconds = () => Number(exec(w, node, ["date", "+%s.%N"]));

        const docker = (...args: string[]) => exec(w, node, ["docker", ...args], "", 60);
        const file = "/etc/prometheus/prometheus.yml";
        const server = () => docker("ps", "-q", "--no-trunc", "--filter", "name=metrics-prometheus-");
        const config = () => docker("exec", server(), "cat", file);
        const enableStack = () => run("POST", "/metrics", { node }, { kind: "metrics.enable", seconds: 240 });

        // Systems with units inside, from the Instance image. They have a project of their own, because Orbit's gives each
        // container IDs that no other has, and a small host has none for twenty.
        const project = "proof";
        const filler = (i: number) => `/lxc.payload.${project}_filler-${i}`;
        const fill = (on: Guest, source: string, pool: string, count: number) =>
          script(
            w,
            on,
            `
{
incus project create ${project} -c features.images=false -c features.profiles=false -c features.storage.volumes=false --quiet
folder=$(mktemp -d /var/tmp/proof-XXXXXX)
incus image export "$(incus image list --project ${source} -f csv -c f | head -n 1)" $folder/image --project ${source} --quiet
incus image import $folder/image* --alias proof-filler --quiet
rm -r $folder
seq 1 ${count} | xargs -P 4 -I '{}' incus launch proof-filler 'filler-{}' --project ${project} --no-profiles --storage ${pool} --quiet >/dev/null 2>&1
} </dev/null
`,
            240,
          );
        const empty = (on: Guest) =>
          script(
            w,
            on,
            `
# The whole group is read before a command could take the rest of this script for its input.
{
incus delete --force --project ${project} $(incus list --project ${project} -f csv -c n)
incus image delete proof-filler
incus project delete ${project}
} </dev/null
`,
            120,
          );
        const poolOf = (on: Guest, source: string) => exec(w, on, ["incus", "profile", "device", "get", "default", "root", "pool", "--project", source]);
        const count = 21;
        fill(node, development, poolOf(node, development), count);

        const wanted = config();
        const process = cadvisor()!, unasked = cadvisor(other)!;
        const old = earlierCadvisor(process), oldOther = earlierCadvisor(unasked, other);
        rewrite("rules", Number(docker("inspect", "-f", '{{index .Config.Labels "orbit.process.id"}}', server())));
        const earlier = wanted.slice(0, wanted.indexOf("    metric_relabel_configs:"));
        exec(w, node, ["bash", "-c", 'cat >/run/proof-prometheus.yml && docker cp -q /run/proof-prometheus.yml "$1:$2" && docker kill -s HUP "$1"', "earlier", server(), file], earlier);
        await after(seconds(), node);
        await after(seconds() - 60, other);
        const before = scraped(node);
        const untouched = (step: string) => {
          const now = scraped(other);
          expect({ step, stored: now.stored, cadvisor: cadvisor(other)!.id }).toEqual({ step, stored: now.exported, cadvisor: oldOther });
          expect(now.stored).toBeGreaterThan(500);
        };
        const current3m = samples(node, "", "3m");
        const containers = (all: typeof current3m) => new Set(all.map(({ metric }) => metric.id).filter((id) => /^\/lxc\.payload\.[^/]+$/.test(id ?? ""))).size;
        expect(containers(current3m)).toBeGreaterThan(20);
        expect(latest(node, insides)).toBeGreaterThan(0);

        // Everything that runs here and must go on: every other container, and the Instance.
        const others = () => docker("ps", "-q", "--no-trunc").split("\n").filter((id) => id !== cadvisor()!.id).toSorted().map((id) => docker("inspect", "-f", "{{.Id}} {{.State.StartedAt}} {{.State.Pid}}", id));
        const pids = () =>
          [[container, development], ...Array.from({ length: count }, (_, i) => [`filler-${i + 1}`, project])].map(([name, of]) => JSON.parse(exec(w, node, ["incus", "query", `/1.0/instances/${name}/state?project=${of}`])).pid as number);
        const running = { others: others(), pids: pids() };

        // Enabling the stack gives no Node a rule that it did not take.
        await enableStack();
        expect(config()).toBe(earlier.trimEnd());

        // Prometheus cannot check the rule: nothing changes, and the earlier exporter serves on.
        const promtool = (from: string, to: string) => docker("exec", "-u", "0", server(), "mv", "/bin/" + from, "/bin/" + to);
        promtool("promtool", "promtool.off");
        await enable(node, undefined, { status: "failed", code: "metrics.exporter_action_failed" });
        promtool("promtool.off", "promtool");
        expect([cadvisor()!.id, config()]).toEqual([old, earlier.trimEnd()]);
        expect(http(node, `http://${ip}:19102/healthz`)).toBe("200");

        const began = seconds();
        await enable(node);
        const changed = seconds();
        const now = cadvisor()!;
        expect(now).toMatchObject({ ...current, process: process.process, health: "healthy" });
        expect(now.id).not.toBe(old);
        const taken = config();
        expect(taken).toContain(`${ip.replaceAll(".", "\\.")}:19102`);
        expect(taken).not.toContain(otherIp.replaceAll(".", "\\."));
        expect({ others: others(), pids: pids() }).toEqual(running);
        // The second changes nothing.
        const reloaded = () => text(node, prometheus + "/metrics").split("\n").find((line) => line.startsWith("prometheus_config_last_reload_success_timestamp_seconds "));
        const loaded = reloaded();
        await enable(node);
        expect([cadvisor()!.id, reloaded(), config()]).toEqual([now.id, loaded, taken]);

        await after(changed, node);
        await after(changed, other);
        untouched("another Node took the rule");
        const all = samples(node, "");
        // A series is stored after the change when a sample of it is newer than the change.
        const kept = all.filter((series) => last(series) > changed);
        const wholes = new Set(kept.map(({ metric }) => metric.id));
        expect([...wholes].filter((id) => id !== "/" && !/^\/lxc\.payload\.[^/]+$/.test(id!) && !/^\/system\.slice\/docker-[0-9a-f]{64}\.scope$/.test(id!))).toEqual([]);
        expect(containers(kept)).toBe(containers(current3m));
        expect(kept.filter(({ metric }) => metric.id === whole(container)).map(({ metric }) => metric.__name__).toSorted()).toEqual(measures);
        const size = { instances: containers(current3m), series_before: new Set(current3m.map(({ metric }) => JSON.stringify(metric))).size, series_after: kept.length, samples_before: before.stored, samples_after: scraped(node).stored, exported_before: before.exported, exported_after: scraped(node).exported };

        // One line for each measure of the Instance, with samples on both sides.
        const lines = measures.map((measure) => {
          const [line, ...more] = query(`${measure}{node="${node}",id="${whole(container)}"}[30m]`);
          expect(more).toEqual([]);
          return { measure, times: line.values.map(([time]) => time) };
        });
        expect(number(`resets(container_cpu_usage_seconds_total{node="${node}",id="${whole(container)}"}[30m])`)).toBe(0);

        // Its Process keeps what Prometheus loaded: one that is made again from it starts with the rule.
        const first = server();
        const id = Number(docker("inspect", "-f", '{{index .Config.Labels "orbit.process.id"}}', first));
        await run("PATCH", "/processes/" + id, { environment: { PROOF: "replaced" } }, { kind: "process.update", node, seconds: 180 });
        expect([server() === first, config()]).toEqual([false, taken]);
        await enableStack();
        expect(config()).toBe(taken);

        // Turned off and on again, it is the same.
        await disable(node);
        expect(cadvisor()).toBeUndefined();
        await enable(node);
        expect(cadvisor()).toMatchObject(current);
        expect(config()).toBe(taken);

        // Prometheus follows an Instance that comes, one that stops and one that is removed, through the same cAdvisor.
        const follower = cadvisor()!.id;
        const created = seconds();
        const next = await awake((await create("proof-metrics", "second")).id);
        const id2 = whole(next.container), stoppedId = filler(1);
        const times = (id: string) => measures.map((measure) => query(`${measure}{node="${node}",id="${id}"}[30m]`).flatMap(({ values }) => values.map(([time]) => time)));
        await until("the new Instance in Prometheus", 210, () => times(id2).every((all) => all.length > 0), true);
        exec(w, node, ["incus", "stop", "--project", project, "filler-1"], "", 60);
        await destroy(next.id);
        const gone = seconds();
        await after(gone, node);
        expect(latest(node, "/lxc[.]payload[.][^/]+")).toBeGreaterThan(gone);
        const [stopped, removed] = [stoppedId, id2].map((id) => times(id).flat().toSorted((a, b) => a - b));
        const rollout: Rollout = { size, change: { began, changed }, lines, follow: { created, gone, exporter: [follower, cadvisor()!.id], removed, stopped } };
        facts.push({ rollout });
        checkRollout(rollout);
        empty(node);

        // Then the other Node is asked for, and the first keeps the rule.
        await enable(other);
        expect(cadvisor(other)!.id).not.toBe(oldOther);
        const both = seconds();
        await after(both, other);
        expect(config()).toContain(otherIp.replaceAll(".", "\\."));
        expect(config()).toContain(`${ip.replaceAll(".", "\\.")}:19102`);
        expect(latest(other, insides)).toBeLessThan(both);

        // A Node with Incus and no Docker is measured by a service of its own.
        expect(script(w, bare, "command -v docker || true")).toBe("");
        fill(bare, production, poolOf(bare, production), 1);
        await enable(bare);
        expect(exporter(bare)).toMatchObject({ enabled: true, mode: "host", node_exporter: "running", cadvisor: "running" });
        const bareIp = w.ips[bare];
        expect(targets()).toContain(`cadvisor ${bare} ${bareIp}:19102`);
        const bareSince = seconds();
        const unit = () => script(w, bare, "systemctl show -p ActiveState,MainPID,User,DynamicUser orbit-cadvisor.service");
        const service = unit();
        expect(service).toContain("ActiveState=active");
        await enable(bare);
        expect(unit()).toBe(service);
        await after(bareSince, bare);
        const bareKept = samples(bare, "");
        expect(new Set(bareKept.map(({ metric }) => metric.id).filter(Boolean))).toEqual(new Set(["/", filler(1)]));
        expect(bareKept.filter(({ metric }) => metric.id !== "/" && metric.id).map(({ metric }) => metric.__name__).toSorted()).toEqual(measures);
        expect(scraped(bare).exported).toBeGreaterThan(scraped(bare).stored);
        await disable(bare);
        await converge(bare);
        expect(exporter(bare)).toMatchObject({ enabled: false, cadvisor: "missing" });
        expect(script(w, bare, "ls /etc/systemd/system/orbit-cadvisor.service /opt/orbit/cadvisor 2>/dev/null || true")).toBe("");
        empty(bare);
        outcomes.push({ id: "metrics-instances", lane: "LIVE", status: "kept", code: "whole instances only" });
      });

      await section(observations, "disabled and external exporters", async () => {
        await disable(other);
        await converge(other);
        expect(exporter(other)).toMatchObject({ enabled: false, mode: "host", node_exporter: "missing", cadvisor: "missing" });
        expect(targets().filter((line) => line.includes(` ${other} `))).toEqual([]);
        // One that somebody else runs is only looked at.
        await enable(other, { mode: "external", port: 19103 }, { status: "failed", code: "metrics.exporter_not_running" });
        exec(w, other, ["systemd-run", "--quiet", "--unit=proof-exporter", "/usr/bin/prometheus-node-exporter", `--web.listen-address=${otherIp}:19103`]);
        await until("the external exporter", 10, () => http(other, `http://${otherIp}:19103/metrics`) === "200", true);
        await enable(other, { mode: "external", port: 19103 });
        expect(targets()).toContain(`node_exporter ${other} ${otherIp}:19103`);
        await disable(other);
        expect(exec(w, other, ["systemctl", "is-active", "proof-exporter"])).toBe("active");
        script(w, other, "systemctl stop proof-exporter");
      });

      await section(observations, "analytics without a stack", async () => {
        const path = "/analytics/credentials";
        ok("POST", "/extensions/analytics/enable");
        expect(ok("GET", path).data).toEqual({ configured: false, driver: "plausible_ce" });
        const key = crypto.randomUUID();
        protect(key);
        const production = `/instances/${instance.id}/analytics`;
        refuse(
          [
            [422, "validation.failed", "PUT", path, { api_key: "short" }],
            [422, "validation.failed", "PUT", path, { api_key: "x".repeat(513) }],
            [422, "validation.failed", "PUT", path, { api_key: "proof-key-with\nbreak" }],
            [422, "validation.failed", "POST", "/analytics", { node: "" }],
            [404, "not_found", "POST", "/analytics", { node: "no-such-node" }],
            [422, "validation.failed", "POST", "/analytics/update", { version: "not-semver" }],
            [409, "analytics.assignment_missing", "POST", "/analytics/update", { version: "2.1.4" }],
            [409, "analytics.production_required", "POST", production],
            [404, "not_found", "POST", "/instances/999999/analytics"],
            [422, "validation.failed", "POST", production, { host: "x.test" }],
          ],
          () => ok("GET", path).data,
        );
        const saved = quiet(() => request(w, path, "PUT", { api_key: key }));
        expect([saved.status, JSON.parse(saved.text).data]).toEqual([200, { configured: true, driver: "plausible_ce" }]);
        expect(saved.text).not.toContain(key);
        const stored = exec(w, "gateway", ["sqlite3", "-readonly", "/var/lib/orbit/hub.db", ".dump analytics%"]);
        expect(stored).toContain("INSERT INTO");
        expect(stored).not.toContain(key);
        expect(ok("DELETE", path).data.configured).toBe(false);
        await run("DELETE", "/analytics", undefined, { kind: "analytics.disable", seconds: 30 });
      });

      // No stack runs here, so a source that is accepted ends at the missing stack.
      await section(observations, "which Route of a production Instance is tracked", async () => {
        const front = "proof-analytics-front.example.com", direct = "proof-analytics.test";
        // A public Route has its Node ask Let's Encrypt for a certificate. No proof may do that.
        script(w, other, "echo '127.0.0.1 acme-v02.api.letsencrypt.org' >>/etc/hosts");
        await awake(instance.id);
        const cloned = await run("POST", `/instances/${instance.id}/clone`, { node: other, name: "production", domain: direct }, { kind: "instance.clone", seconds: 300 });
        const id = cloned.input.instance_id as number;
        expect(show(id)).toMatchObject({ kind: "production", status: "active", node: other, domain: direct });
        const at = `/instances/${id}/analytics`;
        const tracked = () => ok("GET", at).data;
        const route = async (domain: string, more: object) =>
          (await run("POST", "/routes", { domain, node: other, ...more }, { kind: "route.create", node: other, seconds: 180 })).input.route_id as number;
        type Refused = [number, string, string, string, object?];
        const missing = (body?: object): Refused => [409, "analytics.assignment_missing", "POST", at, body];

        const routes = [await route(front, { publication: "public", upstream: "https://" + direct })];
        refuse(
          [
            [422, "validation.failed", "POST", at, { domain: front, extra: 1 }],
            [409, "analytics.source_unavailable", "POST", at, { domain: "proof-analytics-unknown.example.com" }],
            missing(),
            missing({ domain: direct }),
            missing({ domain: front }),
          ],
          tracked,
        );
        // Which one it takes by itself shows once the name it would track the front under is taken.
        routes.push(await route("analytics." + front, { publication: "public", upstream: "http://127.0.0.1:18080" }));
        refuse([[409, "analytics.host_taken", "POST", at], [409, "analytics.host_taken", "POST", at, { domain: front }], missing({ domain: direct })], tracked);
        await run("DELETE", "/routes/" + routes.pop(), undefined, { kind: "route.destroy", node: other, seconds: 60 });

        // With a second public Route in front, somebody has to say which.
        routes.push(await route("www." + front, { publication: "public", upstream: `https://${direct}:443` }));
        refuse([[409, "analytics.source_ambiguous", "POST", at], missing({ domain: front })], tracked);
        expect(tracked()).toMatchObject({ instance_id: id, enabled: false, hosts: [] });

        for (const id of routes) await run("DELETE", "/routes/" + id, undefined, { kind: "route.destroy", node: other, seconds: 60 });
        await run("DELETE", "/instances/" + id, undefined, { kind: "instance.destroy", node: other, seconds: 120 });
        outcomes.push({ id: "analytics-source", lane: "N", status: "refused", code: "analytics.source_ambiguous" });
      });

      await section(observations, "teardown", async () => {
        await run("DELETE", "/metrics", undefined, { kind: "metrics.disable", seconds: 120 });
        // Without a scraper Caddy closes its listener. The exporter itself stays until somebody turns it off.
        expect([http(node, `http://${ip}:19101/metrics`), http(node, `http://${ip}:9100/metrics`)]).toEqual(["000", "200"]);
        await disable(node);
        expect(status()).toMatchObject({ enabled: false, prometheus: "missing", grafana: "missing" });
        expect(cadvisor()).toBeUndefined();
        const left = script(w, node, `docker ps -a --format '{{.Names}}' | grep metrics- || true
systemctl is-active prometheus-node-exporter || true
ls /etc/systemd/system/prometheus-node-exporter.service.d 2>/dev/null || true
ss -Hltn 'sport = :9100 or sport = :19090 or sport = :13000 or sport = :19101 or sport = :19102'`);
        expect(left).toMatch(/^(inactive|failed|unknown)$/);
        expect(ok("GET", "/routes").data.map((route: any) => route.domain)).toEqual(["proof-metrics.test"]);
        outcomes.push({ id: "metrics", lane: "LIVE", status: "removed", code: "nothing left" });
      });
      facts.push({ call: call("GET", "/metrics/status").status });
    }),
  2_700_000,
);
