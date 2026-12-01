import { assertEquals } from "jsr:@std/assert@1.0.19";
import { containerFailure, createResult, defaultContainerFailure, fleetFailure } from "./result.ts";
import { vpInstallSteps } from "../instance-vp-command/steps.ts";
const intent = {
    instance_id: 7,
    setup_steps: [{ index: 0, name: "install" }, { index: 1, name: "migrate" }],
};
const commit = "a".repeat(40);
const phases: Parameters<typeof createResult>[1] = {
    checkout: {
        status: "succeeded",
        outputs: { stdout: `ok: [node] => {\n    "msg": "orbit-commit=${commit}"\n}\n` },
    },
    database: "skipped",
    setup: "succeeded",
    processes: ["succeeded"],
    route: "skipped",
};
Deno.test("create returns only the commit when every step finished", () => {
    assertEquals(JSON.parse(createResult(intent, phases).stdout), {
        instance_id: 7,
        ready: true,
        name_converted_from: null,
        commit,
    });
});
Deno.test("create names the first unfinished phase", () => {
    const failed = (changes: Partial<typeof phases>) =>
        JSON.parse(createResult(intent, { ...phases, ...changes }).stdout);
    assertEquals(
        failed({ checkout: { status: "failed", outputs: { stdout: "" } } })
            .failed_step,
        "checkout",
    );
    // A checkout that ends without printing its commit did not finish.
    const silent = failed({ checkout: { status: "succeeded", outputs: { stdout: "" } } });
    assertEquals([silent.failed_step, silent.error_code], [
        "checkout",
        "instance.create_checkout_failed",
    ]);
    assertEquals(failed({ checkout: null }).failed_step, "checkout");
    const setup = failed({ setup: "failed" });
    assertEquals([setup.failed_step, setup.error_code], [
        "setup",
        "instance.setup_step_failed",
    ]);
    assertEquals(failed({ processes: ["failed"] }).failed_step, "processes");
});
Deno.test("a Project without setup steps runs no setup phase", () => {
    const none = { ...intent, setup_steps: [] };
    assertEquals(
        JSON.parse(createResult(none, { ...phases, setup: "skipped" }).stdout)
            .ready,
        true,
    );
    assertEquals(
        JSON.parse(createResult(intent, { ...phases, setup: "skipped" }).stdout)
            .failed_step,
        "setup",
    );
});
Deno.test("a web-serving create needs its Route; a Project without one skips it", () => {
    const routed = { ...intent, route: { route_id: 9 } };
    assertEquals(
        JSON.parse(
            createResult(routed, { ...phases, route: "succeeded" }).stdout,
        ).ready,
        true,
    );
    const failed = JSON.parse(
        createResult(routed, { ...phases, route: "failed" }).stdout,
    );
    assertEquals([failed.ready, failed.failed_step, failed.error_code], [
        false,
        "route",
        "instance.create_route_failed",
    ]);
    assertEquals(JSON.parse(createResult(intent, phases).stdout).ready, true);
});
Deno.test("an already active create reports ready without step evidence", () => {
    const result = createResult({ instance_id: 7, already_active: true }, {
        ...phases,
        setup: "skipped",
    });
    assertEquals(JSON.parse(result.stdout), {
        ready: true,
        instance_id: 7,
        already_active: true,
    });
});
Deno.test("VP preparation uses stock CLI environment installation and discrete official SSH effects", () => {
    const steps = vpInstallSteps("vp", "inputs.intent");
    const install = steps.find((step) => step.name === "vp-install")!;
    const task = install.task as {
        behaviorType: string;
        methodName: string;
        inputs: { argv: unknown[] };
    };
    assertEquals(task.behaviorType, "@swamp/ssh");
    assertEquals(task.methodName, "exec");
    assertEquals(task.inputs.argv.slice(3, 5), ["env", "install"]);
    assertEquals(
        steps.every((step) =>
            (step.labels as { role?: unknown } | undefined)?.role === "swamp"
        ),
        true,
    );
});
Deno.test("a create that copies the default database needs that copy; others skip it", () => {
    const copy = {
        ...intent,
        database: {
            sqlite: { target: "/srv/apps/p/blog/database/database.sqlite" },
        },
    };
    const failed = JSON.parse(
        createResult(copy, { ...phases, database: "failed" }).stdout,
    );
    assertEquals([failed.ready, failed.failed_step, failed.error_code], [
        false,
        "database",
        "instance.create_database_failed",
    ]);
    assertEquals(
        JSON.parse(
            createResult(copy, { ...phases, database: "succeeded" }).stdout,
        ).ready,
        true,
    );
    assertEquals(JSON.parse(createResult(intent, phases).stdout).ready, true);
});
Deno.test("a Route certificate that failed is the Route's failure, not the setup it skipped", () => {
    const routed = { ...intent, route: { route_id: 9 } };
    const failed = JSON.parse(
        createResult(routed, {
            ...phases,
            setup: "skipped",
            processes: ["skipped"],
            route: "skipped",
            certificates: ["failed", "skipped"],
        }).stdout,
    );
    assertEquals([failed.ready, failed.failed_step, failed.error_code], [
        false,
        "route",
        "instance.create_route_failed",
    ]);
});
Deno.test("a failed setup wins over the Route it skipped", () => {
    const routed = { ...intent, route: { route_id: 9 } };
    const failed = JSON.parse(
        createResult(routed, {
            ...phases,
            setup: "failed",
            processes: ["skipped"],
            route: "skipped",
            certificates: ["succeeded", "succeeded"],
        }).stdout,
    );
    assertEquals([failed.failed_step, failed.error_code], [
        "setup",
        "instance.setup_step_failed",
    ]);
    assertEquals(
        JSON.parse(
            createResult(routed, {
                ...phases,
                route: "succeeded",
                certificates: ["succeeded", "succeeded"],
            }).stdout,
        ).ready,
        true,
    );
});
Deno.test("the Route is not finished until every certificate step succeeded", () => {
    const routed = { ...intent, route: { route_id: 9 } };
    for (const certificates of [["succeeded", "skipped"], ["failed"], []]) {
        const result = JSON.parse(
            createResult(routed, { ...phases, route: "succeeded", certificates })
                .stdout,
        );
        assertEquals(result.ready, certificates.length === 0);
    }
});
Deno.test("a container default takes its commit from the workspace and finishes after the seed snapshot", () => {
    const advisory = JSON.parse(createResult({...intent, container: {clone: null}}, {...phases,
        container: {launch: "succeeded", workspace: phases.checkout, deploy: [], processes: "succeeded", seed: "succeeded"}}).stdout);
    assertEquals(advisory.node_pin, {status: "not_prepared", reason: "container_from_stock_image"});
    assertEquals(advisory.ready, true);
    const container: NonNullable<Parameters<typeof createResult>[1]["container"]> = {
        launch: "succeeded",
        workspace: { status: "succeeded", outputs: { stdout: `"msg": "orbit-commit=${commit}"` } },
        deploy: ["succeeded", "succeeded"],
        processes: "succeeded",
        seed: "succeeded",
    };
    const base = { ...phases, checkout: { status: "skipped" }, setup: "skipped", processes: [], container };
    const create = (changes: Partial<typeof container>) =>
        JSON.parse(createResult({ ...intent, setup_steps: [], route: { route_id: 1 } }, {
            ...base,
            route: "succeeded",
            container: { ...container, ...changes },
        }).stdout);
    assertEquals(create({}), { instance_id: 7, ready: true, name_converted_from: null, commit, node_pin: {status: "not_prepared", reason: "container_from_stock_image"} });
    assertEquals([create({ deploy: ["succeeded", "failed"] }).failed_step, create({ deploy: ["succeeded", "failed"] }).error_code], [
        "deploy",
        "instance.create_deploy_failed",
    ]);
    assertEquals(create({ seed: "failed" }).failed_step, "seed");
    // A workspace that printed no commit did not finish, even when the steps after it were skipped.
    assertEquals(create({ workspace: { status: "succeeded", outputs: { stdout: "" } }, deploy: [], processes: "skipped", seed: "skipped" }).failed_step, "workspace");
    assertEquals(create({ launch: "failed", workspace: null, deploy: [], processes: "skipped", seed: "skipped" }).failed_step, "container");
});
Deno.test("a clone's result carries the seconds of each part of its phases, names and numbers only", () => {
    const step = (stdout: string) => ({ status: "succeeded", outputs: { stdout } });
    const result = (container: Record<string, unknown>, observed: Record<string, string> = {}) =>
        JSON.parse(createResult({ ...intent, setup_steps: [], container: { clone: { source: "instance-1" } } }, {
            ...phases, checkout: { status: "skipped" }, setup: "skipped", processes: [], route: "skipped",
            container: { launch: "succeeded", workspace: step(`orbit-commit=${commit}\n`), deploy: [], processes: "succeeded", seed: "skipped",
                t3: "succeeded", register: "succeeded", server: null, ...container },
            ...observed,
        }).stdout);
    const launched = step('orbit-mail=unchanged\n{"phase":"container","changed":true,"timings":{"acl":0.01,"copy":0.4,"firewall":1.2,"Bad Name":3,"start":"x"}}\n');
    const checkout = step(`orbit-commit=${commit}\n{"phase":"checkout","changes":[],"timings":{"guest":0.6}}\n`);
    // The T3 step prints the checkout's lines, then its own line with the sessions check's seconds.
    const t3 = `${checkout.outputs.stdout}{"phase":"t3","ready_at":"2026-11-14T12:48:42.202Z","checked_at":"2026-11-14T12:48:43.033Z","timings":{"agent":0.5,"t3":4.1,"sessions":0.2}}`;
    assertEquals(result({ mail: launched, workspace: step(t3) }, { t3_observation: t3 }).timings,
        { container: { acl: 0.01, copy: 0.4, firewall: 1.2 }, checkout: { guest: 0.6 }, t3: { agent: 0.5, t3: 4.1, sessions: 0.2 } });
    // A phase that printed no timings (a release before them), or failed, gives none; no phase at all gives no `timings`.
    assertEquals(result({ mail: launched, workspace: { status: "failed", outputs: { stdout: checkout.outputs.stdout } } }).timings,
        { container: { acl: 0.01, copy: 0.4, firewall: 1.2 } });
    assertEquals("timings" in result({ mail: step('{"phase":"container","changed":true}') }), false);
});
Deno.test("a clone finishes only with its registered T3 server, which the receipt carries; it has no deploy step or seed", () => {
    const server = JSON.stringify({
        environment_id: "env-9",
        server_version: "0.1.7",
        expires_at: "2026-12-10T10:00:00.000Z",
        gateway_session: { vault: "orbit-control-inputs", key: "gateway-key" },
        swamp_session: { vault: "orbit-control-inputs", key: "swamp-key" },
    });
    const container: NonNullable<Parameters<typeof createResult>[1]["container"]> = {
        launch: "succeeded",
        workspace: { status: "succeeded", outputs: { stdout: `"msg": "orbit-commit=${commit}"` } },
        deploy: [],
        processes: "succeeded",
        seed: "skipped",
        t3: "succeeded",
        register: "succeeded",
        server,
    };
    const create = (changes: Partial<typeof container>) =>
        JSON.parse(createResult({ ...intent, setup_steps: [], route: { route_id: 1 }, container: { clone: { source: "instance-1" } } }, {
            ...phases,
            checkout: { status: "skipped" },
            setup: "skipped",
            processes: [],
            route: "succeeded",
            container: { ...container, ...changes },
        }).stdout);
    // The clone's Route is published beside it, and says so; it never decides the create.
    assertEquals(create({}), { instance_id: 7, ready: true, name_converted_from: null, commit, t3: JSON.parse(server), route_publication: "published" });
    // The workspace phase's names of the keys copied from and dropped from the default's .env; a name that is no key does not pass.
    const printed = JSON.stringify({ phase: "checkout", changes: [], environment: { copied: ["S3_BUCKET", "APP_KEY", "bad name=x"], dropped: ["DATABASE_URL"] } });
    assertEquals(create({ workspace: { status: "succeeded", outputs: { stdout: `orbit-commit=${commit}\n${printed}\n` } } }).environment,
        { copied: ["S3_BUCKET", "APP_KEY"], dropped: ["DATABASE_URL"] });
    // The names of copied keys rewritten to the clone's own host pass too; a phase that printed none gives no `rewritten`.
    const rewrote = JSON.stringify({ phase: "checkout", changes: [], environment: { copied: ["VITE_APP_URL"], dropped: [], rewritten: ["VITE_APP_URL", "bad name=x"] } });
    assertEquals(create({ workspace: { status: "succeeded", outputs: { stdout: `orbit-commit=${commit}\n${rewrote}\n` } } }).environment,
        { copied: ["VITE_APP_URL"], dropped: [], rewritten: ["VITE_APP_URL"] });
    // The names of the shared connection's keys pass under `shared`; a name that is no key does not pass.
    const sharing = JSON.stringify({ phase: "checkout", changes: [], environment: { copied: [], dropped: ["DATABASE_URL"], shared: ["FOOD_CATALOG_HOST", "bad name=x"] } });
    assertEquals(create({ workspace: { status: "succeeded", outputs: { stdout: `orbit-commit=${commit}\n${sharing}\n` } } }).environment,
        { copied: [], dropped: ["DATABASE_URL"], shared: ["FOOD_CATALOG_HOST"] });
    // A checkout that printed no names (a create admitted before them) gives no `environment`; the full workspace phase's line is no
    // checkout's.
    assertEquals("environment" in create({ workspace: { status: "succeeded", outputs: { stdout: `orbit-commit=${commit}\n{"phase":"checkout","changes":[]}\n` } } }), false);
    assertEquals("environment" in create({ workspace: { status: "succeeded", outputs: { stdout: `orbit-commit=${commit}\n${printed.replace('"checkout"', '"workspace"')}\n` } } }), false);
    // A task copy's checkout names what its cleaning took from the default's tree: counts and first names, under `workspace_cleaned`.
    const cleaned = JSON.stringify({ phase: "checkout", changes: ["clean"], environment: { copied: [], dropped: [] },
        cleaned: { reset_count: 1, reset: ["phpunit.xml"], removed_count: 3, removed: ["node_modules/", "tests/Wip.php", 7] } });
    assertEquals(create({ workspace: { status: "succeeded", outputs: { stdout: `orbit-commit=${commit}\n${cleaned}\n` } } }).workspace_cleaned,
        { reset_count: 1, reset: ["phpunit.xml"], removed_count: 3, removed: ["node_modules/", "tests/Wip.php"] });
    // A clone that is no task copy prints no `cleaned`, and its result has no `workspace_cleaned`.
    assertEquals("workspace_cleaned" in create({ workspace: { status: "succeeded", outputs: { stdout: `orbit-commit=${commit}\n${printed}\n` } } }), false);
    const failure = (changes: Partial<typeof container>) => [create(changes).failed_step, create(changes).error_code];
    assertEquals(failure({ launch: "failed", workspace: null }), ["clone", "instance.create_clone_failed"]);
    // A proof copy's Node without the hold script: clone-ci-hold printed its refusal, so the copy never started. The code names the cause,
    // and the detail the Node; a hold that ran keeps the clone's own outcome.
    const held = (stdout: string) => JSON.parse(createResult({ ...intent, setup_steps: [], route: { route_id: 1 },
        container: { clone: { source: "instance-1", ci_hold: { places: 3, node: "ci-a" } } } }, {
        ...phases, checkout: { status: "skipped" }, setup: "skipped", processes: [], route: "succeeded",
        container: { ...container, launch: "skipped", workspace: null, t3: "skipped", register: "skipped", server: null,
            ci_hold: { status: "succeeded", outputs: { stdout } } },
    }).stdout);
    const refused = held("orbit-ci-hold=unavailable\n");
    assertEquals([refused.ready, refused.failed_step, refused.error_code], [false, "ci_hold", "instance.ci_hold_unavailable"]);
    assertEquals(refused.detail, "The Node ci-a has no hold script of its ci-runner role. Converge the role on the Node.");
    assertEquals([held("").failed_step, held("").error_code, held("").detail], ["clone", "instance.create_clone_failed", undefined]);
    // The T3 step, whose first part writes the agent's files, has its own code, and the registration after it did not run; the
    // Operation's failure detail names the part (instance.container_agent_failed or instance.container_t3_failed).
    assertEquals(failure({ t3: "failed", register: "skipped", server: null }), ["t3", "instance.t3_unready"]);
    // The part the T3 step left in its t3.json decides the code: the agent part keeps the agent phase's code.
    const part = (t3_part: "agent" | "t3" | null) => {
        const failed = JSON.parse(createResult({ ...intent, setup_steps: [], route: { route_id: 1 }, container: { clone: { source: "instance-1" } } }, {
            ...phases, checkout: { status: "skipped" }, setup: "skipped", processes: [], route: "succeeded", t3_part,
            container: { ...container, t3: "failed", register: "skipped", server: null },
        }).stdout);
        return [failed.failed_step, failed.error_code];
    };
    assertEquals(part("agent"), ["t3", "instance.create_agent_failed"]);
    assertEquals(part("t3"), ["t3", "instance.t3_unready"]);
    assertEquals(part(null), ["t3", "instance.t3_unready"]);
    assertEquals(failure({ register: "failed", server: null }), ["register", "instance.create_register_failed"]);
    // A registration without its receipt is no registration, and a failed create carries no server.
    assertEquals(failure({ server: null }), ["register", "instance.create_register_failed"]);
    assertEquals(create({ t3: "failed", register: "skipped" }).t3, undefined);
    // The create ends at the registration: its completion owns the database, a nested fleet, the Processes and the Route. A clone
    // whose intent names them is ready while their steps are skipped, and whatever those report never fails the create.
    const owned = { ...intent, container: { clone: {} }, server_database: { id: 1 }, server_valkey: { id: 2 }, database: {}, fleet: { guests: {} },
        route: { route_id: 1, leaf_indexes: [0] } };
    for (const [database, route, processes] of [["skipped", "skipped", "skipped"], ["failed", "failed", "failed"]]) {
        const ended = JSON.parse(createResult(owned, { ...phases, database, route, certificates: [route], container: { ...container, processes } }).stdout);
        assertEquals([ended.ready, ended.failed_step, ended.commit], [true, undefined, commit], `${database} ${route} ${processes}`);
    }
});

