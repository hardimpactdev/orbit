import { exec, type World } from "./incus";
import type { Node } from "./topology";
import { enginePins } from "./world";

export type Driver = "pgsql" | "mysql" | "redis";
export type Login = { user: string; password: string; database?: string; port: number; host?: string };
export const image = (driver: Driver) => enginePins()[["pgsql", "mysql", "redis"].indexOf(driver)];

// Each engine's own client. It reads the password from its first line of input, so that no
// command line ever holds one, and the statements from the rest.
const clients: Record<Driver, (login: Login, host: string) => string> = {
  pgsql: ({ user, database, port }, host) =>
    `export PGPASSWORD="$password"; exec psql -X -qAt -v ON_ERROR_STOP=1 -h ${host} -p ${port} -U ${user} -d ${database}`,
  mysql: ({ user, database, port }, host) =>
    `export MYSQL_PWD="$password"; exec mysql --ssl-mode=REQUIRED -N -B -h ${host} -P ${port} -u ${user} ${database ?? ""}`,
  redis: ({ user, port }, host) => `export REDISCLI_AUTH="$password"; exec valkey-cli --no-auth-warning -h ${host} -p ${port} --user ${user}`,
};

// Log in over the network the way an application does, from a container of its own on `from`.
export function login(w: World, driver: Driver, who: Login, input: string, from: Node = "dev") {
  const source = `IFS= read -r password; ${clients[driver](who, who.host ?? w.ips.dev)}`;
  const run = ["docker", "run", "--rm", "-i", "--network", "host", "--entrypoint", "sh", image(driver), "-c", source];
  // The exit status is part of the answer: a refused login or statement is what a proof wants to see.
  const reply = exec(w, from, ["bash", "-c", 'rc=0; out=$("$@" 2>&1) || rc=$?; printf "%s\\n%s" "$rc" "$out"', "client", ...run], who.password + "\n" + input + "\n", 60);
  const end = reply.indexOf("\n");
  return { exit: Number(end < 0 ? reply : reply.slice(0, end)), out: end < 0 ? "" : reply.slice(end + 1) };
}

export const container = (slug: string) => "orbit-db-" + slug;
export const volume = (slug: string) => `orbit-${slug}-data`;

// PostgreSQL's superuser, over the server's own socket, which asks for no password.
export const superuser = (w: World, slug: string, sql: string, node: Node = "dev", database = "postgres") =>
  exec(w, node, ["docker", "exec", "-i", "--user", "postgres", container(slug), "psql", "-X", "-qAt", "-v", "ON_ERROR_STOP=1", "-d", database], sql, 60);

// Every database server container and data volume a Node holds.
export function holds(w: World, node: Node) {
  const names = (...args: string[]) =>
    exec(w, node, ["docker", ...args]).split("\n").filter((name) => name.startsWith("orbit-")).toSorted();
  return {
    containers: names("ps", "--all", "--format", "{{.Names}}").filter((name) => name.startsWith("orbit-db-")),
    volumes: names("volume", "ls", "--quiet").filter((name) => name.endsWith("-data")),
  };
}
