import { readFileSync } from "node:fs";
import { script, type World } from "./incus";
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

export const managedSettings = "/etc/claude-code/managed-settings.json";
