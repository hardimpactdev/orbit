import { wsconnect } from "@nats-io/nats-core";
import { beastChecks } from "./beast";
import { bounded, check, fields, gateway, page, read, realtime, request, requireThat, type Row } from "./checks";

const startedAt = new Date().toISOString();
const results: Awaited<ReturnType<typeof check>>[] = [];
const activityList = "/activities";
const nodeShow = "/nodes/beast";

const hud = [
  { path: "/nodes", key: "name", list: ["roles", "online", "health", "last_seen"], show: ["drift"] },
  { path: "/instances", key: "id", list: ["project", "node", "name", "branch", "status", "url"], show: ["container", "power"] },
  { path: "/routes", key: "id", list: ["domain", "publication", "node", "instance_id", "status"], show: ["targets", "upstream"] },
  { path: "/processes", key: "id", list: ["node", "name", "runtime", "desired_state", "status"], show: ["runtime_status"] },
  { path: "/operations", key: "id", list: ["node", "kind", "status", "created_at"], show: ["progress", "poll_after_seconds"] },
];

for (const { path, key, list, show } of hud) {
  let id: string | number | undefined;
  results.push(await check(`GET ${path} list`, async () => {
    const first = await page(path, { limit: "1" });
    const row = first.rows[0];
    fields(row, [key, ...list], path);
    const value = row[key];
    requireThat(typeof value === "string" && value.length > 0 || typeof value === "number", `${path} has no usable record key`);
    id = value;
    requireThat(first.rows.length === 1 && first.cursor, `${path} did not return a cursor at limit=1`);
    const second = await page(path, { limit: "1", cursor: first.cursor });
    requireThat(second.rows.length === 1 && second.rows[0][key] !== id, `${path} cursor did not advance`);
    return { http: 200, first: id, second: second.rows[0][key] };
  }));
  results.push(await check(`GET ${path}/{${key}} show`, async () => {
    requireThat(id !== undefined, `${path} list did not supply a record key`);
    const row = await read(`${path}/${encodeURIComponent(id)}`);
    fields(row, [key, ...list, ...show], path);
    requireThat(row[key] === id, `${path} returned the wrong record`);
    return { http: 200, key: id, detailFields: show };
  }));
}

async function failedNodeRead(name: string, requestId: string) {
  const { response, body } = await request(`/nodes/${name}`, { headers: { "X-Orbit-Request-Id": requestId } });
  requireThat(response.status === 404 && body.error?.code === "not_found", `Harmless node lookup returned HTTP ${response.status}`);
  requireThat(response.headers.get("X-Orbit-Request-Id") === requestId, "Gateway did not echo the failed lookup's request ID");
}

const target = `slice3-proof-${crypto.randomUUID()}`;
const requestIds = [crypto.randomUUID(), crypto.randomUUID()];
const forTarget = { target_type: "node", target_id: target };
let activityId: number | undefined;

results.push(await check("GET /activities list and default page", async () => {
  const { rows, cursor } = await page(activityList);
  requireThat(rows.length === 25 && cursor, "Activity default page did not return 25 rows and a cursor");
  for (const [index, row] of rows.entries()) {
    fields(row, ["id", "command", "status", "target_id", "caller_node", "created_at"], activityList);
    requireThat(typeof row.id === "number" && (index === 0 || Number(rows[index - 1].id) > row.id), "Activity page is not newest first");
    requireThat(["request_id", "properties", "caller_ip", "exit_code"].every((key) => !Object.hasOwn(row, key)), "Activity list exposed show-only fields");
  }
  return { http: 200, rows: rows.length, newest: rows[0].id, oldest: rows.at(-1)?.id };
}));

results.push(await check("GET /activities filters", async () => {
  for (const id of requestIds) await failedNodeRead(target, id);
  const filters = { ...forTarget, caller_node: "beast", command: "node:show", status: "failed" };
  const { rows } = await page(activityList, { ...filters, request_id: requestIds[0] });
  requireThat(rows.length === 1 && typeof rows[0].id === "number", "Activity request_id did not select one audit row");
  activityId = rows[0].id;
  for (const [key, value] of Object.entries(filters)) {
    requireThat(rows[0][key] === value, `Activity row did not match ${key}`);
  }
  const misses = {
    target_type: "instance", target_id: `${target}-other`, caller_node: "sabre", command: "instance:show",
    status: "succeeded", request_id: crypto.randomUUID(), since: "9999-01-01",
  };
  const since = new Date(Date.parse(String(rows[0].created_at)) - 1_000).toISOString();
  const query = { ...filters, request_id: requestIds[0] };
  const inclusive = await page(activityList, { ...query, since });
  requireThat(inclusive.rows.length === 1 && inclusive.rows[0].id === activityId, "Activity since excluded an in-range record");
  for (const [key, value] of Object.entries(misses)) {
    const excluded = await page(activityList, { ...query, [key]: value });
    requireThat(excluded.rows.length === 0 && excluded.cursor === null, `Activity ${key} accepted a nonmatching record`);
  }
  return { http: 200, id: activityId, requestId: requestIds[0], filters: Object.keys(misses) };
}));

