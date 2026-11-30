/** The release Tool phase (docs/decisions/0274-provision-routed-agent-clients-on-agent-nodes.md#release-tool-manager), run by real Ansible
 * against a local fixture Node: a pinned tarball, checked by its SHA-256, unpacked into a version folder and linked with one rename. */
import { assert, assertEquals } from "jsr:@std/assert@1";
import { encodeHex } from "jsr:@std/encoding@1/hex";

const shipped = new URL("../ansible/", import.meta.url).pathname.replace(/\/$/, "");
const playbook = Deno.env.get("ANSIBLE_PLAYBOOK") ?? "ansible-playbook";
const available = new Deno.Command("sh", { args: ["-c", `command -v ${playbook}`] }).outputSync().success;
const user = new TextDecoder().decode(new Deno.Command("id", { args: ["-un"] }).outputSync().stdout).trim();
const test = (name: string, fn: () => Promise<void>) => Deno.test({ name, ignore: !available, fn });

type Options = { checksum?: string; sha512?: boolean; verb?: "install" | "update" | "remove"; version?: string; sha?: string; installed?: string; source?: string; runId?: string; foreign?: boolean;
    // A hand-made link into the Tool's folder, to a binary with no Orbit version marker.
    handMade?: boolean;
    // The rename of the link completes and then reports a failure.
    mvFailsAfter?: boolean;
    // The binary sits below the tarball's top, as claude's `package/claude` and codex's `package/vendor/.../bin/codex` do.
    nested?: boolean };

/** One run in a fresh folder; `installed` links an older release first, as a Node that has one. */
async function release(options: Options, folder = Deno.makeTempDirSync()) {
    const version = options.version ?? "1.5.13";
    Deno.mkdirSync(`${folder}/build`, { recursive: true });
    Deno.mkdirSync(`${folder}/run`, { recursive: true });
    const binary = options.nested ? "package/vendor/x86_64-unknown-linux-musl/bin/antigravity" : "antigravity";
    Deno.mkdirSync(`${folder}/build/${binary}`.replace(/\/[^/]*$/, ""), { recursive: true });
    Deno.writeTextFileSync(`${folder}/build/${binary}`, `#!/bin/sh\necho ${version}\n`);
    Deno.chmodSync(`${folder}/build/${binary}`, 0o755);
    new Deno.Command("tar", { args: ["-czf", `${folder}/agy.tar.gz`, "-C", `${folder}/build`, binary.split("/")[0]] }).outputSync();
    const sha = encodeHex(await crypto.subtle.digest("SHA-256", Deno.readFileSync(`${folder}/agy.tar.gz`)));
    const sha512 = encodeHex(await crypto.subtle.digest("SHA-512", Deno.readFileSync(`${folder}/agy.tar.gz`)));
    const root = `${folder}/clients/antigravity`, link = `${folder}/clients/bin/agy`;
    if (options.foreign) {
        Deno.mkdirSync(`${folder}/clients/bin`, { recursive: true });
        Deno.writeTextFileSync(`${folder}/clients/bin/agy`, "#!/bin/sh\necho mine\n");
    }
    if (options.handMade) {
        Deno.mkdirSync(`${root}/mine`, { recursive: true });
        Deno.mkdirSync(`${folder}/clients/bin`, { recursive: true });
        Deno.writeTextFileSync(`${root}/mine/antigravity`, "#!/bin/sh\necho mine\n");
        Deno.symlinkSync(`${root}/mine/antigravity`, link);
    }
    if (options.installed) {
        Deno.mkdirSync(`${root}/${options.installed}-old`, { recursive: true });
        Deno.mkdirSync(`${folder}/clients/bin`, { recursive: true });
        Deno.writeTextFileSync(`${root}/${options.installed}-old/antigravity`, "#!/bin/sh\n");
        Deno.writeTextFileSync(`${root}/${options.installed}-old/.orbit-version`, `${options.installed}\n`);
        Deno.writeTextFileSync(`${root}/${options.installed}-old/.orbit-binary`, "antigravity\n");
        Deno.symlinkSync(`${root}/${options.installed}-old/antigravity`, link);
    }
    Deno.mkdirSync(`${folder}/shims`, { recursive: true });
    if (options.mvFailsAfter) {
        Deno.writeTextFileSync(`${folder}/shims/mv`, "#!/bin/sh\n/bin/mv \"$@\"\nexit 1\n");
        Deno.chmodSync(`${folder}/shims/mv`, 0o755);
    }
    Deno.writeTextFileSync(`${folder}/run/intent.json`, JSON.stringify({
        node_id: 7, verb: options.verb ?? "install", package: "antigravity", desired_version: version,
        release: { url: `file://${folder}/agy.tar.gz`, checksum: options.checksum ?? (options.sha512 ? `sha512:${sha512}` : `sha256:${options.sha ?? sha}`), bin: "agy", source: options.source ?? binary, root, link },
        ssh: { identity_file: "/fixture", target: { host: "127.0.0.1", port: 22, user, host_keys: ["ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoqKLsabgH5C9okWi0dh2l9GKJl"] } },
    }));
    const done = await new Deno.Command(playbook, {
        args: ["-i", "localhost,", "--tags", "release", "-e", "ansible_connection=local", "-e", "ansible_become=false", "-e", `release_owner=${user}`,
            "-e", "ansible_python_interpreter={{ ansible_playbook_python }}", `${shipped}/tool-release.yml`],
        env: { ORBIT_RUN: `${folder}/run`, ORBIT_RUN_ID: options.runId ?? "run-1", ANSIBLE_HOME: `${folder}/ansible`, ANSIBLE_NOCOLOR: "1", ANSIBLE_CONFIG: `${shipped}/ansible.cfg`,
            PATH: `${folder}/shims:${Deno.env.get("PATH")}` },
    }).output();
    const output = new TextDecoder().decode(done.stdout) + new TextDecoder().decode(done.stderr);
    let target: string | null = null;
    try { target = Deno.readLinkSync(link); } catch { /* no link */ }
    const listed = (path: string) => { try { return [...Deno.readDirSync(path)].map((entry) => entry.name).sort(); } catch { return null; } };
    return { ok: done.success, output, result: JSON.parse(Deno.readTextFileSync(`${folder}/run/result.json`)), target, root, folders: listed(root), folder };
}

