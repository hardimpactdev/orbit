import { exec, type Guest, type World } from "./incus";
import { protect } from "./diagnostics";
import { appNodes } from "./topology";
export const uuid = /^[a-f0-9]{8}-[a-f0-9]{4}-4[a-f0-9]{3}-[89ab][a-f0-9]{3}-[a-f0-9]{12}$/;

export type Request = {
  // The guest that sends the request. The Gateway tells callers apart by address.
  as?: Guest;
  // The caller's source address, when the guest has more than one.
  source?: string;
  key?: string;
  headers?: string[];
  seconds?: number;
};

// The reply as it came: status, headers by lowercase name, and the body's text.
export function request(w: World, path: string, method = "GET", body?: object, options: Request = {}) {
  const { as = "gateway", source, key, headers = [], seconds = 8 } = options;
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
      ...(body ? ["-H", "Content-Type: application/json", "--data-binary", "@-"] : []),
      path.startsWith("http") ? path : w.WORLD_API_URL + path,
    ],
    JSON.stringify(body),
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
    return { status, headers, text: rest };
  }
}

export function api(w: World, path: string, method = "GET", body?: object, options: Request | string = {}) {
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
    throw Error(`invalid Gateway reply to ${method} ${path} (HTTP ${status})`);
  }
}

export function get(w: World, path: string) {
  const reply = api(w, path);
  if (reply.status !== 200) throw Error(`GET ${path} returned ${reply.status} ${reply.code ?? ""}`);
  return reply.data;
}

const terminal = (status: string) => ["succeeded", "failed", "cancelled"].includes(status);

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
  // The disposable Gateway signs its own leaf. A TCP relay in that guest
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
      events.error ??= Error("Gateway realtime WebSocket error");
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
        const readAt = Date.now();
        const terminalAt = event ?? performance.now();
        // The Gateway publishes after commit, and the synchronous GET blocks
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
export function operationFact({ id, node, kind, status, error_code, input, result, progress }: any) {
  return {
    id,
    node,
    kind,
    status,
    error_code,
    // Where the time went, as the node reported it.
    progress: progress?.map(({ phase, state, seconds }: any) => ({ phase, state, seconds })),
    input: input && {
      instance_id: input.instance_id,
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

export function ruleFact({ id, label, port, protocol, action, source, status, drift }: any) {
  return { id, label, port, protocol, action, source, status, drift };
}
