import { expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { request } from "../lib/api";
import { candidateConnServer } from "../lib/conn-server";
import { protect } from "../lib/diagnostics";
import { matches, record, section } from "../lib/evidence";
import { stub } from "../lib/fixture";
import { exec, script, until } from "../lib/incus";
import { inside, instances, records } from "../lib/instances";
import { agentPid, restartHub } from "../lib/lifecycle";
import { approved, routerKeys, scriptedModel } from "../lib/models";
import type { Node } from "../lib/topology";
import { catalogue, modelCalls, offers, router } from "./catalogue";

const node = "dev", host = "app-a";
const nodes = ["dev", "app-a", "app-b"] as const;
// Real releases that a later core.yaml never names again.
const earlier = {
  grok: { version: "2.0.21", linux_x64: { url: "https://x.ai/cli/unified/agent-host-2.0.21-linux-x86_64", sha256: "c2e1e0e9b2fdc73e22ca750b739661e937f235ae5813dd2c4549c350f55bc08a" } },
  router: {
    version: "8.1.35",
    release: { url: "https://github.com/router-for-me/CLIProxyAPI/releases/download/v8.1.35/CLIProxyAPI_8.1.35_linux_amd64.tar.gz", sha256: "9dfbfa57a837fbb444a4ade0ac8a654329456fd04bd3c93800aa67b480f9dbaf", source: "cli-proxy-api" },
  },
};

test(
  "the AI Router gives each Instance its own way to the models, and its versions reach the fleet only after a real message",
  () =>
    record("app", "node/provider-rollout", async (w, observations) => {
      const { facts, outcomes } = observations;
      const steps = instances(w, observations);
      const { ok, run, wait, refuse, project, extend, create, awake } = steps;
      const server = await candidateConnServer(w, node);
      facts.push({ conn_server: { sha256: server.sha256, over: server.promoted } });
      const proxy = stub(w, "gateway", "cliproxy", 8110, { "*": { body: {} } });

      await section(observations, "catalogue", async () => {
        refuse([[409, "extension.disabled", "GET", router]]);
        extend("ai-router");
        await catalogue(w, steps, proxy);
      });

      const active = (on: Node, cli: string) => exec(w, on, ["readlink", `/opt/orbit-runtime/${cli}/current`]);
      type Credentials = Record<string, string>;
      const { first, second, own, other } = await section(observations, "one way in for each Instance", async () => {
        const version = active(node, "codex");
        const model = { slug: "proof-codex-model", display_name: "Proof", visibility: "list", supported_in_api: true, priority: 1, shell_type: "shell_command", support_verbosity: false, truncation_policy: { mode: "tokens", limit: 10000 }, supported_reasoning_levels: [{ effort: "medium", description: "Balanced" }], experimental_supported_tools: [], model_messages: { instructions_template: "You are a proof model.", instructions_variables: null } };
        proxy.answer({
          ["GET /v1/models?client_version=" + version]: { body: { models: [model] } },
          "GET /v1/models": { body: { object: "list", data: [{ id: "claude-opus-5-5" }, { id: "claude-sonnet-5-5" }] } },
          "*": { body: {} },
        });
        ok("POST", router, { cliproxy_url: proxy.url, ...routerKeys });
        project("proof-router");
        const first = await awake((await create("proof-router")).id);
        const second = await awake((await create("proof-router", "second")).id);
        const credentials = (container: string): Credentials => {
          const text = inside(w, node, container, "cat /etc/systemd/system/conn-server.service.d/model.env");
          const env = Object.fromEntries(text.split("\n").map((line) => [line.slice(0, line.indexOf("=")), line.slice(line.indexOf("=") + 1)]));
          protect(env.ROUTER_TOKEN);
          return env;
        };
        const [own, other] = [credentials(first.container), credentials(second.container)];
        expect(own.ROUTER_TOKEN).not.toBe(other.ROUTER_TOKEN);

        // The pinned CLI finds its models through the forwarder. No key is in its configuration.
        const found = inside(
          w,
          node,
          first.container,
          `path=$(tr '\\0' '\\n' </proc/$(systemctl show -p MainPID --value conn-server)/environ | sed -n 's/^PATH=//p')
readlink -f "$(PATH=$path command -v codex)"
stat -c '%U %a' /etc/codex/config.toml
systemd-run --quiet --wait --pipe --collect -p User=agent -p WorkingDirectory=/home/agent -p EnvironmentFile=/etc/systemd/system/conn-server.service.d/model.env -E PATH="$path" codex debug models </dev/null 2>/dev/null | grep -o '"slug":"proof-codex-model"' | head -n 1`,
          { seconds: 60 },
        ).split("\n");
        expect(found).toEqual([`/opt/orbit-runtime/codex/${version}/bin/codex`, "root 644", '"slug":"proof-codex-model"']);
        const config = inside(w, node, first.container, "cat /etc/codex/config.toml");
        expect(config).toContain('model_provider = "orbit"');
        for (const secret of ["env_key", own.ROUTER_TOKEN, ...Object.values(routerKeys)]) expect(config).not.toContain(secret);
        expect(proxy.requests().map((r) => r.path)).toContain("/v1/models?client_version=" + version);
        return { first, second, own, other };
      });

      // Ask the forwarder from inside an Instance. The credential and the body travel on stdin.
      const ask = (container: string, credential: Credentials, path: string, body?: object) => {
        const reply = inside(
          w,
          node,
          container,
          `umask 077; cat >/run/proof-ask <<'CONFIG'
header = "Authorization: Bearer ${credential.ROUTER_TOKEN}"
header = "Content-Type: application/json"
header = "anthropic-version: 2023-06-01"
CONFIG
cat >/run/proof-body <<'BODY'
${JSON.stringify(body ?? {})}
BODY
curl -qsS --noproxy '*' -m 30 -K /run/proof-ask ${body ? "--data-binary @/run/proof-body" : ""} -w '\\n%{http_code}' '${own.ORBIT_SERVICES_URL}${path}'
rm -f /run/proof-ask /run/proof-body`,
          { seconds: 45 },
        );
        const end = reply.lastIndexOf("\n");
        const json = JSON.parse(reply.slice(0, end) || "null");
        return { status: Number(reply.slice(end + 1)), code: json?.error?.code ?? json?.code, json };
      };
      const listed = (container: string, credential: Credentials) => {
        const { status, code, json } = ask(container, credential, "/v1/models");
        return [status, code ?? json.data.map((model: any) => model.id).toSorted()];
      };

      await section(observations, "nobody else's key", async () => {
        const every = ["claude-opus-5-5", "claude-sonnet-5-5"];
        const before = proxy.requests().length;
        expect(exec(w, node, ["stat", "-c", "%U %G %a", "/run/orbit-proxy/owners.json"])).toBe("root orbit-proxy 640");
        expect([listed(first.container, own), listed(second.container, other)]).toEqual([[200, every], [200, every]]);
        // The node holds its own router key, so the requests from here on skip the Hub's relay.
        const direct = () => ok("GET", "/nodes/" + node).data.ai_router_direct_ready === true;
        await until("the node's own way to the router", 40, direct);
        const denied = [403, "model_key_mismatch"];
        expect([listed(second.container, own), listed(first.container, other)]).toEqual([denied, denied]);
        expect(ask(second.container, own, "/api/v1/annotations?environment_id=x&thread_id=y")).toMatchObject({ status: 403, code: "model_key_mismatch" });
        // Both refusals ended at the forwarder.
        expect(proxy.requests().slice(before).filter((r) => r.path === "/v1/models")).toHaveLength(2);

        const guard = (body: object) => run("POST", router + "/task-guard", { instance_id: first.id, ...body }, { kind: "ai_router.task_guard" });
        refuse([
          [422, "validation_failed", "POST", router + "/task-guard", { instance_id: first.id, remove: true, allowed_models: ["claude-opus-5-5"] }],
          [404, "resource.not_found", "POST", router + "/task-guard", { instance_id: 999999, allowed_models: ["claude-opus-5-5"] }],
        ]);
        const model = scriptedModel(w, "forward", 8112);
        ok("POST", router, { cliproxy_url: model.url, ...routerKeys });
        // Another router: the Hub gives the node a new key there, and the node goes to it by itself.
        await until("the node's way to the new router", 40, () => direct() && JSON.stringify(listed(first.container, own)) === JSON.stringify([200, ["claude-opus-5-5"]]), true);
        await guard({ allowed_models: ["claude-opus-5-5"], max_requests: 50 });
        const message = (name: string, effort?: string) => ({ model: name, max_tokens: 64, stream: false, tools: [{ name: "Bash", input_schema: { type: "object" } }], messages: [{ role: "user", content: [{ type: "text", text: "PROOF-FORWARD" }] }], ...(effort && { output_config: { effort } }) });
        const talk = (who: { container: string }, credential: Credentials, name: string, effort?: string) => ask(who.container, credential, "/v1/messages", message(name, effort));
        // The model and the effort arrive as they were asked for. The guard is the Instance's own.
        expect(talk(first, own, "claude-opus-5-5", "high")).toMatchObject({ status: 200, json: { stop_reason: "tool_use" } });
        const guarded = talk(first, own, "claude-sonnet-5-5", "low");
        expect([guarded.status, guarded.code]).toEqual([403, "model_not_allowed"]);
        expect(talk(first, other, "claude-sonnet-5-5")).toMatchObject({ status: 403, code: "model_key_mismatch" });
        expect(talk(second, other, "claude-sonnet-5-5", "low").status).toBe(200);
        await guard({ remove: true });
        expect(talk(first, own, "claude-sonnet-5-5").status).toBe(200);
        const codex = approved.models.codex.sol;
        expect(ask(first.container, own, "/v1/responses", { model: codex, reasoning: { effort: "high" }, input: [] }).status).toBe(200);
        const call = (name: string, effort: string | null, rule = "forward") => ({ rule, model: name, effort });
        expect(model.calls()).toEqual([call("claude-opus-5-5", "high"), call("claude-sonnet-5-5", "low"), call("claude-sonnet-5-5", null), call(codex, "high", "responses")]);

        // And from the pinned Claude itself, as the Conn Server runs it.
        const said = inside(
          w,
          node,
          second.container,
          `path=$(tr '\\0' '\\n' </proc/$(systemctl show -p MainPID --value conn-server)/environ | sed -n 's/^PATH=//p')
systemd-run --quiet --wait --pipe --collect -p User=agent -p WorkingDirectory=/home/agent -p EnvironmentFile=/etc/systemd/system/conn-server.service.d/model.env -E HOME=/home/agent -E PATH="$path" \\
claude -p --model claude-opus-5-5 --effort medium --allowedTools Bash --output-format json 'PROOF-FORWARD' </dev/null`,
          { seconds: 90 },
        );
        expect(JSON.parse(said)).toMatchObject({ is_error: false, result: "Done." });
        expect(model.calls().slice(4)).toEqual([call("claude-opus-5-5", "medium")]);
        facts.push({ calls: model.calls() });
        for (const id of [second.id, first.id]) await steps.destroy(id);
        ok("DELETE", router);
      });

      // ---- the rollout of the versions a merge approved ----
      const grok = approved.models.grok.grok;
      const kinds = (kind: string) => ok("GET", "/operations?limit=200&kind=" + kind).data as any[];
      const messages = () => exec(w, node, ["cat", "/var/lib/rollout-proof/messages"]).split("\n").filter(Boolean);
      const current = () => until("every Node to run its approved CLIs", 240, () => nodes.every((name) => steps.node(name).provider_clis.state === "current"), true);
      const phases = (op: any) => Object.fromEntries((op.progress ?? []).map(({ phase, state }: any) => [phase, state]));
      const rollout = async (count: number) => {
        await until("the Hub to start a rollout", 150, () => kinds("provider.rollout").length === count);
        return wait(kinds("provider.rollout")[0].id, 600);
      };
      // The record a Hub with an earlier core.yaml would have left, given to one that is not running.
      const remember = (change: string) => {
        exec(w, "gateway", ["python3", "-c", `import json, sqlite3, subprocess, sys
subprocess.run(["systemctl", "stop", "orbit-hub"], check=True)
with sqlite3.connect("/var/lib/orbit/hub.db") as db:
  record = json.loads(db.execute("SELECT record FROM provider_approval WHERE id = 1").fetchone()[0])
  earlier = json.loads(sys.stdin.read())
  ${change}
  db.execute("UPDATE provider_approval SET record = ? WHERE id = 1", (json.dumps(record),))
subprocess.run(["systemctl", "start", "orbit-hub"], check=True)`], JSON.stringify(earlier.grok), 60);
        return until("the Hub", 60, () => request(w, "/hub/status").status === 200, true);
      };

      const tool = await section(observations, "an earlier fleet", async () => {
        proxy.answer(offers("xai", [{ id: grok }]));
        ok("POST", router, { cliproxy_url: proxy.url, cliproxy_management_key: routerKeys.cliproxy_management_key });
        const environment = "00000000-0000-4000-8000-000000000003";
        // The first machine's own Conn Server: a stand-in that names the CLI each message ran on.
        exec(w, node, ["tee", "/run/rollout_conn_server.py"], readFileSync("crates/agent/tests/fixtures/rollout_conn_server.py", "utf8"));
        script(
          w,
          node,
          `test "$(systemctl show -p LoadState --value conn-server.service)" = not-found
home=/var/lib/rollout-proof
useradd --system --user-group --shell /bin/bash --create-home --home-dir $home rollout-proof
cd $home
cp /run/rollout_conn_server.py serve; cp serve auth
install -d -o rollout-proof -g rollout-proof state
echo ${environment} >state/environment-id; echo no >answer; echo '${proxy.url}' >router
install -o rollout-proof -g rollout-proof -m 0644 /dev/null messages
install -d /opt/rollout-proof; cp -L /usr/bin/python3 /opt/rollout-proof/conn-server
cat >/etc/systemd/system/conn-server.service <<'UNIT'
[Service]
User=rollout-proof
WorkingDirectory=/var/lib/rollout-proof
Environment=PATH=/usr/bin:/bin SHELL=/bin/bash
ExecStart=/opt/rollout-proof/conn-server serve --host 127.0.0.2 --port 3773 --state-dir /var/lib/rollout-proof/state
UNIT
# Start with the older HTTP routes. The first restart picks up the current ones.
touch no-config
systemctl daemon-reload; systemctl start conn-server
curl -qfsS --noproxy '*' --retry 5 --retry-connrefused http://127.0.0.2:3773/health >/dev/null
rm no-config
systemctl restart orbit-agent`,
          60,
        );
        await steps.online(node, true, 60);
        facts.push({ agent: agentPid(w, node) });
        // Only the registration talks to this one.
        const registration = stub(w, node, "registration", 8113, {
          "GET /.well-known/conn/environment": { body: { environmentId: environment, label: "Rollout proof" } },
          "GET /api/auth/session": { body: { authenticated: true, expiresAt: "2099-01-01T00:00:00Z" } },
          "GET /api/auth/clients": { body: [{ sessionId: "admin-current", subject: "cli-issued-session", current: true, client: { label: "Orbit Hub" } }] },
          "*": { body: { ok: true } },
        });
        await run("POST", `/nodes/${node}/firewall-rules`, { action: "allow", port: String(registration.port), protocol: "tcp", source: w.ips.gateway }, { kind: "firewall.allow", node });
        ok("POST", "/conn/environments", { environment_id: environment, label: "Rollout proof", url: registration.url, admin_session: "proof-admin-session" }, { as: node });
        const op = await run("POST", "/tools", { node: host, manager: "release", package: "cli-proxy-api", desired_version: earlier.router.version, release: earlier.router.release }, { kind: "tool.install", node: host, seconds: 180 });
        await until("the fleet's own record", 90, () => JSON.parse(records(w, "SELECT record FROM provider_approval WHERE id = 1")[0].record).clis);
        await remember('record["clis"]["grok"].update(earlier)');
        return op.input.tool_id as number;
      });
      const installed = () => ok("GET", "/tools/" + tool).data;

      await section(observations, "a refused message puts everything back", async () => {
        const op = await rollout(1);
        matches(op, { node: "*", status: "failed", error_code: "provider.message_failed", error: expect.stringContaining("synthetic refusal") });
        expect(phases(op)).toMatchObject({ "ai-router": "done", "first-machine": "done", messages: "failed", restore: "done" });
        script(w, node, "test -f /var/lib/rollout-proof/state/session-checked");
        expect(installed()).toMatchObject({ status: "installed", installed_version: earlier.router.version });
        await current();
        // What a Node reports and what it runs, together, so that a difference names the Node.
        const restored = nodes.map((name) => {
          const { state, active: reported, reported_at } = steps.node(name).provider_clis;
          return { name, state, reported: reported.grok, reported_at, runs: active(name, "grok") };
        });
        facts.push({ restored });
        expect(restored).toMatchObject(nodes.map((name) => ({ name, state: "current", reported: earlier.grok.version, runs: earlier.grok.version })));
        expect(messages()).toHaveLength(1);
        expect(modelCalls(w).list().released).toEqual({});
        expect(records(w, "SELECT count(*) AS n FROM activities WHERE command = 'release:alert'")).toEqual([{ n: 1 }]);
        // Neither a Hub that starts again nor a converge tries the same versions once more.
        facts.push({ hub: await restartHub(w) });
        await steps.online(node);
        await run("POST", `/nodes/${node}/converge`, { full: true }, { kind: "node.converge", node, seconds: 300 });
        await Bun.sleep(65_000);
        expect([kinds("provider.rollout").length, messages().length, active(node, "grok")]).toEqual([1, 1, earlier.grok.version]);
      });

      await section(observations, "an answered message brings the fleet forward", async () => {
        script(w, node, "echo yes >/var/lib/rollout-proof/answer; : >/var/lib/rollout-proof/messages");
        await remember('record.pop("stopped")');
        const op = await rollout(2);
        expect(op).toMatchObject({ node: "*", status: "succeeded" });
        expect(phases(op)).toMatchObject({ "ai-router": "done", "first-machine": "done", messages: "done", machines: "done", models: "done" });
        expect(installed()).toMatchObject({ status: "installed", installed_version: approved["ai-router"].version });
        await current();
        const version = active(node, "grok");
        expect(version).not.toBe(earlier.grok.version);
        for (const name of nodes) expect(active(name, "grok")).toBe(version);
        // The one message ran on the new version, before any other machine had it.
        expect(messages()).toEqual([`grok ${grok} ${version}`]);
        expect(modelCalls(w).list().released.grok).toEqual({ grok });
        await Bun.sleep(65_000);
        expect(kinds("provider.rollout")).toHaveLength(2);
        outcomes.push({ id: "provider-rollout", lane: "LIVE", status: "failed, succeeded", code: `${earlier.grok.version} -> ${version}` });
      });
    }, { restarts: true }),
  900_000,
);
