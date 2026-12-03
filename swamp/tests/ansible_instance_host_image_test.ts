/** Exercise the shipped Instance host tasks against disposable local boundaries. */
import { assert, assertEquals, assertStringIncludes } from "jsr:@std/assert@1";
import { parse } from "jsr:@std/yaml@1";
import { browserTrust, fixture as rawFixture, hasAnsible } from "./_support/instance_host.ts";

import { capture, readBoundaries, restore, stages, type Stage } from "./_support/host_image_boundary.ts";
const boundaries = readBoundaries();
type Kind = "btrfs" | "zfs" | "nested";
const options = (kind: Kind) => ({ pool: kind === "zfs" ? "zfs" : "btrfs", nested: kind === "nested" });
async function fixture(opts: Parameters<typeof rawFixture>[0] = {}, boundary = "prepare", phases: Stage[] = ["normal", "nested", "finish"]) {
    const kind: Kind = opts?.nested ? "nested" : opts?.pool === "btrfs" ? "btrfs" : "zfs";
    const f = await rawFixture(opts);
    let run: ReturnType<typeof stages>;
    try { run = stages(f); restore(f, boundaries[`${kind}-${boundary}`]); } catch (error) { f.cleanup(); throw error; }
    return { ...f, async run() {
        let output = "";
        for (const phase of phases) {
            const result = await run(phase); output += result.output;
            if (!result.ok) return { ok: false, output };
        }
        return { ok: true, output };
    } };
}
// Regenerate a boundary from capture(f) after the named production stage, never by editing its state by hand.
// Every consumed successful boundary has a producer below. The original full normal command trace also remains pinned.
for (const kind of ["btrfs", "zfs", "nested"] as const) {
    for (const phase of ["system", "prepare"] as const) {
        Deno.test({
            name: `the saved ${kind} host ${phase} boundary matches the shipped tasks`,
            ignore: !hasAnsible,
            async fn() {
                const f = await rawFixture(options(kind));
                try {
                    const run = stages(f);
                    if (phase === "prepare") restore(f, boundaries[`${kind}-system`]);
                    const result = await run(phase); assert(result.ok, result.output);
                    assertEquals(capture(f), boundaries[`${kind}-${phase}`]);
                } finally { f.cleanup(); }
            },
        });
    }
}
// docs/reference/development-containers.md#instance-host-in-the-fleet: an Instance fleet Node's folder plans carry `shift: false`.
const unshifted = (f: Awaited<ReturnType<typeof rawFixture>>) => f.write({ ...f.instances, folders: {
    runtime: { ...f.instances.folders.runtime, shift: "false" }, agent: { ...f.instances.folders.agent, shift: "false" } } });
Deno.test({
    name: "a fleet Node's profile mounts the runtime and agent folders unshifted, as its folder plans say",
    ignore: !hasAnsible,
    async fn() {
        const f = await fixture(options("btrfs"), "system", ["prepare"]);
        try {
            unshifted(f);
            const result = await f.run(); assert(result.ok, result.output);
            const devices = f.state().profiles["orbit-instances"].devices;
            for (const name of ["runtime", "agent"] as const) {
                const path = f.instances.folders[name].path;
                assertEquals(devices[`orbit-${name}`], { type: "disk", source: path, path, readonly: "true", shift: "false" });
            }
        } finally { f.cleanup(); }
    },
});
Deno.test({
    name: "an unshifted agent folder opens its programs to everyone; an idmapped one keeps them to gid 2750",
    ignore: !hasAnsible,
    async fn() {
        const f = await rawFixture(options("btrfs"));
        try {
            unshifted(f);
            const result = await stages(f)("system"); assert(result.ok, result.output);
            const agent = `opt/orbit-agent/${f.instances.folders.agent.version}/agent`;
            const opened = capture(f).entries;
            const kept = boundaries["btrfs-system"].entries;
            const programs = Object.keys(opened).filter((path) => path === agent || path.startsWith(`${agent}/`));
            assert(programs.length > 1, Object.keys(opened).join("\n"));
            // An isolated container reads them as nobody's, so the bits for others must open each directory and file, and run each program.
            for (const path of programs.filter((path) => !opened[path].link)) {
                const { mode, directory } = opened[path];
                const need = directory || (mode & 0o100) !== 0 ? 0o005 : 0o004;
                assertEquals(mode & need, need, path);
            }
            assertEquals(kept[agent].mode, 0o750);
        } finally { f.cleanup(); }
    },
});
Deno.test({
    name: "the normal image on a nested host reaches the verified nested-build boundary",
    ignore: !hasAnsible,
    async fn() {
        const f = await fixture(options("nested"), "prepare", ["normal"]);
        try { const result = await f.run(); assert(result.ok, result.output); assertEquals(capture(f), boundaries["nested-normal"]); }
        finally { f.cleanup(); }
    },
});
// Together these five cases repeat every top-level task of the host role and require zero changes in each range.
for (const phase of ["system", "prepare", "normal", "nested", "finish"] as const) {
    Deno.test({
        name: `a passed nested-fleet image build repeats the host ${phase} stage without changes`,
        ignore: !hasAnsible,
        async fn() {
            const f = await fixture(options("nested"), "finish", [phase]);
            try { const result = await f.run(); assert(result.ok, result.output); assertStringIncludes(result.output, "changed=0"); }
            finally { f.cleanup(); }
        },
    });
}

