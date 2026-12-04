/** Runs the real `swamp/scripts/gateway-release-web.sh` installer against release archives and verifies web assets and the packaged Rust binary. */
import { assert, assertEquals } from "jsr:@std/assert@1";
import { fromFileUrl, join } from "jsr:@std/path@1";

const SCRIPT_SOURCE = fromFileUrl(new URL("../scripts/gateway-release-web.sh", import.meta.url));
const CURRENT_GROUP = new TextDecoder().decode(new Deno.Command("id", { args: ["-gn"] }).outputSync().stdout).trim();

type RunResult = {
    code: number;
    stdout: string;
    stderr: string;
    webReleaseDir: string;
    digestFile: string;
    rustBinary: string;
};

function makeZip(path: string, entries: Record<string, string>): { size: number; digest: string } {
    const out = new Deno.Command("python3", {
        args: [
            "-I",
            "-c",
            `
import hashlib, json, sys, zipfile
archive, entries = sys.argv[1], json.loads(sys.argv[2])
with zipfile.ZipFile(archive, "w") as z:
    for name, body in entries.items():
        z.writestr(name, body.encode("utf-8"))
data = open(archive, "rb").read()
print(json.dumps({"size": len(data), "digest": hashlib.sha256(data).hexdigest()}))
`,
            path,
            JSON.stringify(entries),
        ],
    }).outputSync();
    assert(out.success, new TextDecoder().decode(out.stderr));
    return JSON.parse(new TextDecoder().decode(out.stdout)) as { size: number; digest: string };
}

async function runInstaller(
    entries: Record<string, string>,
    options: { installRust?: boolean; digestOverride?: string; id?: string } = {},
    verify: (result: RunResult) => void,
): Promise<void> {
    const folder = Deno.makeTempDirSync();
    try {
        const home = join(folder, "home");
        const libexec = join(folder, "libexec");
        const bin = join(folder, "bin");
        Deno.mkdirSync(join(home, "web"), { recursive: true });
        Deno.mkdirSync(libexec, { recursive: true });
        Deno.mkdirSync(bin, { recursive: true });

        // Unprivileged shims for owner/group flags only; everything else runs real coreutils, bash, and python3.
        Deno.writeTextFileSync(
            join(bin, "install"),
            `#!/usr/bin/env python3
import os, sys
args = []
it = iter(sys.argv[1:])
for arg in it:
    if arg in ("-o", "-g"):
        next(it, None)
    else:
        args.append(arg)
os.execv("/usr/bin/install", ["/usr/bin/install", *args])
`,
        );
        Deno.chmodSync(join(bin, "install"), 0o755);
        Deno.writeTextFileSync(join(bin, "chown"), "#!/bin/sh\nexit 0\n");
        Deno.chmodSync(join(bin, "chown"), 0o755);

        const script = join(folder, "gateway-release-web.sh");
        const patched = Deno.readTextFileSync(SCRIPT_SOURCE)
            .replaceAll("/home/orbit", home)
            .replaceAll("/usr/local/libexec", libexec);
        Deno.writeTextFileSync(script, patched);
        Deno.chmodSync(script, 0o755);

        const archivePath = join(folder, "release.zip");
        const { size, digest } = makeZip(archivePath, entries);
        const id = options.id ?? "abcdef123456";
        const archiveBytes = Deno.readFileSync(archivePath);

        const child = new Deno.Command("bash", {
            args: [script, id, "hardimpactdev/orbit", "0", String(size), `sha256:${options.digestOverride ?? digest}`],
            stdin: "piped",
            stdout: "piped",
            stderr: "piped",
            env: {
                PATH: `${bin}:${Deno.env.get("PATH") ?? ""}`,
                ORBIT_GATEWAY_WEB_GROUP: CURRENT_GROUP,
                ORBIT_GATEWAY_WEB_ARCHIVE_STDIN: "1",
                ORBIT_GATEWAY_INSTALL_RUST: options.installRust === false ? "0" : "1",
            },
        }).spawn();

        const writer = child.stdin.getWriter();
        await writer.write(archiveBytes);
        await writer.close();
        const out = await child.output();

        verify({
            code: out.code,
            stdout: new TextDecoder().decode(out.stdout),
            stderr: new TextDecoder().decode(out.stderr),
            webReleaseDir: join(home, "web/releases", id),
            digestFile: join(home, "web/releases", `.${id}.digest`),
            rustBinary: join(libexec, "orbit-gateway-rust"),
        });
    } finally {
        Deno.removeSync(folder, { recursive: true });
    }
}

