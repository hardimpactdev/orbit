import { hostTasks } from "./_support/host_task_scope.ts";
/** Exercise the shared folder install of a part that ships its own installer, against disposable local boundaries. */
import { assert, assertEquals, assertStringIncludes } from "jsr:@std/assert@1";
import { fixture, hasAnsible, program } from "./_support/instance_host.ts";

/** An installer like Rust's: it copies its components into --prefix and records where it did, the staging path included. */
const installer = (extra: string) =>
    `for a in "$@"; do case "$a" in --prefix=*) prefix=\${a#--prefix=};; esac; done
mkdir -p "$prefix/bin" && cp "$(dirname "$0")/payload" "$prefix/bin/fake-tool"
printf 'file:%s/bin/fake-tool\\n' "$prefix" > "$prefix/manifest-fake"
printf '$ mkdir %s\\n' "$prefix" > "$prefix/install.log"
${extra}`;

/** The fixture with one installer part; `install` runs the same pin each time and only the folder version changes. */
async function installerFixture() {
    const f = await fixture();
    hostTasks(f.folder, ["Bring the T3 unit drop-ins of the existing containers to their text", "Install the shared folders"]);
    const archive = (name: string, body: string) =>
        program(f.folder, name, {
            "fake-1.0/install.sh": body,
            "fake-1.0/payload": "echo fake-tool installed",
            "fake-1.0/unused-component": "echo never installed",
        });
    const install = (version: string, name: string, sha256: string, remove: string[] = ["out/install.log", "out/manifest-*"]) => {
        f.write({
            ...f.instances,
            folders: {
                ...f.instances.folders,
                runtime: {
                    ...f.instances.folders.runtime,
                    version,
                    parts: [...f.instances.folders.runtime.parts, {
                        name: "fake",
                        version: "1.0",
                        url: `https://example.test/download/${name}`,
                        archive: "tar",
                        sha256,
                        install: { argv: ["sh", "fake-1.0/install.sh", "--prefix={part}/out", "--components=payload"], remove },
                        bin: { "fake-tool": "out/bin/fake-tool" },
                    }],
                },
            },
        });
        return f.run();
    };
    return { f, archive, install };
}

Deno.test({
    name:
        "a part that ships an installer runs it in a scratch folder, keeps only what it wrote into the part, and a failing installer leaves current alone",
    ignore: !hasAnsible,
    async fn() {
        const { f, archive, install } = await installerFixture();
        try {
            const where = `${f.folder}/where`;
            const good = await archive(
                "fake-good.tar.gz",
                installer(`printf '%s\\n' "$prefix" "$PWD" "$*" "$HOME" > ${where}
env | cut -d= -f1 | sort > ${where}-env`),
            );
            let result = await install("555555555551", "fake-good.tar.gz", good);
            assert(result.ok, result.output);
            const version = `${f.folder}/opt/orbit-runtime/555555555551`;
            assertEquals(Deno.readLinkSync(`${version}/bin/fake-tool`), "../fake/out/bin/fake-tool");
            const run = new Deno.Command(`${f.folder}/opt/orbit-runtime/current/bin/fake-tool`).outputSync();
            assertEquals(new TextDecoder().decode(run.stdout).trim(), "fake-tool installed");
            // `{part}` was the part's folder in the staging version, and the installer ran inside its unpacked archive.
            const [prefix, cwd, args, home] = Deno.readTextFileSync(where).trim().split("\n");
            assertStringIncludes(prefix, ".555555555551.stage/fake/out");
            assertStringIncludes(cwd, ".555555555551.stage/.install/fake");
            assertEquals(args, `--prefix=${prefix} --components=payload`);
            // It ran in an environment of its own: nothing of the host's, and a home in its scratch folder.
            assertEquals(home, cwd);
            const names = Deno.readTextFileSync(`${where}-env`).trim().split("\n");
            assertEquals(names.filter((name) => !["HOME", "LC_ALL", "PATH", "PWD", "OLDPWD", "_", "SHLVL"].includes(name)), []);
            // The unpacked archive, with the components nobody installed, never reaches the version.
            assert(!f.has("opt/orbit-runtime/555555555551/.install"));
            assert(!f.has("opt/orbit-runtime/555555555551/fake/fake-1.0"));
            assert(!f.has("opt/orbit-runtime/555555555551/fake/out/bin/unused-component"));
            assertEquals(Deno.statSync(`${version}/fake/out/bin/fake-tool`).mode! & 0o555, 0o555);

            const bad = await archive("fake-bad.tar.gz", "echo installer failed >&2; exit 3");
            result = await install("555555555552", "fake-bad.tar.gz", bad);
            assert(!result.ok);
            assertStringIncludes(result.output, "installer failed");
            assert(!f.has("opt/orbit-runtime/555555555552"));
            assertEquals(Deno.readLinkSync(`${f.folder}/opt/orbit-runtime/current`), "555555555551");
        } finally {
            f.cleanup();
        }
    },
});

