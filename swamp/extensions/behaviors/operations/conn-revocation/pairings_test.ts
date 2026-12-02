import { assertEquals, assertRejects, assertThrows } from "jsr:@std/assert@1";
import { createModelTestContext } from "jsr:@swamp-club/swamp-testing@0.20261016.58";
import { behavior, readReplies, selectPairings } from "./mod.ts";
import { sessionInventory } from "./read_sessions.ts";

const fixture = async (name: string) =>
    JSON.parse(
        await Deno.readTextFile(new URL(`./fixtures/${name}`, import.meta.url)),
    );
const frame = await fixture("stock-0.1.7-clone-1838-auth-access.json");
const rows = sessionInventory(frame)!;
const cli = await fixture("stock-0.1.7-clone-1838-cli-sessions.json");
const mini = {
    id: 1899,
    label: "mini via Orbit p5eflnvr",
    ipAddress: "10.44.0.9",
    issuedAfter: "2026-11-10T16:52:41.000000Z",
    expiresAt: "2026-11-10T16:57:43.000000Z",
    delivered: true,
};
const conn = {
    id: 1898,
    label: "nick via Orbit xfw0gxzm",
    ipAddress: "10.44.0.6",
    issuedAfter: "2026-11-10T16:51:54.095Z",
    expiresAt: "2026-11-10T16:56:54.095Z",
    delivered: true,
};

Deno.test("real stock CLI-linked and Conn sessions are selected from the upstream snapshot", () => {
    const selected = selectPairings(JSON.stringify(rows), [mini, conn]);
    assertEquals(selected.ids, [
        "10275507-0526-4a7e-b365-be59aa9f5439",
        "855dbc55-99e7-4d3b-8ea2-548df4165297",
    ]);
    assertEquals(selected.pairings, [
        { id: 1899, delivered: true, indices: [1] },
        { id: 1898, delivered: true, indices: [0] },
    ]);
    // The independent local CLI read confirms the same two session IDs.
    assertEquals(
        selectPairings(JSON.stringify(cli), [mini, conn]).ids.sort(),
        [...selected.ids].sort(),
    );
});

Deno.test("MCP attribution includes every match and excludes current, other subject, IP and window", () => {
    const base = {
        sessionId: "inside",
        subject: "mcp-client",
        current: false,
        issuedAt: "2026-11-10T16:53:21.318Z",
        client: { label: "arbitrary OAuth client", ipAddress: "10.44.0.9" },
    };
    const inventory = [
        base,
        { ...base, sessionId: "start", issuedAt: mini.issuedAfter },
        { ...base, sessionId: "end", issuedAt: mini.expiresAt },
        { ...base, sessionId: "current", current: true },
        { ...base, sessionId: "other-subject", subject: "cli-issued-session" },
        { ...base, sessionId: "other-ip", client: { ipAddress: "10.44.0.99" } },
        { ...base, sessionId: "missing-ip", client: { label: mini.label } },
        { ...base, sessionId: "before", issuedAt: "2026-11-10T16:52:40.999Z" },
        { ...base, sessionId: "after", issuedAt: "2026-11-10T16:57:43.001Z" },
        { ...base, sessionId: "missing-time", issuedAt: undefined },
    ];
    assertEquals(selectPairings(JSON.stringify(inventory), [mini]).ids, [
        "inside",
        "start",
        "end",
    ]);
});

Deno.test("a delivered pairing without a match stops selection before publishing any requests", async () => {
    const directory = await Deno.makeTempDir({
        prefix: "orbit-conn-revoke.",
        dir: "/tmp",
    });
    try {
        await Deno.writeTextFile(`${directory}/inventory.json`, "[]");
        const { context, getWrittenResources } = createModelTestContext();
        await assertRejects(
            () =>
                behavior.methods.select.execute({
                    directory,
                    intent: {
                        url: "http://t3.test",
                        labels: [],
                        links: ["owned-link"],
                        pairings: [mini],
                    },
                }, context),
            Error,
            "conn.revocation_unmatched",
        );
        assertEquals(getWrittenResources(), []);
        assertThrows(
            () =>
                selectPairings(JSON.stringify(rows), [mini, {
                    ...conn,
                    label: "absent",
                }]),
            Error,
            "conn.revocation_unmatched",
        );
        assertEquals(
            selectPairings("[]", [{ ...mini, delivered: false }]).ids,
            [],
        );
    } finally {
        await Deno.remove(directory, { recursive: true });
    }
});

