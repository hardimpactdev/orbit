import "./env";
import { expect, test } from "bun:test";
import { mkdtempSync, readFileSync, rmSync, statSync, writeFileSync } from "node:fs";
import { createHash } from "node:crypto";
import { tmpdir } from "node:os";
import { eventProblems, kindOf, type Received } from "../lib/conn";
import { addProviders, sources, verifiedConnServer } from "../lib/conn-server";
import { catalog, everyProof } from "../run";

const thread = "thread:7f2c";
const [question, approval] = ["request:claudeAgent:q1", "request:claudeAgent:a1"];
const wanted = [
  { id: `${thread}:waiting_for_input:${question}`, type: "input" },
  { id: `${thread}:waiting_for_input:${approval}`, type: "approval" },
  { id: `${thread}:input_resolved:${question}`, type: "cleared" },
  { id: `${thread}:input_resolved:${approval}`, type: "cleared" },
];
const received = (): Received[] => wanted.map(({ id, type }) => ({ event_id: id, type, thread_id: thread }));

test("the event checker passes the exact sequence, and each part of it at its own time", () => {
  for (let size = 0; size <= wanted.length; size++) expect(eventProblems(received().slice(0, size), wanted.slice(0, size))).toEqual([]);
  expect(kindOf(wanted[0].id, thread)).toBe("waiting_for_input");
  expect(kindOf(wanted[2].id)).toBe("input_resolved");
});

test("one dropped and one duplicated event each fail on their own", () => {
  // The question's resolution, which a relay with one request per thread loses.
  const dropped = received().toSpliced(2, 1);
  expect(eventProblems(dropped, wanted)).toEqual([`dropped event ${wanted[2].id}`]);
  const twice = received().toSpliced(3, 0, received()[2]);
  expect(eventProblems(twice, wanted)).toEqual([`duplicated event ${wanted[2].id}: received 2 times`]);
});

test("an unexpected, mistyped or reordered event fails, and so does one whose ID names another kind", () => {
  const extra = { event_id: `${thread}:turn_finished:run-1`, type: "turn_finished", thread_id: thread };
  expect(eventProblems([...received(), extra], wanted)).toEqual([`unexpected event ${extra.event_id}`]);
  expect(eventProblems(received().with(1, { ...received()[1], type: "input" }), wanted)).toEqual([`event ${wanted[1].id}: type input, expected approval`]);
  const [first, second, ...rest] = received();
  expect(eventProblems([second, first, ...rest], wanted)).toEqual([expect.stringContaining("out of order")]);
  const odd = { id: wanted[2].id, type: "input" };
  expect(eventProblems([{ event_id: odd.id, type: "input" }], [odd])).toEqual([`event ${odd.id}: its ID names input_resolved, not a input event`]);
  expect(eventProblems([], [wanted[0], wanted[0]])).toEqual(["the wanted list names an event twice"]);
});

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