Deno.test({
    name:
        "two builds of one installer pin give identical trees, and an installer record or link that holds the staging path, or is missing, is refused",
    ignore: !hasAnsible,
    async fn() {
        const { f, archive, install } = await installerFixture();
        try {
            // A link with a relative target is fine, and the same in every build.
            const sha = await archive("fake-pin.tar.gz", installer(`ln -s fake-tool "$prefix/bin/alias"`));
            // The same pin at two folder versions is built at two staging paths, which the installer records.
            let result = await install("666666666661", "fake-pin.tar.gz", sha);
            assert(result.ok, result.output);
            // The folder drops a version that nothing maps once the next is current, so keep the first build's part.
            const first = `${f.folder}/first-build`;
            assert(new Deno.Command("cp", { args: ["-a", `${f.folder}/opt/orbit-runtime/666666666661/fake`, first] }).outputSync().success);
            result = await install("666666666662", "fake-pin.tar.gz", sha);
            assert(result.ok, result.output);
            const second = `${f.folder}/opt/orbit-runtime/666666666662/fake`;
            assert(!f.has("opt/orbit-runtime/666666666662/fake/out/install.log"));
            assert(!f.has("opt/orbit-runtime/666666666662/fake/out/manifest-fake"));
            const same = new Deno.Command("python3", {
                args: ["-I", new URL("../ansible/instance_folder_same.py", import.meta.url).pathname, first, second],
            }).outputSync();
            assertEquals(JSON.parse(new TextDecoder().decode(same.stdout)), { same: true, differs: [] });
            const diff = new Deno.Command("diff", { args: ["-r", first, second] }).outputSync();
            assert(diff.success, new TextDecoder().decode(diff.stdout));
            assertEquals(Deno.readLinkSync(`${second}/out/bin/alias`), "fake-tool");

            // A record that the recipe does not list stays, holds the staging path, and fails the build.
            result = await install("666666666663", "fake-pin.tar.gz", sha, ["out/install.log"]);
            assert(!result.ok);
            assertStringIncludes(result.output, "left the staging path");
            assert(!f.has("opt/orbit-runtime/666666666663"));

            // A link whose target is the staging path is no file that grep reads, so it is looked for on its own.
            const linked = await archive("fake-link.tar.gz", installer(`ln -s "$prefix/bin/fake-tool" "$prefix/bin/alias"`));
            result = await install("666666666665", "fake-link.tar.gz", linked);
            assert(!result.ok);
            assertStringIncludes(result.output, "left the staging path in the link");
            assertStringIncludes(result.output, "out/bin/alias");
            assert(!f.has("opt/orbit-runtime/666666666665"));

            // A listed record that the installer did not write is a recipe that no longer matches its pin.
            result = await install("666666666664", "fake-pin.tar.gz", sha, ["out/install.log", "out/manifest-*", "out/uninstall.sh"]);
            assert(!result.ok);
            assertStringIncludes(result.output, "wrote no out/uninstall.sh");
            assert(!f.has("opt/orbit-runtime/666666666664"));
            assertEquals(Deno.readLinkSync(`${f.folder}/opt/orbit-runtime/current`), "666666666662");
        } finally {
            f.cleanup();
        }
    },
});