Deno.test("zero actual revocations for any delivered pairing fail even when another pairing revoked a session", async () => {
    const directory = await Deno.makeTempDir({
        prefix: "orbit-conn-revoke.",
        dir: "/tmp",
    });
    try {
        await Deno.writeTextFile(
            `${directory}/session-0.json`,
            '{"revoked":false}',
        );
        await Deno.writeTextFile(
            `${directory}/session-1.json`,
            '{"revoked":true}',
        );
        for (
            const statuses of [["succeeded"], [
                "succeeded",
                "succeeded",
            ]]
        ) {
            const result = await readReplies(directory, "session", statuses, [
                { id: mini.id, delivered: true, indices: [0] },
                { id: conn.id, delivered: true, indices: [1] },
            ]);
            assertEquals(result.valid, false);
            assertEquals(
                JSON.parse(result.stdout).error_code,
                "conn.revocation_unmatched",
            );
        }
        await Deno.writeTextFile(
            `${directory}/session-0.json`,
            '{"revoked":true}',
        );
        assertEquals(
            (await readReplies(
                directory,
                "session",
                ["succeeded", "succeeded"],
                [
                    { id: mini.id, delivered: true, indices: [0] },
                    { id: conn.id, delivered: true, indices: [1] },
                ],
            )).valid,
            true,
        );
    } finally {
        await Deno.remove(directory, { recursive: true });
    }
});

Deno.test("a matched session whose revoke failed is a retryable failure, never unmatched", async () => {
    const directory = await Deno.makeTempDir({
        prefix: "orbit-conn-revoke.",
        dir: "/tmp",
    });
    try {
        const held = [{ id: 1900, delivered: true, indices: [0] }];
        // A timeout, a refusal or a 5xx: curl fails the step and leaves no reply.
        for (const status of ["failed", "cancelled", "skipped"]) {
            assertEquals(
                await readReplies(directory, "session", [status], held),
                {
                    valid: false,
                    stdout: '{"valid":false,"completed":[],"revoked":0}',
                },
            );
        }
        // The request succeeded, but its reply is unreadable.
        await Deno.writeTextFile(
            `${directory}/session-0.json`,
            "<html>502</html>",
        );
        assertEquals(
            JSON.parse(
                (await readReplies(directory, "session", ["succeeded"], held))
                    .stdout,
            ),
            { valid: false, completed: [], revoked: 0 },
        );
        // One revoke answered that it found nothing, the other request failed: nothing is proven, so nothing is unmatched.
        await Deno.writeTextFile(
            `${directory}/session-0.json`,
            '{"revoked":false}',
        );
        const partial = await readReplies(
            directory,
            "session",
            ["succeeded", "failed"],
            [
                { id: mini.id, delivered: true, indices: [0] },
                { id: conn.id, delivered: true, indices: [1] },
            ],
        );
        assertEquals(partial.valid, false);
        assertEquals(JSON.parse(partial.stdout).error_code, undefined);
        // Every revoke answered and none revoked the pairing's session: that alone is unmatched.
        assertEquals(
            JSON.parse(
                (await readReplies(directory, "session", ["succeeded"], held))
                    .stdout,
            ).error_code,
            "conn.revocation_unmatched",
        );
    } finally {
        await Deno.remove(directory, { recursive: true });
    }
});

Deno.test("an empty pairing or session selection fails before publishing requests", async () => {
    const directory = await Deno.makeTempDir({
        prefix: "orbit-conn-revoke.",
        dir: "/tmp",
    });
    try {
        await Deno.writeTextFile(`${directory}/inventory.json`, "[]");
        for (const pairings of [[], [{ ...mini, delivered: false }]]) {
            const { context, getWrittenResources } = createModelTestContext();
            await assertRejects(
                () =>
                    behavior.methods.select.execute({
                        directory,
                        intent: {
                            url: "http://t3.test",
                            labels: [],
                            links: ["owned-link"],
                            pairings,
                        },
                    }, context),
                Error,
                "conn.revocation_unmatched",
            );
            assertEquals(getWrittenResources(), []);
        }
    } finally {
        await Deno.remove(directory, { recursive: true });
    }
});

