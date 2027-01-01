import { exec, type Guest, type World } from "./incus";
import { protect } from "./diagnostics";
import { appNodes } from "./topology";
export const uuid = /^[a-f0-9]{8}-[a-f0-9]{4}-4[a-f0-9]{3}-[89ab][a-f0-9]{3}-[a-f0-9]{12}$/;

export type Request = {
  // The guest that sends the request. The Hub tells callers apart by address.
  as?: Guest;
  // The caller's source address, when the guest has more than one.
  source?: string;
  key?: string;
  headers?: string[];
  seconds?: number;
  // A file on the guest that sends the request, whose bytes are the body. For anything but text.
  file?: string;
};

// An object goes out as JSON. A string goes out as it is, with a content type of the caller's.
export type Body = object | string;

// The reply as it came: status, headers by lowercase name, and the body's text.
export function request(w: World, path: string, method = "GET", body?: Body, options: Request = {}) {
  const { as = "gateway", source, key, headers = [], seconds = 8, file } = options;
  const start = Date.now();
  const raw = exec(
    w,
    as,
    [
      "curl",
      "-sS",
      "--max-time",
      String(seconds),
      "--noproxy",
      "*",
      ...(source || as === "gateway" ? ["--interface", source ?? w.ips.gateway] : []),
      "-X",
      method,
      "-D",
      "-",
      ...(key ? ["-H", "Idempotency-Key: " + key] : []),
      ...headers.flatMap((header) => ["-H", header]),
      ...(typeof body === "object" ? ["-H", "Content-Type: application/json"] : []),
      ...(file ? ["--data-binary", "@" + file] : body === undefined ? [] : ["--data-binary", "@-"]),
      path.startsWith("http") ? path : w.WORLD_API_URL + path,
    ],
    typeof body === "string" ? body : JSON.stringify(body),
    seconds + 10,
  );
  // An interim reply (100 Continue) comes with a header block of its own.
  let rest = raw;
  for (;;) {
    const blank = /\r?\n\r?\n/.exec(rest);
    const [first, ...lines] = rest.slice(0, blank?.index ?? rest.length).split(/\r?\n/);
    const status = Number(/^HTTP\/[\d.]+ (\d{3})/.exec(first)?.[1]);
    if (!status) throw Error(`invalid HTTP reply to ${method} ${path}`);
    rest = blank ? rest.slice(blank.index + blank[0].length) : "";
    if (status < 200) continue;
    const headers: Record<string, string> = {};
    for (const line of lines) {
      const colon = line.indexOf(":");
      headers[line.slice(0, colon).toLowerCase()] = line.slice(colon + 1).trim();
    }
    // Here and not in `api`, so that no way of asking leaves an Operation out of the receipt.
    if (status === 202) admitted(accepted(rest), start);
    return { status, headers, text: rest };
  }
}

export function api(w: World, path: string, method = "GET", body?: Body, options: Request | string = {}) {
  const { status, text } = request(
    w,
    path,
    method,
    body,
    typeof options === "string" ? { key: options } : options,
  );
  try {
    const { data, error, meta, credentials } = JSON.parse(text);
    return { status, data, code: error?.code, meta, credentials };
  } catch {
    throw Error(`invalid Hub reply to ${method} ${path} (HTTP ${status})`);
  }
}

export function get(w: World, path: string) {
  const reply = api(w, path);
  if (reply.status !== 200) throw Error(`GET ${path} returned ${reply.status} ${reply.code ?? ""}`);
  return reply.data;
}

// The same operation as an agent reaches it, as an MCP tool. `failed` is the tool's own word for it.
export function tool(w: World, name: string, args: object = {}, options: Request = {}) {
  const body = { jsonrpc: "2.0", id: 1, method: "tools/call", params: { name, arguments: args } };
  const url = `http://${w.ips.gateway}:8080/mcp`;
  const reply = request(w, url, "POST", body, { ...options, headers: ["Accept: application/json, text/event-stream"] });
  const { result, error } = JSON.parse(reply.text);
  if (reply.status !== 200 || !result) return { status: reply.status, failed: true, code: error?.code, data: undefined };
  const content = result.structuredContent ?? JSON.parse(result.content[0].text);
  return { status: reply.status, failed: result.isError ?? false, code: content.error?.code, data: content.data };
}

const terminal = (status: string) => ["succeeded", "failed", "cancelled"].includes(status);

