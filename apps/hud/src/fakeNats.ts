import type { HudNatsConnection } from "@/lib/realtime";

/** A fake NATS connection whose messages and closure the test controls. */
export function fakeConnection() {
  type Q<T> = { items: T[]; wake: (() => void) | null; done: boolean };
  const queue = <T,>(): Q<T> => ({ items: [], wake: null, done: false });
  const iter = <T,>(q: Q<T>): AsyncIterable<T> => ({
    async *[Symbol.asyncIterator]() {
      for (;;) {
        while (q.items.length) yield q.items.shift()!;
        if (q.done) return;
        await new Promise<void>((r) => (q.wake = r));
      }
    },
  });
  const push = <T,>(q: Q<T>, v: T) => {
    q.items.push(v);
    q.wake?.();
  };
  const msgs = queue<{ data: Uint8Array }>();
  let resolveClosed: (v: void | Error) => void = () => {};
  const closed = new Promise<void | Error>((r) => (resolveClosed = r));
  const subjects: string[] = [];
  const conn: HudNatsConnection = {
    subscribe: (subject) => {
      subjects.push(subject);
      return iter(msgs);
    },
    closed: () => closed,
    close: async () => {
      msgs.done = true;
      msgs.wake?.();
      resolveClosed();
    },
  };
  return {
    conn,
    subjects,
    message: (v: unknown) => push(msgs, { data: new TextEncoder().encode(JSON.stringify(v)) }),
    drop: (err?: Error) => resolveClosed(err),
  };
}