test("an install checks the tarball, unpacks it into a version folder and links the binary with one rename", async () => {
    const run = await release({});
    try {
        assert(run.ok, run.output);
        assertEquals(run.result, { outcome: "installed", installed_version: "1.5.13", error_code: null });
        assertEquals([run.target, run.folders], [`${run.root}/1.5.13-run-1/antigravity`, ["1.5.13-run-1"]]);
        const again = await release({ runId: "run-2" }, run.folder);
        assert(again.ok, again.output);
        assertEquals([again.result.outcome, again.target], ["unchanged", `${run.root}/1.5.13-run-1/antigravity`]);
    } finally {
        Deno.removeSync(run.folder, { recursive: true });
    }
});

test("an update moves the link to the new version; a tarball with another SHA-256 leaves the old link and no new folder", async () => {
    const bad = await release({ verb: "update", installed: "1.5.12", sha: "0".repeat(64) });
    try {
        assert(!bad.ok);
        assertEquals([bad.result.outcome, bad.result.error_code, bad.result.installed_version], ["failed", "tool.release_checksum_mismatch", "1.5.12"]);
        assertEquals([bad.target, bad.folders], [`${bad.root}/1.5.12-old/antigravity`, ["1.5.12-old"]]);
        const good = await release({ verb: "update" }, bad.folder);
        assert(good.ok, good.output);
        assertEquals([good.result.outcome, good.target], ["installed", `${good.root}/1.5.13-run-1/antigravity`]);
    } finally {
        Deno.removeSync(bad.folder, { recursive: true });
    }
});

test("a tarball without the pinned binary fails and keeps the old link; a removal drops the link and the folders", async () => {
    const run = await release({ verb: "update", installed: "1.5.12", source: "missing" });
    try {
        assert(!run.ok);
        assertEquals([run.result.error_code, run.target, run.folders], ["tool.release_layout_mismatch", `${run.root}/1.5.12-old/antigravity`, ["1.5.12-old"]]);
        const removed = await release({ verb: "remove" }, run.folder);
        assert(removed.ok, removed.output);
        assertEquals([removed.result.outcome, removed.target, removed.folders], ["removed", null, null]);
    } finally {
        Deno.removeSync(run.folder, { recursive: true });
    }
});