// What every Operation of a proof cost, in the order they were asked for. Both times count from
// the start of the request, and the end is the Hub's own. World and Hub share one clock.
// One that the Hub started by itself has no request, so its end counts from its own record.
export type Timing = {
  id: string;
  kind: string;
  node: string;
  status: string;
  admission_ms: number | null;
  terminal_ms: number | null;
  steps: number | null;
};
const timings = new Map<string, Timing & { start: number }>();
export const resetTimings = () => timings.clear();
const listed = (asked: boolean) =>
  [...timings.values()].filter((t) => (t.admission_ms !== null) === asked).map(({ start: _, ...timing }) => timing);
export const operationTimings = (): Timing[] => listed(true);
export const automaticTimings = () => listed(false).map(({ admission_ms: _, ...timing }) => timing);

const accepted = (text: string) => {
  try {
    return JSON.parse(text).data;
  } catch {
    // Whoever asked reads the reply and says what is wrong with it.
  }
};

// A repeated request can name an Operation that is known already. The first one admitted it.
export function admitted(op: any, start: number, now = Date.now()) {
  if (!uuid.test(op?.id) || timings.has(op.id)) return;
  const { id, kind, node, status } = op;
  timings.set(id, { id, kind, node, status, admission_ms: now - start, terminal_ms: null, steps: null, start });
}

// The steps an Operation itself reports: the phases its Node sent, or those in its result. Many
// kinds report neither, which is null and not zero.
export const stepCount = ({ progress, result }: any): number | null =>
  progress?.length || Object.keys(result?.phases ?? {}).length || null;

function finished(op: any) {
  if (!terminal(op.status) || !op.finished_at) return;
  const { id, kind, node, status } = op;
  const known = timings.get(id) ?? { admission_ms: null, start: Date.parse(op.created_at) };
  const terminal_ms = Math.max(0, Date.parse(op.finished_at) - known.start);
  timings.set(id, { ...known, id, kind, node, status, terminal_ms, steps: stepCount(op) });
}

// NATS records may span WebSocket frames, and a frame can contain several records.
export type Update = {
  subject: string;
  id: string;
  operation: string;
  node: string;
  kind: string;
  status: string;
};

export class Events {
  buffer = Buffer.alloc(0);
  finished = new Map<string, number>();
  updates = new Map<string, Update>();
  pong = false;
  error?: Error;
  feed(bytes: Buffer, send: (line: string) => void, ready: () => void) {
    this.buffer = Buffer.concat([this.buffer, bytes]);
    for (;;) {
      const end = this.buffer.indexOf("\r\n");
      if (end < 0) return;
      const line = this.buffer.toString("utf8", 0, end);
      let next = end + 2;
      if (line.startsWith("MSG ")) {
        const size = Number(line.split(" ").at(-1));
        if (!Number.isSafeInteger(size) || size < 0) throw Error("bad frame");
        if (this.buffer.length < next + size + 2) return;
        const event = JSON.parse(this.buffer.toString("utf8", next, next + size));
        if (event.type === "operation.updated" && terminal(event.data.status)) {
          this.finished.set(event.id, performance.now());
          const { id, node, kind, status } = event.data;
          this.updates.set(event.id, {
            subject: line.split(" ")[1],
            id: event.id,
            operation: id,
            node,
            kind,
            status,
          });
        }
        next += size + 2;
      } else if (line === "PING") send("PONG\r\n");
      else if (line === "PONG") {
        this.pong = true;
        ready();
      } else if (line.startsWith("-ERR")) throw Error("subscription refused");
      this.buffer = this.buffer.subarray(next);
    }
  }
}

export function relayUrl(url: string, address: string) {
  const broker = new URL(url);
  if (broker.href !== `wss://${address}:8443/`) throw Error("unexpected realtime URL");
  broker.port = "8444";
  return broker.href;
}