Deno.test({
    name:
        "a new image definition takes the stable alias while retaining the old image",
    ignore: !hasAnsible,
    async fn() {
        const f = await fixture({}, "finish");
        try {
            f.write({
                ...f.instances,
                image: {
                    ...f.instances.image,
                    alias: "orbit-instance-bbbbbbbbbbbb",
                },
            });
            const result = await f.run();
            assert(result.ok, result.output);
            const images = f.state().images.filter((i: { aliases: { name: string }[] }) =>
                i.aliases.some((alias) => alias.name.startsWith("orbit-instance"))
            );
            assertEquals(images.map((i: { aliases: unknown }) => i.aliases), [
                [{name: "orbit-instance-aaaaaaaaaaaa"}],
                [{name: "orbit-instance-bbbbbbbbbbbb"}, {name: "orbit-instance"}],
            ]);
        } finally {
            f.cleanup();
        }
    },
});

Deno.test({
    name: "a Node without its Instance pool is refused before anything changes",
    ignore: !hasAnsible,
    async fn() {
        const f = await rawFixture({ pool: null });
        try {
            const result = await f.run();
            assert(!result.ok);
            assertStringIncludes(result.output, "instance.host_unavailable");
            assertEquals(f.state().projects, []);
        } finally {
            f.cleanup();
        }
    },
});

Deno.test({
    name: "a btrfs pool skips the ZFS clone probe",
    ignore: !hasAnsible,
    async fn() {
        const f = await fixture({ pool: "btrfs" }, "system", ["prepare"]);
        try {
            const result = await f.run();
            assert(result.ok, result.output);
            assert(
                !f.calls().some((c) => c.includes("orbit-clone-probe-copy")),
            );
            // No ZFS, so no ARC cap.
            assert(!f.has("arc.conf"));
        } finally {
            f.cleanup();
        }
    },
});

Deno.test({
    name: "an image that keeps a sudo path is never published",
    ignore: !hasAnsible,
    async fn() {
        const f = await fixture();
        try {
            const state = f.state();
            state.sudo_paths =
                "user:ubuntu\nsudoers:/etc/sudoers.d/90-cloud-init-users\nmember:ubuntu";
            Deno.writeTextFileSync(
                `${f.folder}/state.json`,
                JSON.stringify(state),
            );
            const result = await f.run();
            assert(!result.ok);
            assertStringIncludes(
                result.output,
                "the image's accounts or sudo paths are wrong: user:ubuntu, sudoers:/etc/sudoers.d/90-cloud-init-users, member:ubuntu",
            );
            const after = f.state();
            assert(!f.calls().some((c) => c.includes("publish") && c.includes("orbit-instance-build")));
            assertEquals(after.instances, []);
        } finally {
            f.cleanup();
        }
    },
});

Deno.test({
    name: "the image names the trust module in agent's NSS store, after it checked the module's library in the build container",
    ignore: !hasAnsible,
    async fn() {
        const f = await fixture({ pool: "btrfs" });
        try {
            const result = await f.run();
            assert(result.ok, result.output);
            const calls = f.calls();
            const check = calls.findIndex((call) => call[0] === "exec" && call.includes("orbit-instance-build") && call.includes("dpkg-query"));
            assertEquals(calls[check].slice(-4), ["dpkg-query", "--show", "--showformat=${Version}", "libp11-kit0"]);
            const store = calls.findIndex((call) => call[0] === "exec" && call.includes("install") && call.includes("/home/agent/.pki/nssdb"));
            assertEquals(calls[store].slice(calls[store].indexOf("install")), ["install", "-d", "-o", "2750", "-g", "2750", "-m", "0700", ...browserTrust.directories]);
            const push = calls.findIndex((call) => call[0] === "file" && call.at(-1) === `orbit-instance-build${browserTrust.path}`);
            assertEquals(calls[push], ["file", "push", "--project", "orbit-instances", "--uid", "2750", "--gid", "2750", "--mode", "0600", "-",
                `orbit-instance-build${browserTrust.path}`]);
            assertEquals(f.state().files[`orbit-instance-build${browserTrust.path}`].content, browserTrust.entry);
            const publish = calls.findIndex((call) => call.includes("publish") && call.includes("orbit-instance-build"));
            assert(check < store && store < push && push < publish, JSON.stringify([check, store, push, publish]));
        } finally {
            f.cleanup();
        }
    },
});

