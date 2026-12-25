import {
  backingFree,
  exec,
  execAsync,
  incusAsync,
  members,
  scoped,
  script,
  settle,
  type World,
} from "../lib/incus";
import { spec, type App, type Guest, type Node } from "../lib/topology";
import { inventory, project } from "../lib/containers";
import { markerPath, transferDomain } from "./fixtures";

const file = (w: World, prod: boolean) => (prod ? "/srv/shared" : "/srv/workspace/public") + markerPath(w);

function inside(w: World, node: App, prod: boolean, container: string, body: string) {
  if (!/^instance-\d+(-[a-f0-9]{12})?$/.test(container)) throw Error("invalid container");
  return exec(
    w,
    node,
    [
      "incus",
      "exec",
      "--project",
      project(prod),
      container,
      "--",
      "bash",
      "-eu",
      "-o",
      "pipefail",
      "-c",
      body,
    ],
    "",
    60,
  );
}

export function putMarker(w: World, prod: boolean, container: string, marker: string) {
  if (!/^[a-f0-9]{64}$/.test(marker)) throw Error("invalid marker");
  inside(w, "app-a", prod, container, `set -C; umask 022; printf %s ${marker} >${file(w, prod)}`);
}

// From inside the imported release, loopback avoids the app Node's output
// hook. A healthy /up here distinguishes a rejected probe from a broken build.
export function readiness(w: World, container: string) {
  const [status, body_sha256] = inside(
    w,
    "app-b",
    true,
    container,
    `
body=$(mktemp)
trap 'rm -f "$body"' EXIT
curl -qsS --noproxy '*' -H 'Host: ${transferDomain(true)}' --retry-connrefused --retry 5 --retry-delay 1 --retry-max-time 8 --max-time 3 --max-filesize 4096 \
  -o "$body" -w '%{http_code} ' http://127.0.0.1:8080/up
sha256sum "$body"
`,
  ).split(" ");
  return { path: "/up", status: Number(status), body_sha256 };
}

export function guestFacts(w: World, node: App, prod: boolean, id: number, container: string) {
  if (!Number.isSafeInteger(id) || id < 1) throw Error("invalid Instance");
  const list = inventory(w, node, prod);
  const acls = JSON.parse(exec(w, node, ["incus", "network", "acl", "list", "--format=json"]));
  const volumes = prod
    ? JSON.parse(
        exec(w, node, [
          "incus",
          "storage",
          "volume",
          "list",
          "orbit-releases",
          "--project",
          "orbit-releases",
          "--format=json",
        ]),
      )
    : [];
  const [mirror, folder, link] = script(
    w,
    node,
    `
systemctl is-active --quiet orbit-caddy
cd /var/lib/orbit
for item in ${prod ? "release" : "instance"}-repositories/${id}.git production/${id}; do
  if test -e "$item" || test -L "$item"; then echo yes; else echo no; fi
done
if test -L production/${id}/live; then readlink production/${id}/live; else echo -; fi
`,
  ).split("\n");
  let workspace = null;
  if (list.some((c) => c.name === container && c.status === "Running")) {
    const [head, hash, untracked] = inside(
      w,
      node,
      prod,
      container,
      `
cd /srv/workspace
git -c safe.directory=/srv/workspace rev-parse HEAD
sha256sum ${file(w, prod)}
${prod ? "" : `git -c safe.directory=/srv/workspace ls-files --others --exclude-standard -- public${markerPath(w)}`}
`,
    ).split("\n");
    workspace = { head, digest: hash.split(" ")[0], untracked: untracked || null };
  }
  return {
    node,
    project: project(prod),
    list,
    workspace,
    acl: acls.some((a: any) => a.name === "orbit-instance-" + id),
    volume: volumes.some((v: any) => v.type === "custom" && v.name === `instance-${id}-shared`),
    mirror: mirror === "yes",
    folder: folder === "yes",
    link: link === "-" ? null : link,
  };
}

// The nested pools always share one outer Btrfs filesystem. In a disposable world
// JetStream and both archive staging directories are on it too. Otherwise those are
// on the shared pool, and the tightest filesystem sets the limit.
export function freeDisk(w: World) {
  const read = (guest: Guest, path: string) =>
    exec(w, guest, ["df", "-B1", "--output=used,avail", path]).split("\n").at(-1)!.trim().split(/\s+/).map(Number);
  const samples = [read("gateway", "/var/lib/nats")];
  if (w.pool) samples.push(read("app-a", "/var/lib/orbit/" + spec(w).pools!["app-a"]![0]));
  return {
    used: samples.reduce((sum, [used]) => sum + used, 0),
    free: Math.min(...samples.map(([, free]) => free)),
    backing: backingFree(w),
  };
}

export function payloadSize(w: World, prod: boolean, container: string) {
  return Number(
    inside(w, "app-a", prod, container, `du -sx -B1 -c / ${prod ? "/srv/shared" : ""} | tail -1`).split(
      /\s+/,
    )[0],
  );
}

export function usage(w: World) {
  return settle(
    members(w).map(async (guest) => {
      const [state, sizes] = await Promise.all([
        incusAsync("query", scoped("/1.0/instances/" + w.id + "-" + guest + "/state")),
        execAsync(
          w,
          guest,
          ["bash", "-eu", "-s"],
          ["/", ...(spec(w).pools![guest as Node] ?? []).map((path) => "/var/lib/orbit/" + path)]
            .map((path) => "du -sx -B1 " + path)
            .join("\n"),
          90,
        ),
      ]);
      const { memory } = JSON.parse(state);
      return {
        guest,
        memory: memory.usage,
        memory_peak: memory.usage_peak,
        disk: sizes.split("\n").reduce((sum, line) => sum + Number(line.split("\t")[0]), 0),
      };
    }),
    [],
    "usage sample failed",
  );
}
