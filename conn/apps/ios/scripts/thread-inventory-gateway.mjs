// The Orbit Gateway that thread-inventory-fixture.mjs serves to the iPhone app, kept free of Bun and
// Xcode so `node --test apps/ios/scripts/thread-inventory-gateway.test.mjs` (from conn/) checks it on
// Linux.
//
// CURRENT models the Gateway that the shared native client (crates/conn-orbit) calls today:
//   GET  /api/v1/conn/me                                  {name, profile}
//   GET  /api/v1/nodes | /instances | /projects           pages with meta.next_cursor
//   GET  /api/v1/realtime                                 url null: no live events
//   GET  /api/v1/conn/environments/{environment}/session  200 held (no-store) or 202 hold Operation
//   GET  /api/v1/operations/{uuid}                        operation:show
//   POST /api/v1/operations/{uuid}/cancel                 202, then the Operation ends cancelled
//   POST /api/v1/instances/{instance}/wake                202 instance.wake Operation
// Handlers: crates/gateway/src/api/conn.rs, crates/gateway-core/src/api/operations.rs,
// crates/gateway-instances/src/api/instances{,/power}.rs, crates/gateway-nodes/src/api/nodes.rs and
// crates/ext-conn/src/profiles.rs at the Orbit root; the contract is dev/conn-client.md.
// The retired routes (environment list, pairings, Conn-only branch and name checks) answer 404 and
// are counted, so a client that still calls them is visible.
//
// LEGACY_PAIRING_V0 is the pre-cutover Gateway this fixture used to serve (an environment list and
// single-use pairing links). It is kept, labelled, only to replay old client builds.
//
// Operations take the producer's public shape (crates/gateway/src/api/conn.rs, gateway-core's
// operations/conn.rs and api/operations.rs): a random v4 UUID, the Instance's node, the input
// {held_id, instance_id, consumer} with consumer_identity removed, and the result
// {instance_id, consumer, session_id}. held_id is the held row's own id, not an Operation counter.
//
// Every value is synthetic. Held bearers come from `token`, never reach `log`, and never appear in
// the request record.

export const CURRENT = "orbit-held-session-v1";
export const LEGACY_PAIRING_V0 = "legacy-pairing-v0";
export const VERSIONS = [CURRENT, LEGACY_PAIRING_V0];

export const RETIRED = [
  ["GET", /^\/api\/v1\/conn\/environments$/],
  ["POST", /^\/api\/v1\/conn\/environments\/[^/]+\/pairings$/],
  ["GET", /^\/api\/v1\/conn\/projects(\/.*)?$/],
];

export const ASLEEP_CODE = "conn.environment_asleep";
export const INTERRUPTED_CODE = "operation.interrupted";
export const INTERRUPTED_ERROR =
  "operation.interrupted: the Gateway restarted while this Operation ran; run it again";
export const CANCELLED_CODE = "operation.cancelled";
export const CANCELLED_ERROR = "The Operation was cancelled.";
export const NODE = "fixture-node";

import { randomUUID } from "node:crypto";

const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;
const STAMP = "2026-11-25T10:00:00+00:00";
const FINISHED = "2026-11-25T10:00:01+00:00";
const PROJECT = { id: 1, name: "Fixture workspace", slug: "fixture" };

const json = (status, body, headers = {}) => ({ status, body, headers });
const error = (status, code, message, details) =>
  json(status, { error: { code, message, ...(details ? { details } : {}) } });
const page = (data) => json(200, { data, meta: { next_cursor: null } });
const trim = (url) => String(url).replace(/\/+$/, "");

/**
 * servers: { [environmentId]: { url, kind: "node" | "instance", instanceId?, label?, node?, primary? } }
 *   `primary: true` marks that Node as the fleet's primary agent (`is_primary_agent`).
 *   Nodes are listed while `listed(id, fleetState)` holds; the default lists every node, the
 *   instance only before removal, and "witness-alias" only after it (the old registrations).
 * token(environmentId): the held bearer for that server.
 * polls: how many operation:show reads an Operation stays running before it ends.
 * beforeList(): awaited before each fleet list, so a test can hold discovery.
 * log(line): request lines, method, path and status only.
 */