for (const [held, shown] of [["0.25.5-3", "0.25.5-3"], [null, "not installed"]] as const) {
    Deno.test({
        name: `an image whose libp11-kit0 is ${shown} is never published and gets no NSS store`,
        ignore: !hasAnsible,
        async fn() {
            const f = await fixture();
            try {
                const state = f.state();
                state.packages = { "orbit-instance-build": { "libp11-kit0": held } };
                Deno.writeTextFileSync(`${f.folder}/state.json`, JSON.stringify(state));
                const result = await f.run();
                assert(!result.ok);
                assertStringIncludes(result.output.replace(/\s+/g, " "),
                    `instance.browser_trust_mismatch: the image has libp11-kit0 ${shown}; the trust module needs exactly 0.26.2-2`);
                assert(!f.calls().some((call) => call.at(-1)?.endsWith("/.pki/nssdb/pkcs11.txt") || call.includes("/home/agent/.pki")));
                assert(!f.calls().some((c) => c.includes("publish") && c.includes("orbit-instance-build")));
                assertEquals(f.state().instances, []);
            } finally {
                f.cleanup();
            }
        },
    });
}

for (const [pool, temporary] of [["btrfs", "orbit-instance-build"], ["zfs", "orbit-clone-probe-copy"]]) {
    Deno.test({
        name: `${temporary} refuses an inherited unguarded profile NIC before starting`,
        ignore: !hasAnsible,
        async fn() {
            const f = pool === "zfs" ? await fixture({pool}, "system", ["prepare"]) : await fixture({pool}, "system", ["prepare", "normal", "nested", "finish"]);
            try {
                const state = f.state();
                state.projects.push({name: "orbit-instances", config: {"features.networks": "false", "features.profiles": "true", "features.images": "true"}});
                state.profiles["orbit-instances"] = {config: {}, devices: {eth1: {type: "nic", network: "orbitinst0"}}};
                Deno.writeTextFileSync(`${f.folder}/state.json`, JSON.stringify(state));

                const result = await f.run();

                assert(!result.ok, result.output);
                assertStringIncludes(result.output, "instance.container_network_unsafe");
                assert(f.state().profiles["orbit-instances"].devices.eth0);
                assert(f.state().profiles["orbit-instances"].devices.eth1);
                assert(f.calls().some((call) => call.includes(temporary) && call.includes(temporary === "orbit-instance-build" ? "init" : "copy")));
                assert(!f.calls().some((call) => call.includes("start") && call.includes(temporary)));
                assert(!f.state().instances.some((row: {name: string}) => ["orbit-instance-build", "orbit-clone-probe", "orbit-clone-probe-copy"].includes(row.name)));
            } finally { f.cleanup(); }
        },
    });
}

Deno.test({
    name: "prepared publication clears inherited stock build ownership",
    ignore: !hasAnsible,
    async fn() {
        const f = await fixture();
        try {
            const result = await f.run();
            assert(result.ok, result.output);
            const state = f.state();
            const stock = state.images.find((
                image: { aliases: { name: string }[] },
            ) => image.aliases.some((alias) =>
                alias.name === f.instances.stock
            ));
            const prepared = state.images.find((
                image: { aliases: { name: string }[] },
            ) => image.aliases.some((alias) =>
                alias.name === "orbit-instance"
            ));
            assertEquals(
                stock.properties["user.orbit.stock-build"],
                f.instances.stock,
            );
            assertEquals(prepared.properties["user.orbit.stock-build"], "");
            assertEquals(state.instances, []);
            assertEquals(capture(f), boundaries["zfs-finish"]);
        } finally {
            f.cleanup();
        }
    },
});