Deno.test("readiness records only timestamps from the T3 checks and the Route TLS probe", () => {
    const result = JSON.parse(createResult(intent, {
        ...phases,
        // The T3 step's output: the checkout's lines, then T3's line with both times.
        t3_observation: `orbit-commit=${commit}\n{"phase":"checkout","changes":[]}\n` +
            JSON.stringify({ phase: "t3", ready_at: "2026-11-10T20:00:01Z", checked_at: "2026-11-10T20:00:02Z", token: "never copy" }),
        route_observation: {
            "Sign certificate": { finishedAt: "2026-11-10T20:00:09Z" },
            "Probe the site over TLS-0": { target: { finishedAt: "2026-11-10T20:00:03Z", stdout: "never copy" } },
            "Probe the site over TLS-1": { target: { finishedAt: "2026-11-10T20:00:04Z" } },
        },
    }).stdout);
    assertEquals(result.readiness, {
        t3_answers_at: "2026-11-10T20:00:01.000Z",
        sessions_checked_at: "2026-11-10T20:00:02.000Z",
        route_ready_at: "2026-11-10T20:00:04.000Z",
    });
    assertEquals(JSON.stringify(result).includes("never copy"), false);
    assertEquals(JSON.parse(createResult(intent, { ...phases, t3_observation: "broken" }).stdout).readiness.t3_answers_at, null);
});

