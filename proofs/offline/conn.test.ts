import "./env";
import { expect, test } from "bun:test";
import { mkdtempSync, readFileSync, rmSync, statSync, writeFileSync } from "node:fs";
import { createHash } from "node:crypto";
import { tmpdir } from "node:os";
import { addProviders, sources, verifiedConnServer } from "../lib/conn-server";
import { catalog, everyProof } from "../run";

test("a provider instance joins what the Agent set, and never replaces one", () => {
  const dir = mkdtempSync(tmpdir() + "/providers-");
  try {
    const base = dir + "/instance-7", settings = base + "/userdata/settings.json";
    writeFileSync(dir + "/add.py", addProviders);
    writeFileSync(dir + "/wanted", '{"codex-work":{"driver":"codex"}}');
    const run = (unit: string) => {
      writeFileSync(dir + "/unit", unit);
      return Bun.spawnSync(["python3", "-I", dir + "/add.py", dir + "/unit", dir + "/wanted"]).exitCode;
    };
    const read = () => JSON.parse(readFileSync(settings, "utf8"));
    expect(run("[Service]\nExecStart=/usr/bin/true\n")).not.toBe(0);
    const unit = `[Service]\nUser=agent\nExecStart=/usr/bin/env PATH=/a:\${PATH} /b/conn-server serve --port 3773 --base-dir ${base} --label a.b --no-browser\n`;
    expect(run(unit)).toBe(0);
    expect(read()).toEqual({ providerInstances: { "codex-work": { driver: "codex" } } });
    expect(statSync(settings).mode & 0o777).toBe(0o600);
    const own = { theme: "dark", providerInstances: { grok: { driver: "grok" } } };
    writeFileSync(settings, JSON.stringify(own));
    expect(run(unit)).toBe(0);
    expect(read()).toEqual({ theme: "dark", providerInstances: { ...own.providerInstances, "codex-work": { driver: "codex" } } });
    writeFileSync(settings, '{"providerInstances":{"codex-work":{"driver":"grok"}}}');
    expect(run(unit)).toBe(0);
    expect(read()).toEqual({ providerInstances: { "codex-work": { driver: "grok" } } });
  } finally {
    rmSync(dir, { recursive: true });
  }
});

test("only this checkout's own Conn Server build counts, and only proofs that run agents ask for it", () => {
  const dir = mkdtempSync(tmpdir() + "/conn-");
  try {
    const file = dir + "/build.json", archive = dir + "/conn-server.tar.gz";
    expect(() => verifiedConnServer(file, () => "tree")).toThrow("missing candidate Conn Server");
    writeFileSync(archive, "archive");
    const build = { sources: "tree", archive: "conn-server.tar.gz", sha256: createHash("sha256").update("archive").digest("hex"), binary: "b" };
    writeFileSync(file, JSON.stringify(build));
    expect(verifiedConnServer(file, () => "tree")).toEqual({ ...build, archive });
    expect(() => verifiedConnServer(file, () => "another tree")).toThrow("not for HEAD");
    writeFileSync(archive, "changed");
    expect(() => verifiedConnServer(file, () => "tree")).toThrow("does not match its build");
  } finally {
    rmSync(dir, { recursive: true });
  }
  expect(sources()).toMatch(/^[0-9a-f]{40}:[0-9a-f]{40}$/);
  const conn = everyProof().filter(({ proof }) => proof.conn).map(({ proof }) => proof.test);
  expect(conn).toEqual(["conn/session-events", "task/lifecycle", "ai-router/provider-rollout"]);
  expect(catalog.control.some((proof) => proof.conn)).toBe(false);
});
