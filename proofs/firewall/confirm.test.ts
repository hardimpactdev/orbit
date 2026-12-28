import { expect, test } from "bun:test";
import { get } from "../lib/api";
import { withCleanup } from "../lib/diagnostics";
import { record, section } from "../lib/evidence";
import { exec, script, until } from "../lib/incus";
import { agentPid, lifecycle } from "../lib/lifecycle";

const node = "node-a";
const path = `/nodes/${node}/firewall-rules`;
const agent = "/opt/orbit-agent/current/bin/orbit-agent";
const port = "19510";

test(
  "a Node keeps a changed firewall only when it reaches the Hub with it, and its console opens one for a limited time",
  () =>
    record("control", "firewall-rule/create", async (w, observations) => {
      const { facts } = observations;
      const { run, admit, wait, online } = lifecycle(w, observations);
      const nft = (...args: string[]) => exec(w, node, ["nft", ...args]);
      // The policy table without its counters. A set prints the elements of an emergency opening.
      const policy = () => nft("--stateless", "list", "table", "inet", "orbit_firewall");
      const holds = (table = policy()) => table.includes(`tcp dport ${port} `);
      const drift = () => get(w, "/nodes/" + node).drift.items.find((item: any) => item.family === "firewall").drift ?? [];
      const deny = { action: "deny", port, protocol: "tcp" };
      // No new connection reaches the broker. The one the Agent has stays open.
      const cut = () =>
        script(
          w,
          node,
          `nft 'add table inet proof_cut; add chain inet proof_cut out { type filter hook output priority 0; };
           add rule inet proof_cut out ip daddr ${w.ips.gateway} tcp dport 4222 ct state new drop'`,
        );
      const mend = () => script(w, node, "nft delete table inet proof_cut 2>/dev/null || true");
      const forget = async () => {
        for (const rule of get(w, `/firewall-rules?node=${node}`)[0].rules.filter((rule: any) => rule.port === port))
          await run("DELETE", `${path}/${rule.id}`, undefined, { kind: "firewall.remove", node });
      };

      async function reverts() {
        const before = policy();
        cut();
        const started = Date.now();
        const { id } = admit("POST", path, deny, { kind: "firewall.deny", node });
        await until("the changed table", 10, () => holds(), true);
        expect(get(w, "/nodes/" + node).online).toBe(true);
        await until("the confirmed table", 30, () => !holds(), true);
        const seconds = (Date.now() - started) / 1000;
        facts.push({ reverted_after_seconds: seconds });
        expect(seconds).toBeLessThan(30);
        expect(policy()).toBe(before);
        const op = await wait(id);
        expect({ status: op.status, code: op.error_code }).toEqual({ status: "failed", code: "firewall_rule.unconfirmed" });
        mend();
        await forget();
      }

      async function restarts() {
        const before = policy();
        cut();
        admit("POST", path, deny, { kind: "firewall.deny", node });
        await until("the changed table", 10, () => holds(), true);
        // The path is back only once nobody asks any more.
        script(w, node, `kill -KILL ${agentPid(w, node)}`);
        mend();
        await until("the restarted Agent's table", 30, () => !holds(), true);
        expect(policy()).toBe(before);
        await online(node);
        await until("no running change", 60, () => get(w, `/operations?limit=20`).every((op: any) => op.status !== "running"), true);
        await forget();
      }

      async function confirms() {
        await run("POST", path, deny, { kind: "firewall.deny", node });
        expect(holds()).toBe(true);
        await forget();
        expect(holds()).toBe(false);
      }

      async function opens() {
        const closed = policy();
        facts.push({ opened: exec(w, node, [agent, "firewall", "emergency-open", "--minutes", "1"]) });
        const opened = Date.now();
        expect(policy()).toMatch(/set emergency_ssh \{[^}]*elements = \{ 22 timeout/);
        await until("the drift of an opening", 30, () => drift().includes("firewall.emergency_open"), true);
        // Nothing of Orbit runs on the Node when it closes.
        script(w, node, "systemctl stop orbit-agent", 60);
        try {
          await until("the closed opening", 70, () => policy() === closed, true);
          const seconds = (Date.now() - opened) / 1000;
          facts.push({ closed_after_seconds: seconds });
          expect(seconds).toBeGreaterThan(50);
        } finally {
          script(w, node, "systemctl start orbit-agent", 60);
        }
        await online(node);
        await until("no drift", 60, () => !drift().includes("firewall.emergency_open"), true);
      }

      await withCleanup(
        async () => {
          for (const step of [confirms, reverts, restarts, opens]) await section(observations, step.name, step);
        },
        () => {
          mend();
          exec(w, node, [agent, "firewall", "emergency-close"]);
        },
      );
    }, { restarts: true }),
  300000,
);
