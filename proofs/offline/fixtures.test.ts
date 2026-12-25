import "./env";
import { expect, test } from "bun:test";

// Load one fixture as a module, without the bytecode Python would leave beside it, and
// print what the lines after it compute as JSON.
function python(fixture: string, lines: string) {
  const source = `
import importlib.util, json, sys
sys.dont_write_bytecode = True
spec = importlib.util.spec_from_file_location("fixture", "proofs/fixtures/${fixture}.py")
fixture = importlib.util.module_from_spec(spec)
spec.loader.exec_module(fixture)
${lines}`;
  const run = Bun.spawnSync(["python3", "-I", "-c", source]);
  expect(run.stderr.toString()).toBe("");
  return JSON.parse(run.stdout.toString());
}

test("the NATS fixture dials nothing but a proof world's own broker", () => {
  const ours = ["nats://127.0.0.1:4222", "nats://10.241.10.11:4222", "nats://10.241.49.16"];
  const others = [
    "nats://10.44.0.1:4222", "nats://10.232.2.11:4222", "nats://10.242.0.1:4222", "nats://127.0.0.2:4222",
    "nats://nats.example:4222", "nats://localhost:4222", "nats://user:pw@10.241.10.11:4222", "tls://10.241.10.11:4222",
    "nats://10.241.10.11:4222/x", "nats://0.0.0.0:4222", "nats://[::1]:4222", "", "10.241.10.11",
  ];
  const told = python("nats_observations", `print(json.dumps([bool(fixture.isolated(u)) for u in json.loads('''${JSON.stringify([...ours, ...others])}''')]))`);
  expect(told).toEqual([...ours.map(() => true), ...others.map(() => false)]);

  // It refuses before it opens a socket, whichever of the three URLs is wrong.
  const refusals = python("nats_observations", `
def dial(*_args): raise AssertionError("dialed")
fixture.socket.create_connection = dial
env = lambda hub, agent: f"ORBIT_NATS_URL={hub}\\nORBIT_AGENT_NATS_URL={agent}\\nORBIT_NATS_SEED=base64:synthetic"
local, bridge, real = "nats://127.0.0.1:4222", "nats://10.241.10.11:4222", "nats://10.44.0.1:4222"
out = []
for text, server in ((env(real, bridge), None), (env(local, real), None), (env(local, local), None), ("", None), (env(local, bridge), real)):
    try:
        fixture.connect(text, server)
    except SystemExit as refusal:
        out.append(str(refusal))
print(json.dumps(out))`);
  expect(refusals).toHaveLength(5);
  for (const refusal of refusals) {
    expect(refusal).toStartWith("refused: ");
    expect(refusal).not.toContain("synthetic");
  }
});

test("the NATS fixture signs as RFC 8032 does", () => {
  const seed = "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60";
  expect(python("nats_observations", `print(json.dumps([part.hex() for part in fixture.ed25519(bytes.fromhex("${seed}"), b"")]))`)).toEqual([
    "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a",
    "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e065224901555fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b",
  ]);
});

test("the egress fixture takes every address from its caller and tells the four askers apart", () => {
  const seen = python("egress_fixture", `
places = fixture.Places("11.1.1.1", "10.241.10.203", "10.241.10.202", "10.241.10.204")
modes = {mode: [places.allowed(mode, address, port) for address, port, _ in places.endpoints] for mode in ("host", "unmanaged", "grant", "deny")}
print(json.dumps({"addresses": sorted({address for address, _, _ in places.endpoints}), "flags": places.flags(), "modes": modes,
                  "answer": places.message(53, True)[1][-4:].hex()}))`);
  expect(seen.addresses).toEqual(["10.241.10.202", "10.241.10.203", "10.241.10.204", "11.1.1.1"]);
  expect(seen.flags).toEqual(["--public", "11.1.1.1", "--dns", "10.241.10.203", "--gateway", "10.241.10.202", "--other", "10.241.10.204"]);
  // Public 443 and 444, the resolver over TCP and UDP, the service, then the ungranted place.
  expect(seen.modes).toEqual({
    host: Array(7).fill(true),
    unmanaged: [true, true, false, false, false, false, false],
    grant: [true, false, true, true, true, false, false],
    deny: Array(7).fill(false),
  });
  expect(seen.answer).toBe("0af10aca");
  const bad = Bun.spawnSync(["python3", "-I", "proofs/fixtures/egress_fixture.py", "--dns", "resolver.example", "deny"]);
  expect(bad.exitCode).toBe(2);
});

test("a WebSocket client keeps its token off the command line", async () => {
  for (const file of ["realtime", "nats_observations", "egress_fixture", "registry", "apt_repository", "origin"]) {
    const source = await Bun.file(`proofs/fixtures/${file}.py`).text();
    expect(source).toStartWith('"""');
    // Only addresses of a proof world, of documentation and of nobody.
    for (const ip of source.match(/\b10\.\d+\.\d+\.\d+/g) ?? []) expect(ip).toMatch(/^10\.(241\.0\.0|253\.243\.(2|53|54))$/);
  }
  expect(await Bun.file("proofs/fixtures/realtime.py").text()).toContain("json.load(sys.stdin)");
});