Deno.test("an undelivered pairing still requires an actual session revocation", async () => {
    const directory = await Deno.makeTempDir({
        prefix: "orbit-conn-revoke.",
        dir: "/tmp",
    });
    try {
        await Deno.writeTextFile(
            `${directory}/session-0.json`,
            '{"revoked":false}',
        );
        const reply = await readReplies(directory, "session", ["succeeded"], [
            { id: mini.id, delivered: false, indices: [0] },
        ]);
        assertEquals(reply.valid, false);
        assertEquals(
            JSON.parse(reply.stdout).error_code,
            "conn.revocation_unmatched",
        );
    } finally {
        await Deno.remove(directory, { recursive: true });
    }
});

Deno.test("a held pairing matches only its exact label, never an MCP session of its Node in its window", () => {
    const inventory = [
        { sessionId: "held", subject: "one-time-token", current: false, issuedAt: "2026-11-10T16:53:00.000Z", client: { label: "mini via Orbit h3ld0000", ipAddress: "10.44.0.209" } },
        { sessionId: "cli", subject: "mcp-client", current: false, issuedAt: "2026-11-10T16:53:21.318Z", client: { label: "arbitrary OAuth client", ipAddress: "10.44.0.9" } },
    ];
    const held = { ...mini, id: 1900, label: "mini via Orbit h3ld0000", held: true };
    assertEquals(selectPairings(JSON.stringify(inventory), [held]).ids, ["held"]);
    assertEquals(selectPairings(JSON.stringify(inventory), [{ ...held, held: false }]).ids, ["held", "cli"]);
});

Deno.test("a held pairing matches its exact label as an Orbit-held session too, and a device pairing never does", () => {
    const label = "mini via Orbit h3ld0001";
    const inventory = [
        { sessionId: "token", subject: "one-time-token", current: false, client: { label } },
        { sessionId: "orbit", subject: "orbit-held-session", current: false, client: { label } },
        { sessionId: "other", subject: "orbit-held-session", current: false, client: { label: "mini via Orbit other000" } },
    ];
    const held = { ...mini, id: 1901, label, held: true };
    for (const row of inventory.slice(0, 2)) {
        assertEquals(selectPairings(JSON.stringify([row, inventory[2]]), [held]).ids, [row.sessionId]);
    }
    assertEquals(selectPairings(JSON.stringify(inventory), [held]).ids, ["token", "orbit"]);
    // A device pairing with the same label keeps matching only its token-exchange session.
    assertEquals(selectPairings(JSON.stringify(inventory), [{ ...held, held: false }]).ids, ["token"]);
});

Deno.test("a held revoke fails, never unmatched, when an inventory row omits subject, current or client", async () => {
    const label = "mini via Orbit h3ld0002";
    const held = { ...mini, id: 1902, label, held: true };
    const complete = { sessionId: "held", subject: "one-time-token", current: false, client: { label } };
    assertEquals(selectPairings(JSON.stringify([complete]), [held]).ids, ["held"]);
    const directory = await Deno.makeTempDir({
        prefix: "orbit-conn-revoke.",
        dir: "/tmp",
    });
    try {
        for (
            const row of [
                { sessionId: "held", current: false, client: { label } },
                { sessionId: "held", subject: "one-time-token", client: { label } },
                { sessionId: "held", subject: "one-time-token", current: false },
                { sessionId: "held", subject: "one-time-token", current: false, client: null },
                { sessionId: "held", subject: 7, current: false, client: { label } },
            ]
        ) {
            assertThrows(() => selectPairings(JSON.stringify([row]), [held]));
            await Deno.writeTextFile(`${directory}/inventory.json`, JSON.stringify([complete, row].map((item, index) => ({ ...item, sessionId: `s${index}` }))));
            const { context, getWrittenResources } = createModelTestContext();
            await assertRejects(
                () =>
                    behavior.methods.select.execute({
                        directory,
                        intent: { url: "http://t3.test", labels: [], links: [], pairings: [held] },
                    }, context),
                Error,
                "conn.revocation_failed",
            );
            assertEquals(getWrittenResources(), []);
        }
        // A device revoke keeps reading the rows it always read.
        assertEquals(
            selectPairings(JSON.stringify([{ sessionId: "token", subject: "one-time-token", client: { label } }]), [{ ...held, held: false }]).ids,
            ["token"],
        );
    } finally {
        await Deno.remove(directory, { recursive: true });
    }
});
