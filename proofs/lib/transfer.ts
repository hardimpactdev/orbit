import { command, exec, members, script, type World } from "./incus";
import type { TransferApp } from "./apps";
import { markerPath, transferDomain } from "./https";

const project = (prod: boolean) => (prod ? "orbit-releases" : "orbit-instances");
const file = (w: World, prod: boolean) =>
  (prod ? "/srv/shared" : "/srv/workspace/public") + markerPath(w);

function inside(w: World, node: TransferApp, prod: boolean, container: string, body: string) {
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
curl -qs --noproxy '*' -H 'Host: ${transferDomain(true)}' --retry-connrefused --retry 5 --retry-delay 1 --retry-max-time 8 --max-time 3 --max-filesize 4096 \
  -o "$body" -w '%{http_code} ' http://127.0.0.1:8080/up
sha256sum "$body"
`,
  ).split(" ");
  return { path: "/up", status: Number(status), body_sha256 };
}

export function inventory(w: World, node: TransferApp, prod: boolean) {
  const list = sampleInventory(w, node, prod);
  if (list === null) throw Error(node + " incomplete Incus inventory");
  return list;
}

export function sampleInventory(w: World, node: TransferApp, prod: boolean) {
  const list = exec(w, node, ["incus", "list", "--project", project(prod), "--format=json"]);
  return parseInventory(list);
}

export function parseInventory(list: string) {
  const rows = JSON.parse(list) as any[];
  // During a power transition Incus can return a row without its maps.
  // Only the bounded observer can wait for another sample. Never drop a
  // partial row, which could make a project look empty during cleanup.
  if (rows.some((c) => c.config == null || c.expanded_devices == null)) return null;
  return rows
    .map((c) => ({
      name: c.name as string,
      status: c.status as string,
      address: (c.state?.network?.eth0?.addresses?.find((ip: any) => ip.family === "inet")
        ?.address ?? null) as string | null,
      autostart: c.config["boot.autostart"] ?? null,
      commit: c.config["user.orbit.release.commit"] ?? null,
      artifact: c.config["user.orbit.release.artifact"] ?? null,
      deployment: c.config["user.orbit.release.operation"] ?? null,
      shared:
        c.expanded_devices.shared?.path === "/srv/shared" ? c.expanded_devices.shared.source : null,
    }))
    .sort((a, b) => a.name.localeCompare(b.name));
}

export function guestFacts(
  w: World,
  node: TransferApp,
  prod: boolean,
  id: number,
  container: string,
) {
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
  const [mirror, folder, link, ...config] = script(
    w,
    node,
    `
systemctl is-active --quiet orbit-caddy
cd /var/lib/orbit
for item in ${prod ? "release" : "instance"}-repositories/${id}.git production/${id}; do
  if test -e "$item" || test -L "$item"; then echo yes; else echo no; fi
done
if test -L production/${id}/live; then readlink production/${id}/live; else echo -; fi
# An untouched Caddy with no sites has no persisted state yet.
if test -e agent/caddy.json; then cat agent/caddy.json; else echo '{"sites":{},"releases":{}}'; fi
`,
  ).split("\n");
  const state = JSON.parse(config.join("\n"));
  const sites = Object.values(state.sites).map((s: any) => ({
    id: s.id,
    domain: s.domain,
    publication: s.publication,
    instance: s.instance_id ?? null,
    upstream: s.upstream ?? null,
    release: s.release ?? null,
  }));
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
    sites,
    upstream: state.releases[id]?.address ?? null,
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
  const backing = Number(
    command(["df", "-B1", "--output=avail", "/var/lib/incus"]).split("\n").at(-1),
  );
  return { used, free, backing };
}

export function payloadSize(w: World, prod: boolean, container: string) {
  return Number(
    inside(
      w,
      "app-a",
      prod,
      container,
      `du -sx -B1 -c / ${prod ? "/srv/shared" : ""} | tail -1`,
    ).split(/\s+/)[0],
  );
}

export function usage(w: World) {
  return members(w).map((guest) => {
    const [memory, memory_peak, ...sizes] = script(
      w,
      guest,
      `
cat /sys/fs/cgroup/memory.current /sys/fs/cgroup/memory.peak
du -sx -B1 /
${guest.startsWith("app-") ? "du -s -B1 /var/lib/orbit/instance-pool /var/lib/orbit/release-pool" : ""}
`,
      90,
    )
      .split("\n")
      .map((s) => Number(s.split("\t")[0]));
    return { guest, memory, memory_peak, disk: sizes.reduce((a, b) => a + b, 0) };
  });
}
