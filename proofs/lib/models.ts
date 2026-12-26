import { readFileSync } from "node:fs";
import rules from "../fixtures/scripted_rules.json";
import { ask, daemon, fixture, fixtures } from "./fixture";
import { exec, type World } from "./incus";

// The scripted provider (proofs/fixtures/scripted_model.py) behind the AI Router: what an agent
// asks it is answered by the first rule that fits, and it names the model and effort of each call.
export type RuleSet = keyof typeof rules;
export function scriptedModel(w: World, set: RuleSet, port = 8110) {
  const script = fixture(w, "gateway", "scripted_model.py");
  const file = `${fixtures}/rules-${set}.json`;
  exec(w, "gateway", ["tee", file], JSON.stringify(rules[set]));
  daemon(w, "gateway", "proof-model-" + port, port, `python3 -I ${script} ${port} ${file}`);
  const own = `http://127.0.0.1:${port}/__stub`;
  return {
    url: `http://${w.ips.gateway}:${port}`,
    hits: () => ask(w, "gateway", own + "/requests").hits as Record<string, number>,
    calls: () => ask(w, "gateway", own + "/models").calls as { rule: string; model: string; effort: string | null }[],
  };
}
// What the AI Router is given to reach a stand-in with. Neither key opens anything.
export const routerKeys = { cliproxy_management_key: "proof-management-key", cliproxy_client_key: "proof-client-key" };

// The models the merged versions approve, which are the newest the pinned CLIs know. A Conn Server
// offers those by itself, and others only when the AI Router's catalogue lists them.
export const { approved } = Bun.YAML.parse(readFileSync("crates/core-yaml/core.yaml", "utf8")) as {
  approved: { "ai-router": { version: string }; models: Record<string, Record<string, string>> };
};
export const claude = approved.models.claude;
const role = (effort: string) => ({ provider_instance_id: "claudeAgent", model: claude.opus, effort });
export const taskModels = { implementer: role("medium"), reviewer: role("high") };
