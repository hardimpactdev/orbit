import { hostTasks } from "./_support/host_task_scope.ts";
/**
 * Exercise the fetch of the shared folder's pinned artifacts: a part's mirrors, its own time limit, and the message of a fetch that fails.
 * The case is one run of the install, as in ansible_instance_folder_installer_test.ts. That a mirror that fails falls back to the pin and
 * publishes, and that a download that drops resumes through the task's retry, are the module's own tests (ansible_artifact_test.py).
 */
import { assert, assertEquals, assertStringIncludes } from "jsr:@std/assert@1";
import { fixture, hasAnsible, program } from "./_support/instance_host.ts";

const MIRROR = "https://mirror.test/dl/fake-1.0.tar.gz";
const PIN = "https://example.test/download/fake-1.0.tar.gz";

/** A fixture with only one part, whose mirror and pinned URL both answer 404 (a curl `--fail` exit 22). */
async function fetchFixture() {
    const f = await fixture();
    hostTasks(f.folder, ["Bring the T3 unit drop-ins of the existing containers to their text", "Install the shared folders"]);
    const sha256 = await program(f.folder, "fake-1.0.tar.gz", { "fake-1.0/tool": "echo fake-tool" });
    // curl as the fixture has it, but it records each call and fails the way a missing file does, at the mirror and at the pin.
    Deno.writeTextFileSync(
        `${f.folder}/bin/curl`,
        `#!/bin/sh
echo "$*" >> "$HOST_FIXTURE/curl.log"
for a; do prev=$a; done
case "$prev" in
  ${MIRROR}) echo "curl: (22) The requested URL returned error: 404" >&2; exit 22;;
  ${PIN}) echo "curl: (22) The requested URL returned error: 404" >&2; exit 22;;
esac
exit 1
`,
    );
    Deno.chmodSync(`${f.folder}/bin/curl`, 0o755);
    f.write({
        ...f.instances,
        folders: {
            runtime: {
                ...f.instances.folders.runtime,
                version: "777777777771",
                parts: [{
                    name: "fake",
                    version: "1.0",
                    url: PIN,
                    mirrors: [MIRROR],
                    max_seconds: 1600,
                    archive: "tar",
                    sha256,
                    bin: { "fake-tool": "fake-1.0/tool" },
                }],
            },
            agent: { ...f.instances.folders.agent, parts: [] },
        },
    });
    return f;
}

const calls = (f: { folder: string }) => Deno.readTextFileSync(`${f.folder}/curl.log`).trim().split("\n");

Deno.test({
    name: "a part's mirror is tried before its pin and leaves it time, each run has a share of the part's budget, and a fetch that fails on every candidate names each URL and curl's exit code",
    ignore: !hasAnsible,
    async fn() {
        const f = await fetchFixture();
        try {
            const result = await f.run();
            assert(!result.ok);
            assertStringIncludes(result.output, "All artifact candidates failed in transport");
            assertStringIncludes(result.output, `${MIRROR}: curl exit 22: curl: (22) The requested URL returned error: 404`);
            assertStringIncludes(result.output, `${PIN}: curl exit 22: curl: (22) The requested URL returned error: 404`);
            // A 404 will repeat: the task did not retry it.
            assertStringIncludes(result.output, '"attempts": 1');
            assert(!f.has("opt/orbit-runtime/777777777771"));
            // A 404 will repeat, so each URL is asked once, the mirror first. The pin has a run's share, 400 of the part's 1600 seconds; the mirror
            // has that less the 35 seconds it leaves the pin. Both resume from what is there.
            const lines = calls(f);
            assertEquals(lines.length, 2, lines.join("\n"));
            assertStringIncludes(lines[0], MIRROR);
            assertStringIncludes(lines[1], PIN);
            assertStringIncludes(lines[0], "--max-time 365");
            assertStringIncludes(lines[1], "--max-time 400");
            for (const line of lines) assertStringIncludes(line, "--continue-at -");
        } finally {
            f.cleanup();
        }
    },
});