export async function subscribe(w: World) {
  const events = new Events();
  const { url, subject } = get(w, "/realtime");
  const grant = api(w, "/realtime/auth", "POST");
  if (grant.status !== 200 || !grant.data?.token) throw Error("realtime discovery or grant failed");
  protect(grant.data.token);
  // The disposable Hub signs its own leaf. A TCP relay in that guest
  // originates the connection from the grant's IP on the private bridge.
  const ws = new WebSocket(relayUrl(url, w.ips.gateway), {
    tls: {
      ca: exec(w, appNodes(w)[0], ["cat", "/usr/local/share/ca-certificates/orbit-fleet-root.crt"]),
    },
  });
  ws.binaryType = "arraybuffer";
  const send = (s: string) => ws.send(Buffer.from(s));
  await new Promise<void>((resolve) => {
    const timer = setTimeout(() => {
      events.error = Error("timed out waiting for NATS PONG");
      resolve();
      ws.close();
    }, 5000);
    const ready = () => {
      clearTimeout(timer);
      resolve();
    };
    ws.onclose = (event) => {
      events.error ??= Error("realtime socket closed " + event.code);
      ready();
    };
    ws.onerror = () => {
      events.error ??= Error("Hub realtime WebSocket error");
      ws.close();
      ready();
    };
    ws.onopen = () => {
      const connect = JSON.stringify({
        verbose: false,
        pedantic: false,
        auth_token: grant.data.token,
      });
      send(`CONNECT ${connect}\r\nSUB ${subject} 1\r\nPING\r\n`);
    };
    ws.onmessage = (e) => {
      try {
        events.feed(Buffer.from(e.data), send, ready);
      } catch (error) {
        events.error = Error("realtime frame rejected", { cause: error });
        ws.close();
        ready();
      }
    };
  });
  if (events.error) throw events.error;
  return { events, pong: events.pong, close: () => ws.close() };
}

export async function observe(
  id: string,
  events: Events,
  fetch: () => any,
  limit = 60000,
  eventWait = 1500,
  poll = 1000,
) {
  const start = performance.now();
  let next = start + eventWait;
  while (performance.now() - start < limit) {
    if (events.error) throw events.error;
    const event = events.finished.get(id);
    if (event !== undefined || performance.now() >= next) {
      const op = fetch();
      if (op.id !== id) throw Error("wrong Operation");
      if (terminal(op.status)) {
        finished(op);
        const readAt = Date.now();
        const terminalAt = event ?? performance.now();
        // The Hub publishes after commit, and the synchronous GET blocks
        // WebSocket callbacks. Yield without polling HTTP again or extending
        // the Operation deadline. HTTP-only callers have no subscription.
        const deadline = Math.min(start + limit, terminalAt + 2000);
        while (events.pong && !events.finished.has(id) && performance.now() < deadline) await Bun.sleep(25);
        if (events.error) throw events.error;
        const received = events.finished.get(id);
        const witnessed = received !== undefined && received <= deadline;
        return {
          op,
          transport: witnessed ? "operation.updated" : "http",
          update: witnessed ? events.updates.get(id) : undefined,
          terminalAt,
          readAt,
        };
      }
      next = performance.now() + poll;
      events.finished.delete(id);
    }
    await Bun.sleep(25);
  }
  throw Error("Operation deadline exceeded for " + id);
}

// Operation inputs and results may include credentials. Keep just the public
// identifiers, release fields and observed error codes used in these proofs.
export function operationFact(op: any) {
  const { id, node, kind, status, error_code, input, result, progress } = op;
  finished(op);
  const { admission_ms = null, terminal_ms = null, steps = null } = timings.get(id) ?? {};
  return {
    id,
    node,
    kind,
    status,
    error_code,
    admission_ms,
    terminal_ms,
    steps,
    // Where the time went, as the node reported it.
    progress: progress?.map(({ phase, state, seconds }: any) => ({ phase, state, seconds })),
    input: input && {
      instance_id: input.instance_id,
      parent_operation_id: input.parent_operation_id,
      commit: input.commit,
      transfer: input.transfer,
      source: input.source,
      destination: input.destination,
      address: input.address,
      container: input.container,
      artifact: input.artifact,
      flavor: input.flavor,
      trigger: input.trigger,
      restore_database: input.restore_database,
    },
    result: result && {
      ...(kind === "instance.create" && {
        seconds: result.seconds,
        phases: Object.entries(result.phases ?? {}).map(([name, { state, seconds }]: any) => ({ name, state, seconds })),
        mail: { proxy: { status: result.mail?.proxy?.status } },
      }),
      rule_id: result.rule_id,
      outcome: result.outcome,
      error_code: result.error_code,
      live: result.live,
      old: result.old,
      commit: result.commit,
      best_effort_failed: result.best_effort_failed,
      instance_id: result.instance_id,
      bytes: result.bytes,
      source: result.source,
      destination: result.destination,
      address: result.address,
      container: result.container,
      artifact: result.artifact,
      power: result.power,
    },
  };
}

export function ruleFact({ id, label, port, protocol, action, source, status, waiting, drift }: any) {
  return { id, label, port, protocol, action, source, status, waiting, drift };
}