function assertLocalEffects(f: Awaited<ReturnType<typeof fixture>>, before: number) {
    const targets = Deno.readTextFileSync(`${f.folder}/targets`).trim().split("\n").map((line) => JSON.parse(line)).slice(before);
    const effects = targets.filter((target) => target.args.some((arg: string) =>
        ["image", "init", "publish", "copy", "start", "stop", "delete", "exec", "file"].includes(arg)));
    assert(effects.length > 0);
    assert(effects.every((target) => !target.remote && target.configRemote === "local" && target.socket === `${f.folder}/unix.socket`));
}
Deno.test({
    name: "a prepared-image replacement rechecks the local socket despite the default remote",
    ignore: !hasAnsible,
    async fn() {
        const f = await fixture({}, "finish", ["prepare", "normal", "nested", "finish"]);
        try {
            const remote = f.state();
            Deno.writeTextFileSync(`${f.folder}/remote-state.json`, JSON.stringify(remote));
            Deno.writeTextFileSync(`${f.folder}/state.json`, JSON.stringify({ ...remote, default_remote: true }));
            const before = f.calls().length;
            f.write({ ...f.instances, image: { ...f.instances.image, alias: "orbit-instance-bbbbbbbbbbbb" } });
            const result = await f.run(); assert(result.ok, result.output);
            assertEquals(JSON.parse(Deno.readTextFileSync(`${f.folder}/remote-state.json`)), remote);
            assert(f.state().images.some((i: { aliases: { name: string }[] }) => i.aliases.some((a) => a.name === "orbit-instance-bbbbbbbbbbbb")));
            assertLocalEffects(f, before);
            assertEquals(capture(f), boundaries["zfs-remote-replaced"]);
        } finally { f.cleanup(); }
    },
});
Deno.test({
    name: "a failed replacement cleans up through the rechecked local socket and leaves the default remote intact",
    ignore: !hasAnsible,
    async fn() {
        const f = await fixture({}, "remote-replaced", ["prepare", "normal", "nested", "finish"]);
        try {
            const remote = JSON.parse(Deno.readTextFileSync(`${f.folder}/remote-state.json`));
            Deno.writeTextFileSync(`${f.folder}/state.json`, JSON.stringify({ ...f.state(), sudo_paths: "user:ubuntu" }));
            f.write({ ...f.instances, image: { ...f.instances.image, alias: "orbit-instance-cccccccccccc" } });
            const before = f.calls().length;
            const result = await f.run(); assert(!result.ok, result.output);
            assertEquals(f.state().instances, []);
            assertEquals(JSON.parse(Deno.readTextFileSync(`${f.folder}/remote-state.json`)), remote);
            assertLocalEffects(f, before);
        } finally { f.cleanup(); }
    },
});

Deno.test({
    name:
        "a prior prepared-image builder is refused by exact name and recipe without deletion",
    ignore: !hasAnsible,
    async fn() {
        const f = await fixture({ pool: "btrfs" });
        try {
            const state = f.state();
            const instances = [{
                name: "orbit-instance-build",
                project: "orbit-instances",
                status: "Stopped",
            }];
            Deno.writeTextFileSync(
                `${f.folder}/state.json`,
                JSON.stringify({ ...state, instances }),
            );
            const result = await f.run();
            assert(!result.ok, result.output);
            assertStringIncludes(result.output, "orbit-instance-build");
            assertStringIncludes(
                result.output,
                "/solutions/incus-shared-image-refresh#operator-cleanup",
            );
            assertEquals(f.state().instances, instances);
            assert(
                !f.calls().some((c) =>
                    c.includes("delete") && c.includes("orbit-instance-build")
                ),
            );
        } finally {
            f.cleanup();
        }
    },
});

Deno.test({
    name: "a Node without the nested-fleet switch runs the exact command lines of the normal image",
    ignore: !hasAnsible,
    async fn() {
        const f = await fixture({ pool: "btrfs" });
        try {
            const result = await f.run();
            assert(result.ok, result.output);
            const calls = JSON.stringify(f.calls()).replaceAll(f.folder, "FIXTURE");
            const digest = Array.from(new Uint8Array(await crypto.subtle.digest("SHA-256", new TextEncoder().encode(calls))))
                .map((byte) => byte.toString(16).padStart(2, "0")).join("");
            // Captured from the tasks at 2a-local 7b9e25ba02, before the nested-fleet image existed, with this same host shape; and
            // again when the image removed its linker cache last and the converge read the existing containers (two calls more), and
            // when the image took the Node's Orbit root CA (one push, and `update-ca-certificates` in the definition's finish: two calls more);
            // and when the build container's init took the NIC address filters (the same 57 calls, its init has two `--device` keys more);
            // and when the image named the trust module in agent's NSS store (the library check, the store's folders and its file: three calls more);
            // and when the normal image's sudo audit required agent's grant (ADR 0268, amendment: the same 60 calls, one audit text changed);
            // and when the app account became the stock `www-data` (ADR 0268, second amendment: the same 60 calls, the setup script and the audit changed).
            assertEquals([f.calls().length, digest], [61, "3dc671cdc7dca23d2c53f55b6ad345698220c76a3eb8777466b6950b4c8ea484"]);
            const mask = f.calls().findIndex((call) => call.slice(-3).join(" ") === "systemctl mask systemd-networkd-wait-online.service");
            const publish = f.calls().findIndex((call) => call.includes("publish") && call.includes("orbit-instance-build"));
            assert(mask >= 0 && publish > mask);
            assert(f.calls().some((call) => call.includes("exec") && call.at(-1) === "update-ca-certificates"));
            assert(f.calls().some((call) => call.includes("exec") && call.slice(-3).join(" ") === "rm -f /etc/ld.so.cache"));
            assert(f.calls().some((call) => call[0] === "query" && call.at(-1) === "/1.0/instances?all-projects=true&recursion=1"));
            assertEquals(f.state().images.flatMap((image: {project: string; aliases: {name: string}[]}) =>
                image.aliases.map((alias) => `${image.project}/${alias.name}`)).filter((name: string) => name.includes("orbit-instance-nested")), []);
            assertEquals(capture(f), boundaries["btrfs-finish"]);
        } finally {
            f.cleanup();
        }
    },
});