Deno.test("container mail skips retain their reason and missing mail observations stay advisory", () => {
    const container = {launch: "succeeded", workspace: phases.checkout, deploy: [], processes: "succeeded", seed: "succeeded"};
    const admitted = {...intent, setup_steps: [], route: null, container: {mail: {host: "10.253.0.1", port: 1025}}};
    for (const marker of ["applied", "unchanged", "skipped:mail_port_in_use", "skipped:mail_unit_conflict"]) {
        const result = JSON.parse(createResult(admitted, {...phases, container: {...container,
            mail: {status: "succeeded", outputs: {stdout: 'orbit-mail=' + marker + '\n{"phase":"container","changed":false}'}}}}).stdout);
        assertEquals(result.ready, true);
        assertEquals(result.mail, {status: marker.split(":")[0], ...(marker.includes(":") ? {reason: marker.split(":")[1]} : {}), ports: [1025, 2525]});
    }
    for (const mail of [null, {status: "failed"}, {status: "succeeded", outputs: {stdout: "missing outcome"}}]) {
        const result = JSON.parse(createResult(admitted, {...phases, container: {...container, mail}}).stdout);
        assertEquals(result.ready, true);
        assertEquals(result.failed_step, undefined);
        assertEquals(result.mail, {status: "failed", reason: "instance.mail_update_failed", ports: [1025, 2525]});
        assertEquals(result.warnings, [{code: "instance.mail_update_failed", step: "mail"}]);
    }
});