export function createGateway({
  version = CURRENT, servers, token, polls = 1, beforeList = async () => {}, log = () => {},
  listed = defaultListed,
} = {}) {
  if (!VERSIONS.includes(version)) throw new Error("Unknown Gateway version " + version);
  if (typeof token !== "function") throw new Error("Pass token(environmentId)");
  const state = {
    fleetState: "running",
    sleepingConnectionAttempts: 0,
    retiredCalls: [],
    requests: [],
  };
  const operations = new Map();
  const holds = new Map(); // environment -> { opId, held }
  const injected = new Map(); // "METHOD path" -> [response, ...]
  const refusals = new Map(); // environment -> session answer, until cleared
  let heldRows = 0;

  const awake = () => state.fleetState === "running";
  const ids = () => Object.keys(servers).filter((id) => listed(id, state.fleetState, servers[id]));
  const instanceById = (n) =>
    Object.entries(servers).find(([id, s]) => s.kind === "instance" && s.instanceId === n
      && ids().includes(id));

  function record(kind, node, input, finish) {
    const id = randomUUID();
    const op = {
      id, node, kind, input, status: "running", result: null, error: null,
      error_code: null, created_at: STAMP, finished_at: null, reads: 0, finish, cancelling: false,
    };
    operations.set(id, op);
    return op;
  }
  function view(op, show) {
    const { reads, finish, cancelling, ...rest } = op;
    const done = op.status !== "running";
    return {
      ...rest,
      poll_after_seconds: done ? null : 2,
      ...(show ? { progress: done ? [{ phase: op.kind, state: { succeeded: "done", cancelled: "cancelled" }[op.status] ?? "failed", seconds: 1 }] : [] } : {}),
    };
  }
  function end(op, outcome) {
    op.finished_at = FINISHED;
    if (outcome.ok) {
      op.status = "succeeded";
      op.result = outcome.result;
    } else {
      op.status = outcome.code === CANCELLED_CODE ? "cancelled" : "failed";
      op.error = outcome.error;
      op.error_code = outcome.code;
    }
  }

  function held(environment) {
    const server = servers[environment];
    return json(200, { data: {
      environment_id: environment, url: trim(server.url), token_type: "Bearer",
      access_token: token(environment), expires_at: null,
    } }, { "cache-control": "no-store" });
  }

  function session(environment) {
    const server = servers[environment];
    if (!server || !ids().includes(environment)) {
      return error(404, "not_found", `Conn environment ${environment} not found`);
    }
    const refusal = refusals.get(environment);
    if (refusal) return refusal;
    if (server.kind === "node") return held(environment);
    const hold = holds.get(environment);
    if (hold?.held) return held(environment);
    if (hold) {
      const op = operations.get(hold.opId);
      if (op.status === "running") return json(202, { data: view(op, false) });
      holds.delete(environment); // A failed hold is revoked; the next read starts a new one.
    }
    if (!awake()) state.sleepingConnectionAttempts++;
    const op = record("conn.session_hold", server.node ?? NODE, {
      held_id: ++heldRows, instance_id: server.instanceId, consumer: "phone",
    }, () => awake()
      ? { ok: true, result: { instance_id: server.instanceId, consumer: "phone",
        session_id: `00000000-0000-4000-9000-${String(heldRows).padStart(12, "0")}` } }
      : { ok: false, code: ASLEEP_CODE,
        error: `${ASLEEP_CODE}: instance ${server.instanceId} is asleep; wake it first` });
    holds.set(environment, { opId: op.id, held: false });
    return json(202, { data: view(op, false) });
  }

  function showOperation(id) {
    const op = UUID.test(id) && operations.get(id.toLowerCase());
    if (!op) return error(404, "not_found", `operation ${id} not found`);
    if (op.status === "running" && (op.cancelling || ++op.reads >= polls)) {
      end(op, op.cancelling ? { ok: false, code: CANCELLED_CODE, error: CANCELLED_ERROR } : op.finish());
      if (op.kind === "conn.session_hold") {
        const entry = [...holds.entries()].find(([, h]) => h.opId === op.id);
        if (entry && op.status === "succeeded") entry[1].held = true;
      }
      if (op.kind === "instance.wake" && op.status === "succeeded") state.fleetState = "running";
    }
    return json(200, { data: view(op, true) });
  }

  // operation:cancel: the run stops at its next step, so the Operation reads cancelled afterwards.
  function cancel(id) {
    const op = UUID.test(id) && operations.get(id.toLowerCase());
    if (!op) return error(404, "not_found", `operation ${id} not found`);
    if (op.status !== "running") {
      return error(409, "operation.already_finished", "The Operation already finished.");
    }
    op.cancelling = true;
    return json(202, { data: view(op, false) });
  }

  function wake(raw) {
    const n = /^[1-9][0-9]*$/.test(raw) ? Number(raw) : NaN;
    if (!instanceById(n)) return error(404, "not_found", `instance ${raw} not found`);
    if (!awake()) state.sleepingConnectionAttempts++;
    const op = record("instance.wake", servers[instanceById(n)[0]].node ?? NODE, { instance_id: n },
      () => ({ ok: true, result: null }));
    return json(202, { data: view(op, false) });
  }

  function nodeRow(id) {
    const s = servers[id];
    return {
      name: id + "-node", host: id + ".fixture.invalid", roles: [], online: true,
      wireguard_ip: null, platform: "linux", created_at: STAMP,
      conn: { environment_id: id, label: s.label ?? id, url: trim(s.url), is_primary_agent: s.primary === true },
    };
  }
  function instanceRow(id) {
    const s = servers[id];
    return {
      id: s.instanceId, project: PROJECT.slug, project_id: PROJECT.id, node: s.node ?? NODE,
      name: s.label ?? id, default: false, status: "active", branch: "fixture", url: null,
      kind: "development", power: awake() ? "awake" : "asleep",
      conn: { environment_id: id, url: trim(s.url) }, created_at: STAMP, updated_at: STAMP,
    };
  }

  async function current(method, path) {
    if (method === "GET" && path === "/api/v1/conn/me") {
      return json(200, { data: { name: "phone", profile: null } });
    }
    if (method === "GET" && path === "/api/v1/nodes") {
      await beforeList();
      return page(ids().filter((id) => servers[id].kind === "node").map(nodeRow));
    }
    if (method === "GET" && path === "/api/v1/instances") {
      await beforeList();
      return page(ids().filter((id) => servers[id].kind === "instance")
        .map(instanceRow).sort((a, b) => a.id - b.id));
    }
    if (method === "GET" && path === "/api/v1/projects") {
      return page([{ ...PROJECT, code: "FIX", type: "laravel-app", default_branch: "main",
        created_at: STAMP, updated_at: STAMP }]);
    }
    if (method === "GET" && path === "/api/v1/realtime") {
      return json(200, { data: { url: null, subject: "orbit.events.>",
        subjects: { fleet: "orbit.events.>", profile: null },
        auth_endpoint: "/api/v1/realtime/auth", events: [] } });
    }
    let m;
    if (method === "GET" && (m = path.match(/^\/api\/v1\/conn\/environments\/([^/]+)\/session$/))) {
      return session(decodeURIComponent(m[1]));
    }
    if (method === "GET" && (m = path.match(/^\/api\/v1\/operations\/([^/]+)$/))) {
      return showOperation(m[1]);
    }
    if (method === "POST" && (m = path.match(/^\/api\/v1\/operations\/([^/]+)\/cancel$/))) {
      return cancel(m[1]);
    }
    if (method === "POST" && (m = path.match(/^\/api\/v1\/instances\/([^/]+)\/wake$/))) {
      return wake(m[1]);
    }
    return null;
  }

  // The pre-cutover Gateway, as this fixture served it before the held-session contract.
  async function legacy(method, path) {
    if (path === "/api/v1/conn/me") {
      return json(200, { data: { id: 1, name: "phone", wireguard_ip: "127.0.0.1" } });
    }
    if (path === "/api/v1/conn/environments") {
      await beforeList();
      const registration = (id) => ({
        environment_id: id, label: id, url: servers[id].url, status: "registered", roles: [],
      });
      return json(200, { data: ids().map((id) => servers[id].kind === "instance"
        ? { ...registration(id), instance_id: servers[id].instanceId,
          instance_name: servers[id].label ?? id, power_state: state.fleetState }
        : registration(id)) });
    }
    let m;
    if ((m = path.match(/^\/api\/v1\/conn\/environments\/([^/]+)\/pairings$/))) {
      const id = m[1];
      if (!servers[id]) return json(404, null);
      if (servers[id].kind === "instance" && !awake()) {
        state.sleepingConnectionAttempts++;
        return json(403, null);
      }
      return json(200, { data: { pairing_url: servers[id].url + "#token=test",
        pairing: { environment_id: id } } });
    }
    if ((m = path.match(/^\/api\/v1\/instances\/([^/]+)\/wake$/))) {
      state.sleepingConnectionAttempts++;
      return json(403, null);
    }
    return null;
  }

  return {
    version,
    state,
    setFleetState(next) {
      if (!["running", "stopped", "removed"].includes(next)) throw new Error("Unknown fleet state " + next);
      state.fleetState = next;
    },
    /** The next `method path` request answers `status` with `code` instead. */
    inject(method, path, status, code, message = code, details) {
      const key = method + " " + path;
      injected.set(key, [...(injected.get(key) ?? []), error(status, code, message, details)]);
    },
    /**
     * Every session read of `environment` answers `status` with `code` until `allow(environment)`,
     * as the Gateway does while a grant is missing (403 node_access.required).
     */
    refuse(environment, status, code, message = code, details) {
      refusals.set(environment, error(status, code, message, details));
    },
    allow(environment) { refusals.delete(environment); },
    /** Every Operation so far, as operation:show answers it, oldest first. */
    operations() { return [...operations.values()].map((op) => view(op, true)); },
    /** A Gateway restart: every running Operation fails as interrupted. */
    restart() {
      for (const op of operations.values()) {
        if (op.status === "running") end(op, { ok: false, code: INTERRUPTED_CODE, error: INTERRUPTED_ERROR });
      }
    },
    operation(id) { const op = operations.get(id); return op && view(op, true); },
    async handle(method, target) {
      const path = new URL(target, "http://gateway.invalid").pathname;
      let answer;
      const queue = injected.get(method + " " + path);
      if (queue?.length) answer = queue.shift();
      else if (version === CURRENT) {
        const retired = RETIRED.some(([m, pattern]) => m === method && pattern.test(path));
        if (retired) state.retiredCalls.push(method + " " + path);
        answer = retired
          ? error(404, "not_found", "This route was retired.")
          : (await current(method, path)) ?? error(404, "not_found", "No route matches this request.");
      } else {
        answer = (await legacy(method, path)) ?? json(404, null);
      }
      state.requests.push({ method, path, status: answer.status });
      log(`gateway ${method} ${path} ${answer.status}`);
      return answer;
    },
  };
}

function defaultListed(id, fleetState, server) {
  if (id === "witness-alias") return fleetState === "removed";
  if (server.kind === "instance") return fleetState !== "removed";
  return true;
}

/** The Gateway answer as a Fetch API Response. */
export function toResponse({ status, body, headers }) {
  return body === null || body === undefined
    ? new Response(null, { status, headers })
    : Response.json(body, { status, headers });
}