const aliasesOf = (state: {images: {project: string; aliases: {name: string}[]}[]}) =>
    state.images.flatMap((image) => image.aliases.map((alias) => `${image.project}/${alias.name}`));

Deno.test({
    name: "a switched-on Node builds the nested-fleet image in its project from the verified pinned packages",
    ignore: !hasAnsible,
    async fn() {
        const f = await fixture({ pool: "btrfs", nested: true }, "normal", ["nested", "finish"]);
        try {
            const result = await f.run();
            assert(result.ok, result.output);
            const aliases = aliasesOf(f.state());
            for (const alias of ["orbit-instances/orbit-instance", "orbit-instances/orbit-instance-aaaaaaaaaaaa",
                "orbit-instances-nested/orbit-instance-nested", "orbit-instances-nested/orbit-instance-nested-aaaaaaaaaaaa"]) {
                assert(aliases.includes(alias), JSON.stringify(aliases));
            }
            const nested = f.calls().filter((call) => call.includes("orbit-instances-nested"));
            const exec = (words: string[]) => nested.filter((call) => call[0] === "exec" && words.every((word) => call.includes(word)));
            assertEquals(nested.find((call) => call.includes("init") && call.includes("orbit-instance-build")),
                ["--project", "orbit-instances-nested", "init", "ubuntu-26.04-instance-stock", "orbit-instance-build",
                    // Its fixed address takes the address filters of an Instance NIC.
                    "--config", "security.idmap.isolated=true", "--device", "eth0,ipv4.address=10.253.0.254",
                    "--device", "eth0,security.ipv4_filtering=true", "--device", "eth0,security.mac_filtering=true"]);
            assertEquals(exec(["apt-get", "install"]).map((call) => call.slice(call.indexOf("--yes"))), [
                ["--yes", "--no-install-recommends", "--", "acl", "git", "nftables", "wireguard-tools", "sqlite3", "sudo"],
                ["--yes", "--no-install-recommends", "--", "/tmp/incus-base.deb", "/tmp/incus-client.deb"],
            ]);
            // The service block is in place for the package scripts only, and gone before the image is published.
            const order = nested.map((call) => call.join(" "));
            const blocked = order.findIndex((line) => line.endsWith("--mode 0755 - orbit-instance-build/usr/sbin/policy-rc.d"));
            const installed = order.findIndex((line) => line.includes("/tmp/incus-base.deb") && line.includes("apt-get"));
            const unblocked = order.findIndex((line) => line.includes("rm -- /usr/sbin/policy-rc.d /tmp/incus-base.deb /tmp/incus-client.deb"));
            const published = order.findIndex((line) => line.includes("publish orbit-instance-build"));
            assert(blocked >= 0 && blocked < installed && installed < unblocked && unblocked < published, order.join("\n"));
            for (const pin of f.instances.nested!.image.incus) {
                assertEquals(Deno.readTextFileSync(`${f.folder}/debs/${pin.name}_${pin.sha256}.deb`), `fixture ${pin.name}`);
                assert(nested.some((call) => call.join(" ") ===
                    `file push --project orbit-instances-nested ${f.folder}/debs/${pin.name}_${pin.sha256}.deb orbit-instance-build/tmp/${pin.name}.deb`));
            }
            assertEquals(f.state().files["orbit-instance-build/usr/sbin/policy-rc.d"], { content: "#!/bin/sh\nexit 101\n", mode: "0755", uid: "0", gid: "0" });
            assertEquals(f.state().files["orbit-instance-build/etc/sudoers.d/orbit-agent"],
                { content: "agent ALL=(ALL:ALL) NOPASSWD: ALL\n", mode: "0440", uid: "0", gid: "0" });
            const audit = exec(["sh"]).find((call) => call.at(-1)!.includes("getent passwd ubuntu"))!.at(-1)!;
            for (const check of ["/etc/sudoers.d/orbit-agent", "incus-admin:[^:]*:[0-9]*:agent", "visudo -cqf", "runuser -u agent -- sudo -n true",
                "runuser -u www-data -- sudo -n true 2>/dev/null && echo www-data:sudo", "echo orbit:ids", "echo work:gid"]) {
                assertStringIncludes(audit, check);
            }
            // The normal build audits the same grant (ADR 0268, amendment), and that it has no `incus-admin` group.
            const normalAudit = f.calls().filter((call) => call.includes("orbit-instances") && call[0] === "exec" && call.at(-1)!.includes("getent passwd ubuntu"));
            assertEquals(normalAudit.length, 1);
            for (const check of ["/etc/sudoers.d/orbit-agent", "visudo -cqf", "runuser -u agent -- sudo -n true",
                "runuser -u www-data -- sudo -n true 2>/dev/null && echo www-data:sudo", "getent group incus-admin >/dev/null && echo incus-admin:unexpected",
                "getent passwd orbit >/dev/null && echo user:orbit"]) {
                assertStringIncludes(normalAudit[0].at(-1)!, check);
            }
            assert(!normalAudit[0].at(-1)!.includes("incus-admin:[^:]*:[0-9]*:agent"));
            assertEquals(nestedRecord(f.folder), null);
            assertEquals(capture(f), boundaries["nested-finish"]);
        } finally {
            f.cleanup();
        }
    },
});

