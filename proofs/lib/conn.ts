import { readFileSync } from "node:fs";
import { broker } from "./fixture";
import { exec, script, until, type World } from "./incus";
import { development, insideAsync } from "./instances";
import type { Node } from "./topology";

// ---- the Conn Server of an Instance ----
export type Thread = {
  title: string;
  orbit_project: { id: number; slug: string } | null;
  status: string;
  requests: { id: string; kind: string; status: string }[];
  pending_question: string | null;
  pending_approval: string | null;
};
type Instance = { id: number; container: string };

export function connSession(w: World, node: Node, { id, container }: Instance) {
  // The program goes in beside its question, on stdin. Neither is on a command line.
  const program = readFileSync("proofs/fixtures/conn_session.py", "utf8");
  const send = async (question: object) => {
    const source = `cd /home/agent
cat >/tmp/conn_session.py <<'PROGRAM'
${program}
PROGRAM
HOME=/home/agent python3 -I /tmp/conn_session.py <<'QUESTION'
${JSON.stringify({ base_dir: `/home/agent/.conn/instance-${id}`, ...question })}
QUESTION`;
    return JSON.parse(await insideAsync(w, node, container, source, { user: "agent", seconds: 120 }));
  };
  return {
    call: (tool: string, args: object) => send({ tool, arguments: args }) as Promise<{ error: string | null; result: any }>,
    thread: (thread: string) => send({ thread }) as Promise<Thread>,
  };
}

// ---- the Agent's connection to it ----
// The Agent keeps every open request in memory. So this cuts its one connection and refuses new
// ones, in a table of its own, instead of stopping it. `restore` may run any number of times.
const table = "inet proof_relay_cut";
export function relayCut(w: World, node: Node, container: string) {
  script(
    w,
    node,
    `listen=$(incus --project ${development} config device get ${container} conn listen)
address=\${listen#tcp:}; ip=\${address%:*}; port=\${address##*:}
nft add table ${table}
nft add chain ${table} out '{ type filter hook output priority -10; }'
nft add rule ${table} out ip daddr "$ip" tcp dport "$port" reject with tcp reset
ss -K dst "$ip" dport = "$port" >/dev/null
test -z "$(ss -Htn state established dst "$ip" dport = "$port")"`,
  );
  return () => script(w, node, `nft delete table ${table} 2>/dev/null || true`);
}
export const relayIsCut = (w: World, node: Node) => script(w, node, `nft list table ${table} >/dev/null 2>&1 && echo cut || echo whole`) === "cut";

// ---- what the Gateway received ----
export type Received = { event_id: string; type: string; thread_id?: string | null };
export type Wanted = { id: string; type: string };
const TYPES: Record<string, string[]> = {
  waiting_for_input: ["input", "approval"],
  input_resolved: ["cleared"],
  turn_finished: ["turn_finished"],
  turn_failed: ["turn_failed"],
  work_settled: ["work_settled"],
  wait_refused: ["wait_refused"],
};
// `<thread>:<kind>:<run or request>`, where a thread and a request may hold colons of their own.
export const kindOf = (id: string, thread?: string | null) =>
  thread && id.startsWith(thread + ":") ? id.slice(thread.length + 1).split(":")[0] : id.split(":").find((part) => part in TYPES);

// Every way the events differ from the wanted ones: each must arrive once, with its own type, in
// this order, and nothing else may.
export function eventProblems(received: Received[], wanted: Wanted[]) {
  const ids = wanted.map((w) => w.id);
  if (new Set(ids).size !== ids.length) return ["the wanted list names an event twice"];
  const type = new Map(wanted.map((w) => [w.id, w.type]));
  const seen = received.map((event) => event.event_id);
  const count = (id: string) => seen.filter((other) => other === id).length;
  const first = [...new Set(seen)].filter((id) => type.has(id));
  return [
    ...ids.filter((id) => !count(id)).map((id) => `dropped event ${id}`),
    ...ids.filter((id) => count(id) > 1).map((id) => `duplicated event ${id}: received ${count(id)} times`),
    ...[...new Set(seen)].filter((id) => !type.has(id)).map((id) => `unexpected event ${id}`),
    ...received.flatMap((event) => {
      const expected = type.get(event.event_id);
      if (!expected) return [];
      const kind = kindOf(event.event_id, event.thread_id);
      return [
        ...(event.type === expected ? [] : [`event ${event.event_id}: type ${event.type}, expected ${expected}`]),
        ...(TYPES[kind ?? ""]?.includes(event.type) ? [] : [`event ${event.event_id}: its ID names ${kind}, not a ${event.type} event`]),
      ];
    }),
    ...(first.join("\n") === ids.filter((id) => first.includes(id)).join("\n") ? [] : [`events out of order: received ${first.join(", ")}`]),
  ];
}

// Read the broker's own stream until it holds exactly these events, and once more a while later,
// so that one that comes late, twice or out of turn still fails.
export async function expectEvents(w: World, instance: number, wanted: Wanted[], { seconds = 60, settle = 3 } = {}) {
  const read = () => broker(w, "observations", String(instance)).events as (Received & { seq: number })[];
  let problems: string[] = [];
  await until("events", seconds, () => !(problems = eventProblems(read(), wanted)).length).catch(() => {
    throw Error("events: " + problems.join("; "));
  });
  await Bun.sleep(settle * 1000);
  const events = read();
  problems = eventProblems(events, wanted);
  if (problems.length) throw Error("events after a while: " + problems.join("; "));
  return events;
}

export const managedSettings = "/etc/claude-code/managed-settings.json";
