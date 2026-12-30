import "./env";
import { test, expect } from "bun:test";
import { bind as bindTo } from "../diff";
import { parseInventory } from "../lib/containers";
import { diagnostic, protect, serialize, withCleanup } from "../lib/diagnostics";
import { changed, record } from "../lib/evidence";
import { interruptions, parseSamples, summarize, type Sample } from "../lib/https";
import { awake, boot, command, gate, members, opened, type Guest, type World } from "../lib/incus";
import { identityDigest } from "../lib/world";

test("incomplete inventory is distinct from an empty project", () => {
  expect(parseInventory("[]")).toEqual([]);
  const row = { name: "instance-1", status: "Stopped", config: {}, expanded_devices: {} };
  expect(parseInventory(JSON.stringify([row]))?.[0].address).toBeNull();
  for (const partial of [null, { config: null }, { expanded_devices: null }, { status: "Unknown" }])
    expect(parseInventory(JSON.stringify([row, partial && { ...row, ...partial }]))).toBeNull();
  expect(parseInventory("null")).toBeNull();
});

test("a guest command waits for the client's first line and never sees it", () => {
  expect(command([...gate, "cat"], opened("one\ntwo"))).toBe("one\ntwo");
  expect(command([...gate, "bash", "-s", "--", "a b"], opened('printf %s "$1"'))).toBe("a b");
  expect(command([...gate, "echo", "ran"], opened(""))).toBe("ran");
  // A client that never got its sockets sends nothing.
  expect(() => command([...gate, "echo", "ran"], "")).toThrow("sh failed (1)");
  expect(() => command([...gate, "sh", "-c", "exit 7"], opened(""))).toThrow("sh failed (7)");
});

test("a machine is awake only once its agent reports processes and its address", () => {
  const network = { eth0: { addresses: [{ address: "fe80::1" }, { address: "10.241.10.7" }] } };
  expect(awake({ processes: 31, network }, "10.241.10.7")).toBe(true);
  // A machine's agent reports the machine's own interface names.
  expect(awake({ processes: 31, network: { lo: { addresses: [{ address: "127.0.0.1" }] }, enp5s0: network.eth0 } }, "10.241.10.7")).toBe(true);
  // Without the agent the address may still be known, from the DHCP lease.
  expect(awake({ processes: -1, network }, "10.241.10.7")).toBe(false);
  expect(awake({ processes: 31, network }, "10.241.10.8")).toBe(false);
  expect(awake({ processes: 31, network: null }, "10.241.10.7")).toBe(false);
  expect(awake({}, "10.241.10.7")).toBe(false);
});

test("a started guest is asked for its state until it is awake, and gets no command", async () => {
  const world = { id: "op0123456789ab", ips: { machine: "10.241.10.7" } } as World;
  const calls: string[] = [];
  const network = { eth0: { addresses: [{ address: "10.241.10.7" }] } };
  const replies = [
    () => { throw Error("not yet"); },
    () => ({ processes: -1, network }),
    () => ({ processes: 31, network: { eth0: { addresses: [] } } }),
    () => ({ processes: 31, network }),
  ];
  await boot(world, "machine", 5, async (...args) => {
    calls.push(args.join(" "));
    return args[0] === "query" ? JSON.stringify(replies.shift()!()) : "";
  });
  const state = `query /1.0/instances/${world.id}-machine/state?project=default`;
  expect(calls).toEqual([`start ${world.id}-machine`, state, state, state, state]);
  const asleep = boot(world, "machine", 0.2, async () => JSON.stringify({ processes: -1, network }));
  await expect(asleep).rejects.toThrow("machine address timed out");
});

