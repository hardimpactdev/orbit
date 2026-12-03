import { hostTasks } from "./_support/host_task_scope.ts";
/** Exercise the shared folder install of a part that ships its own installer, against disposable local boundaries. */
import { assert, assertEquals, assertStringIncludes } from "jsr:@std/assert@1";
import { fixture, hasAnsible, program } from "./_support/instance_host.ts";

Deno.test({
    name:
        "a part that ships an installer runs it in a scratch folder, keeps only what it wrote into the part, and a failing installer leaves current alone",
    ignore: !hasAnsible,
    async fn() {
        const f = await fixture();
        try {
            hostTasks(f.folder, ["Bring the T3 unit drop-ins of the existing containers to their text", "Install the shared folders"]);
            // Like a Rust release: an installer and its components beside it, which the installer copies into --prefix.
            const archive = (name: string, installer: string) =>
                program(f.folder, name, {
                    "fake-1.0/install.sh": installer,
                    "fake-1.0/payload": "echo fake-tool installed",
                    "fake-1.0/unused-component": "echo never installed",
                });
            const install = async (version: string, name: string, sha256: string) => {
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
                                install: ["sh", "fake-1.0/install.sh", "--prefix={part}/out", "--components=payload"],
                                bin: { "fake-tool": "out/bin/fake-tool" },
                            }],
                        },
                    },
                });
                return f.run();
            };
            const good = await archive(
                "fake-good.tar.gz",
                `for a in "$@"; do case "$a" in --prefix=*) prefix=\${a#--prefix=};; esac; done
mkdir -p "$prefix/bin" && cp "$(dirname "$0")/payload" "$prefix/bin/fake-tool"
printf '%s\\n' "$prefix" "$PWD" "$*" > "$prefix/where"`,
            );
            let result = await install("555555555551", "fake-good.tar.gz", good);
            assert(result.ok, result.output);
            const version = `${f.folder}/opt/orbit-runtime/555555555551`;
            assertEquals(Deno.readLinkSync(`${version}/bin/fake-tool`), "../fake/out/bin/fake-tool");
            const run = new Deno.Command(`${f.folder}/opt/orbit-runtime/current/bin/fake-tool`).outputSync();
            assertEquals(new TextDecoder().decode(run.stdout).trim(), "fake-tool installed");
            // `{part}` was the part's folder in the staging version, and the installer ran inside its unpacked archive.
            const [prefix, cwd, args] = Deno.readTextFileSync(`${version}/fake/out/where`).trim().split("\n");
            assertStringIncludes(prefix, ".555555555551.stage/fake/out");
            assertStringIncludes(cwd, ".555555555551.stage/.install/fake");
            assertEquals(args, `--prefix=${prefix} --components=payload`);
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
