import { test, expect } from "bun:test";
import { installedConnServer } from "../lib/apps";
import { capacity } from "../lib/containers";
import { record } from "../lib/evidence";
import { create, dataMarker, name, project, publish, setup, transferDomain } from "./fixtures";
import { putMarker } from "./transfer-observations";
import { source, transfer, type Deployed } from "./transfer-run";

test(
  "instance:transfer restores the drained production source on abort, then moves it",
  () =>
    record("transfer-prod", "instance/transfer", async (w, observations) => {
      const { facts } = observations;
      const commits = w.commits!;
      const deploys: Deployed[] = [];
      const installed = installedConnServer(w, "app-dev");
      facts.push({ node: "app-dev", installed });
      expect(installed).toBe(w.connServer!.sha256);
      const slug = "proof-transfer";
      project(w, slug, facts);
      const development = await create(w, facts, "/instances", {
        project: slug,
        node: "app-dev",
        name: "default",
        domain: transferDomain(false),
      });
      const production = await create(w, facts, `/instances/${development}/clone`, {
        node: source,
        name: "production",
        domain: transferDomain(true),
      });
      for (const rev of ["A", "B"] as const) {
        const commit = commits[rev];
        if (rev === "B") publish(w, commit);
        facts.push({ rev, capacity: capacity(w, source) });
        const op = await setup(w, facts, `/instances/${production}/deploy`, { commit });
        expect(op.kind).toBe("instance.deploy");
        expect(op.input.instance_id).toBe(production);
        expect(op.result.live).toBe(commit);
        expect(op.result.old).toBe(rev === "A" ? null : commits.A);
        expect(op.result.artifact).toMatch(/^sha256:[a-f0-9]{64}$/);
        deploys.push({ id: op.id, artifact: op.result.artifact });
      }
      putMarker(w, true, name(production, commits.B), dataMarker(w, production));
      await transfer(w, observations, production, 1, deploys);
      await transfer(w, observations, production, 2, deploys);
    }),
  1800000,
);
