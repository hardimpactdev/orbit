import { hostTasks } from "./_support/host_task_scope.ts";
/**
 * Exercise the shared folder install of a part that ships its own installer, against disposable local boundaries.
 *
 * Each case is its own fixture and one run of the install, with the one part and the smallest installer that shows it: a case that
 * builds a folder twice or fails in a second run is cut by CI's time limit and proves nothing (the fixture budget report).
 */
import { assert, assertEquals, assertStringIncludes } from "jsr:@std/assert@1";
import { fixture, hasAnsible, program } from "./_support/instance_host.ts";

/** An installer like Rust's: it copies its component into --prefix and records where it did, the staging path included. */
const installer = (extra = "") =>
    `for a in "$@"; do case "$a" in --prefix=*) prefix=\${a#--prefix=};; esac; done
mkdir -p "$prefix/bin" && cp "$(dirname "$0")/payload" "$prefix/bin/fake-tool"
printf 'file:%s/bin/fake-tool\\n' "$prefix" > "$prefix/manifest-fake"
printf '$ mkdir %s\\n' "$prefix" > "$prefix/install.log"
${extra}`;

const RECORDS = ["out/install.log", "out/manifest-*"];

/** The fixture with only the installer part in the runtime folder and none in the agent folder, which this test does not read. */
async function installerFixture() {
    const f = await fixture();
    hostTasks(f.folder, ["Bring the T3 unit drop-ins of the existing containers to their text", "Install the shared folders"]);
    f.write({
        ...f.instances,
        folders: {
            runtime: { ...f.instances.folders.runtime, parts: [] },
            agent: { ...f.instances.folders.agent, parts: [] },
        },
    });
    const archive = (name: string, body: string, files: Record<string, string> = {}) =>
        program(f.folder, name, { "fake-1.0/install.sh": body, "fake-1.0/payload": "echo fake-tool installed", ...files });
    const install = (version: string, name: string, sha256: string, remove = RECORDS) => {
        f.write({
            ...f.instances,
            folders: {
                runtime: {
                    ...f.instances.folders.runtime,
                    version,
                    parts: [{
                        name: "fake",
                        version: "1.0",
                        url: `https://example.test/download/${name}`,
                        archive: "tar",
                        sha256,
                        install: { argv: ["sh", "fake-1.0/install.sh", "--prefix={part}/out", "--components=payload"], remove },
                        bin: { "fake-tool": "out/bin/fake-tool" },
                    }],
                },
                agent: { ...f.instances.folders.agent, parts: [] },
            },
        });
        return f.run();
    };
    return { f, archive, install };
}

const text = (output: Uint8Array) => new TextDecoder().decode(output);

Deno.test({
    name: "an installer runs in a scratch folder with an environment of its own, and only what it wrote into the part stays",
    ignore: !hasAnsible,
    async fn() {
        const { f, archive, install } = await installerFixture();
        try {
            const where = `${f.folder}/where`;
            const sha = await archive(
                "fake-good.tar.gz",
                installer(`printf '%s\\n' "$prefix" "$PWD" "$*" "$HOME" > ${where}
env | cut -d= -f1 | sort > ${where}-env`),
                { "fake-1.0/unused-component": "echo never installed" },
            );
            const result = await install("555555555551", "fake-good.tar.gz", sha);
            assert(result.ok, result.output);
            const version = `${f.folder}/opt/orbit-runtime/555555555551`;
            assertEquals(Deno.readLinkSync(`${version}/bin/fake-tool`), "../fake/out/bin/fake-tool");
            const run = new Deno.Command(`${f.folder}/opt/orbit-runtime/current/bin/fake-tool`).outputSync();
            assertEquals(text(run.stdout).trim(), "fake-tool installed");
            // `{part}` was the part's folder in the staging version, and the installer ran inside its unpacked archive.
            const [prefix, cwd, args, home] = Deno.readTextFileSync(where).trim().split("\n");
            assertStringIncludes(prefix, ".555555555551.stage/fake/out");
            assertStringIncludes(cwd, ".555555555551.stage/.install/fake");
            assertEquals(args, `--prefix=${prefix} --components=payload`);
            // Nothing of the host's environment, and a home in its scratch folder.
            assertEquals(home, cwd);
            const names = Deno.readTextFileSync(`${where}-env`).trim().split("\n");
            assertEquals(names.filter((name) => !["HOME", "LC_ALL", "PATH", "PWD", "OLDPWD", "_", "SHLVL"].includes(name)), []);
            // The unpacked archive, with the component nobody installed, never reaches the version.
            assert(!f.has("opt/orbit-runtime/555555555551/.install"));
            assert(!f.has("opt/orbit-runtime/555555555551/fake/fake-1.0"));
            assert(!f.has("opt/orbit-runtime/555555555551/fake/out/bin/unused-component"));
            assertEquals(Deno.statSync(`${version}/fake/out/bin/fake-tool`).mode! & 0o555, 0o555);
        } finally {
            f.cleanup();
        }
    },
});

