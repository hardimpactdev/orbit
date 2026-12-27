import { expect } from "bun:test";
import type { Observations } from "./evidence";
import { exec, execAsync, gate, opened, script, type World } from "./incus";
import { lifecycle } from "./lifecycle";
import type { Node } from "./topology";

export const workspace = "/srv/workspace";
export const development = "orbit-instances";
export const production = "orbit-releases";
type Options = { project?: string; seconds?: number; user?: string };

// A shell script inside an Instance's container. The Node's own Incus has the race that
// `gate` closes, so the command inside waits for a first line of input as well.
function nested(container: string, source: string, { project = development, seconds = 30, user }: Options) {
  const shell = [...(user ? ["runuser", "-u", user, "--"] : []), "bash", "-eu", "-o", "pipefail", "-s"];
  return [["incus", "exec", "--project", project, container, "-T", "--", ...gate, ...shell], opened(source), seconds] as const;
}
export const inside = (w: World, node: Node, container: string, source: string, options: Options = {}) =>
  exec(w, node, ...(nested(container, source, options) as unknown as [string[], string, number]));
export const insideAsync = (w: World, node: Node, container: string, source: string, options: Options = {}) =>
  execAsync(w, node, ...(nested(container, source, options) as unknown as [string[], string, number]));

// What an Instance's `.env` holds. A value may be a secret, so callers protect it.
export function environment(w: World, node: Node, container: string) {
  const text = inside(w, node, container, `cat ${workspace}/.env 2>/dev/null || true`);
  return Object.fromEntries(
    text.split("\n").flatMap((line) => {
      const at = line.indexOf("=");
      return at > 0 && !line.startsWith("#") ? [[line.slice(0, at), line.slice(at + 1).replace(/^"(.*)"$/, "$1")]] : [];
    }),
  ) as Record<string, string>;
}

// Another repository on the world's own Git origin, with everything the first one has. The
// Hub gives each repository to one Project only.
export const repositoryUrl = (w: World, name: string) => `https://${w.ips.gateway}/${name}.git`;
export function repository(w: World, name: string) {
  script(w, "gateway", `cp -a /srv/origin.git /srv/${name}.git`);
  return repositoryUrl(w, name);
}

// The Hub's own records, read beside the running Hub.
const database = (w: World, options: string[], sql: string) =>
  exec(w, "gateway", ["sqlite3", ...options, "/var/lib/orbit/hub.db", sql]);
export const records = (w: World, sql: string) => JSON.parse(database(w, ["-readonly", "-json"], sql) || "[]") as any[];
// For a fact that nothing on this world can make yet. It waits for the Hub's own writes.
export const store = (w: World, sql: string) => void database(w, ["-cmd", ".timeout 10000"], sql);

// Projects and development Instances, on top of the steps every lifecycle proof repeats.
export function instances(w: World, observations: Observations) {
  const steps = lifecycle(w, observations);
  const { ok, run } = steps;
  const show = (id: number) => ok("GET", "/instances/" + id).data;

  function project(slug: string, more: object = {}) {
    // Only a generic Project has no code.
    const source = "type" in more && more.type === "generic" ? {} : { type: "laravel-app", repository_url: repository(w, slug), default_branch: "main", root: "public" };
    const body = { slug, ...source, ...more };
    return ok("POST", "/projects", body, { status: 201 }).data;
  }
  // An extension is off until somebody asks for it.
  const extend = (...names: string[]) => names.forEach((name) => ok("POST", `/extensions/${name}/enable`));
  async function create(project: string, name = "default", more: object = {}) {
    const node = "dev";
    const op = await run("POST", "/instances", { project, node, name, ...more }, { kind: "instance.create", node, seconds: 600 });
    const instance = show(op.input.instance_id);
    expect(instance).toMatchObject({ status: "active", project, name, node });
    return instance;
  }
  const power = (id: number, action: "sleep" | "wake") =>
    run("POST", `/instances/${id}/${action}`, undefined, { kind: "instance." + action, node: "dev", seconds: 180 });
  // A default sleeps by itself after its create. Most of what a proof does needs it awake.
  async function awake(id: number) {
    if (show(id).power === "asleep") await power(id, "wake");
    const instance = show(id);
    expect(instance.power).toBe("awake");
    return instance;
  }
  const destroy = (id: number) =>
    run("DELETE", "/instances/" + id, undefined, { kind: "instance.destroy", node: "dev", seconds: 300 });

  return { ...steps, show, project, extend, create, power, awake, destroy };
}