test("an install refuses a binary at the link that is not the Tool's own, and leaves it as it was", async () => {
    const run = await release({ foreign: true });
    try {
        assert(!run.ok);
        assertEquals([run.result.error_code, run.target, Deno.readTextFileSync(`${run.folder}/clients/bin/agy`), run.folders], ["tool.release_destination_unmanaged", null, "#!/bin/sh\necho mine\n", null]);
    } finally {
        Deno.removeSync(run.folder, { recursive: true });
    }
});

test("an install refuses a hand-made link into the Tool's folder, and a removal keeps what Orbit did not make", async () => {
    const run = await release({ handMade: true });
    try {
        assert(!run.ok);
        assertEquals([run.result.error_code, run.target, run.folders], ["tool.release_destination_unmanaged", `${run.root}/mine/antigravity`, ["mine"]]);
        Deno.removeSync(`${run.folder}/clients/bin/agy`);
        const installed = await release({}, run.folder);
        assert(installed.ok, installed.output);
        const removed = await release({ verb: "remove" }, run.folder);
        assert(removed.ok, removed.output);
        assertEquals([removed.target, removed.folders], [null, ["mine"]]);
    } finally {
        Deno.removeSync(run.folder, { recursive: true });
    }
});

test("a link rename that completes and then reports a failure never leaves the link at a removed binary", async () => {
    const fresh = await release({ mvFailsAfter: true });
    assert(!fresh.ok);
    assertEquals(fresh.result.outcome, "failed");
    assert(fresh.target !== null && Deno.statSync(fresh.target).isFile, `the link points at ${fresh.target}`);
    const update = await release({ installed: "1.5.12", mvFailsAfter: true });
    assert(!update.ok);
    assertEquals([update.target, update.folders], [`${update.root}/1.5.12-old/antigravity`, ["1.5.12-old"]]);
});

test("an install checks a SHA-512 checksum, as an npm tarball of claude or codex carries, and refuses one that differs", async () => {
    const installed = await release({ version: "2.1.311", sha512: true });
    assert(installed.ok, installed.output);
    assertEquals(installed.result.outcome, "installed");
    const refused = await release({ version: "2.1.311", checksum: `sha512:${"0".repeat(128)}` });
    assertEquals([refused.ok, refused.result.error_code, refused.target], [false, "tool.release_checksum_mismatch", null]);
});

test("a release whose binary sits below the tarball's top is updated and removed as Orbit's own, and a link elsewhere in its folder is refused", async () => {
    const folder = Deno.makeTempDirSync();
    const installed = await release({ nested: true, version: "1.0.0", runId: "run-1" }, folder);
    assert(installed.ok, installed.output);
    assertEquals(installed.target, `${installed.root}/1.0.0-run-1/package/vendor/x86_64-unknown-linux-musl/bin/antigravity`);

    const updated = await release({ nested: true, version: "2.0.0", verb: "update", runId: "run-2" }, folder);
    assert(updated.ok, updated.output);
    assertEquals([updated.result.outcome, updated.target], ["installed", `${updated.root}/2.0.0-run-2/package/vendor/x86_64-unknown-linux-musl/bin/antigravity`]);

    const removed = await release({ nested: true, version: "2.0.0", verb: "remove", runId: "run-3" }, folder);
    assert(removed.ok, removed.output);
    assertEquals([removed.result.outcome, removed.target], ["removed", null]);

    // A link into an Orbit version folder, but not at the pinned binary, is not Orbit's to replace.
    const foreign = Deno.makeTempDirSync();
    const root = `${foreign}/clients/antigravity`;
    Deno.mkdirSync(`${root}/1.0.0-old/package/other`, { recursive: true });
    Deno.mkdirSync(`${foreign}/clients/bin`, { recursive: true });
    Deno.writeTextFileSync(`${root}/1.0.0-old/.orbit-version`, "1.0.0\n");
    Deno.writeTextFileSync(`${root}/1.0.0-old/package/other/antigravity`, "#!/bin/sh\n");
    Deno.symlinkSync(`${root}/1.0.0-old/package/other/antigravity`, `${foreign}/clients/bin/agy`);
    const refused = await release({ nested: true, version: "2.0.0" }, foreign);
    assertEquals([refused.ok, refused.result.error_code], [false, "tool.release_destination_unmanaged"]);
});