/** The record a failed nested-fleet build leaves on the Node; a nested-fleet create reads it (instance-container-phase.yml). */
const nestedRecord = (folder: string) => {
    try {
        return JSON.parse(Deno.readTextFileSync(`${folder}/nested-image.json`));
    } catch (error) {
        if (error instanceof Deno.errors.NotFound) return null;
        throw error;
    }
};

// Two different failing tasks of the nested build: the pinned package fetch, and the sudo audit of the built image.
// The first also proves that a later good converge clears the record; one repair run keeps the second case within its lane.
const nestedFailures: [string, string, boolean, (f: Awaited<ReturnType<typeof fixture>>) => void][] = [
    ["a wrong pinned digest", "Fetch and verify pinned artifact", true, (f) => {
        const broken = structuredClone(f.instances);
        broken.nested!.image.incus[1].sha256 = "b".repeat(64);
        f.write(broken);
    }],
    ["a sudo path in the nested-fleet image", "Require the image's accounts and its one sudo path", false, (f) => {
        const state = f.state();
        state.sudo_paths_by_project = { "orbit-instances-nested": "agent:syntax" };
        Deno.writeTextFileSync(`${f.folder}/state.json`, JSON.stringify(state));
    }],
];

for (const [failure, task, repair, breakIt] of nestedFailures) {
    Deno.test({
        name: `${failure} fails only the nested-fleet image: the role succeeds and records the failed task`,
        ignore: !hasAnsible,
        async fn() {
            const f = await fixture({ pool: "btrfs", nested: true }, "normal", ["nested", "finish"]);
            try {
                breakIt(f);
                const result = await f.run();
                assert(result.ok, result.output.slice(-6000));
                // The normal part is complete: its image and stable alias, and the end checks ran after the nested build.
                const aliases = aliasesOf(f.state());
                for (const alias of ["orbit-instances/orbit-instance", "orbit-instances/orbit-instance-aaaaaaaaaaaa"]) {
                    assert(aliases.includes(alias), JSON.stringify(aliases));
                }
                assertStringIncludes(result.output, "TASK [Require a healthy bridge endpoint refresh]");
                assertEquals(aliases.filter((alias) => alias.startsWith("orbit-instances-nested/orbit-instance-nested")), []);
                assert(!f.calls().some((call) => call.includes("publish") && call.includes("orbit-instances-nested") && call.includes("orbit-instance-build")));
                assertEquals(f.state().instances, []);
                assertEquals(nestedRecord(f.folder),
                    { error: "nested image build failed", alias: "orbit-instance-nested-aaaaaaaaaaaa", task });
                assertStringIncludes(result.output, `nested image build failed: ${task}`);
                if (repair) assertEquals(capture(f), boundaries["nested-bad-digest"]);
            } finally {
                f.cleanup();
            }
        },
    });
}

Deno.test({
    name: "a good nested-fleet image build after a failed digest publishes the image and clears the record",
    ignore: !hasAnsible,
    async fn() {
        const f = await fixture(options("nested"), "bad-digest", ["nested", "finish"]);
        try {
            const repaired = await f.run(); assert(repaired.ok, repaired.output);
            assert(aliasesOf(f.state()).includes("orbit-instances-nested/orbit-instance-nested-aaaaaaaaaaaa"));
            assertEquals(nestedRecord(f.folder), null);
        } finally { f.cleanup(); }
    },
});

