const [stock, binary] = Deno.args;
const { readReplies, selectPairings, selectSessions } = await import(
    `${stock}/swamp/extensions/behaviors/operations/conn-revocation/mod.ts`
);
const equal = (actual: unknown, expected: unknown) => {
    if (JSON.stringify(actual) !== JSON.stringify(expected)) {
        throw new Error("Stock component expectation failed");
    }
};
const session = (sessionId: string, label: string, current = false) => ({
    sessionId,
    client: { label },
    current,
    subject: "one-time-token",
});
const pairing = (id: number, label: string, held = false) => ({
    id,
    label,
    ipAddress: "192.0.2.1",
    issuedAfter: "2026-01-01T00:00:00.010Z",
    expiresAt: "2026-01-01T00:00:00.020Z",
    delivered: true,
    held,
});
const directory = await Deno.makeTempDir({
    dir: "/tmp",
    prefix: "orbit-conn-revoke.",
});
const cases = {
    async cleanup_preserves_current_session_and_accepts_zero_revocations() {
        const rows = JSON.stringify([
            session("self", "Gateway", true),
            session("old", "Gateway"),
            session("other", "Other"),
        ]);
        equal(selectSessions(rows, ["Gateway"]), ["old"]);
        equal(selectSessions(rows, ["Absent"]), []);
        await Deno.writeTextFile(
            `${directory}/session-0.json`,
            '{"revoked":false}',
        );
        equal(
            JSON.parse(
                (await readReplies(directory, "session", ["succeeded"])).stdout,
            ),
            { valid: true, completed: [0], revoked: 0 },
        );
    },
    duplicate_inventory_fails_closed() {
        try {
            selectSessions(
                JSON.stringify([
                    session("old", "Gateway"),
                    session("old", "Other"),
                ]),
                ["Gateway"],
            );
        } catch {
            return;
        }
        throw new Error("Stock accepted duplicate inventory");
    },
    pairing_matches_mcp_inside_inclusive_window_unless_held() {
        const rows = JSON.stringify([
            {
                sessionId: "oauth",
                subject: "mcp-client",
                client: { ipAddress: "192.0.2.1" },
                issuedAt: "2026-01-01T00:00:00.020Z",
            },
            session("linked", "Phone"),
        ]);
        equal(selectPairings(rows, [pairing(1, "Phone")]).ids, [
            "oauth",
            "linked",
        ]);
        equal(selectPairings(rows, [pairing(1, "Phone", true)]).ids, [
            "linked",
        ]);
    },
    async each_delivered_pairing_requires_a_confirmed_revocation() {
        const rows = [session("a", "Phone"), session("b", "Laptop")];
        const pairings = [pairing(1, "Phone"), pairing(2, "Laptop")];
        const selected = selectPairings(JSON.stringify(rows), pairings);
        await Deno.writeTextFile(
            `${directory}/session-0.json`,
            '{"revoked":true}',
        );
        const unmatched = "conn.revocation_unmatched";
        equal(
            JSON.parse(
                (await readReplies(directory, "session", [
                    "succeeded",
                    "failed",
                ], selected.pairings)).stdout,
            ),
            { valid: false, completed: [0], revoked: 1, error_code: unmatched },
        );
        try {
            selectPairings(JSON.stringify(rows.slice(0, 1)), pairings);
        } catch (error) {
            if (error instanceof Error && error.message === unmatched) return;
            throw error;
        }
        throw new Error("Stock accepted a missing delivered pairing");
    },
    async false_link_reply_is_completed_and_missing_reply_is_failed() {
        await Deno.writeTextFile(
            `${directory}/link-0.json`,
            '{"revoked":true}',
        );
        await Deno.writeTextFile(
            `${directory}/link-1.json`,
            '{"revoked":false}',
        );
        equal(
            JSON.parse(
                (await readReplies(directory, "link", [
                    "succeeded",
                    "succeeded",
                    "failed",
                ])).stdout,
            ),
            { valid: false, completed: [0, 1], revoked: 1 },
        );
    },
};

try {
    for (const [name, run] of Object.entries(cases)) {
        await run();
        const result = await new Deno.Command(binary, {
            args: ["--exact", `conn::tests::${name}`],
        }).output();
        if (
            !result.success ||
            !new TextDecoder().decode(result.stdout).includes("1 passed;")
        ) {
            throw new Error(`Candidate component case failed: ${name}`);
        }
    }
} finally {
    await Deno.remove(directory, { recursive: true });
}
try {
    await Deno.stat(directory);
    throw new Error("Disposable replies remain");
} catch (error) {
    if (!(error instanceof Deno.errors.NotFound)) throw error;
}
console.log(
    JSON.stringify({ matched: Object.keys(cases).length, leftovers: 0 }),
);