Deno.test("a container step that did not succeed reports no mail result and no mail warning", () => {
    const admitted = {...intent, setup_steps: [], route: null, container: {mail: {host: "10.253.0.1", port: 1025}}};
    for (const launch of ["failed", "skipped"]) {
        const result = JSON.parse(createResult(admitted, {...phases, container: {mail: launch === "failed" ? {status: "failed"} : null, launch,
            workspace: null, deploy: [], processes: "skipped", seed: "skipped"}}).stdout);
        assertEquals([result.ready, result.failed_step, result.error_code], [false, "container", "instance.create_container_failed"]);
        assertEquals("mail" in result, false);
        assertEquals("warnings" in result, false);
    }
});

Deno.test("a container default whose Project has setup steps and no development deploy steps warns that they were ignored", () => {
    const container = {mail: null, launch: "succeeded", workspace: phases.checkout, deploy: [], processes: "succeeded", seed: "succeeded"};
    const admitted = {...intent, setup_steps: [], route: null, container: {}};
    const warned = JSON.parse(createResult({...admitted, setup_steps_ignored: true}, {...phases, container}).stdout);
    assertEquals(warned.ready, true);
    assertEquals(warned.warnings, [{code: "instance.setup_steps_ignored", step: "setup"}]);
    assertEquals("warnings" in JSON.parse(createResult({...admitted, setup_steps_ignored: false}, {...phases, container}).stdout), false);
});

