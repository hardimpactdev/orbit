import { expect, test } from "bun:test";
import { get, request } from "../lib/api";
import { protect, withCleanup } from "../lib/diagnostics";
import { record, section } from "../lib/evidence";
import { reported, unchanged, type Reported } from "../lib/firewall";
import { exec, script, until, type Guest } from "../lib/incus";
import { environment, inside, instances } from "../lib/instances";
import { address6, addressIPv6, type Family } from "../lib/traffic";
import { tunnel } from "../lib/tunnel";

// `node` gets strict access. `consumer` runs an Instance that uses its database and has a grant to it. `stranger` has neither.
const [node, consumer, stranger] = ["app-a", "dev", "app-b"] as const;
const outside: Guest[] = ["allowed", "denied"];
const path = `/nodes/${node}/firewall-access`;
const rules = `/nodes/${node}/firewall-rules`;
const database = 15433;
const undeclared = 19520;
const allowed = 19521;
const denied = 19522;
const ssh = [22, 2222];
const slug = "proof-strict";

test(
  "a Node with strict access lets in who uses it and nobody else, and gets there and back without cutting them off",
  () =>
    record("app", "node/firewall-access-set", async (w, observations) => {
      const { facts, outcomes } = observations;
      const { ok, run, refuse, quiet, online, project, create, awake } = instances(w, observations);
      const preview = () => quiet(() => ok("GET", path)).data;
      const policy = () => exec(w, node, ["nft", "--stateless", "list", "table", "inet", "orbit_firewall"]);
      // Read beside the evidence: a wait asks often.
      const drift = (): string[] => get(w, "/nodes/" + node).drift.items.find((item: any) => item.family === "firewall").drift ?? [];
      const read = (): Reported => ({ ...get(w, path).access, drift: drift() });
      const to = (access: "strict" | "legacy", more: object = {}) =>
        run("PUT", path, { access }, { kind: "firewall.access", node, seconds: 120, ...more });

      // Every connection is a new one. An address outside the tunnel is what the public would use.
      const connects = (from: Guest, address: string, port: number) =>
        script(w, from, `timeout 2 bash -c 'exec 3<>/dev/tcp/${address}/${port}' 2>/dev/null && echo yes || echo no`) === "yes";
      const reach = (from: Guest, port: number) => connects(from, w.ips[node], port);
      const both = (port: number) => ({ consumer: reach(consumer, port), stranger: reach(stranger, port) });
      const login = (from: Guest) =>
        script(
          w,
          from,
          `ssh -o BatchMode=yes -o ControlMaster=no -o ControlPath=none -o ConnectTimeout=3 -o StrictHostKeyChecking=accept-new \\
  -i /run/proof-ssh root@${w.ips[node]} echo in 2>/dev/null || echo out`,
        );

      // Nobody outside gets a new SSH connection on any port, over either family, whatever the switched table says.
      function publicSsh() {
        for (const from of outside)
          for (const port of ssh)
            for (const family of [4, 6] as Family[]) {
              const address = family === 4 ? w.ips[node] : address6(w, node);
              expect({ from, port, family, open: connects(from, address, port) }).toEqual({ from, port, family, open: false });
            }
        expect(login(consumer)).toBe("in");
      }

      let instance: any;
      // The application's own way: from its container, with the login in its `.env`. One connection stays open the whole time, and each turn
      // also opens a new one.
      const php = (source: string) =>
        inside(w, consumer, instance.container, `cd /srv/workspace; PATH=/opt/orbit-runtime/php/8.5/bin:$PATH; ${source}`);
      function startUse() {
        php(`cat >/tmp/proof-use.php <<'PHP'
<?php
$env = parse_ini_file('/srv/workspace/.env', false, INI_SCANNER_RAW);
$open = function () use ($env) {
    $db = new PDO("pgsql:host={$env['DB_HOST']};port={$env['DB_PORT']};dbname={$env['DB_DATABASE']};connect_timeout=2", $env['DB_USERNAME'], $env['DB_PASSWORD']);
    $db->setAttribute(PDO::ATTR_ERRMODE, PDO::ERRMODE_EXCEPTION);
    return $db;
};
$ask = fn ($db) => (int) $db->query('SELECT 1')->fetchColumn();
$kept = null;
while (!file_exists('/tmp/proof-use.stop')) {
    try { $kept ??= $open(); $line = $ask($kept).' '.$ask($open()); } catch (Throwable $e) { $line = 'failed'; }
    file_put_contents('/tmp/proof-use', $line."\\n", FILE_APPEND);
    usleep(200000);
}
PHP
rm -f /tmp/proof-use /tmp/proof-use.stop
setsid php /tmp/proof-use.php </dev/null >/dev/null 2>&1 &`);
      }
      const used = () => php("cat /tmp/proof-use 2>/dev/null || true").split("\n").filter(Boolean);
      async function stillUsed() {
        const before = used().length;
        await until("the application's next queries", 15, () => used().length > before + 2);
        expect(used().filter((line) => line !== "1 1")).toEqual([]);
      }

      // Who gets in where, by the access the Node has.
      async function admits(access: "strict" | "legacy", revision?: number) {
        const legacy = access === "legacy";
        await reported(read, access, revision);
        expect(preview().access).toMatchObject({ current: access, mode: "enforce", in_sync: true });
        await stillUsed();
        expect({
          database: both(database),
          undeclared: both(undeclared),
          allowed: both(allowed),
          denied: both(denied),
          ssh: both(22),
        }).toEqual({
          database: { consumer: true, stranger: legacy },
          undeclared: { consumer: legacy, stranger: legacy },
          allowed: { consumer: legacy, stranger: true },
          denied: { consumer: false, stranger: false },
          ssh: { consumer: true, stranger: legacy },
        });
        publicSsh();
      }

      // No new connection of the Node reaches the broker. The one its Agent has stays open.
      const cut = () =>
        script(
          w,
          node,
          `nft 'add table inet proof_cut; add chain inet proof_cut out { type filter hook output priority 0; };
           add rule inet proof_cut out tcp dport 4222 ct state new drop'`,
        );
      const mend = () => script(w, node, "nft delete table inet proof_cut 2>/dev/null || true");

      async function prepares() {
        await tunnel(w, [node, consumer, stranger]);
        await addressIPv6(w, [node, ...outside]);
        // One more SSH port, and a table of the operator's own that keeps the public from both.
        script(
          w,
          node,
          `printf 'Port ${ssh[0]}\\nPort ${ssh[1]}\\n' >/etc/ssh/sshd_config.d/00-proof.conf
systemctl daemon-reload
if systemctl is-active --quiet ssh.socket; then systemctl restart ssh.socket; else systemctl restart ssh; fi
systemd-run --quiet --unit=proof-listen-${undeclared} socat TCP4-LISTEN:${undeclared},reuseaddr,fork EXEC:/bin/cat
systemd-run --quiet --unit=proof-listen-${allowed} socat TCP4-LISTEN:${allowed},reuseaddr,fork EXEC:/bin/cat
systemd-run --quiet --unit=proof-listen-${denied} socat TCP4-LISTEN:${denied},reuseaddr,fork EXEC:/bin/cat`,
          60,
        );
        // The Agent takes the other SSH port into its table by itself or with this converge. Until then that drops it.
        await run("POST", `/nodes/${node}/converge`, {}, { kind: "node.converge", seconds: 240 });
        const listens = () => script(w, node, `ss -Hltn 'sport = :${ssh[1]}'`) !== "";
        const inTable = () => ssh.every((port) => policy().includes(`tcp dport ${port} `));
        await until("the other SSH port in the legacy table", 90, () => listens() && inTable(), true);
        await until("both SSH ports in the report", 60, () => ssh.every((port) => get(w, path).ssh_ports?.includes(port)), true);
        // Legacy access lets the public in on both, so only the table below can be what refuses them from then on.
        for (const from of outside)
          for (const port of ssh)
            for (const address of [w.ips[node], address6(w, node)])
              expect({ from, port, address, open: connects(from, address, port) }).toEqual({ from, port, address, open: true });
        script(
          w,
          node,
          `nft 'table inet proof_ssh_guard { chain input { type filter hook input priority -10; policy accept;
  iifname { "lo", "orbit" } accept
  tcp dport { ${ssh.join(", ")} } ct state new drop
} }'`,
        );
        const key = script(w, consumer, "ssh-keygen -q -t ed25519 -N '' -f /run/proof-ssh; cat /run/proof-ssh.pub");
        exec(w, node, ["bash", "-ec", 'install -d -m 700 /root/.ssh; echo "$1" >>/root/.ssh/authorized_keys', "key", key]);
        ok("PUT", `/nodes/${node}/access/${consumer}`);

        project(slug, { type: "laravel-package", root: "." });
        instance = await awake((await create(slug)).id);
        const kind = { node, seconds: 180 };
        await run("POST", "/database-servers", { slug, node, port: database, driver: "pgsql" }, { kind: "database_server.create", ...kind });
        await run("POST", "/database-connections", { slug: slug + "-db", server: slug }, { kind: "database.create", ...kind });
        await run("PUT", `/instances/${instance.id}/database-connections/${slug}-db`, {}, { kind: "instance.database_add", node: consumer, seconds: 120 });
        protect(environment(w, consumer, instance.container).DB_PASSWORD);
        await run("POST", rules, { action: "allow", port: String(allowed), protocol: "tcp", source: w.ips[stranger] }, { kind: "firewall.allow", node });
        await run("POST", rules, { action: "deny", port: String(denied), protocol: "tcp" }, { kind: "firewall.deny", node });
        startUse();
        await until("the application's first queries", 15, () => used().length > 2);
      }

      async function refuses() {
        await unchanged(read);
        await admits("legacy");
        const { exposures, closed_flows, unresolved_listeners } = preview();
        const [open] = exposures.filter((e: any) => e.port === database && e.zone === "wireguard");
        expect(open.consumers).toEqual([{ node: consumer, address: w.ips[consumer] }]);
        const closes = closed_flows.items.filter((f: any) => f.port === undeclared).map((f: any) => f.source_node);
        expect(closes.sort()).toEqual([stranger, consumer].sort());
        expect(unresolved_listeners).toEqual([]);
        refuse(
          [
            [404, "not_found", "PUT", "/nodes/no-such-node/firewall-access", { access: "strict" }],
            [403, "node_access.required", "PUT", path, { access: "strict" }, { as: consumer }],
            [422, "validation.failed", "PUT", path, {}],
            [422, "validation.failed", "PUT", path, { access: "open" }],
            [422, "validation.failed", "PUT", path, { access: "strict", force: true }],
          ],
          () => [policy(), preview().access.applied_revision],
        );
        // A grant to the Node alone is not enough, and gives no SSH there under strict access either. One to the node that the refusal names,
        // which runs the Hub, does both.
        const refused = JSON.parse(request(w, path, "PUT", { access: "strict" }, { as: consumer }).text).error;
        const serving: string = refused.details.serving_node.name;
        expect(serving).not.toBe(node);
        const admins = () => preview().admin;
        const admin = { node: consumer, address: w.ips[consumer] };
        expect(admins()).not.toContainEqual(admin);
        ok("PUT", `/nodes/${serving}/access/${consumer}`);
        expect(admins()).toContainEqual(admin);
        expect(admins().map((one: any) => one.node)).not.toContain(stranger);
        await unchanged(read);
        // The unit that loads the table at boot is off. The Node says so with its next report.
        const unit = "orbit-agent-firewall.service";
        exec(w, node, ["systemctl", "disable", unit]);
        await until("the drift of the unit", 90, () => drift().includes("firewall.boot_unit_disabled"), true);
        refuse([[409, "firewall.boot_unit_disabled", "PUT", path, { access: "strict" }]], () => [
          policy(),
          preview().access.applied_revision,
        ]);
        exec(w, node, ["systemctl", "enable", unit]);
        await reported(read, "legacy");
      }

      // The Node cannot reach the Hub with the other table, and puts the one it had back by itself.
      async function undoes(from: "legacy" | "strict", asked: "legacy" | "strict") {
        const before = policy();
        cut();
        const op = await to(asked, { status: "failed", code: "firewall.unconfirmed" });
        expect(op.result).toEqual({ access: from, requested: asked });
        expect(policy()).toBe(before);
        // Also before the way to the broker is back.
        publicSsh();
        mend();
        await admits(from);
      }

      async function switches() {
        // A stranger's connection that nothing declares ends with the switch.
        script(
          w,
          stranger,
          `systemd-run --quiet --unit=proof-held bash -c 'exec 3<>/dev/tcp/${w.ips[node]}/${undeclared}; echo open >/run/proof-held; while echo x >&3 && read -r -t 5 -u 3 _; do sleep 0.2; done; echo ended >/run/proof-held'`,
        );
        await until("the stranger's connection", 10, () => script(w, stranger, "cat /run/proof-held 2>/dev/null || true") === "open");
        const before = await unchanged(read);
        const op = await to("strict");
        expect(op.result).toEqual({ access: "strict", revision: expect.any(Number), changed: true });
        expect(op.result.revision).toBeGreaterThan(before);
        await until("its end", 30, () => script(w, stranger, "cat /run/proof-held") === "ended");
        await admits("strict", op.result.revision);
        expect(preview().admin.map((one: any) => one.node)).toContain(consumer);
        expect(preview().rules.map((rule: any) => rule.action).sort()).toEqual(["allow", "deny"]);
        const again = await to("strict");
        expect(again.result).toEqual({ ...op.result, changed: false });
        facts.push({ strict: op.result });
        outcomes.push({ id: "isolated", lane: "N", status: "ok", code: "strict" });
      }

      // What a boot does: nothing of Orbit's is in the kernel, and the unit loads the strict table without the Agent.
      async function boots() {
        const before = policy();
        script(
          w,
          node,
          `systemctl stop orbit-agent
nft delete table inet orbit_firewall`,
          60,
        );
        try {
          for (const from of outside) for (const port of ssh) expect(connects(from, w.ips[node], port)).toBe(false);
          exec(w, node, ["systemctl", "restart", "orbit-agent-firewall.service"]);
          expect(policy()).toBe(before);
          expect(both(database)).toEqual({ consumer: true, stranger: false });
          publicSsh();
        } finally {
          script(w, node, "systemctl start orbit-agent", 60);
        }
        await online(node);
        await admits("strict");
      }

      async function returns() {
        const before = await unchanged(read);
        const op = await to("legacy");
        expect(op.result).toEqual({ access: "legacy", revision: expect.any(Number), changed: true });
        expect(op.result.revision).toBeGreaterThan(before);
        await admits("legacy", op.result.revision);
        outcomes.push({ id: "returned", lane: "N", status: "ok", code: "legacy" });
      }

      await withCleanup(
        async () => {
          await section(observations, "prepares", prepares);
          await section(observations, "refuses", refuses);
          await section(observations, "legacy stays", () => undoes("legacy", "strict"));
          await section(observations, "switches", switches);
          await section(observations, "strict stays", () => undoes("strict", "legacy"));
          await section(observations, "boots", boots);
          await section(observations, "returns", returns);
        },
        () => {
          mend();
          if (instance) php("touch /tmp/proof-use.stop");
        },
      );
    }, { restarts: [node] }),
  600000,
);
