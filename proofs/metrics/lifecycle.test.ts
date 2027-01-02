import { expect, test } from "bun:test";
import { request } from "../lib/api";
import { byInstance, cadvisorGaps, lineGaps, moveGaps, type Series } from "../lib/cadvisor";
import { protect } from "../lib/diagnostics";
import { record, section } from "../lib/evidence";
import { ask, fixture } from "../lib/fixture";
import { boot, exec, incusAsync, script, until, type Guest } from "../lib/incus";
import { development, instances, records } from "../lib/instances";
import { agentPid } from "../lib/lifecycle";

// `other` has Docker for its database servers. `bare` hosts production Instances without it.
const node = "dev", other = "app-a", bare = "app-b", hub: Guest = "gateway";
const exporters = "/metrics/exporters/";
const prometheus = "http://127.0.0.1:19090";
// Prometheus scrapes once a minute. cAdvisor gives each sample the time it measured at, which moves by some seconds.
const scrape = 60, every = 90;
// Development Instances that are only their cgroups, beside the real ones.
const simulated = { first: 900001, count: 22 };

test(
  "Metrics scrape every Node and awake Instance for real, replace an old cAdvisor in place without a break in any Instance's line, and leave no trace when they go",
  () =>
    record("app", "metrics/enable", async (w, observations, initial) => {
      const { facts, outcomes } = observations;
      const { ok, call, run, refuse, quiet, project, create, awake, power, destroy, show, online } = instances(w, observations);
      const [ip, otherIp, bareIp] = [w.ips[node], w.ips[other], w.ips[bare]];
      const enable = (on: string, body?: object, more: object = {}) =>
        run("PUT", exporters + on, body, { kind: "metrics.exporter_enable", seconds: 180, ...more });
      const disable = (on: string) => run("DELETE", exporters + on, undefined, { kind: "metrics.exporter_disable", seconds: 120 });
      const converge = (on: string) => run("POST", `/nodes/${on}/converge`, {}, { kind: "node.converge", node: on, seconds: 300 });
      const status = () => ok("GET", "/metrics/status").data;
      const dashboard = () => ok("GET", "/insights/dashboard?period=24h").data;
      const exporter = (on: string) => status().exporters.find((row: any) => row.node === on);
      const discovery = (as: Guest = node) => JSON.parse(request(w, "/metrics/discovery", "GET", undefined, { as }).text) as { targets: string[]; labels: Record<string, string> }[];
      // What Prometheus is told to scrape, one line per target.
      const targets = () => discovery().map(({ targets, labels }) => [labels.job, labels.node ?? "", targets[0], labels.__metrics_path__ ?? ""].join(" ").trim());
      const http = (guest: Guest, url: string) =>
        exec(w, guest, ["bash", "-c", 'curl -qsS --noproxy "*" --max-time 5 -o /dev/null -w "%{http_code}" "$1" 2>/dev/null || true', "status", url]);
      const text = (guest: Guest, url: string) => exec(w, guest, ["curl", "-qfsS", "--noproxy", "*", "--max-time", "10", url]);

      const cadvisor = () => {
        const id = exec(w, node, ["docker", "ps", "-aq", "--no-trunc", "--filter", "name=metrics-cadvisor-"]);
        if (!id) return undefined;
        expect(id.split("\n")).toHaveLength(1);
        const [c] = JSON.parse(exec(w, node, ["docker", "inspect", id]));
        return { id: c.Id, name: c.Name.slice(1), process: Number(c.Config.Labels["orbit.process.id"]), spec: c.Config.Labels["orbit.process.spec"], command: c.Config.Cmd, check: c.Config.Healthcheck?.Test, health: c.State.Health?.Status, started: c.State.StartedAt, restarts: c.RestartCount };
      };
      const current = {
        command: [`--listen_ip=${ip}`, "--port=19102", "--enable_metrics=cpu,memory", "--store_container_labels=false", "--docker_only=true", "--raw_cgroup_prefix_whitelist=/lxc.payload."],
        check: ["CMD", "wget", "-q", "-O", "/dev/null", `http://${ip}:19102/healthz`],
      };
      const healthy = () => until("a healthy cAdvisor", 90, () => cadvisor()?.health === "healthy", true);
      const nativeUnit = (on: Guest) => script(w, on, "systemctl is-active orbit-cadvisor || true");
      const query = (q: string, more = "") => ask(w, node, `${prometheus}/api/v1/query?query=${encodeURIComponent(q)}${more}`).data.result as any[];
      const seconds = () => Date.now() / 1000;
      // The Instances whose own group a Node's cAdvisor reports now.
      const measured = (on: Guest, url: string) =>
        [...new Set([...text(on, url + "/metrics").matchAll(/^container_memory_working_set_bytes\{id="\/lxc\.payload\.[^/"]+_instance-(\d+)"/gm)].map((m) => Number(m[1])))].toSorted((a, b) => a - b);

      await section(observations, "before anything runs", async () => {
        refuse([[409, "extension.disabled", "GET", "/metrics/status"], [409, "extension.disabled", "GET", "/analytics/credentials"]]);
        ok("POST", "/extensions/metrics/enable");
        expect(status()).toMatchObject({ enabled: false, prometheus: "missing", grafana: "missing", exporters: [] });
        expect(discovery()).toEqual([]);
        expect(request(w, "/metrics/grafana/authorize").status).toBe(204);
        const insights = request(w, "/metrics/task-insights");
        // Tasks is off here, so there is nothing to ask the Metrics node.
        expect([insights.status, insights.headers["content-type"], insights.text]).toEqual([200, expect.stringContaining("text/plain"), ""]);
        // The Dashboard answers without its sources, and says of each why it has nothing.
        const { sources, series, sites } = dashboard();
        expect(sources).toMatchObject({ metrics: { status: "unavailable", reason: "not_configured" }, visitors: { status: "unavailable", reason: "disabled" }, failed_operations: { status: "available" } });
        expect([sites, new Set(series.map((one: any) => one.current.value))]).toEqual([null, new Set([null])]);
        for (const read of ["routes", "activity", "schedules", "databases", "processes"])
          expect(ok("GET", `/insights/${read}?period=24h`).data.sources).toMatchObject({ metrics: { status: "unavailable", reason: "not_configured" } });
        // The counters count since the Hub started, also while Metrics was off.
        const counters = request(w, "/metrics/counters");
        expect([counters.status, counters.headers["content-type"]]).toEqual([200, expect.stringContaining("text/plain")]);
        expect(counters.text).toMatch(/^orbit_operations_total\{epoch="[0-9a-f]{32}",kind="[^"]+",node="[^"]+",status="succeeded"\} [1-9]/m);
        expect(counters.text).toMatch(/^orbit_commands_total\{epoch="[0-9a-f]{32}",command="extension:enable",caller="[^"]+",status="succeeded"\} [1-9]/m);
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
        // The Nodes keep their firewall. No tunnel joins them here, so the readers from other hosts are let in one by one: the Hub's
        // probes, and Prometheus.
        for (const [on, port, source] of [[node, "9100", hub], [other, "9100", hub], [other, "19103", hub], [other, "19102", node], [bare, "9100", hub], [bare, "19104", hub], [bare, "19104", node]] as const)
          await run("POST", `/nodes/${on}/firewall-rules`, { action: "allow", protocol: "tcp", port, source: w.ips[source] }, { kind: "firewall.allow", node: on, seconds: 60 });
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
        // It answers on the private address only, and knows this Node's root, its containers and its Instances, with what
        // runs inside them, but not the Node's own units.
        expect([http(node, `http://${ip}:19102/healthz`), http(node, "http://127.0.0.1:19102/healthz")]).toEqual(["200", "000"]);
        const groups = [...new Set([...text(node, `http://${ip}:19102/metrics`).matchAll(/[{,]id="([^"]*)"/g)].map((m) => m[1]))];
        expect(groups).toContain("/");
        // cAdvisor sees at least itself in Docker, which the Instances cannot stand in for.
        const container = new RegExp(`^/(system\\.slice/docker-|docker/)${first.id}(\\.scope)?$`);
        expect(groups.filter((id) => container.test(id))).toHaveLength(1);
        expect(groups.filter((id) => new RegExp(`^/lxc\\.payload\\.[^/]+_instance-${instance.id}$`).test(id))).toHaveLength(1);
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
        for (const path of ["/metrics/counters", "/metrics/task-insights", "/metrics/bus"])
          expect(["denied" as Guest, node].map((as) => request(w, path, "GET", undefined, { as }).status)).toEqual([403, 200]);
      });

      const watched = `frankenphp ${node} ${ip}:19101 /frankenphp/${instance.id}`;
      await section(observations, "discovery", async () => {
        // The converge enrolls the exporters of the other Nodes by itself, now that something scrapes them.
        for (const on of [other, bare]) {
          await converge(on);
          expect(exporter(on)).toMatchObject({ enabled: true, mode: "host", node_exporter: "running", cadvisor: "running" });
        }
        // Where there is Docker, cAdvisor is a Process in it. On a Node without, it is a unit.
        expect(ok("GET", "/processes?node=" + other).data).toMatchObject([{ name: expect.stringMatching(/^metrics-cadvisor-/), status: "active" }]);
        expect(nativeUnit(other)).toBe("inactive");
        expect(nativeUnit(bare)).toBe("active");
        const always = [`node_exporter ${node} ${ip}:9100`, `cadvisor ${node} ${ip}:19102`, `caddy ${node} ${ip}:19101 /metrics`, `node_exporter ${other} ${otherIp}:9100`, `cadvisor ${other} ${otherIp}:19102`, `node_exporter ${bare} ${bareIp}:9100`, `cadvisor ${bare} ${bareIp}:19104`];
        expect(targets()).toEqual(expect.arrayContaining(always));
        // A development Instance is watched when it asks for it, while it is awake, and until it takes that back.
        expect([show(instance.id).metrics, targets().includes(watched)]).toEqual([false, false]);
        quiet(() => expect(ok("PATCH", "/instances/" + instance.id, { metrics: true }).data.metrics).toBe(true));
        expect(targets()).toContain(watched);
        for (const path of ["/metrics", "/frankenphp/" + instance.id]) expect(text(node, `http://${ip}:19101${path}`)).toMatch(/^# HELP /m);
        expect([http(node, `http://${ip}:19101/config/`), http(other, `http://${ip}:19101/metrics`)]).toEqual(["404", expect.stringMatching(/^(000|403|404)$/)]);

        // Prometheus reads the list and every address on it, over the Nodes' own firewalls.
        const up = () => (ask(w, node, prometheus + "/api/v1/targets?state=active").data.activeTargets as any[]).map((t) => ({ job: t.labels.job, node: t.labels.node ?? "", health: t.health, url: t.scrapeUrl }));
        const live = ["prometheus", "grafana", "task-insights", "event-counters", "bus", "node_exporter", "cadvisor", "caddy", "frankenphp"];
        await until("every target of this Node to be scraped", 100, () => live.every((job) => up().some((t) => t.job === job && (t.node === node || t.node === "") && t.health === "up")), true);
        facts.push({ targets: up() });
        // The Metrics node computes the rolling task metrics, and still only one target has them.
        expect(up().filter((t) => t.job === "task-insights")).toHaveLength(1);
        // The Metrics node answers the Dashboard from this Prometheus. What it did not see yet is a gap, and no zero.
        const seen = dashboard();
        expect(Date.parse(seen.end) - Date.parse(seen.sources.metrics.observed_at)).toBeWithin(-1000, 5 * 60_000);
        const used = seen.machines.find((one: any) => one.name === node);
        expect(used.observed_at).not.toBeNull();
        for (const { current } of [used.cpu, used.memory]) expect([current.values.length, current.values[0]]).toEqual([24, null]);
        // The Project got nothing done yet. That is no Project in the list, and no part of it that could not be read.
        expect(seen.projects).toEqual({ found: [], more: false, reasons: [] });
        // The Operations that set this up are there by kind. Metrics has not run for a whole day, so a time is of what it saw, and says that it is not all. The mean is known when the totals are.
        expect(seen.operation_kinds.reasons).toEqual([]);
        const { found: kinds, mean } = seen.operation_kinds;
        for (const { kind } of kinds) expect(kind).toEqual(expect.any(String));
        for (const { current, change } of [mean, ...kinds.flatMap(({ p50, p95 }: any) => [p50, p95])]) {
          const known = current.coverage === "gap" ? ["gap", null] : ["incomplete", expect.any(Number)];
          expect([current.coverage, current.value, change]).toEqual([...known, null]);
          expect(current.reasons).toContain("missed_scrapes");
        }
        const median = seen.series.find((one: any) => one.metric === "operation_seconds" && one.group === "p50");
        expect(mean.current.value === null).toBe(median.current.value === null);
        expect(query(`node_uname_info{node="${node}"}`)).toHaveLength(1);
        // Whole Instances, their Processes, Docker containers and the Node are all that Prometheus keeps of cAdvisor.
        const kept = query(`{job="cadvisor",node="${node}",id!=""}`).map((s) => s.metric);
        expect(cadvisorGaps(kept, instance.id, cadvisor()!.id)).toEqual([]);
        expect(query(`container_cpu_usage_seconds_total{node="${node}"}`).length).toBeGreaterThan(1);
        expect(query(`{job="cadvisor",__orbit_reads_instances!=""}`)).toEqual([]);
        for (const on of [other, bare]) {
          await until(`the cAdvisor of ${on} to be scraped`, 100, () => up().some((t) => t.job === "cadvisor" && t.node === on && t.health === "up"), true);
          expect(query(`container_cpu_usage_seconds_total{node="${on}",id="/"}`)).toHaveLength(1);
        }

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

      const url = `http://${ip}:19102`;
      const mine = `job="cadvisor",node="${node}"`;
      const tracked = `id=~"/lxc[.]payload[.][^/]+_instance-${instance.id}"`;
      const stack = () => {
        const [c] = JSON.parse(exec(w, node, ["bash", "-c", "docker inspect $(docker ps -aq --no-trunc --filter name=metrics-prometheus-)"]));
        return { id: c.Id as string, name: c.Name.slice(1) as string, process: Number(c.Config.Labels["orbit.process.id"]), started: c.State.StartedAt, restarts: c.RestartCount };
      };
      const rule = () => {
        const { yaml } = ask(w, node, prometheus + "/api/v1/status/config").data;
        return { jobs: [...yaml.matchAll(/job_name: (\S+)/g)].map((m: string[]) => m[1]), keeps: yaml.includes("action: keep\n") && yaml.includes("payload") };
      };
      const ruled = { jobs: ["orbit", "orbit-instances"], keeps: true };
      // Everything on the Node that an exporter has no business with, by what a restart would change.
      const bystanders = () => {
        const containers = JSON.parse(exec(w, node, ["bash", "-c", "docker inspect $(docker ps -aq --no-trunc)"])) as any[];
        const guests = JSON.parse(exec(w, node, ["incus", "list", "--project", development, "--format=json"])) as any[];
        return {
          containers: containers.filter((c) => !/metrics-(cadvisor|prometheus)-/.test(c.Name)).map((c) => [c.Name, c.Id, c.State.Pid, c.State.StartedAt, c.RestartCount].join(" ")).toSorted(),
          instances: guests.map((g) => [g.name, g.status, g.state.pid].join(" ")).toSorted(),
          units: exec(w, node, ["systemctl", "show", "docker", "incus", "orbit-agent", "prometheus-node-exporter", "-p", "Id,MainPID,NRestarts"]),
        };
      };
      // Who gets in: what the Hub has on record, what the kernel has of that, and what comes of it.
      const access = () => ({
        rules: [node, other].map((on) => ok("GET", "/firewall-rules?node=" + on).data),
        policy: exec(w, node, ["nft", "-s", "list", "table", "inet", "orbit_firewall"]),
        gets: ([hub, node, other, "denied"] as Guest[]).map((from) => `${from} ${http(from, url + "/healthz")}`),
      });
      // Every other table too, without the flows it saw, which come and go. A start of the machine makes those of Docker and Incus anew.
      const kernel = () => exec(w, node, ["nft", "-s", "list", "ruleset"]).replaceAll(/\n\tset \w+ \{[^}]*?flags dynamic[^}]*?(\{[^}]*\}[^}]*)?\}/g, "");
      // What Docker did to containers since `since`, in order.
      const events = (since: number) =>
        exec(w, node, ["docker", "events", "--since", String(since), "--until", String(seconds()), "--filter", "type=container", "--format", "{{json .}}"])
          .split("\n").filter(Boolean).map((line) => JSON.parse(line))
          .filter(({ Action }) => ["create", "start", "die", "destroy"].includes(Action))
          .map(({ Action, Actor }) => {
            const name = Actor.Attributes.name.replace(/^.*metrics-(cadvisor|prometheus)-[^.]*/, "$1").replace(/\.(check|candidate|parked)-\w+$/, ".$1");
            return [Action, name, ...(Action === "die" && name.endsWith(".check") ? [Actor.Attributes.exitCode] : [])].join(" ");
          });
      const check = (exit: number) => ["create prometheus.check", "start prometheus.check", `die prometheus.check ${exit}`, "destroy prometheus.check"];
      const samples = (selector: string, since: number) => query(`${selector}[${Math.ceil(seconds() - since)}s]`) as Series[];
      const lines = (since: number) => ({
        cpu: samples(`container_cpu_usage_seconds_total{${mine},${tracked}}`, since),
        memory: samples(`container_memory_working_set_bytes{${mine},${tracked}}`, since),
      });
      const count = (since: number) => lines(since).cpu[0]?.values.filter(([at]) => at > since).length ?? 0;
      // A little more than the time between two scrapes always holds one.
      const minute = scrape + 15;
      // One scrape: what cAdvisor sent, what Prometheus kept of it, and the container series it holds of that minute. A group that
      // rests has older samples, which that leaves out: it can only count too few of an earlier release's.
      const volume = () => {
        const one = (q: string) => Number(query(q)[0]?.value[1]);
        return {
          scraped: one(`scrape_samples_scraped{${mine}}`),
          kept: one(`scrape_samples_post_metric_relabeling{${mine}}`),
          series: one(`count(last_over_time({${mine},__name__=~"container_.+"}[${minute}s]))`),
        };
      };
      const fake = Array.from({ length: simulated.count }, (_, i) => simulated.first + i);
      const legacyTool = (on: Guest, args: string[], input = "") => exec(w, on, ["python3", "-I", fixture(w, on, "legacy_cadvisor.py"), ...args], input, 60);

      const switched = await section(observations, "an earlier release's cAdvisor and Prometheus", async () => {
        quiet(() => expect(ok("PATCH", "/instances/" + instance.id, { never_sleep: true }).data.never_sleep).toBe(true));
        const wanted = { cadvisor: cadvisor()!, prometheus: stack() };
        const updates = () => records(w, "SELECT id, kind, status, json_extract(result, '$.outcome') AS outcome, CAST(json_extract(params, '$.process') AS TEXT) AS process FROM operations WHERE kind LIKE 'process.%' ORDER BY created_at, id");
        const past = updates().length;
        // A container that nobody but this proof knows of.
        const image = JSON.parse(exec(w, node, ["docker", "inspect", wanted.prometheus.id]))[0].Config.Image;
        exec(w, node, ["docker", "run", "--detach", "--network=none", "--name=proof-bystander", "--entrypoint=/bin/sleep", image, "infinity"], "", 60);
        const groups = script(w, node, `cd /sys/fs/cgroup/lxc.payload.${development}_${show(instance.id).container}; find . -mindepth 1 -type d -printf '%P\\n'`);
        expect(groups.split("\n").length).toBeGreaterThan(10);
        legacyTool(node, ["payloads", String(simulated.first), String(simulated.count)], groups);

        const file = fixture(w, hub, "legacy_cadvisor.py");
        for (const { process } of [wanted.prometheus, wanted.cadvisor])
          exec(w, hub, ["python3", "-I", file, "record", "/var/lib/orbit/hub.db", "/etc/orbit/hub.env", String(process)]);
        const start = seconds();
        const legacy = { prometheus: legacyTool(node, ["container", wanted.prometheus.name]), cadvisor: legacyTool(node, ["container", wanted.cadvisor.name]) };
        const old = cadvisor()!;
        expect(old).toMatchObject({ id: legacy.cadvisor, process: wanted.cadvisor.process });
        expect(old.command).not.toContain("--docker_only=true");
        expect(old.check).not.toEqual(current.check);
        expect(old.spec).not.toBe(wanted.cadvisor.spec);
        expect(stack()).toMatchObject({ id: legacy.prometheus, process: wanted.prometheus.process });
        await until("the earlier Prometheus", 60, () => rule().jobs.length === 1, true);
        expect(rule()).toEqual({ jobs: ["orbit"], keeps: false });
        // It reports every group of the Node and of what is inside the Instances.
        await until("the earlier cAdvisor", 60, () => measured(node, url).length === simulated.count + 1, true);
        expect(measured(node, url)).toEqual([instance.id, ...fake].toSorted((a, b) => a - b));

        const same = () => ({ cadvisor: cadvisor()!.id, prometheus: stack().id });
        // A converge comes by itself and leaves running containers alone, old as they are.
        await converge(node);
        expect(same()).toEqual(legacy);

        // Prometheus refuses the new configuration. That is before anything is replaced, so the earlier exporter serves on.
        const before = { bystanders: bystanders(), access: access(), kernel: kernel(), targets: targets() };
        // Prometheus is on this Node. Nobody else was let in.
        expect(before.access.gets).toEqual([`${hub} 000`, `${node} 200`, `${other} 000`, "denied 000"]);
        const refused = seconds();
        legacyTool(node, ["refuse", "on"]);
        await enable(node, undefined, { status: "failed", code: "metrics.child_failed" });
        legacyTool(node, ["refuse", "off"]);
        expect(events(refused)).toEqual(check(1));
        expect(same()).toEqual(legacy);
        expect(rule()).toEqual({ jobs: ["orbit"], keeps: false });
        expect(exporter(node)).toMatchObject({ enabled: true, cadvisor: "running", node_exporter: "running" });
        expect({ bystanders: bystanders(), access: access(), kernel: kernel(), targets: targets() }).toEqual(before);

        await until("scrapes of the earlier cAdvisor, also after the refusal", 300, () => count(start) >= 3 && count(refused) >= 1 && seconds() - start > minute, true);
        const earlier = volume();
        expect(earlier.kept).toBe(earlier.scraped);

        // Asking for the exporter replaces both in place: the same Processes, and cAdvisor healthy when that ends.
        const from = seconds();
        await enable(node);
        const to = seconds();
        const replaced = cadvisor()!;
        expect(replaced).toMatchObject({ ...current, process: wanted.cadvisor.process, spec: wanted.cadvisor.spec, health: "healthy" });
        expect(replaced.id).not.toBe(legacy.cadvisor);
        expect(stack()).toMatchObject({ process: wanted.prometheus.process, name: wanted.prometheus.name });
        await until("the new Prometheus", 30, () => rule().jobs.length === 2, true);
        expect(rule()).toEqual(ruled);
        // The check passed before the running Prometheus went, and the rule was there before the new cAdvisor. Docker did nothing else.
        const log = events(from);
        facts.push({ replaced: log, seconds: to - from });
        const replacement = (name: string) => [`create ${name}.candidate`, `die ${name}`, `start ${name}`, `destroy ${name}.parked`];
        expect(log).toEqual([...check(0), ...replacement("prometheus"), ...replacement("cadvisor")]);
        expect({ bystanders: bystanders(), access: access(), kernel: kernel(), targets: targets() }).toEqual(before);
        // Once more changes nothing and starts nothing.
        const settled = { updates: updates(), same: same() };
        await enable(node);
        expect({ updates: updates(), same: same() }).toEqual(settled);
        const of = (process: number) => settled.updates.slice(past).filter((op) => op.process === String(process)).map(({ kind, status, outcome }) => [kind, status, outcome]);
        expect(of(wanted.cadvisor.process)).toEqual([["process.update", "succeeded", "applied"]]);
        expect(of(wanted.prometheus.process)).toEqual([["process.update", "failed", null], ["process.update", "succeeded", "applied"]]);
        return { start, from, to, earlier, exporter: replaced, prometheus: stack(), before };
      });

      await section(observations, "Instances that come and go", async () => {
        const { start, from, to, earlier } = switched;
        const steady = () => {
          const { id, started, restarts } = cadvisor()!;
          expect({ id, started, restarts }).toEqual({ id: switched.exporter.id, started: switched.exporter.started, restarts: 0 });
        };
        const [moved, gone] = fake as [number, number];
        const native = `http://${bareIp}:19104`;
        const nativeProcess = () => exec(w, bare, ["systemctl", "show", "orbit-cadvisor", "-p", "MainPID,NRestarts"]);
        const unit = nativeProcess();

        // Created: cAdvisor finds it by itself.
        const late = await awake((await create("proof-metrics", "late")).id);
        await until("the new Instance to be measured", 60, () => measured(node, url).includes(late.id), true);
        steady();
        // Renamed: its container keeps the name.
        const rename = (domain: string) => run("POST", `/instances/${instance.id}/rename`, { domain }, { kind: "route.update", node, seconds: 60 });
        await rename("proof-metrics-renamed.test");
        expect(show(instance.id).container).toBe(instance.container);
        expect(measured(node, url)).toContain(instance.id);
        await rename("proof-metrics.test");
        steady();
        // Asleep: one that is frozen keeps its series.
        await power(late.id, "sleep");
        expect(exec(w, node, ["incus", "list", late.container, "--project", development, "--format=csv", "--columns=s"])).toBe("FROZEN");
        expect(measured(node, url)).toContain(late.id);
        steady();
        await power(late.id, "wake");
        expect(measured(node, url)).toContain(late.id);
        // Moved to another Node: the same ID there, and no longer here. This world has one development Node, so only the cgroups move.
        const both = ["cpu", "memory"] as const;
        const metric = { cpu: "container_cpu_usage_seconds_total", memory: "container_memory_working_set_bytes" };
        const of = (kind: (typeof both)[number], on: string, id: number, since: number) => samples(`${metric[kind]}{node="${on}",id=~".+_instance-${id}"}`, since);
        await until("a scrape of both before they go", 150, () => [moved, late.id].every((id) => both.every((kind) => of(kind, node, id, to).length === 1)), true);
        const left = seconds();
        legacyTool(node, ["unpayload", String(moved)]);
        legacyTool(bare, ["payloads", String(moved), "1"], "init.scope\nsystem.slice");
        await until("the moved Instance", 60, () => measured(bare, native).includes(moved) && !measured(node, url).includes(moved), true);
        const arrived = seconds();
        // Removed: a real one and a simulated one.
        await destroy(late.id);
        legacyTool(node, ["unpayload", String(gone)]);
        await until("the removed Instances to go", 60, () => !measured(node, url).some((id) => id === late.id || id === gone), true);
        const removed = seconds();
        steady();
        expect(nativeProcess()).toBe(unit);

        // Three scrapes after the replacement, one of everything after the last change, and enough of the new Node for a rate of its own.
        const settledThere = () => both.every((kind) => (of(kind, bare, moved, arrived)[0]?.values.length ?? 0) >= 2);
        await until("scrapes after the last change", 240, () => count(to) >= 3 && count(removed) >= 1 && settledThere() && volume().kept < volume().scraped, true);
        // The minute that is counted holds no scrape from before discovery told Prometheus about the new cAdvisor.
        await until("a minute of the new rule alone", 180, () => { const { series, kept } = volume(); return series > 0 && series <= kept; }, true);
        const now = volume();
        const reduction = { series: 1 - now.series / earlier.series, samples: 1 - now.kept / earlier.kept };
        facts.push({ instances: simulated.count + 1, before: earlier, after: now, reduction });
        console.error("container series and samples per scrape", JSON.stringify({ before: earlier, after: now, reduction }));
        expect(now.series).toBeGreaterThan(0);
        expect(reduction.series).toBeGreaterThan(0.9);
        expect(reduction.samples).toBeGreaterThan(0.9);
        // That is not because an Instance is missing.
        const kept = query(`last_over_time({${mine},id!=""}[${minute}s])`).map((s) => s.metric);
        const alive = [instance.id, ...fake.slice(2)];
        expect(alive.length).toBeGreaterThanOrEqual(20);
        for (const id of alive) expect(cadvisorGaps(kept, id, switched.exporter.id)).toEqual([]);

        // The samples of the Instance from the earlier cAdvisor and from the new one are one series.
        const { cpu, memory } = lines(start);
        const gap = (series: Series[]) => Math.max(...series[0]!.values.slice(1).map(([at], i) => at - series[0]!.values[i]![0]));
        facts.push({ replacement: to - from, gaps: { cpu: gap(cpu), memory: gap(memory) }, samples: cpu[0]!.values.length });
        console.error("the tracked Instance", JSON.stringify({ replacement: to - from, gaps: { cpu: gap(cpu), memory: gap(memory) }, times: cpu[0]!.values.map(([at]) => Math.round(at - from)) }));
        expect(lineGaps(cpu, { from, to, every, counter: true })).toEqual([]);
        expect(lineGaps(memory, { from, to, every })).toEqual([]);
        // What a page asks for: a value at every step, by the ID alone.
        const range = (q: string, since: number) => {
          const end = Math.floor(seconds());
          const steps = Math.floor((end - since) / 15);
          const result = ask(w, node, `${prometheus}/api/v1/query_range?query=${encodeURIComponent(q)}&start=${end - steps * 15}&end=${end}&step=15`).data.result as Series[];
          return result.map(({ metric, values }) => ({ metric, whole: values.length === steps + 1 }));
        };
        for (const kind of both)
          expect(range(byInstance(kind, [instance.id], ["node"]), from - scrape)).toEqual([{ metric: { node, orbit_instance: String(instance.id) }, whole: true }]);
        // The moved one, from before it left until now. That line alone could still be made of the old Node's last five minutes, so each
        // Node's own samples have to show the move, and the new Node's have to answer by themselves.
        for (const kind of both) {
          const source = of(kind, node, moved, start), destination = of(kind, bare, moved, left);
          const times = (series: Series[]) => series.flatMap((s) => s.values.map(([at]) => Math.round(at - left)));
          facts.push({ moved: kind, took: arrived - left, source: times(source), destination: times(destination) });
          console.error("the moved Instance", kind, JSON.stringify({ took: arrived - left, source: times(source), destination: times(destination) }));
          expect(moveGaps(source, destination, { left, arrived, every, counter: kind === "cpu" })).toEqual([]);
          expect(range(byInstance(kind, [moved]), left - scrape)).toEqual([{ metric: { orbit_instance: String(moved) }, whole: true }]);
          const answers = range(byInstance(kind, [moved], ["node"]), destination[0]!.values[1]![0]);
          expect(answers.filter(({ metric }) => metric.node === bare)).toEqual([{ metric: { node: bare, orbit_instance: String(moved) }, whole: true }]);
        }
        // The removed ones have a past and no present.
        for (const kind of both)
          for (const id of [late.id, gone, moved]) {
            const last = Math.max(...of(kind, node, id, start).flatMap((s) => s.values.map(([at]) => at)));
            expect(last).toBeGreaterThan(to);
            expect(last).toBeLessThan(removed);
          }
        steady();
      });

      const agent = await section(observations, "a machine that goes off and on", async () => {
        const { before, prometheus: kept } = switched;
        const holds = () => {
          expect(cadvisor()).toMatchObject({ ...current, spec: switched.exporter.spec });
          expect(rule()).toEqual(ruled);
          expect(stack().id).toBe(kept.id);
          expect(access()).toEqual(before.access);
        };
        // Its exporters alone.
        await disable(node);
        expect(cadvisor()).toBeUndefined();
        expect(targets().filter((line) => line.startsWith(`cadvisor ${node} `))).toEqual([]);
        expect(rule()).toEqual(ruled);
        await enable(node);
        await healthy();
        holds();
        expect(kernel()).toBe(before.kernel);
        expect(targets().toSorted()).toEqual(before.targets.toSorted());
        // The whole machine.
        const { id, started } = cadvisor()!;
        // Its Agent is still the one from the start. Only this may give it another.
        expect(agentPid(w, node)).toBe(initial.processes.find(({ guest }) => guest === node)!.pid);
        await incusAsync("stop", `${w.id}-${node}`, "--timeout", "90");
        await boot(w, node);
        script(w, node, "mount -t tmpfs none /sys/class/hwmon");
        await online(node);
        const agent = agentPid(w, node);
        await until("the stack after the start", 120, () => cadvisor()?.health === "healthy" && rule().jobs.length === 2, true);
        const back = seconds();
        expect(cadvisor()!.id).toBe(id);
        expect(cadvisor()!.started).not.toBe(started);
        await awake(instance.id);
        await until("the access rules after the start", 60, () => Bun.deepEquals(access().gets, before.access.gets), true);
        holds();
        await until("a scrape after the start", 180, () => count(back) >= 1, true);
        const found = query(`last_over_time({${mine},id!=""}[${Math.floor(seconds() - back)}s])`).map((s) => s.metric);
        expect(found.filter(({ id }) => /_instance-\d+\/./.test(id))).toEqual([]);
        const { scraped, kept: stored } = volume();
        expect(stored).toBeLessThan(scraped / 10);
        await enable(node);
        expect(cadvisor()!.id).toBe(id);
        exec(w, node, ["docker", "rm", "--force", "proof-bystander"]);
        quiet(() => expect(ok("PATCH", "/instances/" + instance.id, { never_sleep: null }).data.never_sleep).toBe(false));
        return agent;
      });

      await section(observations, "disabled and external exporters", async () => {
        for (const on of [other, bare]) {
          await disable(on);
          await converge(on);
          expect(exporter(on)).toMatchObject({ enabled: false, mode: "host", node_exporter: "missing", cadvisor: "missing" });
          expect(targets().filter((line) => line.includes(` ${on} `))).toEqual([]);
        }
        expect(ok("GET", "/processes?node=" + other).data).toEqual([]);
        expect(script(w, bare, "ls /etc/systemd/system/orbit-cadvisor.service /opt/orbit/cadvisor 2>/dev/null || true")).toBe("");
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
      expect(agentPid(w, node)).toBe(agent);
    }, { restarts: [node] }),
  1_800_000,
);
