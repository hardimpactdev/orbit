import { exec, type World } from "./incus";

export function api(w: World, path: string, method = "GET", body?: object, key?: string) {
  const raw = exec(
    w,
    "gateway",
    [
      "curl",
      "-sS",
      "--max-time",
      "8",
      "--noproxy",
      "*",
      "--interface",
      w.ips.gateway,
      "-X",
      method,
      "-w",
      "\\n%{http_code}",
      ...(key ? ["-H", "Idempotency-Key: " + key] : []),
      ...(body ? ["-H", "Content-Type: application/json", "--data-binary", "@-"] : []),
      w.WORLD_API_URL + path,
    ],
    JSON.stringify(body),
  );
  const split = raw.lastIndexOf("\n");
  try {
    const { data, error, meta } = JSON.parse(raw.slice(0, split));
    return { status: Number(raw.slice(split)), data, code: error?.code, meta };
  } catch {
    throw Error("invalid Gateway reply");
  }
}

export function get(w: World, path: string) {
  const reply = api(w, path);
  if (reply.status !== 200) throw Error(`GET ${path} returned ${reply.status}`);
  return reply.data;
}

const terminal = (status: string) => ["succeeded", "failed"].includes(status);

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
  // The disposable Gateway signs its own leaf. A TCP relay in that guest
  // originates the connection from the grant's IP on the private bridge.
  const ws = new WebSocket(relayUrl(url, w.ips.gateway), {
    tls: {
      ca: exec(w, w.transfer ? "app-a" : "app-dev", [
        "cat",
        "/usr/local/share/ca-certificates/orbit-fleet-root.crt",
      ]),
    },
  });
  ws.binaryType = "arraybuffer";
  const send = (s: string) => ws.send(Buffer.from(s));
  await new Promise<void>((resolve) => {
    const timer = setTimeout(() => {
      resolve();
      ws.close();
    }, 5000);
    const ready = () => {
      clearTimeout(timer);
      resolve();
    };
    ws.onclose = ready;
    ws.onerror = () => {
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
      } catch {
        ws.close();
        ready();
      }
    };
  });
  return { events, pong: events.pong, close: () => ws.close() };
}

export async function observe(
  id: string,
  events: Events,
  fetch: () => any,
  limit = 60000,
  eventWait = 1500,
) {
  const start = performance.now();
  let next = start + eventWait;
  while (performance.now() - start < limit) {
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
        while (events.pong && !events.finished.has(id) && performance.now() < deadline)
          await Bun.sleep(25);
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
      next = performance.now() + 1000;
      events.finished.delete(id);
    }
    await Bun.sleep(25);
  }
  throw Error("Operation deadline exceeded");
}