Deno.test("a default's failed container phase keeps its written refusal and the failed task as its detail", () => {
    const detail = "Refuse an unresolved bridge endpoint: instance.container_endpoint_unresolved";
    assertEquals(defaultContainerFailure({error_code: "instance.container_endpoint_unresolved", detail}),
        {error_code: "instance.container_endpoint_unresolved", detail});
    // The phase's generic code stays the create's own code; its detail still says why.
    assertEquals(defaultContainerFailure({error_code: "instance.container_container_failed", detail: "Start the container: non-zero return code: boom"}),
        {error_code: "instance.container_container_failed", detail: "Start the container: non-zero return code: boom"});
    // A private task's failure keeps its phase code and the task's name.
    assertEquals(defaultContainerFailure({error_code: "instance.container_container_failed", detail: "Write the read token"}),
        {error_code: "instance.container_container_failed", detail: "Write the read token"});
    // What containerFailure keeps stays, now with the detail.
    assertEquals(defaultContainerFailure({error_code: "instance.nested_fleet_image_unavailable", detail: "Refuse: x"}),
        {error_code: "instance.nested_fleet_image_unavailable", detail: "Refuse: x"});
    assertEquals(defaultContainerFailure({error_code: "instance.container_network_unsafe"}), {error_code: "instance.container_network_unsafe"});
    assertEquals(defaultContainerFailure({error_code: "Not A Code", detail: "y"}), null);
    assertEquals(defaultContainerFailure({detail: "no code"}), null);
    assertEquals(defaultContainerFailure(null), null);
    // An oversized detail keeps its head, the task's name, and the end of its stderr, in 4096 characters.
    const long = defaultContainerFailure({error_code: "instance.container_container_failed",
        detail: "Install the packages: non-zero return code: " + "x".repeat(5000) + "the last stderr line"})?.detail as string;
    assertEquals(new TextEncoder().encode(long).length, 4096);
    assertEquals(long.startsWith("Install the packages: non-zero return code: "), true);
    assertEquals(long.endsWith("the last stderr line"), true);
});

