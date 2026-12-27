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

test("a fixture names only addresses of a proof world, of documentation and of nobody", async () => {
  for (const file of ["egress_fixture", "registry", "apt_repository", "origin"]) {
    const source = await Bun.file(`proofs/fixtures/${file}.py`).text();
    expect(source).toStartWith('"""');
    for (const ip of source.match(/\b10\.\d+\.\d+\.\d+/g) ?? []) expect(ip).toMatch(/^10\.(241\.0\.0|253\.243\.(2|53|54))$/);
  }
});