function exists(path: string): boolean {
    try {
        Deno.statSync(path);
        return true;
    } catch {
        return false;
    }
}

Deno.test("installs web files and the packaged Rust binary into libexec while keeping the binary out of the web root", async () => {
    const rustPayload = "#!/bin/sh\necho orbit-gateway-rust-ok\n";
    await runInstaller(
        {
            "index.html": "<!doctype html><title>Orbit</title>\n",
            "assets/app.js": "console.log('orbit');\n",
            ".orbit-gateway-rust": rustPayload,
        },
        { installRust: true },
        (result) => {
            assertEquals(result.code, 0, result.stderr);
            assertEquals(Deno.readTextFileSync(join(result.webReleaseDir, "index.html")), "<!doctype html><title>Orbit</title>\n");
            assertEquals(Deno.readTextFileSync(join(result.webReleaseDir, "assets/app.js")), "console.log('orbit');\n");
            assert(!exists(join(result.webReleaseDir, ".orbit-gateway-rust")), "Rust binary must not land in the web directory");
            assert(exists(result.rustBinary), "Rust binary must be installed into libexec");
            assertEquals(Deno.readTextFileSync(result.rustBinary), rustPayload);
            assert((Deno.statSync(result.rustBinary).mode! & 0o111) !== 0, "Rust binary must be executable");
            assert(Deno.readTextFileSync(result.digestFile).trim().length === 64);
        },
    );
});

Deno.test("fails with gateway.release_rust_build_missing when ORBIT_GATEWAY_INSTALL_RUST=1 and the archive omits the Rust binary", async () => {
    await runInstaller(
        { "index.html": "<!doctype html>\n" },
        { installRust: true },
        (result) => {
            assert(result.code !== 0, "installer must fail when Rust binary is missing");
            assert(result.stderr.includes("gateway.release_rust_build_missing"), result.stderr);
            assert(!exists(result.rustBinary), "no Rust binary should be created");
            assert(!exists(result.webReleaseDir), "web release directory must not be published on missing Rust binary");
        },
    );
});

Deno.test("publishes only web files when ORBIT_GATEWAY_INSTALL_RUST=0 and still strips .orbit-gateway-rust from the web root", async () => {
    await runInstaller(
        {
            "index.html": "<!doctype html>\n",
            ".orbit-gateway-rust": "#!/bin/sh\necho unused\n",
        },
        { installRust: false },
        (result) => {
            assertEquals(result.code, 0, result.stderr);
            assert(exists(join(result.webReleaseDir, "index.html")));
            assert(!exists(join(result.webReleaseDir, ".orbit-gateway-rust")));
            assert(!exists(result.rustBinary), "Rust binary must not be installed when ORBIT_GATEWAY_INSTALL_RUST=0");
        },
    );
});

Deno.test("rejects an archive whose digest does not match before extracting or installing anything", async () => {
    await runInstaller(
        {
            "index.html": "<!doctype html>\n",
            ".orbit-gateway-rust": "#!/bin/sh\necho ok\n",
        },
        { installRust: true, digestOverride: "0".repeat(64) },
        (result) => {
            assert(result.code !== 0);
            assert(result.stderr.includes("gateway.release_web_build_invalid"), result.stderr);
            assert(!exists(result.rustBinary));
            assert(!exists(result.webReleaseDir));
        },
    );
});