results.push(await check("GET /activities opaque cursor pagination", async () => {
  const first = await page(activityList, { ...forTarget, limit: "1" });
  requireThat(first.rows.length === 1 && first.cursor, "Activity first page has no continuation");
  const second = await page(activityList, { ...forTarget, limit: "1", cursor: first.cursor });
  requireThat(second.rows.length === 1 && second.cursor === null && Number(first.rows[0].id) > Number(second.rows[0].id),
    "Activity second page did not advance to the final older row");
  const older = await read(`${activityList}/${second.rows[0].id}`);
  const newer = await read(`${activityList}/${first.rows[0].id}`);
  requireThat(older.request_id === requestIds[0] && newer.request_id === requestIds[1], "Activity pages did not contain both probe rows in order");
  return { http: 200, first: newer.id, second: older.id, lastCursor: second.cursor };
}));

results.push(await check("GET /activities include_reads", async () => {
  await read(nodeShow);
  const filter = { target_type: "node", target_id: "beast", caller_node: "beast", command: "node:show", status: "succeeded", limit: "1" };
  const included = await page(activityList, { ...filter, include_reads: "true" });
  requireThat(included.rows.length === 1 && included.rows[0].status === "succeeded", "Activity did not include a sampled successful node show");
  const sampled = await read(`${activityList}/${included.rows[0].id}`);
  requireThat(typeof sampled.request_id === "string", "Sampled Activity is missing its request ID");
  const exact = { ...filter, request_id: sampled.request_id };
  const excluded = await page(activityList, exact);
  const explicitlyExcluded = await page(activityList, { ...exact, include_reads: "false" });
  requireThat(excluded.rows.length === 0 && explicitlyExcluded.rows.length === 0, "Activity exposed the sampled read with include_reads off");
  return { http: 200, sampledId: sampled.id, included: 1, excluded: 0 };
}));

results.push(await check("GET /activities validation", async () => {
  const invalid = { limit: "201", cursor: "!", since: "yesterday", target_type: "unknown", target_id: "orphan",
    command: "", status: "invalid", request_id: "invalid", include_reads: "invalid" };
  for (const [field, value] of Object.entries(invalid)) {
    const { response, body } = await request(`${activityList}?${new URLSearchParams({ [field]: value })}`);
    requireThat(response.status === 422 && body.error?.code === "validation.failed" && body.error.details?.[field],
      `Invalid Activity ${field} returned HTTP ${response.status} or omitted its field error`);
  }
  return { http: 422, code: "validation.failed", fields: Object.keys(invalid) };
}));

results.push(await check("GET /activities/{id} show", async () => {
  requireThat(activityId, "Activity filters did not supply a record key");
  const row = await read(`${activityList}/${activityId}`);
  fields(row, ["id", "request_id", "caller_ip", "exit_code", "properties"], "Activity show");
  const properties = row.properties as Row;
  requireThat(row.id === activityId && row.request_id === requestIds[0] && row.caller_ip === new URL(gateway).hostname
    && row.error_code === "not_found" && row.operation_id === null && properties?.method === "GET"
    && properties.path === `/api/v1/nodes/${target}` && properties.input === null, "Activity detail did not match the failed lookup");
  return { http: 200, id: row.id, requestId: row.request_id, method: properties.method, code: row.error_code };
}));

results.push(await check("GET /activities/{id} missing and malformed", async () => {
  for (const id of ["9223372036854775807", "not-an-id"]) {
    const { response, body } = await request(`${activityList}/${id}`);
    requireThat(response.status === 404 && body.error?.code === "not_found", `Activity ${id} returned HTTP ${response.status}`);
  }
  return { http: 404, code: "not_found", cases: 2 };
}));