Deno.test({
    name: "a failed normal image build on a switched-on Node still fails the role and builds no nested-fleet image",
    ignore: !hasAnsible,
    async fn() {
        const f = await fixture({ pool: "btrfs", nested: true });
        try {
            const state = f.state();
            state.sudo_paths_by_project = { "orbit-instances": "user:ubuntu" };
            Deno.writeTextFileSync(`${f.folder}/state.json`, JSON.stringify(state));
            const result = await f.run();
            assert(!result.ok, result.output);
            assertStringIncludes(result.output, "the image's accounts or sudo paths are wrong: user:ubuntu");
            assertEquals(aliasesOf(f.state()).filter((alias) => alias.split("/")[1].startsWith("orbit-instance")), []);
            assert(!f.calls().some((call) => call.includes("orbit-instances-nested") && call.includes("orbit-instance-build")));
            assertEquals(nestedRecord(f.folder), null);
        } finally {
            f.cleanup();
        }
    },
});

Deno.test({
    name: "a hosting intent without the nested-fleet image builds only the normal image",
    ignore: !hasAnsible,
    async fn() {
        const f = await fixture({ pool: "btrfs", nested: true });
        try {
            f.write({ ...f.instances, nested: { project: f.instances.nested!.project } });
            const result = await f.run();
            assert(result.ok, result.output);
            assertEquals(aliasesOf(f.state()).filter((alias) => alias.includes("orbit-instance-nested")), []);
            // The hosting change still prepares the nested project; no image build runs there.
            assert(!f.calls().some((call) => call.includes("orbit-instances-nested") && call.includes("orbit-instance-build")));
        } finally {
            f.cleanup();
        }
    },
});

Deno.test("cached Instance images get the network wait mask before the container starts", () => {
    type Task = { name?: string; tags?: string[]; "ansible.builtin.command"?: { argv: string } };
    const tasks = parse(Deno.readTextFileSync(new URL("../ansible/tasks/instance-container-phase.yml", import.meta.url))) as Task[];
    const boot = tasks.findIndex((task) => task.name === "Start the container");
    assert(boot > 0);
    const mask = tasks[boot - 1];
    assertEquals(mask.tags, ["container", "clone", "start"]);
    assert(mask["ansible.builtin.command"]?.argv.includes("/etc/systemd/system/systemd-networkd-wait-online.service', '/dev/null'"));
});

// The shipped audit texts of both images, run by a real shell against stand-ins for the image's commands and its sudoers.d.
const auditVars = (() => {
    type Task = { name?: string; block?: Task[]; vars?: Record<string, string> };
    const tasks = parse(Deno.readTextFileSync(new URL("../ansible/tasks/instance-image.yml", import.meta.url))) as Task[];
    const all = (list: Task[]): Task[] => list.flatMap((task) => [task, ...all(task.block ?? [])]);
    return all(tasks).find((task) => task.name === "Read the accounts and the sudo paths of the image")!.vars!;
})();
const nestedAudit = auditVars.image_audit + auditVars.image_nested_audit;
const normalAudit = auditVars.image_audit + auditVars.image_normal_audit;
/** A nested-fleet image's own accounts: `orbit` (1000) and `work` (2760) beside `www-data`. */
const nested = { users: "agent orbit www-data", groups: "agent orbit work www-data", orbit: "1000", work: "2760", appGroups: "www-data work" };