Deno.test("an oversized container failure detail stays within 4096 UTF-8 bytes, keeps its task name and never splits a character", () => {
    const lone = /[\ud800-\udbff](?![\udc00-\udfff])|(?<![\ud800-\udbff])[\udc00-\udfff]/;
    for (const [name, unit] of [["accented", "é"], ["emoji", "😀"], ["mixed", "aé😀"]] as const) {
        const raw = "Install the packages: non-zero return code: " + unit.repeat(4096) + "the last line";
        const detail = defaultContainerFailure({error_code: "instance.container_container_failed", detail: raw})?.detail as string;
        const encoded = new TextEncoder().encode(detail);
        assertEquals(encoded.length <= 4096, true, name);
        assertEquals(new TextDecoder("utf-8", {fatal: true}).decode(encoded), detail, name);
        assertEquals(lone.test(detail), false, name);
        assertEquals(detail.startsWith("Install the packages: non-zero return code: "), true, name);
        assertEquals(detail.endsWith("the last line"), true, name);
        // The receipt is JSON the Gateway decodes whole.
        assertEquals(JSON.parse(JSON.stringify({detail})).detail, detail, name);
    }
});

Deno.test("default and clone finish workspace T3 and registration despite bounded mail failure", () => {
    for (const clone of [null, {}]) {
        const admitted = {...intent, setup_steps: [], route: null, container: {clone, mail: {host: "10.253.0.1", port: 1025}}};
        for (const reason of ["instance.host_unavailable", "process.target_inactive", "instance.mail_update_failed"]) {
            const result = JSON.parse(createResult(admitted, {...phases, container: {
                launch: "succeeded", workspace: phases.checkout, deploy: [], processes: "succeeded", seed: "succeeded",
                t3: "succeeded", register: "succeeded", server: '{"server_id":8}',
                mail: {status: "succeeded", outputs: {stdout: "orbit-mail=failed:" + reason}}
            }}).stdout);
            assertEquals(result.ready, true);
            assertEquals(result.commit, commit);
            assertEquals(result.t3, {server_id: 8});
            assertEquals(result.mail, {status: "failed", reason, ports: [1025, 2525]});
            assertEquals(result.warnings, [{code: "instance.mail_update_failed", step: "mail"}]);
        }
    }
});

Deno.test("a Node without the main Mailpit gets no mail warning or failure", () => {
    const admitted = {...intent, setup_steps: [], route: null, container: {mail: null}};
    const result = JSON.parse(createResult(admitted, {...phases, container: {
        launch: "succeeded", workspace: phases.checkout, deploy: [], processes: "succeeded", seed: "succeeded"
    }}).stdout);
    assertEquals(result.ready, true);
    assertEquals(result.mail, undefined);
    assertEquals(result.warnings, undefined);
});
Deno.test("a failed container phase keeps a Node service target refusal and the nested-fleet image refusal, nothing else", () => {
    const target = { error_code: "instance.node_service_target_unreachable", node_service_target: { port: 6379 } };
    assertEquals(containerFailure(target), target);
    assertEquals(containerFailure({ error_code: "instance.nested_fleet_image_unavailable" }),
        { error_code: "instance.nested_fleet_image_unavailable" });
    // A nested-fleet start that refused or failed its Club key keeps that code.
    for (const code of ["instance.nested_club_key_unsafe_transfer", "instance.nested_club_key_not_tmpfs", "instance.nested_club_key_delivery_failed"]) {
        assertEquals(containerFailure({ error_code: code }), { error_code: code });
    }
    // Every other refusal keeps the phase's own code, as on main: a normal create's Operation does not change.
    for (const raw of [{ error_code: "instance.container_network_unsafe" }, { error_code: "instance.default_seed_moved" }, {}, null, "x"]) {
        assertEquals(containerFailure(raw), null);
    }
});