let token: string | undefined;
results.push(await check("POST /realtime/auth same origin", async () => {
  const now = Math.floor(Date.now() / 1_000);
  const { response, body } = await request<{ token: string; expires_at: number }>("/realtime/auth", {
    method: "POST", headers: { Origin: gateway },
  });
  requireThat(response.status === 200 && typeof body.data?.token === "string" && body.data.token.length > 0,
    `Same-origin grant returned HTTP ${response.status} or omitted its token`);
  const ttl = body.data.expires_at - now;
  requireThat(ttl >= 895 && ttl <= 905 && response.headers.get("Cache-Control") === "no-store", "Realtime grant has the wrong TTL or cache policy");
  token = body.data.token;
  return { http: 200, origin: gateway, cacheControl: "no-store", ttlSeconds: ttl };
}));

results.push(await check("POST /realtime/auth cross origin", async () => {
  const { response, body } = await request("/realtime/auth", {
    method: "POST", headers: { Origin: "https://slice3-proof.invalid" },
  });
  requireThat(response.status === 403 && body.error?.code === "peer.origin_forbidden" && body.data === undefined,
    `Cross-origin grant returned HTTP ${response.status} (${body.error?.code ?? "no error code"})`);
  return { http: 403, code: body.error.code };
}));

let subject: string | undefined;
results.push(await check("GET /realtime discovery", async () => {
  const discovery = await read<{ url: string; subject: string; events: string[] }>("/realtime");
  const expected = ["activity.created",
    ...["node", "instance", "route", "process"].flatMap((kind) => ["created", "updated", "deleted"].map((verb) => `${kind}.${verb}`)),
    "operation.created", "operation.updated"];
  requireThat(discovery.url === realtime && discovery.subject === "omega.events.>"
    && Array.isArray(discovery.events) && discovery.events.length === expected.length && expected.every((event) => discovery.events.includes(event)),
  "Realtime discovery did not return the standing URL, wildcard and event types");
  subject = discovery.subject;
  return { http: 200, url: discovery.url, subject, eventTypes: discovery.events.length };
}));

results.push(await check("NATS WebSocket delivers the correlated live Activity", async () => {
  requireThat(token && subject, "Realtime grant or discovery failed");
  const nc = await wsconnect({ servers: realtime, token, reconnect: false, timeout: 5_000 });
  const id = crypto.randomUUID();
  const name = `slice3-proof-${id}`;
  type Event = { type: string; id: number; at: string; data: Row };
  try {
    const pending = Promise.withResolvers<{ subject: string; event: Event }>();
    const sub = nc.subscribe(subject, {
      callback(error, message) {
        if (error) {
          pending.reject(new Error("NATS subscription closed with an error"));
          return;
        }
        if (message.subject !== "omega.events.activity.created") return;
        try {
          const event = message.json<Event>();
          if (event?.data?.request_id === id) pending.resolve({ subject: message.subject, event });
        } catch {
          pending.reject(new Error("NATS delivered an invalid Activity message"));
        }
      },
    });
    try {
      const receive = bounded(pending.promise, 10_000, "No matching live Activity event arrived within the deadline");
      const [{ subject: delivered, event }] = await Promise.all([receive, (async () => {
        await bounded(nc.flush(), 4_000, "NATS did not acknowledge the subscription");
        await failedNodeRead(name, id);
      })()]);
      requireThat(event.type === "activity.created" && Number.isInteger(event.id) && event.id === event.data.id
        && Number.isFinite(Date.parse(event.at)) && event.data.command === "node:show" && event.data.status === "failed"
        && event.data.target_id === name && !Object.hasOwn(event.data, "properties"), "Live Activity had the wrong envelope or snapshot");
      const row = await read(`${activityList}/${event.id}`);
      requireThat(row.request_id === id && row.target_id === name, "Live Activity did not match the stored Activity");
      return { url: realtime, subject: delivered, id: event.id, requestId: id, triggerHttp: 404, at: event.at };
    } finally {
      sub.unsubscribe();
    }
  } finally {
    await nc.close();
  }
}));

results.push(...await beastChecks());

const fail = results.filter((result) => result.status === "fail").length;
console.log(JSON.stringify({ startedAt, finishedAt: new Date().toISOString(), gateway, realtime,
  totals: { pass: results.length - fail, fail }, results }, null, 2));
process.exitCode = fail ? 1 : 0;
