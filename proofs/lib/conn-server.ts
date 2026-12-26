// The Conn Server of this checkout, built apart from the other candidates: it takes minutes from
// nothing, and only the proofs that run an agent need it (`conn` in run.ts).
import { existsSync, mkdirSync, readFileSync, readdirSync, renameSync, rmSync, writeFileSync } from "node:fs";
import { basename, dirname, resolve } from "node:path";
import { hash, target } from "./candidates";
import { client, command, commandAsync, exec, script, type World } from "./incus";
import { development } from "./instances";
import type { Node } from "./topology";

// Beside the other candidates when somebody else built them.
export const folder = resolve(process.env.WORLD_BIN || target, "proof-conn-server");
const manifest = folder + "/build.json";
// Everything it is compiled and packed from. The same trees make the same server, so a commit
// that touches neither keeps the build.
const SOURCES = ["conn", "contracts"];
export const sources = () => command(["git", "rev-parse", ...SOURCES.map((path) => "HEAD:" + path)]).split("\n").join(":");

export type ConnServer = { sources: string; archive: string; sha256: string; binary: string };

// The archive this checkout's own build recorded. Anything else, or another tree, is refused.
export function verifiedConnServer(file = manifest, wanted = sources): ConnServer {
  if (!existsSync(file)) throw Error("missing candidate Conn Server, run bun proofs/lib/conn-server.ts first");
  const build: ConnServer = JSON.parse(readFileSync(file, "utf8"));
  if (build.sources !== wanted()) throw Error("the candidate Conn Server is not for HEAD");
  const archive = resolve(dirname(file), build.archive);
  if (hash(archive) !== build.sha256) throw Error("the candidate Conn Server does not match its build");
  return { ...build, archive };
}

export function buildConnServer() {
  try {
    return verifiedConnServer();
  } catch (error) {
    if (process.env.WORLD_BIN) throw error;
  }
  command(["git", "diff", "--quiet", "HEAD", "--", ...SOURCES]);
  const built = sources();
  rmSync(folder, { recursive: true, force: true });
  mkdirSync(folder, { recursive: true });
  // Its own target folder: the server has another toolchain and lockfile than the Gateway.
  const env = { ...process.env, CARGO_TARGET_DIR: resolve(target, "conn-server-build") };
  const run = Bun.spawnSync(["timeout", "-k", "15", "60m", "node", "conn/apps/server/tools/release-tarball.mjs", "--out", folder], {
    env,
    stdio: ["ignore", "inherit", "inherit"],
  });
  if (!run.success) throw Error("candidate Conn Server build failed");
  const archives = readdirSync(folder).filter((name) => name.endsWith(".tar.gz"));
  if (archives.length !== 1) throw Error(`expected one Conn Server archive, found ${archives.length}`);
  const archive = folder + "/" + archives[0];
  const binary = command(["bash", "-o", "pipefail", "-c", 'tar -xzOf "$1" "$2" | sha256sum', "digest", archive, `${basename(archive, ".tar.gz")}/conn-server`]);
  const build = { sources: built, archive: archives[0], sha256: hash(archive), binary: binary.split(" ")[0] };
  if (sources() !== built) throw Error("checkout changed during build");
  writeFileSync(manifest + ".next", JSON.stringify(build));
  renameSync(manifest + ".next", manifest);
  return verifiedConnServer();
}

// Adds provider instances to what the Agent set for a server, before it starts. It learns the
// server's folder from its unit, argv[1]. An instance the server already knows stays as it is.
export const addProviders = `import json, os, re, sys
unit, wanted = sys.argv[1:]
base = re.search(r'^ExecStart=.* --base-dir (\\S+)', open(unit).read(), re.M)[1]
path = base + '/userdata/settings.json'
settings = json.load(open(path)) if os.path.exists(path) else {}
known = settings.setdefault('providerInstances', {})
new = {name: value for name, value in json.load(open(wanted)).items() if name not in known}
if new:
    known.update(new)
    os.umask(0o077)
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path + '.proof', 'w') as out:
        json.dump(settings, out)
    os.replace(path + '.proof', path)
`;

const releases = "/opt/orbit-runtime/conn-server";
const root = "/opt/proof-conn-server";

// Every Instance on the Node runs the candidate from its first start, a task's copy included.
// The Agent downloads and checks the release its Gateway promoted, and the candidate is mounted
// over that in the containers only. So the Agent still finds the release it installed, and takes
// the server that runs for it: one of another name would be started again at every wake.
export async function candidateConnServer(w: World, node: Node, instances: Record<string, { driver: "codex" | "claudeAgent" }> = {}) {
  const build = verifiedConnServer();
  const promoted = JSON.parse(exec(w, node, ["cat", "/var/lib/orbit/agent/conn-server.json"]));
  if (promoted.sha256 !== w.station?.sha256) throw Error("the Node runs another Conn Server than its world was made with");
  if (promoted.sha256 === build.sha256) throw Error("the candidate is the promoted release, so it proves nothing");
  script(w, node, `install -d -m755 ${root}`);
  const archive = `${root}/${build.sha256}.tar.gz`;
  await commandAsync(client("file", "push", "--quiet", build.archive, `${w.id}-${node}${archive}`), "Conn Server push");
  script(
    w,
    node,
    `
cd ${root}
echo "${build.sha256}  ${archive}" | sha256sum -c --status
rm -rf current; mkdir current
tar -xzf ${archive} -C current --strip-components=1 --no-same-owner
test -f current/sdk-host/index.mjs
chmod -R go-w,a+rX current
incus --project ${development} profile device add default proof-conn-server disk source=${root}/current path=${releases}/${promoted.sha256} readonly=true >/dev/null
`,
    120,
  );
  if (Object.keys(instances).length) {
    const at = "/usr/lib/systemd/system/conn-server.service.d";
    script(w, node, `install -d -m755 ${root}/unit`);
    const files = {
      "providers.py": addProviders,
      "providers.json": JSON.stringify(instances),
      "proof.conf": `[Service]\nExecStartPre=/usr/bin/python3 -I ${at}/providers.py /etc/systemd/system/conn-server.service ${at}/providers.json\n`,
    };
    for (const [name, text] of Object.entries(files)) exec(w, node, ["tee", `${root}/unit/${name}`], text);
    script(w, node, `incus --project ${development} profile device add default proof-conn-settings disk source=${root}/unit path=${at} readonly=true >/dev/null`);
  }
  return { ...build, promoted: promoted.commit as string };
}

if (import.meta.main) console.log(JSON.stringify(buildConnServer()));
