// Run from the repository root with Deno's read, write and git run permissions.
import { deepStrictEqual, throws } from "node:assert/strict";
import * as current from "../../../../swamp/extensions/behaviors/operations/firewall/plan.ts";

Deno.test("both Swamp releases remove only the unowned protocols", async () => {
    const previous = await new Deno.Command("git", {
        args: [
            "show",
            "f49b2109:swamp/extensions/behaviors/operations/firewall/plan.ts",
        ],
    }).output();
    if (!previous.success) {
        throw new Error(new TextDecoder().decode(previous.stderr));
    }

    const path = await Deno.makeTempFile({ suffix: ".ts" });
    try {
        await Deno.writeFile(path, previous.stdout);
        const { check, plan } = await import(`file://${path}`);
        const fixture = JSON.parse(
            await Deno.readTextFile(
                new URL("./firewall-remove-rollback.json", import.meta.url),
            ),
        ) as Record<string, { owned: string[]; intent: { rule: object } }>;
        const protocols = ["tcp", "udp"];
        const inventory = (remaining: string[]) =>
            [
                "Status: active",
                ...remaining.map((protocol, index) =>
                    `[ ${index + 1}] 443/${protocol} ALLOW IN Anywhere`
                ),
                ...remaining.map((protocol, index) =>
                    `[ ${
                        remaining.length + index + 1
                    }] 443/${protocol} (v6) ALLOW IN Anywhere (v6)`
                ),
            ].join("\n");

        for (const [name, { owned, intent }] of Object.entries(fixture)) {
            const deletes = protocols.filter((protocol) =>
                !owned.includes(protocol)
            ).flatMap((protocol) =>
                ["0.0.0.0/0", "::/0"].map((source) => [
                    "timeout",
                    "60",
                    "/usr/sbin/ufw",
                    "--force",
                    "delete",
                    "allow",
                    "in",
                    "proto",
                    protocol,
                    "from",
                    source,
                    "to",
                    "any",
                    "port",
                    "443",
                ])
            );
            deepStrictEqual(plan(intent, inventory(protocols)), deletes, name);
            deepStrictEqual(
                current.plan(intent, inventory(protocols)),
                deletes,
                name,
            );
            deepStrictEqual(check(intent, inventory(owned), deletes.length), {
                backend: "absent",
            }, name);
        }

        const intent = fixture.tcp.intent;
        throws(
            () =>
                plan({
                    ...intent,
                    rule: { ...intent.rule, retain: { tcp: true, udp: false } },
                }, inventory(protocols)),
            /firewall\.input_invalid/,
        );
    } finally {
        await Deno.remove(path);
    }
});