Deno.test("a nested-fleet create carries what its start did with the Club key, from the run, and a normal create never names it", () => {
    const club = {directory: "/run/orbit-club"};
    const container: NonNullable<Parameters<typeof createResult>[1]["container"]> = {
        launch: "succeeded",
        workspace: { status: "succeeded", outputs: { stdout: `"msg": "orbit-commit=${commit}"` } },
        deploy: [], processes: "succeeded", seed: "succeeded",
    };
    const base = { ...phases, checkout: { status: "skipped" }, setup: "skipped", processes: [], container };
    const create = (clubKey: unknown, file: unknown, step?: Parameters<typeof createResult>[1]["club_key_file"]) =>
        JSON.parse(createResult({ ...intent, setup_steps: [], container: { clone: null, club_key: clubKey } },
            { ...base, club_key_file: file, container: { ...container, club_key: step as never } }).stdout);
    assertEquals(create(club, { commit, club_key: "changed" }).club_key, "changed");
    assertEquals(create(club, { commit, club_key: "unchanged" }).club_key, "unchanged");
    assertEquals(create(club, { commit, club_key: "changed_serve_pending" }).club_key, "changed_serve_pending");
    // A start that wrote nothing leaves no word; the Gateway reports `missing`.
    assertEquals(create(club, { commit }).club_key, undefined);
    assertEquals(create(club, null).club_key, undefined);
    assertEquals(create(club, { commit, club_key: "delivered" }).club_key, undefined);
    // A normal default never names it, whatever a file says.
    assertEquals(create(undefined, { commit, club_key: "changed" }).club_key, undefined);

    // A clone takes the word from its own club-key step.
    const server = JSON.stringify({ id: "s" });
    const clone = (step: unknown) => JSON.parse(createResult({ ...intent, setup_steps: [], container: { clone: { t3: {} }, club_key: club } },
        { ...base, container: { ...container, deploy: [], seed: "skipped", t3: "succeeded", register: "succeeded", server,
            club_key: step as never } }).stdout);
    assertEquals(clone({ status: "succeeded", outputs: { stdout: '{"phase": "club-key", "changed": true, "club_key": "changed", "completed_at": "x"}' } }).club_key, "changed");
    assertEquals(clone({ status: "succeeded", outputs: { stdout: '{"phase": "club-key", "changed": true, "club_key": "changed_serve_pending"}' } }).club_key, "changed_serve_pending");
    assertEquals(clone({ status: "succeeded", outputs: { stdout: '{"phase": "club-key", "changed": false, "club_key": "unchanged"}' } }).club_key, "unchanged");
    // Only the script's own word counts, never the change flag.
    assertEquals(clone({ status: "succeeded", outputs: { stdout: '{"phase": "club-key", "changed": true}' } }).club_key, undefined);
    assertEquals(clone(null).club_key, undefined);
    assertEquals(clone({ status: "failed", outputs: { stdout: '{"phase": "club-key", "club_key": "changed"}' } }).club_key, undefined);
    assertEquals(clone({ status: "succeeded", outputs: { stdout: "not json" } }).club_key, undefined);
});

Deno.test("the fleet phase's result file gives its own code, detail and drift lines to the completion's receipt", () => {
    // The run's result file gives the fleet phase's own code, its detail and its drift lines; nothing else passes.
    assertEquals(fleetFailure({ error_code: "instance.container_fleet_resume_failed", detail: "Check Doctor: HTTP 200: {}", commit: null, club_key: "changed" }),
        { error_code: "instance.container_fleet_resume_failed", detail: "Check Doctor: HTTP 200: {}" });
    assertEquals(fleetFailure({ error_code: "instance.container_fleet_drift", fleet_drift: ["nested-gateway config raw.idmap"] }),
        { error_code: "instance.container_fleet_drift", fleet_drift: ["nested-gateway config raw.idmap"] });
    assertEquals(fleetFailure({ error_code: "instance.container_fleet_check_failed", detail: "x".repeat(2000) })?.detail, "x".repeat(1000));
    for (const raw of [{ error_code: "instance.container_network_unsafe" }, { commit: null }, {}, null, "x"]) assertEquals(fleetFailure(raw), null);
});