// The image's accounts: `app` is `www-data`'s `uid:gid` or "" when it is missing; `orbit` is `orbit`'s uid; `users` and `groups` are the
// names that `getent` finds, and `work` is the gid it prints for the group `work`.
const runAudit = (audit: string, {
    visudo = 'echo "$2: parsed OK"',
    incusAdmin = true,
    grant = "agent ALL=(ALL:ALL) NOPASSWD: ALL\n",
    webSudo = false,
    app = "33:33",
    agentGroups = "agent www-data",
    users = "agent www-data",
    groups = "agent www-data",
    orbit = "",
    work = "",
    appGroups = "www-data",
} = {}) => {
    const folder = Deno.makeTempDirSync();
    try {
        Deno.mkdirSync(`${folder}/bin`);
        Deno.mkdirSync(`${folder}/sudoers.d`);
        Deno.writeTextFileSync(`${folder}/sudoers.d/README`, "");
        if (grant !== "") Deno.writeTextFileSync(`${folder}/sudoers.d/orbit-agent`, grant);
        const stubs: Record<string, string> = {
            // `sudo` and `admin` exist without members.
            getent: (incusAdmin ? '[ "$1 $2" = "group incus-admin" ] && echo incus-admin:x:994:agent && exit 0; ' : "") +
                '[ "$1 $2" = "group incus-admin" ] && exit 2; [ "$1 $2 $3" = "group sudo admin" ] && exit 0; ' +
                `[ "$1 $2" = "group work" ] && [ -n '${work}' ] && echo 'work:x:${work}:' && exit 0; ` +
                `case " $([ "$1" = passwd ] && echo '${users}' || echo '${groups}') " in *" $2 "*) exit 0;; esac; exit 2`,
            id: `case "$1 $2" in "-u www-data") [ -n '${app}' ] && echo '${app.split(":")[0]}';; ` +
                `"-g www-data") [ -n '${app}' ] && echo '${app.split(":")[1] ?? ""}';; "-u orbit") [ -n '${orbit}' ] && echo '${orbit}';; ` +
                `"-nG agent") echo '${agentGroups}';; "-nG www-data") echo '${appGroups}';; *) exit 1;; esac`,
            runuser: webSudo ? "true" : '[ "$2" = agent ]',
            visudo,
        };
        for (const [name, body] of Object.entries(stubs)) {
            Deno.writeTextFileSync(`${folder}/bin/${name}`, `#!/bin/sh\n${body}\n`, { mode: 0o755 });
        }
        const output = new Deno.Command("sh", {
            args: ["-c", audit.replaceAll("/etc/sudoers.d", `${folder}/sudoers.d`)],
            env: { PATH: `${folder}/bin:/usr/bin:/bin` },
            stdout: "piped",
            stderr: "null",
        }).outputSync();
        assert(output.success);
        return new TextDecoder().decode(output.stdout);
    } finally {
        Deno.removeSync(folder, { recursive: true });
    }
};

Deno.test({
    name: "the normal image's audit requires agent's one grant, no sudo for www-data and no incus-admin group",
    fn() {
        assertEquals(runAudit(normalAudit, { incusAdmin: false }), "");
        assertEquals(runAudit(normalAudit, { incusAdmin: true }), "incus-admin:unexpected\n");
        assertEquals(runAudit(normalAudit, { incusAdmin: false, grant: "" }), "agent:grant\n");
        assertEquals(runAudit(normalAudit, { incusAdmin: false, grant: "agent ALL=(ALL:ALL) ALL\n" }), "agent:grant\n");
        assertEquals(runAudit(normalAudit, { incusAdmin: false, webSudo: true }), "www-data:sudo\n");
        // The nested-fleet image keeps its incus-admin check on top of the same grant.
        assertEquals(runAudit(nestedAudit, nested), "");
        assertEquals(runAudit(nestedAudit, { ...nested, incusAdmin: false }), "incus-admin:unexpected\n");
    },
});

Deno.test({
    name: "the image's audit requires www-data as 33:33 with agent in its group; only the nested-fleet image keeps orbit 1000 and work 2760",
    fn() {
        // ADR 0268, second amendment: the app account is the stock `www-data`. A normal image has no `orbit`, `work` or gid 1000.
        assertEquals(runAudit(normalAudit, { incusAdmin: false }), "");
        assertEquals(runAudit(normalAudit, { incusAdmin: false, agentGroups: "agent work", users: "agent orbit www-data",
            groups: "agent orbit work 1000 www-data" }), "agent:group\nuser:orbit\ngroup:orbit\ngroup:work\ngroup:1000\n");
        assertEquals(runAudit(normalAudit, { incusAdmin: false, app: "1000:2760" }), "www-data:ids\n");
        // The nested-fleet image keeps `orbit` (1000) and `work` (2760) for its inner fleet, and `agent` is in `www-data` there too.
        assertEquals(runAudit(nestedAudit, nested), "");
        assertEquals(runAudit(nestedAudit, { ...nested, orbit: "", work: "" }), "orbit:ids\nwork:gid\n");
        assertEquals(runAudit(nestedAudit, { ...nested, agentGroups: "agent work incus-admin" }), "agent:group\n");
        // There `www-data` is in `work`, the workspace's group, so the app opens the workspace.
        assertEquals(runAudit(nestedAudit, { ...nested, appGroups: "www-data" }), "www-data:work\n");
    },
});

const runNestedAudit = (visudo: string) => runAudit(nestedAudit, { ...nested, visudo });

Deno.test({
    name: "the nested-fleet audit judges visudo by its exit code, not by what it prints",
    fn() {
        // visudo-rs ignores -q and reports a clean file on stdout.
        assertEquals(runNestedAudit('echo "$2: parsed OK"'), "");
        assertEquals(runNestedAudit('echo "$2: parsed OK"; exit 1'), "agent:syntax\n");
    },
});
