import { command, exec, incus, members, script, type World } from "../lib/incus";
import type { App } from "../lib/topology";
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

// The nested pools, JetStream, and both archive staging directories share the
// outer Btrfs filesystem. Its free space and the backing filesystem can differ.
export function freeDisk(w: World) {
  const [used, free] = exec(w, "gateway", ["df", "-B1", "--output=used,avail", "/var/lib/nats"])
    .split("\n")
    .at(-1)!
    .trim()
    .split(/\s+/)
    .map(Number);
  const backing = Number(command(["df", "-B1", "--output=avail", "/var/lib/incus"]).split("\n").at(-1));
  return { used, free, backing };
}

export function payloadSize(w: World, prod: boolean, container: string) {
  return Number(
    inside(w, "app-a", prod, container, `du -sx -B1 -c / ${prod ? "/srv/shared" : ""} | tail -1`).split(
      /\s+/,
    )[0],
  );
}

export function usage(w: World) {
  return members(w).map((guest) => {
    const { memory } = JSON.parse(incus("query", "/1.0/instances/" + w.id + "-" + guest + "/state"));
    const sizes = script(
      w,
      guest,
      `
du -sx -B1 /
${guest.startsWith("app-") ? "du -s -B1 /var/lib/orbit/instance-pool /var/lib/orbit/release-pool" : ""}
`,
      90,
    )
      .split("\n")
      .map((s) => Number(s.split("\t")[0]));
    return {
      guest,
      memory: memory.usage,
      memory_peak: memory.usage_peak,
      disk: sizes.reduce((a, b) => a + b, 0),
    };
  });
}
