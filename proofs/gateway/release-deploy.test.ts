import { test, expect } from "bun:test";
import { createHash } from "node:crypto";
import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { root } from "../lib/world";
import { command, exec, script, until } from "../lib/incus";
import { api, get, request, subscribe, observe, uuid, operationFact, ruleFact } from "../lib/api";
import { lifecycle } from "../lib/lifecycle";
import { adoptApp, dir, front, outside, requests, storage } from "../lib/outside";
import { listen, probe } from "../lib/traffic";
import { brokerSample, gatewaySample, health, processSample } from "../lib/probes";
import { record } from "../lib/evidence";
import { withCleanup } from "../lib/diagnostics";
import { bin, type Release } from "../lib/candidates";

const collection = "/gateway/releases";
const firewall = "/nodes/node-a/firewall-rules";
const firstPort = 19420;

test(
  "gateway:release:deploy verifies takeover, rollback and automatic recovery",
  () =>
    record("control", "gateway/release-deploy", async (w, observations, initial) => {
      const { facts, outcomes } = observations;
      const { ok, refuse, run, quiet, node, online } = lifecycle(w, observations);
      const a = { commit: w.build_sha, sha256: w.candidates["orbit-hub"] };
      const b = w.release!;
      const find = (guest: string) => initial.processes.find((p) => p.guest === guest)!;
      const gateway = find("gateway");
      const agent = find("node-a");
      const operation = (id: string) => get(w, "/operations/" + id);
      const rules = new Map<number, { id: string; label: string; port: string }>();
      const releases = new Map<number, { operationId: string; outcome: string; sha: string }>();
      const pids = new Set<number>();
      const baseline = brokerSample(w);
      facts.push({ baseline });
      expect(baseline.pid).toBeGreaterThan(0);
      expect(baseline.after).toBe(baseline.pid);
      expect(baseline.max_connections).toBe(43210);
      expect(baseline.sha256).not.toBe(baseline.clean);

      function serving(expected: Release, unhealthy = false) {
        const sample = gatewaySample(w);
        facts.push({ gateway: sample });
        expect(sample.process.pid).toBeGreaterThan(0);
        expect(sample.process.after).toBe(sample.pid);
        expect(sample.process.pid).toBe(sample.pid);
        expect(sample.staged).toBe(expected.sha256);
        expect(sample.process.sha256).toBe(expected.sha256);
        expect(sample.current).toBe(expected.commit.slice(0, 12));
        expect(sample.bridge.status).toBe("ok");
        expect(sample.bridge.version).toBe(expected.commit);
        expect(sample.loopback.exit).toBe(unhealthy ? 7 : 0);
        if (!unhealthy) {
          expect(sample.loopback.status).toBe("ok");
          expect(sample.loopback.version).toBe(expected.commit);
        }
        expect(pids.has(sample.pid)).toBe(false);
        pids.add(sample.pid);
        return sample.pid;
      }

      async function traffic(i: number) {
        await until("enrolled Agent online", 90, () => get(w, "/nodes/node-a").online === true);
        const current = processSample(w, "orbit-agent");
        facts.push({ agent: current });
        expect(current.pid).toBe(agent.pid);
        expect(current.after).toBe(agent.pid);
        expect(current.sha256).toBe(agent.sha256);
        const port = firstPort + i;
        listen(w, port);
        function connect(peer: "allowed" | "denied" | "node-a") {
          const sample = probe(w, peer, port);
          facts.push(sample);
          return sample.output;
        }
        expect(connect("node-a")).toBe("connect=0");
        expect(connect("allowed")).toBe("connect=124");
        const channel = await subscribe(w);
        try {
          expect(channel.pong).toBe(true);
          const body = {
            action: "allow",
            protocol: "tcp",
            port: String(port),
            source: w.ips.allowed + "/32",
            label: i === 1 ? "sentinel-on-b" : "release-" + i,
          };
          const { status, data, code } = api(w, firewall, "POST", body);
          facts.push({ body, status, code, id: data?.id });
          expect(status).toBe(202);
          expect(data.id).toMatch(uuid);
          const { op, update, transport } = await observe(data.id, channel.events, () => operation(data.id));
          facts.push({ op: operationFact(op), update, transport });
          expect(transport).toBe("operation.updated");
          expect(update?.subject).toBe("orbit.events.operation.updated");
          expect(update?.id).toBe(data.id);
          expect(update?.operation).toBe(data.id);
          expect(update?.kind).toBe("firewall.allow");
          expect(update?.node).toBe("node-a");
          expect(update?.status).toBe("succeeded");
          expect(op.kind).toBe("firewall.allow");
          expect(op.status).toBe("succeeded");
          expect(op.result.outcome).toBe("applied");
          expect(op.result.rule_id).toBe(data.input.rule_id);
          expect(op.result.rule_id).toBeGreaterThan(0);
          expect(rules.has(op.result.rule_id)).toBe(false);
          rules.set(op.result.rule_id, { id: data.id, label: body.label, port: body.port });
          expect(connect("allowed")).toBe("connect=0");
          expect(connect("denied")).toBe("connect=124");
        } finally {
          channel.close();
        }
        const stored = get(w, "/firewall-rules?node=node-a")[0].rules.map(ruleFact);
        facts.push({ stored });
        for (const [rule, { id, label, port }] of rules) {
          const entry = stored.find((r: any) => r.id === rule);
          const op = operation(id);
          facts.push(operationFact(op));
          expect(entry?.status).toBe("active");
          expect(entry.label).toBe(label);
          expect(entry.port).toBe(port);
          expect(entry.source).toBe(w.ips.allowed);
          expect(entry.action).toBe("allow");
          expect(op.id).toBe(id);
          expect(op.status).toBe("succeeded");
          expect(op.result.rule_id).toBe(rule);
          expect(op.result.outcome).toBe("applied");
        }
      }

      async function change(id: string) {
        const rollback = id === "explicit-rollback";
        const fault = id === "unhealthy-switch-back";
        const badDigest = id === "prepare-failed";
        const interrupted = id === "interrupted-switch-back";
        const target = rollback ? a : b;
        const previous = (rollback ? b : a).commit.slice(0, 12);
        const path = rollback ? `${collection}/${target.commit.slice(0, 12)}/rollback` : collection;
        if (fault)
          script(
            w,
            "gateway",
            `
set -C
test ! -e ${root}/${a.commit.slice(0, 12)}/proof.env
echo 'ORBIT_LISTEN=${w.ips.gateway}:8080' >${root}/${b.commit.slice(0, 12)}/proof.env`,
          );
        const { status, data, code } = api(w, path, "POST", rollback ? {} : { commit: target.commit });
        facts.push({ path, status, code, release: data });
        expect(status).toBe(202);
        expect(data.id).toBeGreaterThan(0);
        expect(releases.has(data.id)).toBe(false);
        const operationId = data.phases.run.operation_id;
        expect(operationId).toMatch(uuid);
        if (!badDigest) {
          await until("target bridge health", 90, () => {
            const bridge = health(w, w.ips.gateway);
            facts.push({ bridge });
            return bridge.version === target.commit;
          });
          if (fault) serving(b, true);
          if (interrupted) {
            // B already answers, but its updater still watches it. Without the updater
            // nobody has confirmed the switch, so a second one has to undo it.
            const unit = "orbit-hub-release-" + operationId;
            const started = script(
              w,
              "gateway",
              `test -e ${root}/.releases/${operationId}/started.json
test ! -e ${root}/.releases/${operationId}/result.json
systemctl kill --signal=KILL ${unit}
echo killed`,
            );
            facts.push({ interrupted: unit, started });
          }
        }
        // Only reads are retried across the restart. Never repeat admission.
        let release: ReturnType<typeof get>;
        await until("release settlement", 120, () => {
          try {
            release = get(w, collection + "/" + data.id);
            return release.finished === true;
          } catch (error) {
            facts.push({ retry: error });
            return false;
          }
        });
        const op = operation(operationId);
        facts.push({ release, op: operationFact(op) });
        const errorCode = badDigest
          ? "gateway.release_prepare_failed"
          : fault || interrupted
            ? "gateway.release_switched_back"
            : null;
        expect(release.id).toBe(data.id);
        expect(release.sha).toBe(target.commit);
        expect(release.previous).toBe(previous);
        expect(release.trigger).toBe(rollback ? "rollback" : "deploy");
        expect(release.phases.run.operation_id).toBe(operationId);
        expect(release.phases.run.status).toBe(op.status);
        expect(release.outcome).toBe(badDigest ? "failed" : fault || interrupted ? "switched_back" : "verified");
        expect(release.error_code).toBe(errorCode);
        expect(op.id).toBe(operationId);
        expect(op.kind).toBe("gateway.release");
        expect(op.node).toBe("gateway");
        expect(op.input.commit).toBe(target.commit);
        expect(op.input.trigger).toBe(release.trigger);
        expect(op.input.restore_database).toBe(false);
        expect(op.status).toBe(errorCode ? "failed" : "succeeded");
        expect(op.error_code).toBe(errorCode);
        expect(op.result.outcome).toBe(release.outcome);
        expect(op.result.error_code).toBe(errorCode);
        if (badDigest) {
          expect(release.message).toContain("SHA-256 does not match");
          const unchanged = gatewaySample(w);
          facts.push({ unchanged });
          expect(unchanged.pid).toBe(gateway.pid);
          expect(unchanged.current).toBe(a.commit.slice(0, 12));
          expect(unchanged.process.sha256).toBe(a.sha256);
          expect(unchanged.loopback.version).toBe(a.commit);
        }
        if (fault) expect(release.message).toContain("Gateway did not serve /health at commit " + b.commit);
        if (interrupted) {
          expect(release.message).toContain("The previous Gateway is serving again");
          const journal = exec(w, "gateway", ["journalctl", "--no-pager", "-o", "cat", "-u", `orbit-hub-release-${operationId}-recover`]);
          facts.push({ recovery: journal.split("\n").length });
          expect(journal).not.toBe("");
        }
        releases.set(data.id, { operationId, outcome: release.outcome, sha: release.sha });
        outcomes.push({
          id,
          lane: badDigest ? "G" : "U",
          operation: op.id,
          status: op.status,
          code: op.error_code ?? op.result.outcome,
        });
        return data.id;
      }

      // What the Gateway says about itself, to whom, and what it refuses.
      function surface() {
        const peer = { as: "node-b" } as const;
        quiet(() => {
          // Anyone on the network may ask for health. A stranger gets nothing else.
          const plain = exec(w, "allowed", ["bash", "-c", `exec 3<>/dev/tcp/${w.ips.gateway}/8080; printf 'GET /health HTTP/1.0\\r\\n\\r\\n' >&3; cat <&3`]);
          expect(JSON.parse(plain.slice(plain.indexOf("{")))).toMatchObject({ status: "ok", version: a.commit });

          const first = ok("GET", "/gateway/status").data;
          expect(first).toMatchObject({ version: a.commit, nats_connected: true, database_ok: true, nodes: { total: 3, online: 2 } });
          expect(Date.parse(first.started_at)).toBeFinite();
          const again = ok("GET", "/gateway/status").data;
          expect(again.uptime_secs).toBeGreaterThanOrEqual(first.uptime_secs);
          expect(again.version).toBe(first.version);

          const ca = request(w, "/ca/root", "GET", undefined, peer);
          expect(ca.status).toBe(200);
          expect(ca.headers["content-type"]).toBe("application/x-pem-file");
          expect(ca.text.match(/BEGIN CERTIFICATE/g)).toHaveLength(1);
          expect(ca.text).not.toContain("PRIVATE KEY");
          // The Nodes already trust exactly this root.
          expect(exec(w, "node-a", ["cat", "/usr/local/share/ca-certificates/orbit-fleet-root.crt"])).toBe(ca.text.trim());
          script(w, "node-a", "openssl verify -CAfile /etc/ssl/certs/ca-certificates.crt /usr/local/share/ca-certificates/orbit-fleet-root.crt");

          const source = readFileSync("docs/openapi.json", "utf8");
          const spec = request(w, "/openapi.json");
          expect(spec.headers["content-type"]).toBe("application/json");
          expect(spec.headers["x-orbit-openapi-sha256"]).toBe(createHash("sha256").update(source).digest("hex"));
          expect(spec.text).toBe(source.trim());

          expect(ok("GET", "/gateway/releases").data).toEqual([]);
        });
        const none = "d".repeat(40);
        refuse(
          [
            [403, "node_access.required", "GET", "/gateway/status", undefined, peer],
            [403, "node_access.required", "GET", "/gateway/releases", undefined, peer],
            [403, "node_access.required", "POST", "/gateway/releases", { commit: b.commit }, peer],
            [403, "peer.origin_forbidden", "GET", "/gateway/status", undefined, { headers: ["Sec-Fetch-Site: cross-site"] }],
            [422, "gateway.release_commit_invalid", "POST", "/gateway/releases", { commit: "not-a-commit" }],
            [422, "validation.failed", "POST", "/gateway/releases", { commit: b.commit, reconcile: true }],
            [409, "gateway.release_already_current", "POST", "/gateway/releases", { commit: a.commit }],
            [503, "gateway.release_source_unavailable", "POST", "/gateway/releases", { commit: none }],
            [404, "gateway.release_not_found", "GET", "/gateway/releases/" + none.slice(0, 12)],
            [422, "gateway.release_id_invalid", "GET", "/gateway/releases/nope"],
            [422, "gateway.release_id_invalid", "POST", "/gateway/releases/nope/rollback", {}],
            [409, "gateway.release_not_prepared", "POST", `/gateway/releases/${none.slice(0, 12)}/rollback`, {}],
          ],
          () => get(w, "/gateway/release-automation"),
        );
      }

      // GitHub, a bucket and the Gateway's TLS front, as this Gateway would meet them.
      const agentArchive = `orbit-agent-${a.commit}-linux-x86_64.tar.gz`;
      async function publishBuilds() {
        const temp = mkdtempSync(tmpdir() + "/orbit-proof-build-");
        try {
          command(["tar", "-I", "gzip -1", "-cf", `${temp}/${agentArchive}`, "--owner=0", "--group=0", "-C", bin, "orbit-agent"], "", 120);
          await outside(w, [a.commit], [{ name: agentArchive, from: `${temp}/${agentArchive}` }]);
          return command(["sha256sum", `${temp}/${agentArchive}`]).split(" ")[0];
        } finally {
          rmSync(temp, { recursive: true });
        }
      }

      async function agentAssets() {
        const asset = (commit: string) => "/gateway/agent-assets/" + commit;
        const forged = "expires=9999999999&sha256=" + "b".repeat(64) + "&signature=" + "A".repeat(43);
        const none = "c".repeat(40);
        const digest = await publishBuilds();
        const download = asset(a.commit) + "/download";
        refuse([
          [404, "gateway.agent_asset_missing", "GET", asset("not-a-sha")],
          [422, "validation.failed", "GET", asset(none) + "?platform=windows"],
          [422, "validation.failed", "GET", asset(none) + "/download?platform=windows"],
          [409, "gateway.agent_asset_not_ready", "GET", asset(none) + "?platform=darwin-arm64"],
          // The builds are there, but without its App the Gateway may not read them.
          [502, "gateway.agent_asset_unavailable", "GET", asset(a.commit)],
          [403, "gateway.agent_asset_forbidden", "GET", download],
          [403, "gateway.agent_asset_forbidden", "GET", download + "?" + forged],
          [403, "gateway.agent_asset_forbidden", "GET", download + "?platform=darwin-arm64"],
          [403, "gateway.agent_asset_forbidden", "GET", download + "?platform=darwin-arm64&node=gateway&" + forged],
          [403, "gateway.agent_asset_forbidden", "GET", download + "?binary=orbit-dns&" + forged],
          [403, "gateway.agent_asset_forbidden", "GET", download + "?binary=orbit-dns&node=gateway&" + forged],
          [403, "gateway.agent_asset_forbidden", "GET", download + "?binary=orbit-relay&node=gateway&" + forged],
        ]);
        adoptApp(w);
        const pin = quiet(() => ok("GET", asset(a.commit)).data);
        expect(pin).toEqual({
          desired_version: a.commit,
          release: expect.objectContaining({ url: `${front(w)}/api/v1${download}`, sha256: digest, source: "orbit-agent" }),
        });
        refuse([
          [404, "gateway.agent_asset_missing", "GET", asset(none)],
          // GitHub answers now, and has no Gateway for this commit.
          [409, "gateway.release_not_ready", "POST", "/gateway/releases", { commit: none }],
          // A pin alone opens nothing: its URL carries no grant.
          [403, "gateway.agent_asset_forbidden", "GET", download],
        ]);

        // A real update of node-b's Agent spends the one grant the Gateway signs for it.
        const tool = quiet(() => ok("GET", "/tools?node=node-b").data).find((t: any) => t.package === "orbit-agent");
        const before = node("node-b").version;
        const fetched = () => requests(w).filter((line) => line === `front GET /api/v1${download}`).length;
        const already = fetched();
        await run(
          "POST",
          `/tools/${tool.id}/update`,
          { desired_version: a.commit, release: pin.release },
          { kind: "tool.update", node: "node-b", seconds: 180 },
        );
        await online("node-b");
        expect(fetched()).toBe(already + 1);
        const running = exec(w, "node-b", ["bash", "-ec", "sha256sum /proc/$(systemctl show orbit-agent -p MainPID --value)/exe; readlink /opt/orbit-agent/current"]);
        facts.push({ updated: { before, after: node("node-b").version, running } });
        expect(running.split(/[ \n]/)[0]).toBe(w.candidates["orbit-agent"]);
        expect(running.split("\n")[1]).toBe(a.commit);
        const { release } = ok("GET", `/tools/${tool.id}`).data;
        expect(release.url).toBe(pin.release.url);
        outcomes.push({ id: "signed-agent-download", lane: "N", status: "succeeded", code: "downloaded" });
      }

      function pipelines() {
        const path = "/release-pipelines";
        const pipeline = {
          id: "acme-app",
          kind: "macos_app",
          enabled: true,
          source: {
            repository: "acme/desktop-app",
            branch: "main",
            workflow_path: ".github/workflows/ci.yml",
            gate_jobs: ["Checks verdict", "Required checks"],
            build_job: "Build Acme App unsigned (macos-arm64)",
            attest_job: "Attest Acme App provenance",
            verify_job: "Verify Acme App provenance",
            verify_steps: ["Verify bundle", "Upload verified signing input"],
            verified_artifact_prefix: "apple-signing-verified-acme-darwin-arm64",
          },
          signing: { target_id: "acme-app", node_selector: { capability: "macos.app_sign" } },
          storage: { artifact_key: "macos/acme-app", archive_filename: "acme-app-macos-arm64.zip", max_releases: 1 },
        };
        const stored = () => ok("GET", path).data.pipelines;
        expect(request(w, path).headers["cache-control"]).toBe("no-store");
        quiet(() => {
          expect(stored()).toEqual([]);
          expect(ok("PUT", path + "/acme-app", pipeline).data.pipeline).toMatchObject({ id: "acme-app", enabled: true });
          expect(ok("PUT", path + "/acme-app", { ...pipeline, enabled: false }).data.pipeline.enabled).toBe(false);
          expect(stored()).toHaveLength(1);
        });
        refuse(
          [
            [422, "validation.failed", "PUT", path + "/other-app", pipeline],
            [422, "validation.failed", "PUT", path + "/acme-app", { ...pipeline, kind: "nope" }],
            [422, "validation.failed", "PUT", path + "/acme-app", { id: "acme-app" }],
            [422, "validation.failed", "POST", path + "/import", { toml: "schema = 2\n" }],
            [422, "validation.failed", "POST", path + "/import", { toml: "not toml" }],
            [404, "release_pipeline.not_found", "DELETE", path + "/no-such-app"],
          ],
          stored,
        );
        quiet(() => {
          const toml = 'schema = 1\n[rollout]\ncanary_node_tags = ["canary"]\n';
          for (let i = 0; i < 2; i++) expect(ok("POST", path + "/import", { toml }).data.imported).toBe(0);
          expect(stored()).toHaveLength(1);
        });
        return () => {
          quiet(() => expect(ok("DELETE", path + "/acme-app").data).toEqual({ id: "acme-app", deleted: true }));
          refuse([[404, "release_pipeline.not_found", "DELETE", path + "/acme-app"]], stored);
          expect(stored()).toEqual([]);
        };
      }

      // Pruning deletes from a real bucket over signed TLS requests, and only there.
      function releaseStorage() {
        const path = "/release-artifact-storage";
        const show = () => ok("GET", path).data;
        const settings = { endpoint: storage, region: "nl-ams1", bucket: "orbit-releases", access_key_id: "proof-access", secret_access_key: "proof-storage-value" };
        const bare = { configured: false, credentials_configured: false, max_releases_per_artifact: 5, active_publications_count: 0 };
        expect(show()).toMatchObject(bare);
        quiet(() => expect(ok("POST", path + "/prune").data).toMatchObject({ s3_configured: false, max_releases_per_artifact: 5 }));
        refuse(
          [
            [422, "validation.failed", "PUT", path, { ...settings, endpoint: "http://not-https.example.test" }],
            [422, "validation.failed", "PUT", path, { ...settings, endpoint: "https://127.0.0.1:8446" }],
            [422, "validation.failed", "PUT", path, { ...settings, bucket: "BAD_BUCKET_NAME" }],
            [422, "validation.failed", "PUT", path, { ...settings, secret_access_key: undefined }],
            [503, "release_storage.unavailable", "PUT", path, { ...settings, access_key_id: "someone-else" }],
          ],
          show,
        );
        const saved = quiet(() => ok("PUT", path, settings));
        expect(saved.data).toMatchObject({ configured: true, credentials_configured: true, max_releases_per_artifact: 5 });
        expect(JSON.stringify(saved)).not.toContain(settings.secret_access_key);
        expect(quiet(() => ok("PUT", path, { max_releases_per_artifact: 2 })).data).toMatchObject({ configured: true, max_releases_per_artifact: 2 });
        refuse([[503, "release_storage.unavailable", "PUT", path, { ...settings, access_key_id: "someone-else" }]], show);

        // Three old releases, one still inside the grace window, and a backup next to them.
        // This artifact's pipeline keeps one release, which overrides the two above.
        const rev = (digit: string) => digit.repeat(40);
        script(
          w,
          "gateway",
          `
cd ${dir}/bucket
put() { mkdir -p "$1"; for file in manifest.json app.zip.sha256 app.zip; do echo "$1" >"$1/$file"; done; find "$1" -type f -exec touch -d "$2" {} +; }
put macos/acme-app/${rev("1")} '3 days ago'
put macos/acme-app/${rev("2")} '2 days ago'
put macos/acme-app/${rev("3")} '1 day ago'
put linux/other-app/${rev("4")} '4 days ago'
mkdir -p hub-backups/proof; echo kept >hub-backups/proof/hub.db.age; touch -d '9 days ago' hub-backups/proof/hub.db.age`,
        );
        const files = () => exec(w, "gateway", ["bash", "-c", `cd ${dir}/bucket && find . -type f | sort`]).split("\n");
        const three = ["app.zip", "app.zip.sha256", "manifest.json"];
        const seen = requests(w).length;
        const report = quiet(() => ok("POST", path + "/prune").data);
        facts.push({ prune: report });
        expect(report).toMatchObject({ s3_configured: true, errors: [] });
        const mine = report.artifacts.find((x: any) => x.artifact_key === "macos/acme-app");
        expect(mine).toMatchObject({ max_releases: 1, pruned_s3_revisions: [rev("1"), rev("2")], pruned_s3_objects: 6 });
        expect(mine.kept_revisions).toContain(rev("3"));
        // What this Gateway runs and could return to is safe whatever a bucket holds.
        for (const { commit } of [a, b]) expect(mine.pinned_revisions).toContain(commit);
        expect(files()).toEqual([
          "./hub-backups/proof/hub.db.age",
          ...three.map((f) => `./linux/other-app/${rev("4")}/${f}`),
          ...three.map((f) => `./macos/acme-app/${rev("3")}/${f}`),
        ]);
        // The manifest goes first, so a half deleted release never looks whole.
        const deleted = requests(w).slice(seen).filter((line) => line.startsWith("s3 DELETE")).map((line) => line.split("/").at(-1));
        expect(deleted).toEqual(["manifest.json", "app.zip.sha256", "app.zip", "manifest.json", "app.zip.sha256", "app.zip"]);
        quiet(() => expect(ok("POST", path + "/prune").data.errors).toEqual([]));
        expect(files()).toHaveLength(7);
        outcomes.push({ id: "storage-prune", lane: "GW", status: "200", code: "pruned" });
      }

      async function automation(paused: boolean) {
        const path = "/gateway/release-automation";
        const status = () => ok("GET", path).data;
        const state = () => {
          const { enabled, paused: held, current_sha, current_release } = status();
          return { enabled, paused: held, current_sha, current_release };
        };
        const at = { current_sha: a.commit, current_release: a.commit.slice(0, 12) };
        const pinned = () => ok("GET", "/tools?node=node-a").data.find((t: any) => t.package === "orbit-agent").release;
        expect(pinned() ?? null).toBeNull();
        if (paused) {
          expect(state()).toEqual({ enabled: expect.any(Boolean), paused: true, ...at } as any);
          expect(quiet(() => ok("POST", path + "/resume").data)).toMatchObject({ paused: false, pause: null, ...at });
        }
        refuse([[409, "gateway.release_not_paused", "POST", path + "/resume"]], state);
        quiet(() => {
          expect(ok("POST", path + "/enable").data).toMatchObject({ enabled: true, paused: false, ...at });
          expect(state()).toEqual({ enabled: true, paused: false, ...at });
        });
        if (paused) {
          // Enabled, it reads main for itself, and finds that it already runs the newest build.
          await until("an automatic release check", 90, () => status().branch_head === a.commit);
          expect(status().last_tick).not.toBeNull();
          expect(get(w, collection).filter((r: any) => r.trigger === "auto")).toEqual([]);

          // The newest Agent is another matter: node-a has never been pinned to it. The
          // automation converges the fleet on its own, and node-a fetches the build with a
          // grant of its own.
          const fleet = () => status().fleet;
          await until("the automatic fleet rollout", 180, () => fleet().last_rolled_out_agent_sha === a.commit);
          facts.push({ fleet: fleet() });
          expect(pinned().url).toContain(a.commit);
          expect(status().paused).toBe(false);
          for (const name of ["node-a", "node-b"] as const) {
            await online(name);
            expect(exec(w, name, ["readlink", "/opt/orbit-agent/current"])).toBe(a.commit);
          }
          const rollout = ok("GET", "/operations?kind=node.converge&limit=1").data[0];
          expect(rollout.status).toBe("succeeded");
          expect(processSample(w, "orbit-agent").sha256).toBe(w.candidates["orbit-agent"]);
          outcomes.push({ id: "automatic-rollout", lane: "GW", operation: rollout.id, status: rollout.status, code: "converged" });
        }
        quiet(() => expect(ok("POST", path + "/disable").data).toMatchObject({ enabled: false, paused: false, ...at }));
        expect(state()).toEqual({ enabled: false, paused: false, ...at });
      }

      const section = async (name: string, work: () => unknown) => {
        const start = performance.now();
        const value = await work();
        facts.push({ section: name, ms: Math.round(performance.now() - start) });
        return value;
      };
      await section("surface", surface);
      await section("automation", () => automation(false));

      const control = await subscribe(w);
      try {
        expect(control.pong).toBe(true);
        const deny = api(w, firewall, "POST", {
          action: "deny",
          port: firstPort + ":" + (firstPort + 4),
          protocol: "tcp",
          source: "any",
        });
        facts.push({ deny: deny.status, code: deny.code, id: deny.data?.id });
        expect(deny.status).toBe(202);
        expect(deny.data.id).toMatch(uuid);
        const { op, update, transport } = await observe(deny.data.id, control.events, () =>
          operation(deny.data.id),
        );
        facts.push({ op: operationFact(op), transport, update });
        expect(transport).toBe("operation.updated");
        expect(update?.subject).toBe("orbit.events.operation.updated");
        expect(update?.kind).toBe("firewall.deny");
        expect(update?.node).toBe("node-a");
        expect(update?.operation).toBe(deny.data.id);
        expect(update?.id).toBe(deny.data.id);
        expect(update?.status).toBe("succeeded");
        expect(op.status).toBe("succeeded");
        expect(op.result.outcome).toBe("applied");
      } finally {
        control.close();
      }

      for (const [i, id] of [
        "baseline",
        "manual-deploy",
        "explicit-rollback",
        "unhealthy-switch-back",
        "interrupted-switch-back",
      ].entries()) {
        if (i === 1) {
          const checksum = root + "/artifacts/" + b.commit + "/sha256";
          exec(w, "gateway", ["tee", checksum], a.sha256);
          await withCleanup(
            () => change("prepare-failed"),
            () => exec(w, "gateway", ["tee", checksum], b.sha256),
          );
        }
        const release = i ? await change(id) : undefined;
        const expected = i === 1 ? b : a;
        const pid = serving(expected);
        if (!i) expect(pid).toBe(gateway.pid);
        const { version, database_ok, nats_connected } = get(w, "/gateway/status");
        const { current_sha, current_release, pause } = get(w, "/gateway/release-automation");
        facts.push({ id, version, database_ok, nats_connected, current_sha, pause });
        expect(version).toBe(expected.commit);
        expect(current_sha).toBe(expected.commit);
        expect(current_release).toBe(expected.commit.slice(0, 12));
        expect(database_ok).toBe(true);
        expect(nats_connected).toBe(true);
        if (i >= 2) {
          expect(pause.reason).toBe(i === 2 ? "rollback" : "release_failed");
          expect(pause.record).toBe(release);
        }
        for (const [number, { operationId, outcome, sha }] of releases) {
          const prior = get(w, collection + "/" + number);
          const stored = operation(operationId);
          facts.push({ prior, stored: operationFact(stored) });
          expect(prior.sha).toBe(sha);
          expect(prior.outcome).toBe(outcome);
          expect(prior.finished).toBe(true);
          expect(prior.phases.run.operation_id).toBe(operationId);
          expect(stored.id).toBe(operationId);
          expect(stored.result.outcome).toBe(prior.outcome);
          expect(stored.status).toBe(prior.phases.run.status);
        }
        await until("broker effective configuration", 15, () => {
          const broker = brokerSample(w);
          facts.push({ broker });
          expect(broker.pid).toBe(baseline.pid);
          expect(broker.after).toBe(baseline.pid);
          expect(broker.gid).toMatch(/^[1-9]\d*$/);
          expect(broker.dir).toBe(`0:${broker.gid}:750`);
          expect(broker.store).toBe(`${broker.uid}:${broker.gid}:700`);
          for (const file of [broker.config, broker.auth, broker.pem_mode])
            expect(file).toBe(`0:${broker.gid}:640`);
          expect(broker.sha256).toBe(i ? baseline.clean : baseline.sha256);
          return (
            !i ||
            (broker.max_connections === 65536 &&
              Date.parse(broker.config_load_time) > Date.parse(baseline.config_load_time))
          );
        });
        await traffic(i);
      }

      const list = ok("GET", collection).data;
      expect(list.map((r: any) => r.id).sort()).toEqual([...releases.keys()].sort());
      await section("agent assets", agentAssets);
      const dropPipeline = (await section("pipelines", pipelines)) as () => void;
      await section("storage", releaseStorage);
      dropPipeline();
      await section("automatic releases", () => automation(true));
    }),
  720000,
);
