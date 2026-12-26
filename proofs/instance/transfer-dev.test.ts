import { test, expect } from "bun:test";
import { api, get } from "../lib/api";
import { installedConnServer } from "../lib/apps";
import { inventory } from "../lib/containers";
import { record } from "../lib/evidence";
import { apps } from "../lib/topology";
import { create, dataMarker, project, setup, transferDomain } from "./fixtures";
import { putMarker } from "./transfer-observations";
import { destination, source, transfer } from "./transfer-run";

test(
  "instance:transfer moves a development Instance with its untracked files",
  () =>
    record("transfer-dev", "instance/transfer", async (w, observations) => {
      const { facts } = observations;
      for (const node of apps) {
        const installed = installedConnServer(w, node);
        facts.push({ node, installed });
        expect(installed).toBe(w.connServer!.sha256);
      }
      const slug = "proof-transfer";
      project(w, slug, facts);
      const development = await create(w, facts, "/instances", {
        project: slug,
        node: source,
        name: "default",
        domain: transferDomain(false),
      });
      const base = "/instances/" + development;
      const wake = await setup(w, facts, base + "/wake");
      const { power, container, address } = get(w, base);
      const guest = inventory(w, source, false).find((c) => c.name === container);
      facts.push({ power, container, address, guest });
      expect(wake.kind).toBe("instance.wake");
      expect(wake.node).toBe(source);
      expect(wake.result.instance_id).toBe(development);
      expect(wake.result.power).toBe("awake");
      expect(power).toBe("awake");
      expect(container).toBe("instance-" + development);
      expect(guest?.status).toBe("Running");
      expect(guest?.address).toBe(address);
      putMarker(w, false, container, dataMarker(w, development));
      await transfer(w, observations, development, 0);
      await setup(w, facts, base, undefined, "DELETE");
      expect(api(w, base).status).toBe(404);
      for (const node of [source, destination]) expect(inventory(w, node, false)).toHaveLength(0);
    }),
  900000,
);