// Incus 7.0.2 can crash when a command fails to start, so no other code may start a guest
// or reach one with the host's client.
test("only boot starts a guest and only the gate runs commands in one", async () => {
  const found: string[] = [];
  for await (const file of new Bun.Glob("**/*.ts").scan("proofs")) {
    if (file.startsWith("offline/")) continue;
    const source = await Bun.file("proofs/" + file).text();
    for (const [verb] of source.matchAll(/\b(?:incus|incusAsync|client|run)\(\s*"(?:start|restart|exec|console)"|--project",\s*\w+,\s*"(?:start|restart|exec)"/g))
      found.push(file + " " + /"(\w+)"$/.exec(verb)![1]);
  }
  expect(found.toSorted()).toEqual(["lib/incus.ts exec", "lib/incus.ts start"]);
});

test("serial peer trace distinguishes long gaps and consecutive failed rounds", () => {
  const line = (n: number, time: string, status = 200) =>
    `${n} ${time}000 ${time}001 0 ${status} ${"a".repeat(64)} 192.0.2.1 192.0.2.1 app.test /`;
  const trace = parseSamples(
    [line(1, "1.999"), line(2, "2.001", 503), line(3, "2.456", 503), line(4, "48.000")].join("\n"),
  );
  expect(trace[1].start).toBe(2001);
  expect(trace[1].status).toBe(503);
  const summary = summarize(trace, 1);
  expect(summary.max_gap_ms).toBeGreaterThan(45000);
  expect(summary.outages).toEqual([
    { start: trace[1].start, end: trace[2].end, rounds: 2, duration_ms: trace[2].end - trace[1].start },
  ]);
  for (const text of [
    "bad",
    line(1, "1.999", 500) + " extra",
    line(1, "1.999").replace("1.999001", "1.000000"),
    line(1, "2.000") + "\n" + line(2, "1.000"),
    line(1, "1.999").replace(" 0 200 ", " x 200 "),
  ])
    expect(() => parseSamples(text)).toThrow();
});

test("diagnostics preserve child stderr and nested primary and cleanup failures without credentials", async () => {
  protect("synthetic-grant");
  const err = await withCleanup(
    async () => {
      try {
        command(
          ["sh", "-c", "echo hidden-stdout; cat >&2; exit 9"],
          "fetch https://synthetic:pw@example.invalid/pkg\nAuthorization: Bearer synthetic-auth\nmissing archive",
        );
      } catch (cause) {
        throw Error("fetch failed synthetic-grant", { cause });
      }
    },
    () => {
      throw Error('cleanup failed {"token":"synthetic-nested"}');
    },
  ).catch((e) => e);
  for (const result of [diagnostic(err), serialize({ err, nested: [{ password: "synthetic-pass" }] })]) {
    expect(result).toContain("fetch failed");
    expect(result).toContain("missing archive");
    expect(result).toContain("cleanup failed");
    expect(result).toContain("example.invalid");
    expect(result).not.toContain("synthetic");
    expect(result).not.toContain("hidden-stdout");
  }
});

test("redaction covers environment, URL, PEM, headers and bare tokens", () => {
  const output = serialize({
    cause: {
      stderr: [
        "download https://host.invalid/file?access_token=synthetic-url",
        "Cookie: a=synthetic-cookie; b=synthetic-cookie",
        "ORBIT_NATS_SEED=base64:synthetic-seed",
        "-----BEGIN PRIVATE KEY-----\nsynthetic-pem\n-----END PRIVATE KEY-----",
        "ghp_synthetic-abc-001 --token synthetic-cli",
        "connection refused",
      ].join("\n"),
    },
  });
  expect(output).not.toContain("synthetic");
  expect(output).toContain("connection refused");
});

test("diff requires exactly one --chart family/command before reading proof state", async () => {
  const invalid = ["", "create", "/create", "rule/", "rule/a/b", "../create", "rule/..", "rule/a b", "--x/y"];
  for (const chart of invalid)
    await expect(record("control", chart, async () => {})).rejects.toThrow("invalid proof chart");
  for (const args of [
    [],
    ["--chart"],
    ["--other", "a/b"],
    ["--chart", "a/b", "--chart", "a/b"],
    ...invalid.map((chart) => ["--chart", chart]),
  ]) {
    const result = Bun.spawnSync([process.execPath, "proofs/diff.ts", ...args], {
      env: { WORLD_RECEIPT: "/dev/null", WORLD_STATE: "/dev/null" },
    });
    expect(result.exitCode).not.toBe(0);
    expect(result.stderr.toString()).toContain("error: usage: bun proofs/diff.ts --chart");
  }
});

test("binding checks the expected chart independently of the world, build and process identities", () => {
  const build = {
    build_sha: "b".repeat(40),
    candidates: { "orbit-hub": "c".repeat(64), "orbit-agent": "d".repeat(64), "orbit-dns": "f".repeat(64), "orbit-bus": "a".repeat(64) },
  };
  const w = {
    id: "op123456789abc",
    topology: "control",
    image_fingerprint: "e".repeat(64),
    ips: {} as World["ips"],
    WORLD_API_URL: "",
    ...build,
  } as World;
  const processes = [
    {
      guest: "gateway" as const,
      service: "orbit-hub" as const,
      pid: 18,
      sha256: build.candidates["orbit-hub"],
      staged: build.candidates["orbit-hub"],
    },
  ];
  w.attestation_digest = identityDigest(w, processes);
  const live = { processes, digest: w.attestation_digest, build_sha: w.build_sha, memory_bytes: {} };
  const chart = "firewall-rule/create";
  const other = "firewall-rule/destroy";
  const binding = {
    ...build,
    world: w.id,
    image_fingerprint: w.image_fingerprint,
    ips: w.ips,
    topology: w.topology,
    chart,
    initial: live,
    identity: live,
    sources: { tree: "7".repeat(40), changed: [] as string[] },
    passed: true,
  };
  const bind = (receipt: any, world: World, made: typeof build, now: typeof live, expected: string, sources = binding.sources) => bindTo(receipt, world, made, now, expected, sources);
  bind(binding, w, build, live, chart);
  // Outcomes are a record. Neither missing nor unknown ones affect identity.
  bind({ ...binding, outcomes: [{ id: "not-in-any-chart" }] }, w, build, live, chart);
  bind({ ...binding, chart: other }, w, build, live, other);
  expect(() => bind(binding, w, build, live, other)).toThrow("another chart");
  for (const change of [{ pid: 19 }, { staged: "bad" }, { sha256: "bad" }]) {
    const identity = { ...live, processes: [{ ...processes[0], ...change }] };
    expect(() => bind({ ...binding, identity }, w, build, live, chart)).toThrow();
    expect(() => bind({ ...binding, initial: identity }, w, build, live, chart)).toThrow("identity");
  }
  expect(() => bind(binding, w, build, { ...live, digest: "0".repeat(64) }, chart)).toThrow("identity");
  expect(() => bind(binding, { ...w, golden: "f".repeat(64) }, build, live, chart)).toThrow("identity");
  // The build says nothing about the proof that ran. Its own files have to be those of the commit, when it starts and when it is bound.
  const edited = { ...binding.sources, changed: [" M proofs/lib/apps.ts"] };
  for (const sources of [undefined, edited, { ...edited, changed: [], tree: "8".repeat(40) }])
    expect(() => bind({ ...binding, sources }, w, build, live, chart)).toThrow("sources of the commit");
  expect(() => bind(binding, w, build, live, chart, edited)).toThrow("sources of the commit");
  const release = { commit: "1".repeat(40), sha256: "2".repeat(64) };
  expect(() => bind({ ...binding, release }, w, { ...build, release }, live, chart)).toThrow("wrong candidate");
  for (const change of [
    { passed: false },
    { passed: 1 },
    { world: "other" },
    { topology: "app" },
    { chart: undefined },
    { chart: "firewall-rule/" },
    { chart: other },
    { build_sha: "stale" },
    { candidates: {} },
    { image_fingerprint: "f".repeat(64) },
  ])
    expect(() => bind({ ...binding, ...change }, w, build, live, chart)).toThrow();
});

test("only a guest that a proof restarts may come back with other processes", () => {
  const row = (guest: Guest, service: string, pid: number) => ({ guest, service, pid });
  const hub = members({ topology: "app" } as World)[0]!;
  const before = [row(hub, "orbit-hub", 10), row(hub, "orbit-bus", 11), row("dev", "orbit-agent", 20), row("app-a", "orbit-agent", 30), row("app-b", "orbit-agent", 40)];
  const after = (...restarted: [Guest, string][]) => before.map((p) => (restarted.some(([g, s]) => g === p.guest && s === p.service) ? { ...p, pid: p.pid + 1000 } : p));
  expect(changed(before, before, false)).toEqual([]);
  expect(changed(before, after(["dev", "orbit-agent"]), false)).toEqual(["dev orbit-agent"]);
  // The planned restart of one machine passes, and hides nobody else's.
  expect(changed(before, after(["dev", "orbit-agent"]), ["dev"])).toEqual([]);
  for (const other of [["app-a", "orbit-agent"], ["app-b", "orbit-agent"], [hub, "orbit-hub"], [hub, "orbit-bus"]] as [Guest, string][])
    expect(changed(before, after(["dev", "orbit-agent"], other), ["dev"])).toEqual([other.join(" ")]);
  // One that is gone or new is a change, also on a machine that restarts.
  expect(changed(before, before.filter((p) => p.guest !== "dev"), ["dev"])).toEqual(["dev orbit-agent"]);
  expect(changed(before, [...before, row("allowed", "orbit-agent", 50)], ["dev"])).toEqual(["allowed orbit-agent"]);
  expect(changed(before, after(["app-a", "orbit-agent"]), true)).toEqual([]);
});

test("a failed request belongs to the change it fell into, and to nothing else", () => {
  const sample = (start: number, status = 200, exit = 0) => ({ start, end: start + 40, status, exit }) as Sample;
  const changes = [{ start: 1000, end: 1400 }, { start: 9000, end: 9100 }];
  // The first failure can come before the new page was ever seen, and one after it.
  const trace = [sample(900), sample(1050, 502), sample(1200), sample(1300, 502), sample(1500), sample(9150, 502), sample(9300)];
  expect(interruptions(trace, changes)).toEqual({
    stray: [],
    changes: [
      { after: [50, 300], statuses: [502, 502], ms: 290 },
      { after: [150], statuses: [502], ms: 40 },
    ],
  });
  expect(interruptions([sample(1), sample(1100)], changes).changes.map((c) => c.ms)).toEqual([0, 0]);
  // Before a change, long after one, or without a reply at all outside of any.
  const strays = [sample(900, 502), sample(3500, 502), sample(6000, 0, 28)];
  expect(interruptions([...strays, sample(1100, 502)], changes).stray).toEqual(strays);
  // An outage that lasts through the change is all inside it, and its length says so.
  const long = [{ start: 1000, end: 11_000 }];
  expect(interruptions([1500, 4000, 8000].map((at) => sample(at, 502)), long)).toMatchObject({ stray: [], changes: [{ ms: 6540 }] });
});
