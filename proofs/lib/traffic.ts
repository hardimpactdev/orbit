import { exec, type World } from "./incus";

export function listen(w: World, port: number) {
  exec(w, "app-dev", [
    "systemd-run",
    "--unit=listener-" + port,
    "--property=Type=exec",
    "/usr/bin/socat",
    `TCP4-LISTEN:${port},reuseaddr,fork`,
    "EXEC:/bin/cat",
  ]);
}

// Only a connect timeout is a candidate drop. ECONNREFUSED, bad routes,
// missing tools and failures of the outer Incus command stay errors.
export function probe(w: World, peer: "allowed" | "denied" | "app-dev", port: number) {
  const host = peer === "app-dev" ? "127.0.0.1" : w.ips["app-dev"];
  const output = exec(
    w,
    peer,
    ["bash", "-s", "--", host, String(port)],
    `
timeout 2 bash -c 'exec 3<>/dev/tcp/$1/$2' connect "$1" "$2"
printf 'connect=%s' "$?"
`,
    10,
  );
  return { peer, host, port, output };
}

export function inputRules(w: World) {
  const raw = exec(w, "app-dev", [
    "nft",
    "-j",
    "-a",
    "list",
    "chain",
    "inet",
    "orbit_firewall",
    "input",
  ]);
  return JSON.parse(raw).nftables.flatMap((row: any) => (row.rule ? [row.rule] : []));
}

export function removeHandle(w: World, handle: number) {
  if (!Number.isSafeInteger(handle) || handle <= 0) throw Error("invalid handle");
  exec(w, "app-dev", [
    "nft",
    "delete",
    "rule",
    "inet",
    "orbit_firewall",
    "input",
    "handle",
    String(handle),
  ]);
}
