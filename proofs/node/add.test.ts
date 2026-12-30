import { expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { withCleanup } from "../lib/diagnostics";
import { record, section } from "../lib/evidence";
import { exec, script, until, type World } from "../lib/incus";
import { development, inside } from "../lib/instances";
import { enrollment, lifecycle } from "../lib/lifecycle";

const name = "node-a";
const stable = "orbit-instance";
const query = (w: World, path: string) => JSON.parse(exec(w, name, ["incus", "query", `/1.0/${path}?recursion=1&project=${development}`]));

// How long the Agent says its own steps took, for whoever compares two runs. No proof depends on it.
function steps(w: World, since: string) {
  const log = script(w, name, `journalctl -u orbit-agent --since=@${since} -o cat --no-pager`).replace(/\x1b\[[\d;]*m/g, "");
  return Array.from(log.matchAll(/(?:role step step=(.+) changed=\w+|(instance image publish) .*) elapsed_ms=(\d+)/g), ([, step, publish, ms]) => ({
    step: step ?? publish,
    ms: Number(ms),
  }));
}

test(
  "a machine joins as a development Node, and its own image makes Instances",
  () =>
    record("control", "node/add", async (w, observations) => {
      const { facts, outcomes } = observations;
      const { run, node } = lifecycle(w, observations);

      await run("DELETE", "/nodes/" + name, { force: true }, { kind: "node.remove", node: name, seconds: 120 });
      await until("the removed Agent to go", 20, () => script(w, name, "test ! -e /etc/orbit/nats.nkey && echo gone || true") === "gone");

      const since = exec(w, name, ["date", "+%s"]);
      const machine = exec(w, name, ["uname", "-m"]);
      expect(["x86_64", "aarch64"]).toContain(machine);
      const body = enrollment(w, name, { ssh_user: "orbit", roles: ["app-dev"], settings: { linux_architecture: machine } });
      const joined = await section(observations, "join", () => run("POST", "/nodes", body, { kind: "node.add", node: name, seconds: 900 }));
      facts.push({ agent: steps(w, since) });
      expect(joined.result.roles_added).toEqual(["app-dev"]);
      expect(node(name)).toMatchObject({ online: true, roles: [{ role: "app-dev", status: "active" }] });

      // A fresh container host runs the pinned daemon without the VM package.
      const { packages } = Bun.YAML.parse(readFileSync("crates/core-yaml/core.yaml", "utf8")) as { packages: { incus: { version: string }; caddy: { version: string } } };
      const server = JSON.parse(exec(w, name, ["incus", "query", "/1.0"])).environment.server_version;
      expect(server.split(".").length === 2 ? server + ".0" : server).toBe(packages.incus.version);
      const installed = exec(w, name, ["dpkg-query", "-W", "-f=${Package} ${db:Status-Status}\\n", "incus*"]).split("\n");
      expect(installed).toContain("incus-base installed");
      expect(installed).toContain("incus-client installed");
      const debArch = machine === "aarch64" ? "arm64" : "amd64";
      for (const pkg of ["incus-base", "incus-client"]) {
        expect(exec(w, name, ["dpkg-query", "-W", "-f=${Architecture}", pkg])).toBe(debArch);
      }
      expect(installed).not.toContain("incus installed");
      // Orbit extracts its own Caddy. Check the ELF machine field on that executable.
      const caddy = `/opt/orbit/caddy/${packages.caddy.version}/caddy`;
      expect(exec(w, name, ["od", "-An", "-j18", "-N2", "-tu2", caddy]).trim()).toBe(machine === "aarch64" ? "183" : "62");
      // The packages Incus and Caddy were installed from are gone.
      expect(exec(w, name, ["find", "/var/cache/orbit", "-name", "*.deb"])).toBe("");

      // One image, under its own name and the one that Instance creates use. What built it is gone.
      const images = query(w, "images").filter((image: any) => image.aliases.some((a: any) => a.name.startsWith(stable)));
      expect(images).toHaveLength(1);
      const [image] = images;
      const names = image.aliases.map((a: any) => a.name).toSorted();
      expect(names).toEqual([stable, expect.stringMatching(/^orbit-instance-[0-9a-f]{12}$/)]);
      expect(query(w, "instances")).toEqual([]);
      expect(query(w, "images").filter((i: any) => i.cached)).toEqual([]);
      facts.push({ image: { names, type: image.type, size: image.size } });

      // Containers of it boot, hold what the recipe made, and share no identity.
      const probes = ["proof-one", "proof-two"];
      await withCleanup(
        async () => {
          const ids: string[] = [];
          for (const probe of probes) {
            const start = performance.now();
            exec(w, name, ["incus", "launch", "--project", development, "--quiet", "-c", "security.idmap.isolated=true", stable, probe], "", 120);
            facts.push({ launched: probe, ms: Math.round(performance.now() - start) });
            await until(probe + " to boot", 60, () => inside(w, name, probe, "systemctl is-active multi-user.target || true") === "active", true);
            const [id, agent, owner] = inside(w, name, probe, "cat /etc/machine-id; id -u agent; stat -c '%U:%G:%a' /srv/workspace").split("\n");
            expect(id).toMatch(/^[0-9a-f]{32}$/);
            expect([agent, owner]).toEqual(["2750", "agent:www-data:2770"]);
            ids.push(id);
          }
          expect(new Set(ids).size).toBe(probes.length);
          outcomes.push({ id: "image-boots", lane: "N", status: "succeeded", code: "distinct" });
        },
        async () => {
          for (const probe of probes) script(w, name, `incus delete --project ${development} --force ${probe} 2>/dev/null || true`, 60);
        },
      );
    }),
  1500000,
);
