import { expect } from "bun:test";
import { api, Events, get, observe, operationFact, uuid, type Body, type Request } from "./api";
import type { Observations } from "./evidence";
import { exec, script, until, type Guest, type World } from "./incus";

type Expected = {
  kind: string;
  node?: string;
  status?: "succeeded" | "failed" | "cancelled";
  code?: string | null;
  seconds?: number;
  as?: Request;
};

// The steps every lifecycle proof repeats: admit an Operation and follow it to its end,
// refuse a request and show that nothing was recorded, and keep both as evidence.
// `automatic` names the kind of Operation the Hub may start by itself at any moment.
export function lifecycle(w: World, { facts, outcomes }: Observations, automatic?: string) {
  const operations = () => {
    const page = api(w, "/operations?limit=200");
    expect(page.status).toBe(200);
    return page.data.filter((op: any) => op.kind !== automatic).map((op: any) => op.kind + " " + op.id) as string[];
  };

  function call(method: string, path: string, body?: Body, options: Request = {}) {
    const reply = api(w, path, method, body, options);
    facts.push({ method, path, as: options.as, source: options.source, status: reply.status, code: reply.code });
    return reply;
  }

  // A read or a change that answers at once and starts no Operation.
  function ok(method: string, path: string, body?: Body, options: Request & { status?: number } = {}) {
    const reply = call(method, path, body, options);
    expect({ method, path, status: reply.status, code: reply.code }).toEqual({
      method,
      path,
      status: options.status ?? 200,
      code: undefined,
    });
    return reply;
  }

  async function wait(id: string, seconds = 60) {
    const { op } = await observe(id, new Events(), () => get(w, "/operations/" + id), seconds * 1000, 150, 250);
    facts.push(operationFact(op));
    return op;
  }

  function admit(method: string, path: string, body: Body | undefined, { kind, node, as }: Expected) {
    const reply = call(method, path, body, as);
    expect({ method, path, status: reply.status, code: reply.code }).toEqual({ method, path, status: 202, code: undefined });
    expect(reply.data.id).toMatch(uuid);
    expect(reply.data.kind).toBe(kind);
    if (node) expect(reply.data.node).toBe(node);
    return reply.data;
  }

  async function run(method: string, path: string, body: Body | undefined, expected: Expected) {
    const admitted = admit(method, path, body, expected);
    const op = await wait(admitted.id, expected.seconds);
    const { status = "succeeded", code = null } = expected;
    expect({ kind: op.kind, status: op.status, code: op.error_code, error: status === "succeeded" ? op.error : null }).toEqual({
      kind: expected.kind,
      status,
      code,
      error: null,
    });
    outcomes.push({ id: expected.kind, lane: "N", operation: op.id, status: op.status, code: op.error_code ?? "succeeded" });
    return op;
  }

  // Each refusal names its status and code. Together they must leave no Operation, and
  // `state` must read the same before and after.
  type Refusal = [status: number, code: string, method: string, path: string, body?: Body, options?: Request];
  function refuse(refusals: Refusal[], state: () => unknown = () => null) {
    const before = { operations: operations(), state: state() };
    for (const [status, code, method, path, body, options] of refusals) {
      const reply = call(method, path, body, options);
      expect({ method, path, body, status: reply.status, code: reply.code }).toEqual({ method, path, body, status, code });
      outcomes.push({ id: `${method} ${path}`, lane: "GW", status: String(status), code });
    }
    expect({ operations: operations(), state: state() }).toEqual(before);
  }

  // Reads and settings start no Operation either.
  function quiet<T>(work: () => T): T {
    const before = operations();
    const result = work();
    expect(operations()).toEqual(before);
    return result;
  }

  const node = (name: string) => get(w, "/nodes/" + name);
  const online = (name: string, state = true, seconds = 60) =>
    until(`${name} ${state ? "online" : "offline"}`, seconds, () => node(name).online === state, true);

  return { operations, call, ok, wait, admit, run, refuse, quiet, node, online };
}

export const fingerprint = (w: World, guest: Guest) =>
  exec(w, guest, ["ssh-keygen", "-lf", "/etc/ssh/ssh_host_ed25519_key.pub"]).split(" ")[1];

// What `node:add` needs to reach one of this world's guests.
export const enrollment = (w: World, guest: Guest, more: object = {}) => ({
  name: guest,
  host: w.ips[guest],
  wireguard_ip: w.ips[guest],
  ssh_host_fingerprint: fingerprint(w, guest),
  ssh_user: "root",
  ...more,
});

// The Agent's process, read twice so a restart in between cannot pass as one process.
export function agentPid(w: World, guest: Guest) {
  const pid = () => exec(w, guest, ["systemctl", "show", "orbit-agent", "-p", "MainPID", "--value"]);
  const [before, after] = [pid(), pid()];
  if (!/^[1-9]\d*$/.test(before) || before !== after) throw Error(`${guest} has no steady Agent process`);
  return Number(before);
}

// Restart the Hub alone and return once it answers with a new process.
export async function restartHub(w: World) {
  const pid = () => exec(w, "gateway", ["systemctl", "show", "orbit-hub", "-p", "MainPID", "--value"]);
  const before = pid();
  script(w, "gateway", "systemctl restart orbit-hub", 60);
  await until("Hub restart", 60, () => api(w, "/hub/status").data?.nats_connected === true, true);
  const after = pid();
  if (before === after || !/^[1-9]\d*$/.test(after)) throw Error("the Hub did not restart");
  return { before: Number(before), after: Number(after) };
}

// Hold the Agent's process still and cut it off from the broker, so that its Node goes offline in
// seconds and its PID stays the one a receipt names. Returns what lets it go on.
export function agentAway(w: World, guest: Guest) {
  const pid = agentPid(w, guest);
  script(w, guest, `kill -STOP ${pid}`);
  const cut = () => script(w, "gateway", `ss -K state established src ${w.ips.gateway}:4222 dst ${w.ips[guest]} >/dev/null`);
  let held = true;
  const resume = () => {
    if (held) script(w, guest, `kill -CONT ${pid}`);
    held = false;
  };
  return { pid, cut, resume };
}
