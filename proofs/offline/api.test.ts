import "./env";
import { test, expect } from "bun:test";
import { randomUUID } from "node:crypto";
import { Events, observe, relayUrl, operationFact, ruleFact } from "../lib/api";

test("discovery accepts the Gateway's serialized WSS URL and only its address", () => {
  for (const suffix of ["", "/"])
    expect(relayUrl("wss://192.0.2.1:8443" + suffix, "192.0.2.1")).toBe("wss://192.0.2.1:8444/");
  expect(() => relayUrl("wss://192.0.2.2:8443/", "192.0.2.1")).toThrow();
});

test("fragmented NATS messages wake only the matching terminal Operation and fetch its result", async () => {
  const events = new Events();
  const msg = (id: string, status: string) => {
    const body = JSON.stringify({ id, type: "operation.updated", data: { status } });
    return `MSG orbit.events.operation.updated 1 ${Buffer.byteLength(body)}\r\n${body}\r\n`;
  };
  const bytes = Buffer.from("PING\r\n" + msg("a", "running") + msg("b", "failed") + msg("a", "succeeded"));
  const sent: string[] = [];
  const feed = (b: Buffer) =>
    events.feed(
      b,
      (line) => sent.push(line),
      () => {},
    );
  feed(bytes.subarray(0, -8));
  expect(events.finished.has("a")).toBe(false);
  feed(bytes.subarray(-8));
  expect(sent).toEqual(["PONG\r\n"]);
  const op = { id: "a", status: "succeeded", result: { outcome: "applied" } };
  const result = await observe("a", events, () => op);
  expect(result.transport).toBe("operation.updated");
  expect(result.op).toEqual(op);
});

test("bounded HTTP fallback records transport and rejects unrelated Operations", async () => {
  const events = new Events();
  const result = await observe("a", events, () => ({ id: "a", status: "failed" }), 100, 0);
  expect(result.transport).toBe("http");
  await expect(observe("a", events, () => ({ id: "b" }), 100, 0)).rejects.toThrow("wrong");
  await expect(observe("a", events, () => ({ id: "a", status: "running" }), 1, 0)).rejects.toThrow(
    "deadline",
  );
});

test("only a PONG and terminal MSG carry realtime evidence, without raw sensitive fields", () => {
  const secret = "synthetic-confidential";
  const events = new Events();
  const id = randomUUID();
  const raw = {
    id,
    kind: "firewall.allow",
    status: "succeeded",
    node: "node-a",
    error: secret,
    result: { token: secret },
    input: { key: secret },
    message: secret,
    phases: { run: {} },
  };
  const msg = JSON.stringify({ type: "operation.updated", id, data: raw });
  const feed = (s: string) =>
    events.feed(
      Buffer.from(s),
      () => {},
      () => {},
    );
  feed("PING\r\n");
  expect(events.pong).toBe(false);
  feed("PONG\r\nMSG orbit.events.operation.updated 1 " + Buffer.byteLength(msg) + "\r\n" + msg + "\r\n");
  expect(events.pong).toBe(true);
  expect(events.updates.get(id)?.operation).toBe(id);
  expect(JSON.stringify([events.updates.get(id), operationFact(raw), ruleFact(raw)])).not.toContain(secret);
});