Deno.test("a clone's Route publication never decides its create: published, failed with the Route warning, or absent without a Route", () => {
    const container = {launch: "succeeded", workspace: phases.checkout, deploy: [], processes: "skipped", seed: "skipped",
        t3: "succeeded", register: "succeeded", server: '{"server_id":8}'};
    const admitted = {...intent, setup_steps: [], route: {leaf_indexes: [0]}, container: {clone: {}, mail: null}};
    const run = (route: string, certificates: string[], intended: Record<string, unknown> = admitted) =>
        JSON.parse(createResult(intended, {...phases, container, route, certificates}).stdout);
    const published = run("succeeded", ["succeeded"]);
    assertEquals([published.ready, published.route_publication, published.warnings, published.failed_step], [true, "published", undefined, undefined]);
    // A failed CSR skips clone-route; a failed clone-route or its probe fails the step. The create still succeeds at the registration.
    for (const [route, certificates] of [["skipped", ["failed"]], ["failed", ["succeeded"]]] as const) {
        const failed = run(route, [...certificates]);
        assertEquals([failed.ready, failed.route_publication, failed.failed_step], [true, "failed", undefined], route);
        assertEquals(failed.warnings, [{code: "instance.create_route_failed", step: "route"}], route);
    }
    // A merge that a Node refused (its mark in the run folder) changed nothing there: deferred to the completion, with no Route warning.
    const deferred = JSON.parse(createResult(admitted, {...phases, container, route: "failed", certificates: ["succeeded"], route_deferred: true}).stdout);
    assertEquals([deferred.ready, deferred.route_publication, deferred.warnings, deferred.failed_step], [true, "deferred", undefined, undefined]);
    // The mark never turns a failed CSR or a published Route into a deferral.
    assertEquals(JSON.parse(createResult(admitted, {...phases, container, route: "skipped", certificates: ["failed"], route_deferred: true}).stdout).route_publication, "failed");
    assertEquals(JSON.parse(createResult(admitted, {...phases, container, route: "succeeded", certificates: ["succeeded"], route_deferred: true}).stdout).route_publication, "published");
    // A clone whose admission found the Route Nodes held carries no `route`; neither does a Project without one.
    assertEquals(run("skipped", [], {...admitted, route: null}).route_publication, undefined);
    // A default container create keeps its Route as a phase of the create.
    const fallen = JSON.parse(createResult({...admitted, container: {mail: null}}, {...phases, container: {...container, processes: "succeeded", seed: "succeeded"},
        route: "failed", certificates: ["succeeded"]}).stdout);
    assertEquals([fallen.ready, fallen.failed_step, fallen.route_publication], [false, "route", undefined]);
});

Deno.test("a ready create's finish removes its run folder; a failed create keeps it for the container stop and the cleanup step", async () => {
    const { behavior } = await import("./assets.ts");
    const run = async (ready: boolean) => {
        const folder = await Deno.makeTempDir({ prefix: "orbit-ansible-" });
        // The checked T3 sessions wait in the run folder until it goes.
        await Deno.writeTextFile(`${folder}/t3.json`, '{"gateway":{"token":"never kept"}}');
        try {
            const checkout = ready ? { status: "succeeded", outputs: { stdout: `orbit-commit=${commit}` } } : { status: "failed", outputs: { stdout: "" } };
            const done = await behavior.methods.create_result.execute({
                intent: { ...intent, setup_steps: [] }, folder, checkout, database: "succeeded", setup: "skipped", processes: [], route: "skipped",
            }, { writeResource: async () => undefined });
            let kept = true;
            try { await Deno.stat(folder); } catch { kept = false; }
            return [done.ready, done.removed, kept];
        } finally {
            await Deno.remove(folder, { recursive: true }).catch(() => undefined);
        }
    };
    assertEquals(await run(true), [true, true, false]);
    assertEquals(await run(false), [false, false, true]);
});

Deno.test("create_result forwards seed_promoted and seed_agent_digest from result.json for ordinary and nested-fleet defaults", async () => {
    const { behavior } = await import("./assets.ts");
    const checkout = { status: "succeeded", outputs: { stdout: `orbit-commit=${commit}` } };
    const containerPhases = {
        launch: "succeeded", workspace: checkout, deploy: [], processes: "succeeded", seed: "succeeded",
        t3: "skipped", register: "skipped", server: null,
    };
    for (const containerIntent of [{ mail: null }, { mail: null, club_key: {} }]) {
        const folder = await Deno.makeTempDir({ prefix: "orbit-ansible-" });
        await Deno.writeTextFile(`${folder}/result.json`, JSON.stringify({
            seed_promoted: true, seed_agent_digest: "digest-123",
        }));
        try {
            const done = await behavior.methods.create_result.execute({
                intent: { ...intent, setup_steps: [], route: null, container: containerIntent },
                folder,
                checkout,
                database: "succeeded",
                setup: "skipped",
                processes: [],
                container: containerPhases,
                route: "skipped",
            }, { writeResource: async () => undefined });
            const receipt = JSON.parse(done.stdout);
            assertEquals(done.ready, true);
            assertEquals(receipt.seed_promoted, true);
            assertEquals(receipt.seed_agent_digest, "digest-123");
        } finally {
            await Deno.remove(folder, { recursive: true }).catch(() => undefined);
        }
    }
});