Deno.test({
    name: "a failing installer publishes no version and leaves current where it was",
    ignore: !hasAnsible,
    async fn() {
        const { f, archive, install } = await installerFixture();
        try {
            // A version in use, as an earlier run left it.
            Deno.mkdirSync(`${f.folder}/opt/orbit-runtime/555555555551`, { recursive: true });
            Deno.symlinkSync("555555555551", `${f.folder}/opt/orbit-runtime/current`);
            const sha = await archive("fake-bad.tar.gz", "echo installer failed >&2; exit 3");
            const result = await install("555555555552", "fake-bad.tar.gz", sha);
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
    name: "the installed part is exactly its fixed tree, whatever the staging path: records are removed and a relative link is kept",
    ignore: !hasAnsible,
    async fn() {
        const { f, archive, install } = await installerFixture();
        try {
            // The installer records the staging path, which differs in every build. A tree that equals a fixed listing, whose
            // contents hold no path, is the same tree in every build: it needs no second build to compare with.
            const sha = await archive("fake-pin.tar.gz", installer(`ln -s fake-tool "$prefix/bin/alias"`));
            const result = await install("666666666661", "fake-pin.tar.gz", sha);
            assert(result.ok, result.output);
            const part = `${f.folder}/opt/orbit-runtime/666666666661/fake`;
            const listing = new Deno.Command("find", { args: [part, "-mindepth", "1", "-printf", "%y %m %P %l\n"] }).outputSync();
            assertEquals(
                text(listing.stdout).replace(/\n$/, "").split("\n").sort(),
                ["d 755 out ", "d 755 out/bin ", "f 755 out/bin/fake-tool ", "l 777 out/bin/alias fake-tool"].sort(),
            );
            assertEquals(Deno.readTextFileSync(`${part}/out/bin/fake-tool`), "#!/bin/sh\necho fake-tool installed\n");
        } finally {
            f.cleanup();
        }
    },
});

Deno.test({
    name: "an installer record that the recipe does not list holds the staging path and fails the build",
    ignore: !hasAnsible,
    async fn() {
        const { f, archive, install } = await installerFixture();
        try {
            const sha = await archive("fake-record.tar.gz", installer());
            const result = await install("666666666662", "fake-record.tar.gz", sha, ["out/install.log"]);
            assert(!result.ok);
            assertStringIncludes(result.output, "left the staging path");
            assert(!f.has("opt/orbit-runtime/666666666662"));
        } finally {
            f.cleanup();
        }
    },
});

Deno.test({
    name: "a link into the staging folder fails the build, though grep never reads a link's target",
    ignore: !hasAnsible,
    async fn() {
        const { f, archive, install } = await installerFixture();
        try {
            const sha = await archive("fake-link.tar.gz", installer(`ln -s "$prefix/bin/fake-tool" "$prefix/bin/alias"`));
            const result = await install("666666666663", "fake-link.tar.gz", sha);
            assert(!result.ok);
            assertStringIncludes(result.output, "left the staging path in the link");
            assertStringIncludes(result.output, "out/bin/alias");
            assert(!f.has("opt/orbit-runtime/666666666663"));
        } finally {
            f.cleanup();
        }
    },
});

Deno.test({
    name: "a record that the recipe lists and the installer did not write fails the build",
    ignore: !hasAnsible,
    async fn() {
        const { f, archive, install } = await installerFixture();
        try {
            Deno.mkdirSync(`${f.folder}/opt/orbit-runtime/555555555551`, { recursive: true });
            Deno.symlinkSync("555555555551", `${f.folder}/opt/orbit-runtime/current`);
            const sha = await archive("fake-missing.tar.gz", installer());
            const result = await install("666666666664", "fake-missing.tar.gz", sha, [...RECORDS, "out/uninstall.sh"]);
            assert(!result.ok);
            assertStringIncludes(result.output, "wrote no out/uninstall.sh");
            assert(!f.has("opt/orbit-runtime/666666666664"));
            assertEquals(Deno.readLinkSync(`${f.folder}/opt/orbit-runtime/current`), "555555555551");
        } finally {
            f.cleanup();
        }
    },
});
